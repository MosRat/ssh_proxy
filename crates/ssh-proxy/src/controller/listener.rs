use super::SharedState;
pub(super) use crate::legacy_control::run_control_server;

impl crate::legacy_control::LegacyControl for SharedState {
    async fn status(&self) -> anyhow::Result<String> {
        self.status_json().await
    }
    fn shutdown(&self) {
        self.request_shutdown();
    }
    async fn stopped(&self) {
        self.shutdown_notified().await;
    }
}
