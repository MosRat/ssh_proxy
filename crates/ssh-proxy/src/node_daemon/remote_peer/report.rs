use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::{cli, deploy, peer_lifecycle};

use super::{PeerStatusRecord, phase_mapping::lifecycle_phase_from_install_state};

pub(super) struct DescriptorStatusInput<'a> {
    pub(super) alias: &'a str,
    pub(super) descriptor: &'a Value,
    pub(super) remote_control: std::net::SocketAddr,
    pub(super) remote_tcp: std::net::SocketAddr,
    pub(super) install_state: &'a str,
    pub(super) install_phase: &'a str,
    pub(super) service_manager: &'a str,
    pub(super) recovery_attempts: u32,
    pub(super) install_args: Option<&'a cli::InstallRemoteArgs>,
    pub(super) remote_path: Option<&'a str>,
    pub(super) operation: peer_lifecycle::workflow::LifecycleOperation,
}

pub(super) fn peer_status_from_descriptor(input: DescriptorStatusInput<'_>) -> PeerStatusRecord {
    let DescriptorStatusInput {
        alias,
        descriptor,
        remote_control,
        remote_tcp,
        install_state,
        install_phase,
        service_manager,
        recovery_attempts,
        install_args,
        remote_path,
        operation,
    } = input;
    let protocols = descriptor
        .get("transport_protocols")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(Value::as_str)
                .map(ToOwned::to_owned)
                .collect::<Vec<_>>()
        })
        .filter(|items| !items.is_empty())
        .unwrap_or_else(|| vec!["plain-tcp".to_string()]);
    PeerStatusRecord {
        target: alias.to_string(),
        state: "healthy".to_string(),
        health: "healthy".to_string(),
        version: descriptor
            .get("version")
            .and_then(Value::as_str)
            .map(ToOwned::to_owned),
        control_endpoint: descriptor
            .pointer("/endpoints/control")
            .and_then(Value::as_str)
            .map(ToOwned::to_owned)
            .or_else(|| Some(format!("tcp://{remote_control}"))),
        transport: descriptor
            .pointer("/endpoints/transport")
            .and_then(Value::as_str)
            .map(ToOwned::to_owned)
            .or_else(|| Some(remote_tcp.to_string())),
        transport_protocols: protocols,
        service_manager: Some(service_manager.to_string()),
        descriptor_hash: Some(value_hash(descriptor)),
        install: Some(remote_peer_lifecycle_report(LifecycleReportInput {
            alias,
            phase: lifecycle_phase_from_install_state(install_state, install_phase),
            operation,
            install_args,
            remote_path,
            service_manager,
            blocker: None,
            last_error: None,
            recovery_attempts,
        })),
        dependency_report: Some(remote_dependency_report()),
        update_required: descriptor_update_required(descriptor),
        blocker: None,
        repair_action: None,
        last_error: None,
        retry_after_ms: None,
        recovery_attempts,
        updated_at_unix: now_unix(),
    }
}

pub(super) fn descriptor_update_required(descriptor: &Value) -> bool {
    descriptor.get("version").and_then(Value::as_str) != Some(env!("CARGO_PKG_VERSION"))
}

pub(super) fn descriptor_install_required(descriptor: &Value, force: bool) -> bool {
    force || descriptor_update_required(descriptor)
}

pub(super) fn descriptor_version_message(descriptor: &Value) -> String {
    let version = descriptor
        .get("version")
        .and_then(Value::as_str)
        .unwrap_or("unknown");
    format!(
        "remote peer version {version} does not match local {}",
        env!("CARGO_PKG_VERSION")
    )
}

