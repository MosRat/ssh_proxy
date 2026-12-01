import { asRecord, asString } from './jsonValues';
import * as vscode from 'vscode';
import { detectActiveSshRemoteCommand } from './activeSshRemote';
import { registerRemoteProxyCommands } from './commandRegistry';
import { applyHostProfile, clearSshHost, readConfig, readHostProfile, setManualProxyUrl, setSshHost } from './config';
import {
  REMOTE_PROXY_DIAGNOSTICS_HEADER,
  REMOTE_PROXY_DIAGNOSTICS_SKIP_LINE,
} from './diagnosticsPresenter';
import { detectLocalProxy, findProbeCandidates, makeRemoteProxyUrl } from './proxyDetection';
import { buildLocalProxyPickItems, buildSshHostPickItems, sshHostPickPlaceholder } from './quickPickItems';
import { recordHealthCheckFailure } from './reliabilityPolicy';
import { getRemoteContext } from './remoteContext';
import { buildRemoteProxyMenuItems } from './remoteProxyMenu';
import { readSshHostEntries } from './sshConfig';
import { ForwardingBackend } from './forwardingBackend';
import { healthCheckIntervalMs, shouldRunTimedCheck } from './healthMonitor';
import { findAvailableSshProxyCli } from './sshProxyCli';
import {
  describeSshProxyDiscovery,
  resolveSshProxyExecutableCandidates,
  sshProxyUnavailableCandidatesMessage,
} from './sshProxyDiscovery';
import { isSshProxyDaemonInstallCancelledMessage, redactSshProxyText } from './sshProxyCliUtils';
import { isSshProxyDaemonRejectedError, SshProxyKernelBackend } from './sshProxyKernelBackend';
import { SshProxyKernelStatusSnapshot } from './sshProxyKernelStatus';
import { buildRemoteProxyStatusLines } from './statusDisplay';
import { describeRemoteProxyMenuPlaceholder, updateRemoteProxyStatusBar } from './statusPresenter';
import {
  checkApplySettingsPreflight,
  checkCleanupPreflight,
  checkStartPreflight,
  planAutoStart,
} from './startupCoordinator';
import { AppliedProxy, ForwardingBackendKind, RemoteProxyConfig, SshTargetConfig } from './types';
import { detectSshHostFromVsCodeStorage } from './vscodeStorage';

let controller: RemoteProxyController | undefined;

interface StatusSnapshot {
  readonly lines: string[];
  readonly detectedHost: string | undefined;
  readonly detectedSource: string | undefined;
  readonly detectedConfidence: string;
  readonly proxy: AppliedProxy | undefined;
  readonly kernelStatus: SshProxyKernelStatusSnapshot | undefined;
}

export function activate(context: vscode.ExtensionContext): void {
  const output = vscode.window.createOutputChannel('Remote Proxy');
  controller = new RemoteProxyController(output, context);
  context.subscriptions.push(output, controller);
  registerRemoteProxyCommands(context, () => controller);

  void controller.maybeAutoStart().catch(error => output.appendLine(redactSshProxyText(String(error))));
}

export async function deactivate(): Promise<void> {
  await controller?.dispose();
}

class RemoteProxyController implements vscode.Disposable {
  private readonly sshProxyBackend: SshProxyKernelBackend;
  private forwarder: ForwardingBackend;
  private readonly statusBar: vscode.StatusBarItem;
  private readonly monitorTimer: NodeJS.Timeout;
  private disposal: Promise<void> | undefined;
  private monitoring = false;
  private applyingEpoch: number | undefined;
  private get applying(): boolean { return this.applyingEpoch === this.startEpoch; }
  private startEpoch = 0;
  private lastResolvedTargetKey: string | undefined;
  private lastResolvedSshTarget: SshTargetConfig | undefined;
  private lastLoggedSshHostResolution: string | undefined;
  private lastHealthCheckAt = 0;
  private healthFailures = 0;

