use std::sync::Arc;

use anyhow::{Context, Result, anyhow};
use tokio::net::TcpListener;
use tracing::{debug, info, warn};

use crate::{cli, socks};

use super::{State, StateSlot};

pub async fn run_with_state(args: cli::ProxyArgs, state: Arc<State>) -> Result<()> {
    let _shutdown = crate::legacy_control::ShutdownOnDrop(state.clone());
    if let Some(addr) = args.control_listen {
        let control_state = state.clone();
        tokio::spawn(async move {
            if let Err(err) = crate::legacy_control::run_control_server(addr, control_state).await {
                warn!(%addr, error = %err, "quic-native control server stopped");
            }
        });
    }

    let listener = TcpListener::bind(args.listen)
        .await
        .with_context(|| format!("failed to bind quic-native proxy listener {}", args.listen))?;
    info!(listen = %args.listen, "quic-native proxy listening");

    loop {
        tokio::select! {
            accept = listener.accept() => {
                let (stream, peer) = accept?;
                let _ = stream.set_nodelay(true);
                let state = state.clone();
                let tcp_target = args.tcp_target.clone();
                tokio::spawn(async move {
                    let result = if let Some(target) = tcp_target {
                        socks::handle_fixed_target_quic_native(stream, peer, target, state).await
                    } else {
                        socks::handle_client_quic_native(stream, peer, state).await
                    };
                    if let Err(err) = result {
                        debug!(%peer, error = %err, "quic-native proxy client failed");
                    }
                });
            }
            _ = state.shutdown_notified() => {
                info!("shutdown requested; stopping quic-native proxy listener");
                break;
            }
        }
    }
    if let Some(err) = state.shutdown_error().await {
        return Err(anyhow!("quic-native control stream degraded: {err}"));
    }
    Ok(())
}

pub async fn run_with_slot(args: cli::ProxyArgs, slot: Arc<StateSlot>) -> Result<()> {
    let state = State::connect(args.clone()).await?;
    slot.set_current(state.clone()).await;
    let result = run_with_state(args, state.clone()).await;
    let err = result.as_ref().err().map(|err| err.to_string());
    slot.clear_current(&state, err).await;
    result
}

impl crate::legacy_control::LegacyControl for State {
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
