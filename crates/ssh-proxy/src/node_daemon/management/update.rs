use std::{fs, io::Read, path::Path};

use anyhow::{Context, Result, anyhow};
use serde_json::json;
use sha2::{Digest, Sha256};
use ssh_proxy_core::external::ExternalActionClass;
use ssh_proxy_daemon::{
    DaemonStagedUpdate as StagedUpdate, DaemonUpdatePlan,
    DaemonUpdateSwitchPlan as UpdateSwitchPlan,
};
use ssh_proxy_platform::{PlatformCommandPlan, PlatformScriptPlan};

use crate::node_daemon::{NodeManager, NodeRequest, jobs, response_line};

#[cfg(windows)]
mod windows_staging;

const MAX_UPDATE_BYTES: u64 = 256 * 1024 * 1024;

pub(in crate::node_daemon) async fn running_binary_digest() -> Result<String> {
    tokio::task::spawn_blocking(|| {
        #[cfg(target_os = "linux")]
        let path = std::path::PathBuf::from("/proc/self/exe");
        #[cfg(not(target_os = "linux"))]
        let path = std::env::current_exe()?;
        file_sha256_hex(&path)
    })
    .await?
}

impl NodeManager {
    pub(in crate::node_daemon) async fn reconcile_daemon_update_job(&self) -> Result<()> {
        let update_state = self.state.daemon_value().await;
        let outcome = update_state
            .pointer("/update/state")
            .and_then(serde_json::Value::as_str);
        if !matches!(outcome, Some("healthy" | "failed")) {
            return Ok(());
        }
        let Some(job) = self.jobs.get("self-update:pending").await else {
            return Ok(());
        };
        if !matches!(
            job.state,
            jobs::JobState::Queued | jobs::JobState::Running | jobs::JobState::WaitingRetry
        ) {
            return Ok(());
        }
        if outcome == Some("failed") {
            let error = update_state
                .pointer("/update/last_error")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("daemon update failed");
            self.jobs
                .upsert(
                    job.failed(error, Some("update_failed".into())),
                    "daemon self-update failed",
                )
                .await?;
            return Ok(());
        }
        let mut completed = job.transition(jobs::JobState::Healthy, jobs::JobPhase::Healthy, 100);
        completed.blocker = None;
        completed.next_action = None;
        completed.last_error = None;
        self.jobs
            .upsert(completed, "daemon self-update completed after restart")
            .await?;
        Ok(())
    }

