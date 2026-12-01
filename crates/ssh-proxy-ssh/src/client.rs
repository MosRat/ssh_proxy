use std::{
    path::{Path, PathBuf},
    pin::Pin,
    sync::Arc,
    task::{Context as TaskContext, Poll},
    time::Duration,
};

use anyhow::{Context, Result, bail};
use bytes::Bytes;
use russh::{
    client::{self, DisconnectReason},
    keys,
};
use ssh_proxy_core::intent::SshTargetIntent;
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tracing::{debug, error, info, warn};

mod target;
pub use target::{openssh_default_identity_candidates, resolve_intent_target, resolve_target};

use crate::auth;
pub use ssh_proxy_core::command::ExecOutput;

#[derive(Debug, Clone)]
pub struct Target {
    pub alias: String,
    pub host: String,
    pub port: u16,
    pub user: String,
    pub identities: Vec<PathBuf>,
    pub known_hosts: Option<PathBuf>,
    pub accept_new: bool,
    pub insecure_ignore_host_key: bool,
    pub jumps: Vec<Target>,
    jump_specs: Vec<String>,
}

pub struct Client {
    target: Target,
    session: client::Handle<ClientHandler>,
    _parents: Vec<client::Handle<ClientHandler>>,
}

pub struct SshStream {
    inner: russh::ChannelStream<client::Msg>,
}

impl SshStream {
    fn new(inner: russh::ChannelStream<client::Msg>) -> Self {
        Self { inner }
    }
}

impl AsyncRead for SshStream {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut TaskContext<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.inner).poll_read(cx, buf)
    }
}

impl AsyncWrite for SshStream {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut TaskContext<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        Pin::new(&mut self.inner).poll_write(cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut TaskContext<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.inner).poll_flush(cx)
    }

    fn poll_shutdown(
        mut self: Pin<&mut Self>,
        cx: &mut TaskContext<'_>,
    ) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.inner).poll_shutdown(cx)
    }
}

impl Client {
    pub async fn connect(target: Target) -> Result<Self> {
        tokio::time::timeout(Duration::from_secs(60), Self::connect_target(target))
            .await
            .context("SSH connection setup timed out")?
    }

    async fn connect_target(target: Target) -> Result<Self> {
        if target.jumps.is_empty() {
            let session = connect_tcp_session(&target)
                .await
                .with_context(|| format!("failed to connect SSH target {}", target.describe()))?;
            return Ok(Self {
                target,
                session,
                _parents: Vec::new(),
            });
        }

        let mut parents = Vec::new();
        let mut current = connect_tcp_session(&target.jumps[0])
            .await
            .with_context(|| {
                format!(
                    "failed to connect first jump {}",
                    target.jumps[0].describe()
                )
            })?;
        for hop in target.jumps.iter().skip(1) {
            let stream = open_direct_stream(&current, hop)
                .await
                .with_context(|| format!("jump channel to {} failed", hop.describe()))?;
            let next = connect_stream_session(hop, stream)
                .await
                .with_context(|| format!("failed to authenticate jump {}", hop.describe()))?;
            parents.push(current);
            current = next;
        }

        let stream = open_direct_stream(&current, &target)
            .await
            .with_context(|| {
                format!("jump channel to final target {} failed", target.describe())
            })?;
        let session = connect_stream_session(&target, stream)
            .await
            .with_context(|| {
                format!("failed to authenticate final target {}", target.describe())
            })?;
        parents.push(current);

        Ok(Self {
            target,
            session,
            _parents: parents,
        })
    }

    pub fn target(&self) -> &Target {
        &self.target
    }
}

impl Target {
    fn describe(&self) -> String {
        format!("{}@{}:{}", self.user, self.host, self.port)
    }
}

async fn connect_tcp_session(target: &Target) -> Result<client::Handle<ClientHandler>> {
    let config = ssh_config();
    let addr = (target.host.as_str(), target.port);
    let handler = handler_for(target);
    info!(host = %target.host, port = target.port, user = %target.user, "connecting with russh");
    let mut session = client::connect(config, addr, handler)
        .await
        .with_context(|| format!("russh TCP connect failed for {}", target.describe()))?;
    auth::authenticate(&mut session, target).await?;
    info!(target = %target.describe(), "russh authentication succeeded");
    Ok(session)
}

async fn connect_stream_session<S>(
    target: &Target,
    stream: S,
) -> Result<client::Handle<ClientHandler>>
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let handler = handler_for(target);
    let mut session = client::connect_stream(ssh_config(), stream, handler)
        .await
        .with_context(|| format!("russh stream connect failed for {}", target.describe()))?;
    auth::authenticate(&mut session, target).await?;
    info!(target = %target.describe(), "russh authentication over jump succeeded");
    Ok(session)
}