pub(super) fn remote_dependency_report() -> Value {
    json!([
        {
            "name": "remote_posix_shell",
            "classification": "required",
            "state": "checked_during_peer_ensure",
            "message": "Linux/macOS remote peer install uses a POSIX shell for service setup"
        },
        {
            "name": "remote_systemd_user",
            "classification": "optional",
            "state": "preferred_on_linux",
            "message": "user systemd is the preferred Linux remote peer service manager"
        },
        {
            "name": "remote_nohup_supervisor",
            "classification": "optional",
            "state": "fallback_on_linux",
            "message": "managed nohup supervisor is used when user systemd is unavailable"
        },
        {
            "name": "remote_launchd_user",
            "classification": "optional",
            "state": "macos_provider",
            "message": "LaunchAgent provider is used for macOS remotes"
        },
        {
            "name": "remote_schtasks_user",
            "classification": "optional",
            "state": "windows_provider",
            "message": "scheduled task provider is used for Windows user-scope remotes"
        }
    ])
}

pub(super) fn remote_peer_blocker(error: &str) -> String {
    if error.contains("SSH authentication failed") {
        "ssh_auth_failed".to_string()
    } else if error.contains("ProxyCommand")
        || error.contains("unsupported --ssh-arg")
        || error.contains("unsupported -o")
    {
        "ssh_config_unsupported".to_string()
    } else {
        "remote_peer_install_failed".to_string()
    }
}

pub(super) fn remote_transport_protocols(result: &deploy::RemoteInstallResult) -> Vec<String> {
    let mut protocols = Vec::new();
    if result.remote_quic_transport.is_some() {
        protocols.push("quic".to_string());
    }
    if result.remote_tls_transport.is_some() {
        protocols.push("tls-tcp".to_string());
    }
    protocols.push("plain-tcp".to_string());
    protocols
}

fn value_hash(value: &Value) -> String {
    let mut hasher = Sha256::new();
    hasher.update(value.to_string().as_bytes());
    let digest = hasher.finalize();
    let mut out = String::with_capacity(digest.len() * 2);
    for byte in digest {
        use std::fmt::Write;
        let _ = write!(&mut out, "{byte:02x}");
    }
    out
}

pub(super) fn remote_peer_lifecycle_report(input: LifecycleReportInput<'_>) -> Value {
    remote_peer_lifecycle_report_record(input).to_redacted_value()
}

pub(super) struct LifecycleReportInput<'a> {
    pub(super) alias: &'a str,
    pub(super) phase: peer_lifecycle::workflow::PeerLifecyclePhase,
    pub(super) operation: peer_lifecycle::workflow::LifecycleOperation,
    pub(super) install_args: Option<&'a cli::InstallRemoteArgs>,
    pub(super) remote_path: Option<&'a str>,
    pub(super) service_manager: &'a str,
    pub(super) blocker: Option<&'a str>,
    pub(super) last_error: Option<&'a str>,
    pub(super) recovery_attempts: u32,
}

pub(super) fn remote_peer_lifecycle_report_record(
    input: LifecycleReportInput<'_>,
) -> peer_lifecycle::report::PeerLifecycleReport {
    let LifecycleReportInput {
        alias,
        phase,
        operation,
        install_args,
        remote_path,
        service_manager,
        blocker,
        last_error,
        recovery_attempts,
    } = input;
    let mut report = if let Some(args) = install_args {
        let provider = peer_lifecycle::service_provider::provider_for_remote_report(
            service_manager,
            args.remote_os.into(),
            args.persist.into(),
        );
        let remote_path = remote_path
            .or(args.remote_path.as_deref())
            .unwrap_or("ssh_proxy");
        let spec = peer_lifecycle::spec::PeerLifecycleSpec::remote_peer(
            alias.to_string(),
            remote_path,
            args,
            provider,
        );
        peer_lifecycle::workflow::phase_report_for_operation(&spec, operation, phase)
    } else {
        let mut report = peer_lifecycle::report::PeerLifecycleReport::new(alias, phase);
        report.operation = Some(operation.as_str().to_string());
        if let Some(provider) =
            peer_lifecycle::service_provider::ServiceProviderKind::from_manager_name(
                service_manager,
            )
        {
            report.provider = Some(provider.manager_name().to_string());
        }
        report
    };
    report.service_manager = Some(service_manager.to_string());
    report.recovery_attempts = recovery_attempts;
    report.blocker = blocker.map(ToOwned::to_owned);
    report.last_error = last_error.map(ToOwned::to_owned);
    report
}

pub(super) fn now_unix() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}