    pub(in crate::node_daemon) async fn daemon_update(
        &self,
        request: NodeRequest,
    ) -> Result<String> {
        let _guard = self
            .update_lock
            .try_lock()
            .context("another daemon update is in progress")?;
        anyhow::ensure!(
            self.state.daemon_value().await["update_state"] != "restart_daemon",
            "daemon update is awaiting restart"
        );
        let source = request.update_source.clone();
        self.state
            .record_daemon_update_requested(source.clone())
            .await?;
        let job = jobs::JobRecord::new("self-update:pending", "self_update")
            .transition(jobs::JobState::Running, jobs::JobPhase::StageUpdate, 10)
            .with_next_action("stage_new_binary");
        let job = self
            .jobs
            .upsert(job, "daemon self-update requested")
            .await?;
        let staged = match source.as_deref() {
            Some(source) => match stage_candidate(source.into()).await {
                Ok(staged) => staged,
                Err(err) => {
                    let error = err.to_string();
                    let update_state = self
                        .state
                        .record_daemon_update_state(
                            "failed",
                            Some(source.to_string()),
                            None,
                            None,
                            Some(error.clone()),
                        )
                        .await?;
                    let job = jobs::JobRecord::new(job.id.clone(), "self_update")
                        .transition(jobs::JobState::Failed, jobs::JobPhase::Failed, 100)
                        .failed(error, Some("update_stage_failed".to_string()))
                        .with_next_action("pass a readable ssh_proxy binary with --source");
                    let job = self
                        .jobs
                        .upsert(job, "daemon self-update staging failed")
                        .await?;
                    return response_line(json!({
                        "ok": false,
                        "kind": "daemon_update",
                        "daemon_api": "v0.3",
                        "job": job.to_value(),
                        "update_state": update_state,
                        "requires_daemon": true,
                    }));
                }
            },
            None => {
                let error = "daemon update requires --source in v0.3 staged mode".to_string();
                let update_state = self
                    .state
                    .record_daemon_update_state("blocked", None, None, None, Some(error.clone()))
                    .await?;
                let job = jobs::JobRecord::new(job.id.clone(), "self_update")
                    .failed(error, Some("missing_update_source".to_string()))
                    .with_next_action("ssh_proxy daemon update --source <path-to-new-binary>");
                let job = self
                    .jobs
                    .upsert(job, "daemon self-update missing source")
                    .await?;
                return response_line(json!({
                    "ok": false,
                    "kind": "daemon_update",
                    "daemon_api": "v0.3",
                    "job": job.to_value(),
                    "update_state": update_state,
                    "requires_daemon": true,
                }));
            }
        };
        let job = self
            .jobs
            .upsert(
                jobs::JobRecord::new(job.id.clone(), "self_update")
                    .transition(jobs::JobState::Running, jobs::JobPhase::VerifyUpdate, 55)
                    .with_next_action("verify_staged_binary"),
                "daemon self-update binary staged",
            )
            .await?;
        self.state
            .record_daemon_update_state(
                "staged",
                Some(staged.source.display().to_string()),
                Some(&staged),
                None,
                None,
            )
            .await?;
        let candidate = staged.clone();
        let prepared =
            tokio::task::spawn_blocking(move || prepare_update_switch(&candidate)).await?;
        let switch_plan = match prepared {
            Ok(plan) => plan,
            Err(err) => {
                let error = err.to_string();
                let update_state = self
                    .state
                    .record_daemon_update_state(
                        "failed",
                        Some(staged.source.display().to_string()),
                        Some(&staged),
                        None,
                        Some(error.clone()),
                    )
                    .await?;
                let job = self
                    .jobs
                    .upsert(
                        jobs::JobRecord::new(job.id.clone(), "self_update")
                            .transition(jobs::JobState::Failed, jobs::JobPhase::Failed, 100)
                            .failed(error, Some("update_switch_prepare_failed".to_string()))
                            .with_next_action(
                                "run ssh_proxy daemon install --scope system --elevate",
                            ),
                        "daemon self-update switch preparation failed",
                    )
                    .await?;
                return response_line(json!({
                    "ok": false,
                    "kind": "daemon_update",
                    "daemon_api": "v0.3",
                    "job": job.to_value(),
                    "update_state": update_state,
                    "requires_daemon": true,
                }));
            }
        };
        let job = self
            .jobs
            .upsert(
                jobs::JobRecord::new(job.id.clone(), "self_update")
                    .transition(jobs::JobState::Running, jobs::JobPhase::SwitchBinary, 70)
                    .with_next_action("launch_supervised_update_switch"),
                "daemon self-update switch script prepared",
            )
            .await?;
        let update_plan = DaemonUpdatePlan::new(staged.clone()).with_switch(switch_plan.clone());
        let switch_script_plan = platform_switch_script_plan(&switch_plan);
        let update_state = self
            .state
            .record_daemon_update_state(
                "restart_daemon",
                Some(staged.source.display().to_string()),
                Some(&staged),
                Some(&switch_plan),
                None,
            )
            .await?;
        let waiting_job = self
            .jobs
            .upsert(
                jobs::JobRecord::new(job.id.clone(), "self_update")
                    .transition(
                        jobs::JobState::WaitingRetry,
                        jobs::JobPhase::RestartDaemon,
                        80,
                    )
                    .with_next_action(
                        "wait for daemon service restart and control endpoint health",
                    ),
                "daemon self-update ready for supervised restart",
            )
            .await?;
        let script = switch_script_plan.clone();
        if let Err(err) = tokio::task::spawn_blocking(move || launch_update_switch(&script)).await?
        {
            let error = err.to_string();
            let update_state = self
                .state
                .record_daemon_update_state(
                    "failed",
                    Some(staged.source.display().to_string()),
                    Some(&staged),
                    Some(&switch_plan),
                    Some(error.clone()),
                )
                .await?;
            let job = self
                .jobs
                .upsert(
                    jobs::JobRecord::new(job.id.clone(), "self_update")
                        .transition(jobs::JobState::Failed, jobs::JobPhase::Failed, 100)
                        .failed(error, Some("update_switch_launch_failed".to_string()))
                        .with_next_action("run ssh_proxy daemon install --scope system --elevate"),
                    "daemon self-update switch launch failed",
                )
                .await?;
            return response_line(json!({
                "ok": false,
                "kind": "daemon_update",
                "daemon_api": "v0.3",
                "job": job.to_value(),
                "update_state": update_state,
                "update_plan": update_plan.to_json(),
                "external_action": switch_script_plan.command_plan(),
                "requires_daemon": true,
            }));
        }
        response_line(json!({
            "ok": true,
            "kind": "daemon_update",
            "daemon_api": "v0.3",
            "job": waiting_job.to_value(),
            "update_state": update_state,
            "switch": {
                "service_name": switch_plan.service_name,
                "current_exe": switch_plan.current_exe,
                "backup_path": switch_plan.backup_path,
                "script_path": switch_plan.script_path,
            },
            "update_plan": update_plan.to_json(),
            "external_action": switch_script_plan.command_plan(),
            "requires_daemon": true,
        }))
    }
}