async fn open_direct_stream(
    session: &client::Handle<ClientHandler>,
    target: &Target,
) -> Result<russh::ChannelStream<client::Msg>> {
    info!(target = %target.describe(), "opening russh direct-tcpip jump channel");
    let channel = session
        .channel_open_direct_tcpip(target.host.clone(), target.port as u32, "127.0.0.1", 0)
        .await
        .with_context(|| format!("direct-tcpip open failed for {}", target.describe()))?;
    Ok(channel.into_stream())
}

fn ssh_config() -> Arc<client::Config> {
    Arc::new(client::Config {
        keepalive_interval: Some(Duration::from_secs(20)),
        keepalive_max: 3,
        nodelay: true,
        ..Default::default()
    })
}

fn handler_for(target: &Target) -> ClientHandler {
    ClientHandler {
        host: target.host.clone(),
        port: target.port,
        known_hosts: target.known_hosts.clone(),
        accept_new: target.accept_new,
        insecure_ignore_host_key: target.insecure_ignore_host_key,
    }
}

impl Client {
    pub async fn exec_stream(&self, command: String) -> Result<SshStream> {
        let channel =
            tokio::time::timeout(Duration::from_secs(30), self.session.channel_open_session())
                .await
                .context("SSH channel open timed out")?
                .context("failed to open SSH session channel")?;
        channel
            .exec(true, command.into_bytes())
            .await
            .context("failed to exec remote command")?;
        Ok(SshStream::new(channel.into_stream()))
    }

    pub async fn direct_tcpip_stream(&self, host: String, port: u16) -> Result<SshStream> {
        let target = Target {
            alias: host.clone(),
            host,
            port,
            user: self.target.user.clone(),
            identities: Vec::new(),
            known_hosts: None,
            accept_new: false,
            insecure_ignore_host_key: false,
            jumps: Vec::new(),
            jump_specs: Vec::new(),
        };
        open_direct_stream(&self.session, &target)
            .await
            .map(SshStream::new)
    }

    pub async fn exec_upload(&self, command: String, bytes: Vec<u8>) -> Result<()> {
        let mut channel =
            tokio::time::timeout(Duration::from_secs(30), self.session.channel_open_session())
                .await
                .context("SSH channel open timed out")?
                .context("failed to open upload channel")?;
        channel
            .exec(true, command.into_bytes())
            .await
            .context("failed to exec upload command")?;
        channel
            .data_bytes(Bytes::from(bytes))
            .await
            .context("failed to send upload bytes")?;
        channel.eof().await.ok();

        let mut status = None;
        while let Some(msg) = tokio::time::timeout(Duration::from_secs(600), channel.wait())
            .await
            .context("remote command idle timeout")?
        {
            match msg {
                russh::ChannelMsg::ExitStatus { exit_status } => status = Some(exit_status),
                russh::ChannelMsg::Close => break,
                russh::ChannelMsg::ExtendedData { data, .. } => {
                    if let Ok(s) = std::str::from_utf8(&data) {
                        for line in s.lines() {
                            warn!(target: "remote-stderr", "{line}");
                        }
                    }
                }
                _ => {}
            }
        }
        if status.context("remote command closed without an exit status")? != 0 {
            bail!("remote upload command exited with status {:?}", status);
        }
        Ok(())
    }

    pub async fn exec_output(&self, command: String) -> Result<String> {
        self.exec_output_with_stdin(command, None).await
    }

    pub async fn exec_output_with_stdin(
        &self,
        command: String,
        stdin: Option<Vec<u8>>,
    ) -> Result<String> {
        let output = self.exec_capture(command, stdin).await?;
        if output.exit_status != 0 {
            bail!(
                "remote command exited with status {}: {}",
                output.exit_status,
                output.stderr.trim()
            );
        }
        Ok(output.stdout)
    }

