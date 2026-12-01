use super::report::LifecycleReportInput;
use anyhow::Result;

use crate::{cli, deploy, peer_lifecycle, repair};

use crate::node_daemon::{
    NodeManager, jobs::JobPhase, proxy_session::ProxySessionSpec, state::PeerStatusRecord,
};

use super::{
    job::remote_peer_job,
    report::{
        descriptor_install_required, descriptor_version_message, now_unix,
        remote_dependency_report, remote_peer_blocker, remote_peer_lifecycle_report,
    },
};

impl NodeManager {
    pub(super) async fn run_remote_peer_ensure_job(
        &self,
        alias: &str,
        install_args: cli::InstallRemoteArgs,
        job_id: &str,
        job_kind: &str,
        spec: Option<&ProxySessionSpec>,
        force_install: bool,
    ) -> Result<bool> {
        let job = super::RemotePeerJob {
            alias,
            job_id,
            job_kind,
            spec,
        };
        self.remote_peer_phase(
            job,
            &install_args,
            JobPhase::InspectPeerDescriptor,
            "inspecting persistent remote peer descriptor",
        )
        .await?;
        match deploy::refresh_remote_peer_descriptor(install_args.clone()).await {
            Ok(result) => {
                if !descriptor_install_required(&result.descriptor, force_install) {
                    self.record_refreshed_peer(
                        alias,
                        &result,
                        &install_args,
                        job_id,
                        job_kind,
                        spec,
                    )
                    .await?;
                    return Ok(true);
                }
                let message = if force_install {
                    "remote peer update forced by caller".to_string()
                } else {
                    descriptor_version_message(&result.descriptor)
                };
                self.record_peer_waiting(
                    job,
                    &install_args,
                    Some(message),
                    "remote descriptor is stale; bootstrapping persistent peer",
                )
                .await?;
            }
            Err(err) => {
                self.record_peer_waiting(
                    job,
                    &install_args,
                    Some(format!("{err:#}")),
                    "remote descriptor unavailable; bootstrapping persistent peer",
                )
                .await?;
            }
        }

        for (phase, message) in [
            (
                JobPhase::DependencyCheck,
                "checking remote peer dependencies",
            ),
            (JobPhase::StageRemotePeer, "staging remote peer binary"),
            (
                JobPhase::WritePeerConfig,
                "writing remote peer configuration",
            ),
            (
                JobPhase::InstallPeerService,
                "installing remote peer service",
            ),
        ] {
            self.remote_peer_phase(job, &install_args, phase, message)
                .await?;
        }

        match deploy::install_remote(install_args.clone()).await {
            Ok(result) => {
                self.remote_peer_phase(
                    job,
                    &install_args,
                    JobPhase::PeerHealthProbe,
                    "remote peer service answered health probe",
                )
                .await?;
                self.record_installed_peer(alias, &result, &install_args, job_id, job_kind, spec)
                    .await?;
                Ok(true)
            }
            Err(err) => {
                let error = format!("{err:#}");
                let blocker = remote_peer_blocker(&error);
                let job = remote_peer_job(alias, job_id, job_kind, spec, JobPhase::Failed, 100)
                    .failed(error.clone(), Some(blocker.clone()))
                    .with_next_action("run ssh_proxy doctor --json --report");
                let job = self.jobs.upsert(job, "remote peer ensure failed").await?;
                if let Some(spec) = spec {
                    self.state.upsert_session_from_job(spec, &job, None).await?;
                }
                self.state
                    .upsert_peer_status(PeerStatusRecord {
                        target: alias.to_string(),
                        state: "failed".to_string(),
                        health: "failed".to_string(),
                        version: None,
                        control_endpoint: None,
                        transport: None,
                        transport_protocols: Vec::new(),
                        service_manager: Some("auto".to_string()),
                        descriptor_hash: None,
                        install: Some(remote_peer_lifecycle_report(LifecycleReportInput {
                            alias,
                            phase: peer_lifecycle::workflow::PeerLifecyclePhase::Failed,
                            operation: peer_lifecycle::workflow::LifecycleOperation::Ensure,
                            install_args: Some(&install_args),
                            remote_path: install_args.remote_path.as_deref(),
                            service_manager: "auto",
                            blocker: Some(&blocker),
                            last_error: Some(&error),
                            recovery_attempts: 0,
                        })),
                        dependency_report: Some(remote_dependency_report()),
                        update_required: false,
                        blocker: Some(blocker.clone()),
                        repair_action: repair::action_for_blocker(&blocker),
                        last_error: Some(error),
                        retry_after_ms: Some(1000),
                        recovery_attempts: 0,
                        updated_at_unix: now_unix(),
                    })
                    .await?;
                Ok(false)
            }
        }
    }
}