  public constructor(private readonly output: vscode.OutputChannel, private readonly context: vscode.ExtensionContext) {
    this.sshProxyBackend = new SshProxyKernelBackend(output, context.extensionPath);
    this.forwarder = this.sshProxyBackend;
    this.statusBar = vscode.window.createStatusBarItem(vscode.StatusBarAlignment.Left, 30);
    this.statusBar.command = 'remoteProxy.openMenu';
    this.statusBar.tooltip = undefined;
    this.statusBar.show();
    this.sshProxyBackend.onDidChange(() => this.updateStatusBar());
    this.monitorTimer = setInterval(() => {
      void this.monitorHostChange();
    }, 5000);
    this.context.subscriptions.push(vscode.window.onDidChangeWindowState((state) => {
      if (state.focused) {
        void this.monitorHostChange();
      }
    }));
    this.updateStatusBar();
  }

  private async ensureForwardingBackend(config: RemoteProxyConfig): Promise<ForwardingBackend> {
    const desired = await this.selectForwardingBackend(config);
    if (desired !== this.forwarder) {
      await this.forwarder.stop();
      this.forwarder = desired;
    }
    return this.forwarder;
  }

  private async selectForwardingBackend(config: RemoteProxyConfig): Promise<ForwardingBackend> {
    const resolved = await findAvailableSshProxyCli(
      config.sshProxyExecutable,
      this.output,
      { extensionPath: this.context.extensionPath },
    );
    if (resolved) {
      void config;
      this.log(`Using ${describeSshProxyDiscovery(resolved.discovery)} as Remote Proxy daemon client.`);
      return this.sshProxyBackend;
    }
    const unavailable = sshProxyUnavailableCandidatesMessage(resolveSshProxyExecutableCandidates(
      config.sshProxyExecutable,
      { extensionPath: this.context.extensionPath },
    ));
    this.log(`${unavailable} ssh_proxy daemon client is required in production mode.`);
    return this.sshProxyBackend;
  }

  private getBackendName(): ForwardingBackendKind {
    return 'ssh_proxy';
  }

  public async maybeAutoStart(): Promise<void> {
    let config = readConfig();
    const remote = getRemoteContext(config.sshHostOverride);
    const decision = planAutoStart(config, remote);
    if (decision.action === 'skip') {
      this.log(decision.outputLine);
      if (decision.statusText) {
        this.updateStatusBar(decision.statusText);
      }
      return;
    }

    await this.start({ interactive: false });
  }

