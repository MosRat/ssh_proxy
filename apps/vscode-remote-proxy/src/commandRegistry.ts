import * as vscode from 'vscode';
import { redactSshProxyText } from './sshProxyCliUtils';
import { REMOTE_PROXY_COMMANDS, RemoteProxyCommandHandler } from './commandDefinitions';

export type RemoteProxyCommandController = Record<RemoteProxyCommandHandler, () => unknown> & {
  onConfigChanged(): unknown;
};

export function registerRemoteProxyCommands(
  context: vscode.ExtensionContext,
  controllerProvider: () => RemoteProxyCommandController | undefined,
): void {
  context.subscriptions.push(
    ...REMOTE_PROXY_COMMANDS.map(({ command, handler }) => (
      vscode.commands.registerCommand(command, async () => {
        try {
          return await controllerProvider()?.[handler]();
        } catch (error) {
          void vscode.window.showErrorMessage(redactSshProxyText(String(error)));
        }
      })
    )),
    vscode.workspace.onDidChangeConfiguration((event) => {
      if (event.affectsConfiguration('remoteProxy')) {
        void Promise.resolve(controllerProvider()?.onConfigChanged()).catch(error => vscode.window.showErrorMessage(redactSshProxyText(String(error))));
      }
    }),
  );
}