async fn stage_candidate(path: std::path::PathBuf) -> Result<StagedUpdate> {
    tokio::task::spawn_blocking(move || stage_update_binary(&path)).await?
}

fn stage_update_binary(source: &Path) -> Result<StagedUpdate> {
    // Reject devices and FIFOs before opening. Nonblocking open also covers a concurrent swap to a FIFO.
    anyhow::ensure!(
        fs::metadata(source)?.is_file(),
        "update candidate must be a regular file"
    );
    let mut options = fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NONBLOCK);
    }
    let input = options
        .open(source)
        .with_context(|| format!("failed to open update source {}", source.display()))?;
    let metadata = input.metadata()?;
    anyhow::ensure!(
        metadata.is_file(),
        "update candidate must be a regular file"
    );
    anyhow::ensure!(
        metadata.len() <= MAX_UPDATE_BYTES,
        "update candidate exceeds 256 MiB"
    );
    let executable = std::env::current_exe()?;
    let install_dir = executable
        .parent()
        .context("daemon executable has no parent")?;
    let staging = create_update_directory(install_dir)?;
    let result = stage_in_directory(source, input, metadata.len(), &staging);
    if result.is_err() {
        let _ = fs::remove_dir_all(&staging);
    }
    result
}

#[cfg(unix)]
fn create_update_directory(install_dir: &Path) -> Result<std::path::PathBuf> {
    use std::os::unix::fs::PermissionsExt;
    Ok(tempfile::Builder::new()
        .prefix("update-")
        .permissions(fs::Permissions::from_mode(0o700))
        .tempdir_in(install_dir)?
        .keep())
}

#[cfg(windows)]
use windows_staging::create_update_directory;