  public async start(options: { interactive: boolean } = { interactive: true }): Promise<void> {
    if (this.disposal || this.applying) {
      return;
    }

    const epoch = this.startEpoch;
    let config = readConfig();
    const remote = getRemoteContext(config.sshHostOverride);
    const preflight = checkStartPreflight(config, remote);
    if (preflight.action === 'disabled') {
      if (options.interactive) vscode.window.showInformationMessage(preflight.informationMessage);
      return;
    }
    if (preflight.action === 'unsupported-remote') {
      if (options.interactive) vscode.window.showWarningMessage(preflight.warningMessage);
      this.log(preflight.outputLine);
      return;
    }

    const sshHost = await this.resolveSshHost(config, options.interactive);
    if (epoch !== this.startEpoch || this.applying) return;
    if (!sshHost) {
      this.log(`Cannot start: remote=${JSON.stringify(remote)}`);
      if (options.interactive) {
        vscode.window.showWarningMessage('Remote Proxy needs an SSH host alias. Run "Remote Proxy: Pick SSH Host" or set remoteProxy.ssh.host.');
      } else {
        this.updateStatusBar('$(question) Proxy host');
      }
      return;
    }

    this.applyingEpoch = epoch;
    this.updateStatusBar('$(sync~spin) Proxy');
    let retryAfterDaemonInstall = false;
    try {
      const targetKey = this.lastResolvedTargetKey ?? sshHost;
      config = applyHostProfile(config, readHostProfile([sshHost, targetKey]));
      const local = await detectLocalProxy(config);
      if (epoch !== this.startEpoch) return;
      if (!local) {
        this.log('No local proxy detected.');
        if (!options.interactive) return;
        const action = await vscode.window.showWarningMessage(
          'No local proxy was detected.',
          'Pick Local Proxy',
          'Open Settings'
        );
        if (action === 'Pick Local Proxy') {
          await this.pickLocalProxy();
        } else if (action === 'Open Settings') {
          await this.openSettings();
        }
        return;
      }

      const backend = await this.ensureForwardingBackend(config);
      const applied: AppliedProxy = {
        local,
        remoteUrl: makeRemoteProxyUrl(local, config.remoteBindHost, config.remotePort),
        remotePort: config.remotePort,
        remoteBindHost: config.remoteBindHost,
        sshTarget: this.lastResolvedSshTarget,
        workspaceId: targetKey,
      };
      this.log(`Starting daemon-owned proxy session for ${sshHost} (${targetKey}).`);
      if (epoch !== this.startEpoch) return;
      await backend.startAndWait(config, sshHost, applied, 900);
      if (epoch !== this.startEpoch) return;
      this.healthFailures = 0;
      this.lastHealthCheckAt = 0;
      const active = backend.appliedProxy ?? applied;
      if (!active) {
        throw new Error('forwarding backend did not produce an applied proxy');
      }
      if (options.interactive) vscode.window.showInformationMessage(redactSshProxyText(`Remote Proxy active: ${active.remoteUrl}`));
    } catch (error) {
      if (epoch !== this.startEpoch || (error instanceof Error && error.name === 'AbortError')) return;
      const failure = await this.handleStartFailure(error, options, config);
      if (epoch !== this.startEpoch) return;
      if (failure === 'retry') {
        retryAfterDaemonInstall = true;
      } else if (failure !== 'handled') {
        const message = error instanceof Error ? error.message : String(error);
        this.log(`Start failed: ${message}`);
        this.forwarder.fail(message);
        if (options.interactive) vscode.window.showErrorMessage(redactSshProxyText(`Remote Proxy failed: ${message}`));
      }
    } finally {
      if (this.applyingEpoch === epoch) this.applyingEpoch = undefined;
      if (epoch === this.startEpoch) this.updateStatusBar();
    }
    if (retryAfterDaemonInstall && epoch === this.startEpoch) {
      await this.start({ interactive: false });
    }
  }

  public async stop(): Promise<void> {
    await this.stopForwarder();
    vscode.window.showInformationMessage('Remote Proxy stopped.');
    this.updateStatusBar();
  }

  public async restart(options = { interactive: true }): Promise<void> {
    const stopped = this.stopForwarder();
    const epoch = this.startEpoch;
    try {
      await stopped;
    } catch (error) {
      this.log(`Daemon stop failed during restart: ${error}`);
    }
    if (epoch === this.startEpoch) await this.start(options);
  }

  public async cleanupRemote(): Promise<void> {
    const config = readConfig();
    const remote = getRemoteContext(config.sshHostOverride);
    const preflight = checkCleanupPreflight(config, remote);

    if (preflight.action === 'unsupported-remote') {
      vscode.window.showWarningMessage(preflight.warningMessage);
      return;
    }

    const sshHost = await this.resolveSshHost(config, true);
    if (!sshHost) {
      vscode.window.showWarningMessage('Remote Proxy cleanup needs an SSH host alias.');
      return;
    }

    const confirmation = await vscode.window.showWarningMessage(
      `Clean Remote Proxy settings on ${sshHost}? This removes managed VS Code machine proxy settings, terminal proxy env, server-env-setup block, remote status file, and global Git proxy config.`,
      { modal: true },
      'Clean Remote'
    );
    if (confirmation !== 'Clean Remote') {
      return;
    }

    try {
      if (this.forwarder.currentSshHost === sshHost) {
        await this.stopForwarder();
      } else {
        const resolved = await findAvailableSshProxyCli(config.sshProxyExecutable, this.output, { extensionPath: this.context.extensionPath });
        if (!resolved) throw new Error('ssh_proxy executable unavailable');
        const stopped = await resolved.cli.downJson({ workspace: this.lastResolvedTargetKey ?? sshHost, target: sshHost });
        if (asRecord(stopped)?.ok === false) throw new Error("Daemon rejected session cleanup");
      }
      vscode.window.showInformationMessage(`Remote Proxy cleanup requested through daemon on ${sshHost}.`);
    } catch (error) {
      const message = error instanceof Error ? error.message : String(error);
      this.log(`Cleanup failed: ${message}`);
      vscode.window.showErrorMessage(redactSshProxyText(`Remote Proxy cleanup failed: ${message}`));
    } finally {
      this.updateStatusBar();
    }
  }

