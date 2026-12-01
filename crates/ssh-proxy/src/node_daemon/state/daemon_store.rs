use anyhow::Result;
use serde_json::{Value, json};
use ssh_proxy_daemon::{DaemonStagedUpdate, DaemonUpdateSwitchPlan};

use super::{ProductionState, STORE_VERSION, now_unix};

impl ProductionState {
    pub(in crate::node_daemon) async fn record_daemon_started(
        &self,
        name: &str,
        control_endpoint: &str,
    ) -> Result<()> {
        let pending = matches!(
            self.daemon.read().await.daemon.update_state.as_str(),
            "switching" | "restart_daemon"
        );
        let digest = if pending {
            Some(super::super::management::running_binary_digest().await)
        } else {
            None
        };
        self.daemon
            .update(|store| {
                let now = now_unix();
                store.version = STORE_VERSION;
                store.daemon.version = env!("CARGO_PKG_VERSION").to_string();
                store.daemon.health = "healthy".to_string();
                if let Some(actual) = digest {
                    let mut update = store
                        .daemon
                        .update
                        .take()
                        .and_then(|v| v.as_object().cloned())
                        .unwrap_or_default();
                    let expected = update.get("staged_hash").and_then(Value::as_str);
                    let error = match actual {
                        Ok(hash) if expected.is_some_and(|h| hash.eq_ignore_ascii_case(h)) => None,
                        Ok(_) => Some(
                            "running binary does not match the staged SHA-256 digest".to_string(),
                        ),
                        Err(e) => Some(format!("could not verify the running binary: {e}")),
                    };
                    let outcome = if error.is_some() { "failed" } else { "healthy" };
                    store.daemon.update_state = outcome.to_string();
                    update.insert("state".into(), json!(outcome));
                    update.insert("last_error".into(), json!(error));
                    update.insert("updated_at_unix".into(), json!(now));
                    store.daemon.update = Some(Value::Object(update));
                }
                store.daemon.control_endpoint = Some(control_endpoint.to_string());
                store.daemon.name = Some(name.to_string());
                store.daemon.started_at_unix = now;
                store.daemon.updated_at_unix = now;
            })
            .await
    }

    pub(in crate::node_daemon) async fn record_daemon_update_requested(
        &self,
        source: Option<String>,
    ) -> Result<Value> {
        self.daemon
            .update(|store| {
                let now = now_unix();
                store.version = STORE_VERSION;
                store.daemon.version = env!("CARGO_PKG_VERSION").to_string();
                store.daemon.health = "healthy".to_string();
                store.daemon.update_state = "pending".to_string();
                store.daemon.updated_at_unix = now;
                store.daemon.update = Some(json!({
                    "state": store.daemon.update_state,
                    "source": source,
                    "updated_at_unix": now,
                }));
                store.daemon.update.clone().unwrap_or_else(|| {
                    json!({
                        "state": store.daemon.update_state,
                    })
                })
            })
            .await
    }

    pub(in crate::node_daemon) async fn record_daemon_update_state(
        &self,
        state: &str,
        source: Option<String>,
        staged: Option<&DaemonStagedUpdate>,
        switch: Option<&DaemonUpdateSwitchPlan>,
        last_error: Option<String>,
    ) -> Result<Value> {
        self.daemon
            .update(|store| {
                let now = now_unix();
                store.version = STORE_VERSION;
                store.daemon.version = env!("CARGO_PKG_VERSION").to_string();
                store.daemon.health = if state == "failed" {
                    "degraded".to_string()
                } else {
                    "healthy".to_string()
                };
                store.daemon.update_state = state.to_string();
                store.daemon.updated_at_unix = now;
                let update = json!({
                    "state": store.daemon.update_state,
                    "source": source,
                    "staged_path": staged.map(|s| s.staged_path.display().to_string()),
                    "staged_hash": staged.map(|s| &s.hash),
                    "staged_version": staged.map(|s| &s.version),
                    "switch_script": switch.map(|p| p.script_path.display().to_string()),
                    "backup_path": switch.map(|p| p.backup_path.display().to_string()),
                    "last_error": last_error,
                    "updated_at_unix": now,
                });
                store.daemon.update = Some(update.clone());
                update
            })
            .await
    }

    pub(in crate::node_daemon) async fn daemon_value(&self) -> Value {
        let store = self.daemon.read().await;
        serde_json::to_value(&store.daemon).unwrap_or_else(|_| json!({ "health": "unknown" }))
    }
}