fn stage_in_directory(
    source: &Path,
    input: fs::File,
    size: u64,
    staging: &Path,
) -> Result<StagedUpdate> {
    let staged_path = staging.join(format!("ssh_proxy{}", std::env::consts::EXE_SUFFIX));
    let mut staged = fs::File::create_new(&staged_path)?;
    let copied = std::io::copy(&mut input.take(size + 1), &mut staged)?;
    drop(staged);
    anyhow::ensure!(copied == size, "update source changed size during staging");
    let hash = file_sha256_hex(&staged_path)?;
    verify_update_digest(source, &hash)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&staged_path, fs::Permissions::from_mode(0o700))?;
    }
    let version = binary_version(&staged_path)?;
    Ok(StagedUpdate {
        source: source.to_path_buf(),
        staged_path,
        hash,
        version,
    })
}

fn verify_update_digest(source: &Path, digest: &str) -> Result<()> {
    if let Some(key) = std::env::var_os("SSH_PROXY_UPDATE_PUBLIC_KEY") {
        let key = key.to_str().context("invalid update public key encoding")?;
        let key_bytes: [u8; 32] = hex::decode(key)?
            .try_into()
            .map_err(|_| anyhow!("invalid Ed25519 public key length"))?;
        let mut name = source.as_os_str().to_owned();
        name.push(".sig");
        let mut signature = Vec::new();
        fs::File::open(name)?.take(65).read_to_end(&mut signature)?;
        verify_signature(&key_bytes, digest, &signature)?;
    } else {
        let pin = std::env::var("SSH_PROXY_TRUSTED_UPDATE_SHA256").context(
            "configure a trusted update public key or SHA-256 digest in the daemon environment",
        )?;
        if !digest.eq_ignore_ascii_case(&pin) {
            anyhow::bail!("staged binary does not match the daemon's trusted SHA-256 digest");
        }
    }
    Ok(())
}

fn verify_signature(key: &[u8; 32], digest: &str, signature: &[u8]) -> Result<()> {
    ed25519_dalek::VerifyingKey::from_bytes(key)?.verify_strict(
        digest.as_bytes(),
        &ed25519_dalek::Signature::from_slice(signature)?,
    )?;
    Ok(())
}

fn prepare_update_switch(staged: &StagedUpdate) -> Result<UpdateSwitchPlan> {
    let current_exe = std::env::current_exe().context("failed to locate running daemon binary")?;
    if same_path(&current_exe, &staged.staged_path) {
        anyhow::bail!("staged update path is the currently running binary");
    }
    let updates_dir = staged
        .staged_path
        .parent()
        .ok_or_else(|| anyhow!("staged update path has no parent directory"))?;
    let short_hash = staged.hash.get(..12).unwrap_or(&staged.hash);
    let backup_path = updates_dir.join(format!(
        "ssh_proxy-backup-{short_hash}{}",
        std::env::consts::EXE_SUFFIX
    ));
    let script_path = updates_dir.join(format!(
        "ssh_proxy-self-update-{short_hash}{}",
        if cfg!(windows) { ".ps1" } else { ".sh" }
    ));
    let plan = UpdateSwitchPlan {
        service_name: "ssh_proxy".to_string(),
        current_exe,
        backup_path,
        script_path,
    };
    write_update_switch_script(&plan, &staged.staged_path)?;
    Ok(plan)
}

fn write_update_switch_script(plan: &UpdateSwitchPlan, staged_path: &Path) -> Result<()> {
    let script = if cfg!(windows) {
        format!("\u{feff}{}", windows_update_script(plan, staged_path))
    } else {
        unix_update_script(plan, staged_path)
    };
    fs::write(&plan.script_path, script).with_context(|| {
        format!(
            "failed to write daemon self-update script {}",
            plan.script_path.display()
        )
    })?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mut permissions = fs::metadata(&plan.script_path)?.permissions();
        permissions.set_mode(0o700);
        fs::set_permissions(&plan.script_path, permissions)?;
    }
    Ok(())
}