  public async applySettingsOnly(): Promise<void> {
    let config = readConfig();
    const remote = getRemoteContext(config.sshHostOverride);
    const preflight = checkApplySettingsPreflight(config, remote);

    if (preflight.action === 'unsupported-remote') {
      vscode.window.showWarningMessage(preflight.warningMessage);
      return;
    }

    const sshHost = await this.resolveSshHost(config, true);
    if (!sshHost) {
      vscode.window.showWarningMessage('Remote Proxy settings need an SSH host alias. Run "Remote Proxy: Pick SSH Host" or set remoteProxy.ssh.host.');
      return;
    }

    try {
      const targetKey = this.lastResolvedTargetKey ?? sshHost;
      config = applyHostProfile(config, readHostProfile([sshHost, targetKey]));
      const activeProxy = this.forwarder.appliedProxy;
      const local = activeProxy?.local ?? await detectLocalProxy(config);
      if (!local) {
        vscode.window.showWarningMessage('Remote Proxy settings need a detectable local proxy or an active daemon session.');
        return;
      }
      const proxyUrl = activeProxy?.remoteUrl ?? makeRemoteProxyUrl(local, config.remoteBindHost, config.remotePort);
      const resolved = await findAvailableSshProxyCli(
        config.sshProxyExecutable,
        this.output,
        { extensionPath: this.context.extensionPath },
      );
      if (!resolved) {
        throw new Error(sshProxyUnavailableCandidatesMessage(resolveSshProxyExecutableCandidates(
          config.sshProxyExecutable,
          { extensionPath: this.context.extensionPath },
        )));
      }
      const result = await resolved.cli.vscodeApplySettingsJson({
        target: sshHost,
        workspace: targetKey,
        proxyUrl,
      });
      this.log(`ssh_proxy vscode apply-settings: ${JSON.stringify(result)}`);
      await this.sshProxyBackend.refreshStatus();
      vscode.window.showInformationMessage(`Remote Proxy settings apply requested through daemon on ${sshHost}.`);
    } catch (error) {
      const message = error instanceof Error ? error.message : String(error);
      this.log(`Apply settings failed: ${message}`);
      vscode.window.showErrorMessage(redactSshProxyText(`Remote Proxy settings failed: ${message}`));
    }
  }

  public async pickLocalProxy(): Promise<void> {
    const config = readConfig();
    const candidates = await findProbeCandidates(config);
    const picked = await vscode.window.showQuickPick(
      buildLocalProxyPickItems(candidates),
      { title: 'Pick local proxy for remote forwarding' }
    );

    if (!picked) {
      return;
    }

    if (picked.candidate) {
      await setManualProxyUrl(picked.candidate.url);
      vscode.window.showInformationMessage(redactSshProxyText(`Remote Proxy local proxy set to ${picked.candidate.url}`));
      return;
    }

    const value = await vscode.window.showInputBox({
      title: 'Local proxy URL',
      prompt: 'Use a local proxy URL such as http://127.0.0.1:<port> or socks5://127.0.0.1:<port>',
      password: true,
      value: config.localProxyUrl || ''
    });
    if (value) {
      await setManualProxyUrl(value);
      vscode.window.showInformationMessage(redactSshProxyText(`Remote Proxy local proxy set to ${value}`));
    }
  }

