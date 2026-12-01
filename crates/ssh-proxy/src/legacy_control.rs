use std::{net::SocketAddr, sync::Arc};

use anyhow::{Context, Result};
use tokio::{
    io::{AsyncBufReadExt, BufReader},
    net::{TcpListener, TcpStream},
};
use tracing::{info, warn};

pub(crate) const TOKEN_ENV: &str = "SSH_PROXY_LEGACY_CONTROL_TOKEN";

pub(crate) trait LegacyControl: Send + Sync + 'static {
    fn status(&self) -> impl Future<Output = Result<String>> + Send;
    fn shutdown(&self);
    fn stopped(&self) -> impl Future<Output = ()> + Send;
}

pub(crate) struct ShutdownOnDrop<S: LegacyControl>(pub(crate) Arc<S>);

impl<S: LegacyControl> Drop for ShutdownOnDrop<S> {
    fn drop(&mut self) {
        self.0.shutdown();
    }
}

pub(crate) async fn run_control_server<S: LegacyControl>(
    addr: SocketAddr,
    state: Arc<S>,
) -> Result<()> {
    anyhow::ensure!(
        addr.ip().is_loopback(),
        "legacy control listener requires a loopback address"
    );
    let token = std::env::var(TOKEN_ENV)
        .with_context(|| format!("set {TOKEN_ENV} to enable the legacy control listener"))?;
    anyhow::ensure!(
        !token.is_empty() && token.len() <= 1024,
        "legacy control token must contain 1 to 1024 bytes"
    );
    let token = Arc::<str>::from(token);
    let listener = TcpListener::bind(addr)
        .await
        .with_context(|| format!("failed to bind control listener {addr}"))?;
    info!(%addr, "control listener ready");
    loop {
        tokio::select! {
            accept = listener.accept() => {
                let (stream, peer) = accept?;
                let state = state.clone();
                let token = token.clone();
                tokio::spawn(async move {
                    if let Err(err) = handle_control(stream, state, &token).await {
                        warn!(%peer, error = %err, "control request failed");
                    }
                });
            }
            _ = state.stopped() => break,
        }
    }
    Ok(())
}

async fn handle_control<S: LegacyControl>(
    stream: TcpStream,
    state: Arc<S>,
    token: &str,
) -> Result<()> {
    let (reader, mut writer) = stream.into_split();
    let mut reader = tokio::io::AsyncReadExt::take(BufReader::new(reader), 8193);
    let mut command = String::new();
    let count = tokio::time::timeout(
        std::time::Duration::from_secs(10),
        reader.read_line(&mut command),
    )
    .await??;
    anyhow::ensure!(count <= 8192, "control command too large");
    #[derive(serde::Deserialize)]
    struct Request {
        cmd: String,
        auth_token: String,
    }
    use subtle::ConstantTimeEq;
    let request = serde_json::from_str::<Request>(&command)
        .ok()
        .filter(|r| bool::from(r.auth_token.as_bytes().ct_eq(token.as_bytes())));
    let response = match request.as_ref().map(|r| r.cmd.as_str()) {
        None => "{\"ok\":false,\"error\":\"unauthorized\"}\n".to_owned(),
        Some("status" | "") => state.status().await?,
        Some("shutdown") => {
            state.shutdown();
            "{\"ok\":true,\"message\":\"shutdown requested\"}\n".to_owned()
        }
        Some(other) => {
            let response = serde_json::json!({
                "ok": false,
                "error": format!("unknown command {other:?}; expected status or shutdown")
            });
            format!("{}\n", serde_json::to_string_pretty(&response)?)
        }
    };
    crate::control_socket::write_control_response(&mut writer, &response).await
}