fn platform_switch_script_plan(plan: &UpdateSwitchPlan) -> PlatformScriptPlan {
    if cfg!(windows) {
        PlatformScriptPlan::new(
            "powershell",
            [
                "-NoProfile".to_string(),
                "-ExecutionPolicy".to_string(),
                "Bypass".to_string(),
                "-File".to_string(),
                plan.script_path.display().to_string(),
            ],
            plan.script_path.display().to_string(),
            ExternalActionClass::SelfUpdate,
            "launch daemon self-update switch script",
        )
        .with_repair_action("run ssh_proxy daemon install --scope system --elevate")
    } else {
        let script = plan.script_path.display().to_string();
        #[cfg(target_os = "macos")]
        let (program, args) = (
            "launchctl",
            vec![
                "submit".into(),
                "-l".into(),
                format!("local.ssh-proxy.update-{}", std::process::id()),
                "--".into(),
                "/bin/sh".into(),
                script.clone(),
            ],
        );
        #[cfg(not(target_os = "macos"))]
        let (program, args) = {
            let mut args = vec![
                "--quiet".into(),
                "--collect".into(),
                "--service-type=exec".into(),
            ];
            #[cfg(unix)]
            if unsafe { libc::geteuid() } != 0 {
                args.push("--user".into());
            }
            args.extend(["--".into(), "/bin/sh".into(), script.clone()]);
            ("systemd-run", args)
        };
        PlatformScriptPlan::new(
            program,
            args,
            script,
            ExternalActionClass::SelfUpdate,
            "schedule update outside the daemon service",
        )
        .with_repair_action("restart ssh_proxy service after verifying the staged binary")
    }
}

fn launch_update_switch(plan: &PlatformScriptPlan) -> Result<()> {
    #[cfg(unix)]
    {
        let result = ssh_proxy_platform::capture_command(plan.command_plan().clone())?;
        anyhow::ensure!(
            result.ok,
            "could not schedule daemon update: {}",
            result.stderr.trim()
        );
        Ok(())
    }
    #[cfg(not(unix))]
    ssh_proxy_platform::spawn_command(plan.command_plan().clone()).with_context(|| {
        format!(
            "failed to launch daemon self-update script {}",
            plan.script_path
        )
    })
}

fn windows_update_script(plan: &UpdateSwitchPlan, staged_path: &Path) -> String {
    format!(
        r#"$ErrorActionPreference = 'Stop'
Start-Sleep -Milliseconds 750
$serviceName = {service}
$current = {current}
$staged = {staged}
$backup = {backup}
function Set-ServiceState($action, $target) {{
  sc.exe $action $serviceName | Out-Null
  if ($LASTEXITCODE -ne 0) {{ throw "sc.exe $action failed with exit code $LASTEXITCODE" }}
  (Get-Service -Name $serviceName).WaitForStatus($target, [TimeSpan]::FromSeconds(45))
}}
Copy-Item -LiteralPath $current -Destination $backup -Force
Set-ServiceState stop Stopped
try {{
  Copy-Item -LiteralPath $staged -Destination $current -Force
  Set-ServiceState start Running
}} catch {{
  $svc = Get-Service -Name $serviceName
  if ($svc.Status -ne 'Stopped') {{ Set-ServiceState stop Stopped }}
  Copy-Item -LiteralPath $backup -Destination $current -Force
  Set-ServiceState start Running
  exit 1
}}
exit 0
"#,
        service = ps_quote(&plan.service_name),
        current = ps_quote(&plan.current_exe.display().to_string()),
        staged = ps_quote(&staged_path.display().to_string()),
        backup = ps_quote(&plan.backup_path.display().to_string()),
    )
}