  public async pickSshHost(): Promise<string | undefined> {
    const config = readConfig();
    const remote = getRemoteContext(config.sshHostOverride);
    const entries = await readSshHostEntries();
    const current = remote.sshHost ?? config.sshHostOverride;
    const items = buildSshHostPickItems(entries, current);
    const picked = await vscode.window.showQuickPick(
      items,
      {
        title: 'Pick SSH host for Remote Proxy',
        placeHolder: sshHostPickPlaceholder(current)
      }
    );

    if (!picked) {
      return undefined;
    }

    let host = picked.entry?.alias;
    if (picked.manual) {
      host = await vscode.window.showInputBox({
        title: 'SSH host alias',
        prompt: 'Use the same value you pass to ssh, for example my-server or user@example.com',
        value: current || ''
      });
    }

    host = host?.trim();
    if (!host) {
      return undefined;
    }

    await setSshHost(host);
    vscode.window.showInformationMessage(`Remote Proxy SSH host set to ${host}`);
    return host;
  }

  public async clearSshHost(): Promise<void> {
    await clearSshHost();
    vscode.window.showInformationMessage('Remote Proxy SSH host override cleared.');
  }

  public async showStatus(): Promise<void> {
    const snapshot = await this.collectStatusSnapshot();
    this.log(snapshot.lines.join('\n'));
    this.output.show(true);
  }

  public showOutput(): void {
    this.output.show(true);
  }

  public async openSettings(): Promise<void> {
    await vscode.commands.executeCommand('workbench.action.openSettings', '@ext:MosRat-2333.vscode-remote-proxy');
  }

  private async handleStartFailure(
    error: unknown,
    options: { interactive: boolean },
    config: RemoteProxyConfig,
  ): Promise<'handled' | 'retry' | 'unhandled'> {
    if (!isSshProxyDaemonRejectedError(error)) {
      return 'unhandled';
    }

    const message = redactSshProxyText(error.userMessage);
    this.log(`Start blocked: ${message}`);
    if (error.nextAction) {
      this.log(`Daemon repair action: ${error.nextAction}`);
    }
    const repairLabel = asString(asRecord(error.repairAction)?.label);
    if (repairLabel) {
      this.log(`Daemon repair suggestion: ${repairLabel}`);
    }
    this.forwarder.fail(message);

    if (!options.interactive) {
      this.updateStatusBar('$(warning) Proxy daemon');
      return 'handled';
    }

    const installAction = 'Install Daemon';
    const diagnoseAction = 'Diagnose';
    const showOutputAction = 'Show Output';
    const actions = error.requiresDaemon || error.requiresElevation
      ? [installAction, diagnoseAction, showOutputAction]
      : [diagnoseAction, showOutputAction];
    const picked = await vscode.window.showErrorMessage(
      `${message}.`,
      ...actions,
    );

    if (picked === installAction) {
      const installed = await this.installDaemonWithElevation(config);
      return installed ? 'retry' : 'handled';
    }
    if (picked === diagnoseAction) {
      await this.diagnose();
      return 'handled';
    }
    if (picked === showOutputAction) {
      this.output.show(true);
      return 'handled';
    }
    return 'handled';
  }

  private async installDaemonWithElevation(config: RemoteProxyConfig): Promise<boolean> {
    try {
      const resolved = await findAvailableSshProxyCli(
        config.sshProxyExecutable,
        this.output,
        { extensionPath: this.context.extensionPath },
      );
      if (!resolved) {
        throw new Error(sshProxyUnavailableCandidatesMessage(resolveSshProxyExecutableCandidates(
          config.sshProxyExecutable,
          { extensionPath: this.context.extensionPath },
        )));
      }
      await vscode.window.withProgress(
        {
          location: vscode.ProgressLocation.Notification,
          title: 'Installing ssh_proxy daemon. Approve the Windows UAC prompt if it appears.',
          cancellable: false,
        },
        async () => {
          const result = await resolved.cli.installDaemonElevated();
          if (result.stdout.trim()) {
            this.log(`ssh_proxy daemon install result: ${result.stdout.trim()}`);
          }
        },
      );
      this.log('ssh_proxy daemon install completed; retrying proxy session.');
      vscode.window.showInformationMessage('ssh_proxy daemon installed. Retrying Remote Proxy.');
      await delay(1000);
      return true;
    } catch (installError) {
      const message = installError instanceof Error ? installError.message : String(installError);
      if (isSshProxyDaemonInstallCancelledMessage(message)) {
        this.log('ssh_proxy daemon install was cancelled before completion.');
        void vscode.window.showWarningMessage('ssh_proxy daemon install was cancelled.');
        return false;
      }
      this.log(`ssh_proxy daemon install failed: ${message}`);
      if (await vscode.window.showErrorMessage(redactSshProxyText(`ssh_proxy daemon install failed: ${message}`), 'Show Output') === 'Show Output') {
        this.output.show(true);
      }
      return false;
    }
  }

