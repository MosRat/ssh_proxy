use std::{net::SocketAddr, sync::Arc};

use anyhow::Result;
use ssh_proxy_transport::proxy::http::{HttpRequest, HttpRequestKind, write_http_error};
use tokio::net::TcpStream;

use crate::{controller, quic_native, socks::relay::RelayMode, ssh_native};

pub(super) enum TunnelBackend {
    Spx(Arc<controller::SharedState>),
    SshNative(Arc<ssh_native::State>),
    QuicNative {
        state: Arc<quic_native::State>,
        kind: quic_native::TargetKind,
    },
}

impl TunnelBackend {
    pub(super) fn spx(state: Arc<controller::SharedState>) -> Self {
        Self::Spx(state)
    }

    pub(super) fn ssh_native(state: Arc<ssh_native::State>) -> Self {
        Self::SshNative(state)
    }

    pub(super) fn quic_native(
        state: Arc<quic_native::State>,
        kind: quic_native::TargetKind,
    ) -> Self {
        Self::QuicNative { state, kind }
    }
}

pub(super) struct TunnelRequest {
    pub host: String,
    pub port: u16,
    pub response: TunnelResponse,
    pub initial_remote: Vec<u8>,
    pub mode: RelayMode,
}

pub(super) enum TunnelResponse {
    None,
    SocksSuccess,
    HttpConnect,
}

pub(super) async fn handle_http_proxy(
    mut stream: TcpStream,
    peer: SocketAddr,
    backend: TunnelBackend,
) -> Result<()> {
    let request = match HttpRequest::read_from(&mut stream).await {
        Ok(request) => request,
        Err(err) => {
            let _ = write_http_error(&mut stream, 400, "Bad Request").await;
            return Err(err);
        }
    };
    match request.kind {
        HttpRequestKind::Connect { host, port } => {
            open_tunnel(
                stream,
                peer,
                backend,
                TunnelRequest {
                    host,
                    port,
                    response: TunnelResponse::HttpConnect,
                    initial_remote: Vec::new(),
                    mode: RelayMode::Raw,
                },
            )
            .await
        }
        HttpRequestKind::Forward {
            host,
            port,
            request,
        } => {
            open_tunnel(
                stream,
                peer,
                backend,
                TunnelRequest {
                    host,
                    port,
                    response: TunnelResponse::None,
                    initial_remote: request,
                    mode: RelayMode::HttpForward,
                },
            )
            .await
        }
    }
}

pub(super) async fn open_tunnel(
    stream: TcpStream,
    peer: SocketAddr,
    backend: TunnelBackend,
    request: TunnelRequest,
) -> Result<()> {
    match backend {
        TunnelBackend::Spx(state) => super::open_tunnel(stream, peer, state, request).await,
        TunnelBackend::SshNative(state) => {
            super::open_tunnel_ssh_native(stream, peer, state, request).await
        }
        TunnelBackend::QuicNative { state, kind } => {
            super::open_tunnel_quic_native(stream, peer, kind, state, request).await
        }
    }
}