fn unix_update_script(plan: &UpdateSwitchPlan, staged_path: &Path) -> String {
    format!(
        r#"#!/bin/sh
set -eu
sleep 1
current={current}
staged={staged}
backup={backup}
service={service}
# The private staging directory is on the installation filesystem.
candidate="$backup.new"
cp -p "$current" "$backup"
cp "$staged" "$candidate"
chmod 755 "$candidate"

if [ "$(uname -s)" = Darwin ]; then
  domain=system
  if [ "$(id -u)" != 0 ]; then domain="gui/$(id -u)"; fi
  restart_service() {{ launchctl kickstart -k "$domain/local.ssh-proxy.daemon"; }}
  launchctl print "$domain/local.ssh-proxy.daemon" >/dev/null
else
  service_ctl() {{
    if [ "$(id -u)" = 0 ]; then systemctl "$@"; else systemctl --user "$@"; fi
  }}
  restart_service() {{ service_ctl start "$service"; }}
  service_ctl stop "$service"
fi
if mv -f "$candidate" "$current" && restart_service; then
  exit 0
fi
mv -f "$backup" "$current"
restart_service
exit 1
"#,
        current = sh_quote(&plan.current_exe.display().to_string()),
        staged = sh_quote(&staged_path.display().to_string()),
        backup = sh_quote(&plan.backup_path.display().to_string()),
        service = sh_quote(&plan.service_name),
    )
}

fn same_path(left: &Path, right: &Path) -> bool {
    match (fs::canonicalize(left), fs::canonicalize(right)) {
        (Ok(left), Ok(right)) => left == right,
        _ => left == right,
    }
}

fn ps_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "''"))
}

fn sh_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

fn file_sha256_hex(path: &Path) -> Result<String> {
    let mut file = std::fs::File::open(path)
        .with_context(|| format!("failed to open update source {}", path.display()))?;
    let mut hasher = Sha256::new();
    let mut buf = [0_u8; 64 * 1024];
    loop {
        let read = file
            .read(&mut buf)
            .with_context(|| format!("failed to read update source {}", path.display()))?;
        if read == 0 {
            break;
        }
        hasher.update(&buf[..read]);
    }
    Ok(hasher
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect())
}