  public async diagnose(): Promise<void> {
    const snapshot = await this.collectStatusSnapshot();
    this.log(REMOTE_PROXY_DIAGNOSTICS_HEADER);
    this.log(snapshot.lines.join('\n'));

    if (this.forwarder === this.sshProxyBackend) {
      try {
        await this.sshProxyBackend.refreshStatus();
        this.log('Remote forward verification is owned by the ssh_proxy daemon; use the daemon job and remote_setup fields above.');
      } catch (error) {
        const message = error instanceof Error ? error.message : String(error);
        this.log(`Daemon status refresh failed: ${message}`);
      }
    } else {
      this.log(REMOTE_PROXY_DIAGNOSTICS_SKIP_LINE);
    }

    const config = readConfig();
    try {
      const resolved = await findAvailableSshProxyCli(
        config.sshProxyExecutable,
        this.output,
        { extensionPath: this.context.extensionPath },
      );
      if (resolved) {
        const report = await resolved.cli.doctorReportJson();
        const text = redactSshProxyText(JSON.stringify(report, null, 2));
        this.log('Remote Proxy report');
        this.log(text);
        const action = await vscode.window.showInformationMessage('Remote Proxy diagnostics collected.', 'Copy Report', 'Show Output');
        if (action === 'Copy Report') {
          await vscode.env.clipboard.writeText(text);
        } else if (action === 'Show Output') {
          this.output.show(true);
        }
      }
    } catch (error) {
      const message = error instanceof Error ? error.message : String(error);
      this.log(`Doctor report collection failed: ${message}`);
    }

    this.output.show(true);
  }

  public async openMenu(): Promise<void> {
    const snapshot = await this.collectStatusSnapshot();
    const items = buildRemoteProxyMenuItems(this.forwarder.status, snapshot, {
      start: () => this.start(),
      restart: () => this.restart(),
      stop: () => this.stop(),
      diagnose: () => this.diagnose(),
      applySettingsOnly: () => this.applySettingsOnly(),
      cleanupRemote: () => this.cleanupRemote(),
      pickLocalProxy: () => this.pickLocalProxy(),
      pickSshHost: () => this.pickSshHost(),
      clearSshHost: () => this.clearSshHost(),
      openSettings: () => this.openSettings(),
      showOutput: () => this.showOutput(),
    });

    const picked = await vscode.window.showQuickPick(items, {
      title: 'Remote Proxy',
      placeHolder: describeRemoteProxyMenuPlaceholder(snapshot, this.forwarder.status)
    });
    await picked?.run();
  }