    pub async fn exec_capture(
        &self,
        command: String,
        stdin: Option<Vec<u8>>,
    ) -> Result<ExecOutput> {
        let mut channel =
            tokio::time::timeout(Duration::from_secs(30), self.session.channel_open_session())
                .await
                .context("SSH channel open timed out")?
                .context("failed to open command channel")?;
        channel.exec(true, command.into_bytes()).await?;
        if let Some(stdin) = stdin {
            channel
                .data_bytes(Bytes::from(stdin))
                .await
                .context("failed to send command stdin")?;
        }
        channel.eof().await.ok();
        let mut status = None;
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        while let Some(msg) = tokio::time::timeout(Duration::from_secs(600), channel.wait())
            .await
            .context("remote command idle timeout")?
        {
            match msg {
                russh::ChannelMsg::ExitStatus { exit_status } => status = Some(exit_status),
                russh::ChannelMsg::Close => break,
                russh::ChannelMsg::Data { ref data }
                | russh::ChannelMsg::ExtendedData { ref data, .. }
                    if stdout.len() + stderr.len() + data.len() > 16 * 1024 * 1024 =>
                {
                    bail!("remote command output exceeds 16 MiB")
                }
                russh::ChannelMsg::Data { data } => stdout.extend_from_slice(&data),
                russh::ChannelMsg::ExtendedData { data, .. } => stderr.extend_from_slice(&data),
                _ => {}
            }
        }
        Ok(ExecOutput {
            exit_status: status.context("remote command closed without an exit status")?,
            stdout: String::from_utf8(stdout).context("remote command stdout was not utf-8")?,
            stderr: String::from_utf8(stderr).context("remote command stderr was not utf-8")?,
        })
    }
}

#[derive(Clone)]
pub(crate) struct ClientHandler {
    host: String,
    port: u16,
    known_hosts: Option<PathBuf>,
    accept_new: bool,
    insecure_ignore_host_key: bool,
}

impl client::Handler for ClientHandler {
    type Error = russh::Error;

    fn check_server_key(
        &mut self,
        server_public_key: &keys::PublicKeyOrCertificate,
    ) -> impl std::future::Future<Output = std::result::Result<bool, Self::Error>> + Send {
        let host = self.host.clone();
        let port = self.port;
        let known_hosts = self.known_hosts.clone();
        let accept_new = self.accept_new;
        let insecure_ignore_host_key = self.insecure_ignore_host_key;
        let key = server_public_key;
        async move {
            if insecure_ignore_host_key {
                warn!(
                    host = %host,
                    port,
                    "accepting SSH host key because --insecure-ignore-host-key is set"
                );
                return Ok(true);
            }
            if known_hosts
                .as_ref()
                .is_some_and(|path| is_null_known_hosts(path))
            {
                warn!(host = %host, port, "accepting SSH host key because known_hosts is disabled");
                return Ok(true);
            }
            let keys::PublicKeyOrCertificate::PublicKey { key, .. } = key else {
                error!(%host, port, "host certificate requires certificate authority verification");
                return Ok(false);
            };
            let check = match known_hosts {
                Some(ref path) => keys::check_known_hosts_path(&host, port, key, path),
                None => keys::check_known_hosts(&host, port, key),
            };
            match check {
                Ok(true) => Ok(true),
                Ok(false) if accept_new => {
                    let learned = match known_hosts {
                        Some(path) => {
                            keys::known_hosts::learn_known_hosts_path(&host, port, key, path)
                        }
                        None => keys::known_hosts::learn_known_hosts(&host, port, key),
                    };
                    if let Err(err) = learned {
                        warn!(error = %err, "failed to learn host key");
                        Ok(false)
                    } else {
                        warn!(host = %host, port, "learned new SSH host key");
                        Ok(true)
                    }
                }
                Ok(false) => {
                    error!(host = %host, port, "unknown SSH host key; pass --accept-new to trust it");
                    Ok(false)
                }
                Err(err) => {
                    error!(host = %host, port, error = %err, "SSH host key check failed");
                    Ok(false)
                }
            }
        }
    }

    fn auth_banner(
        &mut self,
        banner: &str,
        _session: &mut client::Session,
    ) -> impl std::future::Future<Output = std::result::Result<(), Self::Error>> + Send {
        let banner = banner.to_string();
        async move {
            info!(%banner, "SSH auth banner");
            Ok(())
        }
    }

    async fn disconnected(
        &mut self,
        reason: DisconnectReason<Self::Error>,
    ) -> std::result::Result<(), Self::Error> {
        match reason {
            DisconnectReason::ReceivedDisconnect(_) => {
                debug!(?reason, "russh disconnected");
                Ok(())
            }
            DisconnectReason::Error(russh::Error::Disconnect) => {
                debug!(?reason, "russh disconnected");
                Ok(())
            }
            DisconnectReason::Error(e) => Err(e),
        }
    }
}

fn is_null_known_hosts(path: &Path) -> bool {
    let value = path.to_string_lossy();
    value.eq_ignore_ascii_case("nul") || value == "/dev/null"
}

pub async fn connect_intent(intent: &SshTargetIntent) -> Result<Client> {
    let target = resolve_intent_target(intent)?;
    Client::connect(target).await
}