fn binary_version(path: &Path) -> Result<String> {
    let plan = PlatformCommandPlan::new(
        path.display().to_string(),
        ["--version"],
        ExternalActionClass::SelfUpdate,
        "verify staged daemon update candidate version",
    )
    .with_repair_action("pass a runnable ssh_proxy binary with --source");
    let outcome = ssh_proxy_platform::capture_command(plan)
        .with_context(|| format!("failed to run staged update candidate {}", path.display()))?;
    if !outcome.ok {
        anyhow::bail!(
            "staged update candidate --version failed with status {:?}: {}",
            outcome.status_code,
            outcome.stderr.trim()
        );
    }
    let text = outcome.stdout;
    let version = text
        .split_whitespace()
        .last()
        .ok_or_else(|| anyhow!("staged update candidate returned empty --version output"))?;
    Ok(version.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn update_signature_binds_the_staged_digest() {
        use ed25519_dalek::{Signer, SigningKey};
        let key = SigningKey::from_bytes(&[42; 32]);
        let digest = hex::encode(Sha256::digest(b"approved candidate"));
        let signature = key.sign(digest.as_bytes()).to_bytes();
        let public = key.verifying_key().to_bytes();
        verify_signature(&public, &digest, &signature).unwrap();
        assert!(
            verify_signature(
                &public,
                &hex::encode(Sha256::digest(b"changed")),
                &signature
            )
            .is_err()
        );
    }

    #[test]
    fn rejects_oversize_update_before_staging() {
        let dir = tempfile::tempdir().unwrap();
        let candidate = dir.path().join("candidate");
        fs::File::create(&candidate)
            .unwrap()
            .set_len(MAX_UPDATE_BYTES + 1)
            .unwrap();
        let error = stage_update_binary(&candidate).unwrap_err();
        assert!(error.to_string().contains("exceeds 256 MiB"));
    }

    #[test]
    fn sha256_hex_has_stable_length() {
        let path =
            std::env::temp_dir().join(format!("ssh_proxy-update-hash-{}.bin", std::process::id()));
        std::fs::write(&path, b"update-candidate").unwrap();

        let hash = file_sha256_hex(&path).unwrap();

        assert_eq!(hash.len(), 64);
        assert_eq!(hash, file_sha256_hex(&path).unwrap());
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn unsuccessful_service_start_restores_original_binary() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path();
        let plan = UpdateSwitchPlan {
            service_name: "mock-service".into(),
            current_exe: dir.join("installed binary"),
            backup_path: dir.join("backup"),
            script_path: dir.join(if cfg!(windows) {
                "switch.ps1"
            } else {
                "switch.sh"
            }),
        };
        let staged = dir.join("candidate");
        fs::write(&plan.current_exe, "old").unwrap();
        fs::write(&staged, "new").unwrap();

        #[cfg(windows)]
        let (program, args, script) = (
            "powershell.exe",
            vec!["-NoProfile", "-NonInteractive", "-File"],
            format!(
                r#"function Start-Sleep {{ }}
function sc.exe($action, $name) {{
  $global:LASTEXITCODE = 0
  if ($action -eq 'start') {{
    $contents = Get-Content -Raw -LiteralPath $current
    Add-Content -LiteralPath ($backup + ".starts") -Value $contents
    if ($contents -eq 'new') {{ $global:LASTEXITCODE = 1 }}
  }}
}}
function Get-Service {{
  $svc = [pscustomobject]@{{Status='Stopped'}}
  $svc | Add-Member -MemberType ScriptMethod -Name WaitForStatus -Value {{ param($state, $timeout) }}
  return $svc
}}
{}"#,
                windows_update_script(&plan, &staged)
            ),
        );
        #[cfg(unix)]
        let (program, args, script) = (
            "/bin/sh",
            Vec::<&str>::new(),
            format!(
                r#"sleep() {{ :; }}
systemctl() {{
  if [ "$1" = --user ]; then shift; fi
  if [ "$1" = start ]; then record_start; fi
}}
launchctl() {{ if [ "$1" = kickstart ]; then record_start; fi; }}
record_start() {{
  contents=$(cat "$current")
  echo "$contents" >> "$backup.starts"
  [ "$contents" = old ]
}}
{}"#,
                unix_update_script(&plan, &staged)
            ),
        );
        fs::write(&plan.script_path, script).unwrap();
        let args = args
            .into_iter()
            .map(str::to_string)
            .chain([plan.script_path.display().to_string()]);
        let output = ssh_proxy_platform::capture_command(PlatformCommandPlan::new(
            program,
            args,
            ExternalActionClass::SelfUpdate,
            "test service switch with a mock service manager",
        ))
        .unwrap();
        assert_eq!(output.status_code, Some(1), "{output:?}");
        assert_eq!(fs::read(&plan.current_exe).unwrap(), b"old");
        assert_eq!(
            fs::read_to_string(dir.join("backup.starts"))
                .unwrap()
                .lines()
                .collect::<Vec<_>>(),
            ["new", "old"]
        );
    }

    #[test]
    fn update_switch_script_is_allowlisted_to_service_replacement() {
        let dir =
            std::env::temp_dir().join(format!("ssh_proxy-update-script-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let plan = UpdateSwitchPlan {
            service_name: "ssh_proxy".to_string(),
            current_exe: dir.join("ssh_proxy.exe"),
            backup_path: dir.join("ssh_proxy.backup.exe"),
            script_path: dir.join("update.ps1"),
        };
        let staged = dir.join("ssh_proxy.staged.exe");

        let script = windows_update_script(&plan, &staged);

        assert!(script.contains("Set-ServiceState stop Stopped"));
        assert!(script.contains("Copy-Item -LiteralPath $staged -Destination $current -Force"));
        assert!(script.contains("Copy-Item -LiteralPath $backup -Destination $current -Force"));
        assert!(!script.contains("Invoke-Expression"));
        let _ = std::fs::remove_dir_all(dir);
    }
}