  private async collectStatusSnapshot(): Promise<StatusSnapshot> {
    const config = readConfig();
    const remote = getRemoteContext(config.sshHostOverride);
    const proxy = this.forwarder.appliedProxy;
    const activeCommandHost = remote.sshHost ? undefined : await detectActiveSshRemoteCommand();
    const storageHost = remote.sshHost || activeCommandHost ? undefined : await detectSshHostFromVsCodeStorage(this.context, { includeGlobalStorage: true });
    const detectedHost = remote.sshHost ?? activeCommandHost?.host ?? storageHost?.host;
    const detectedSource = remote.sshHostSource ?? activeCommandHost?.source ?? storageHost?.source;
    const detectedConfidence = remote.sshHost ? 'high' : activeCommandHost?.confidence ?? storageHost?.confidence ?? 'none';
    const backend = this.getBackendName();
    const kernelStatus = this.getKernelStatus();
    const lines = buildRemoteProxyStatusLines({
      status: this.getEffectiveStatus(),
      backend,
      remoteName: remote.name ?? 'none',
      remoteAuthority: remote.authority ?? 'no authority',
      detectedHost,
      detectedSource,
      detectedConfidence,
      forwardSshHost: this.forwarder.currentSshHost,
      restartBackoff: 'daemon-managed',
      proxy,
      kernelStatus,
      lastError: this.forwarder.lastError,
    });
    return {
      lines,
      detectedHost,
      detectedSource,
      detectedConfidence,
      proxy,
      kernelStatus,
    };
  }

  public async onConfigChanged(): Promise<void> {
    const config = readConfig();
    if (!config.enabled) {
      await this.stopForwarder();
      return;
    }
    this.updateStatusBar();
  }

  public dispose(): Promise<void> {
    this.startEpoch++;
    clearInterval(this.monitorTimer);
    this.disposal ??= this.sshProxyBackend.dispose().finally(() => this.statusBar.dispose());
    return this.disposal;
  }

  private async resolveSshHost(config: RemoteProxyConfig, interactive: boolean): Promise<string | undefined> {
    const remote = getRemoteContext(config.sshHostOverride);
    if (remote.sshHost) {
      this.lastResolvedTargetKey = remote.sshHost;
      this.lastResolvedSshTarget = undefined;
      return remote.sshHost;
    }

    const activeCommandHost = await detectActiveSshRemoteCommand();
    if (activeCommandHost) {
      this.logSshHostResolution(
        'Remote SSH active command',
        activeCommandHost.host,
        activeCommandHost.source,
        activeCommandHost.targetKey,
        interactive,
      );
      this.lastResolvedTargetKey = activeCommandHost.targetKey ?? activeCommandHost.host;
      this.lastResolvedSshTarget = activeCommandHost.sshTarget;
      return activeCommandHost.host;
    }

    const storageHost = await detectSshHostFromVsCodeStorage(this.context, { includeGlobalStorage: config.sshUseStorageFallback });
    if (storageHost?.confidence === 'high') {
      this.logSshHostResolution(
        'VS Code storage',
        storageHost.host,
        storageHost.source,
        storageHost.targetKey,
        interactive,
      );
      this.lastResolvedTargetKey = storageHost.targetKey ?? storageHost.host;
      this.lastResolvedSshTarget = storageHost.sshTarget;
      return storageHost.host;
    }
    if (storageHost) {
      this.logSshHostResolution(
        'low-confidence VS Code storage',
        storageHost.host,
        storageHost.source,
        storageHost.targetKey,
        interactive,
      );
    }

    if (!interactive) {
      return undefined;
    }

    const picked = await this.pickSshHost();
    this.lastResolvedTargetKey = picked;
    this.lastResolvedSshTarget = undefined;
    return picked;
  }

  private logSshHostResolution(
    sourceLabel: string,
    host: string,
    source: string,
    targetKey: string | undefined,
    interactive: boolean,
  ): void {
    const signature = `${sourceLabel}\n${host}\n${source}\n${targetKey ?? ''}`;
    if (!interactive && this.lastLoggedSshHostResolution === signature) {
      return;
    }
    this.lastLoggedSshHostResolution = signature;
    if (sourceLabel === 'low-confidence VS Code storage') {
      this.log(`Ignored low-confidence SSH host candidate from VS Code storage: ${host} (${source})`);
      return;
    }
    this.log(`Resolved SSH host from ${sourceLabel}: ${host} (${source})`);
  }

  private async monitorHostChange(): Promise<void> {
    if (this.monitoring) return;
    this.monitoring = true;
    try {
      await this.checkHostChange();
    } catch (error) {
      this.log(redactSshProxyText(`Proxy monitor failed: ${error}`));
    } finally {
      this.monitoring = false;
    }
  }

  private get hasMonitoredSession(): boolean {
    return !this.disposal && !this.applying && (this.forwarder.status === 'running'
      || (this.forwarder.status !== 'stopped' && !!this.forwarder.currentSshHost));
  }

  private async checkHostChange(): Promise<void> {
    if (!this.hasMonitoredSession) {
      return;
    }

    const config = readConfig();
    if (!config.enabled || !config.autoStart) {
      return;
    }

    const remote = getRemoteContext(config.sshHostOverride);
    if (remote.kind !== 'ssh') {
      return;
    }

    if (!config.restartOnHostChange) {
      await this.monitorHealth(config);
      return;
    }

    const epoch = this.startEpoch;
    const expectedHost = await this.resolveSshHost(config, false);
    if (epoch !== this.startEpoch || this.disposal) return;
    const currentHost = this.forwarder.currentSshHost;
    if (!expectedHost || !currentHost || expectedHost === currentHost) {
      await this.monitorHealth(config);
      return;
    }

    this.log(`Detected Remote SSH host change: ${currentHost} -> ${expectedHost}. Restarting proxy.`);
    await this.restart({ interactive: false });
  }

  private async monitorHealth(config: RemoteProxyConfig): Promise<void> {
    if (!config.healthCheckEnabled || !this.hasMonitoredSession) {
      return;
    }

    const now = Date.now();
    const healthIntervalMs = healthCheckIntervalMs(config.healthCheckIntervalSeconds);
    if (!shouldRunTimedCheck(now, this.lastHealthCheckAt, healthIntervalMs)) {
      return;
    }
    this.lastHealthCheckAt = now;
    const epoch = this.startEpoch;

    try {
      if (this.forwarder === this.sshProxyBackend) {
        await this.sshProxyBackend.refreshStatus();
      }
      if (epoch !== this.startEpoch || this.disposal) return;
      if (this.forwarder.status === 'failed') {
        throw new Error(this.forwarder.lastError ?? 'Daemon reported a failed proxy session');
      }
      if (this.forwarder.status === 'starting') {
        // The daemon owns this retry. Keep polling for its outcome.
        this.healthFailures = 0;
        return;
      }
      if (this.healthFailures > 0) {
        this.log(`Daemon health status recovered after ${this.healthFailures} failed refresh attempt(s).`);
      }
      this.healthFailures = 0;
    } catch (error) {
      const message = error instanceof Error ? error.message : String(error);
      if (epoch !== this.startEpoch || this.disposal) return;
      const decision = recordHealthCheckFailure(this.healthFailures, config.healthCheckFailureThreshold);
      this.healthFailures = decision.failures;
      this.log(`Daemon health status refresh failed (${decision.failures}/${decision.threshold}): ${message}`);
      if (!decision.shouldRestart) {
        return;
      }
      this.forwarder.fail(message);
      this.healthFailures = 0;
      await this.restart({ interactive: false });
    }
  }

  private async stopForwarder(): Promise<void> {
    this.startEpoch++;
    await this.forwarder.stop();
  }

  private getEffectiveStatus(): string {
    return this.forwarder.status;
  }

  private getKernelStatus(): SshProxyKernelStatusSnapshot | undefined {
    return this.forwarder === this.sshProxyBackend ? this.sshProxyBackend.kernelStatus : undefined;
  }

  private log(line: string): void {
    this.output.appendLine(redactSshProxyText(line));
  }

  private updateStatusBar(text?: string): void {
    updateRemoteProxyStatusBar(this.statusBar, {
      status: this.forwarder.status,
      effectiveStatus: this.getEffectiveStatus(),
      backend: this.getBackendName(),
      sshHost: this.forwarder.currentSshHost,
      proxy: this.forwarder.appliedProxy,
      kernelStatus: this.getKernelStatus(),
      lastError: this.forwarder.lastError,
    }, text);
  }

}



function delay(ms: number): Promise<void> {
  return new Promise((resolve) => setTimeout(resolve, ms));
}
