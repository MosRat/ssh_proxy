use std::{
    pin::Pin,
    sync::{
        Arc, Mutex as StdMutex,
        atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering},
    },
    task::{Context as TaskContext, Poll},
    time::{Duration, Instant},
};

use anyhow::{Result, anyhow};
use tokio::{
    io::{AsyncRead, AsyncWrite},
    sync::{Mutex, Notify},
    time,
};

use crate::{
    cli,
    ssh_client::{Client, SshStream},
};

mod control;
mod listener;
mod metrics_guard;
mod scheduler;
mod status;

pub use listener::run_with_state;
use metrics_guard::{RuntimeCounterGuard, update_atomic_max};

#[cfg(test)]
use scheduler::calculate_session_score;
use scheduler::{
    RECENT_FAILURE_WINDOW_MS, SSH_SESSION_GROWTH_MIN_ACTIVE_CHANNELS, SessionScoreComponents,
    should_open_new_session,
};

pub struct State {
    args: cli::ProxyArgs,
    sessions: Mutex<Vec<Arc<Session>>>,
    connect_gate: Arc<Mutex<Option<Instant>>>,
    pool_size: usize,
    started: Instant,
    shutdown: AtomicBool,
    shutdown_notify: Notify,
    next_session_id: AtomicU32,
    tcp_open_attempts: AtomicU64,
    tcp_open_successes: AtomicU64,
    tcp_open_failures: AtomicU64,
    last_tcp_open_latency_ms: AtomicU64,
    ssh_session_connect_attempts: AtomicU64,
    ssh_session_connect_failures: AtomicU64,
    ssh_channel_open_attempts: AtomicU64,
    ssh_channel_open_failures: AtomicU64,
    active_ssh_channels: AtomicU64,
    total_tcp: AtomicU64,
    active_tcp: AtomicU64,
    bytes_client_to_remote: AtomicU64,
    bytes_remote_to_client: AtomicU64,
    first_byte_samples: AtomicU64,
    first_byte_latency_total_ms: AtomicU64,
    last_first_byte_latency_ms: AtomicU64,
    max_first_byte_latency_ms: AtomicU64,
    first_byte_latency_buckets: [AtomicU64; FIRST_BYTE_LATENCY_BUCKET_COUNT],
    graceful_closes: AtomicU64,
    error_closes: AtomicU64,
    last_close_reason: StdMutex<Option<String>>,
    session_growth_events: AtomicU64,
    session_growth_suppressed: AtomicU64,
    last_channel_queue_depth: AtomicU64,
    max_channel_queue_depth: AtomicU64,
    last_error: Mutex<Option<String>>,
}

struct Session {
    id: u32,
    client: Client,
    active_channels: AtomicU32,
    bulk_channels: AtomicU32,
    opened_channels: AtomicU64,
    open_failures: AtomicU64,
    last_open_latency_ms: AtomicU64,
    last_failure_elapsed_ms: AtomicU64,
    bytes_client_to_remote: AtomicU64,
    bytes_remote_to_client: AtomicU64,
    first_byte_samples: AtomicU64,
    first_byte_latency_total_ms: AtomicU64,
    last_first_byte_latency_ms: AtomicU64,
    max_first_byte_latency_ms: AtomicU64,
    first_byte_latency_buckets: [AtomicU64; FIRST_BYTE_LATENCY_BUCKET_COUNT],
    graceful_closes: AtomicU64,
    error_closes: AtomicU64,
    last_close_reason: StdMutex<Option<String>>,
    last_channel_queue_depth: AtomicU64,
    max_channel_queue_depth: AtomicU64,
}

pub struct Stream {
    inner: SshStream,
    state: Arc<State>,
    session: Arc<Session>,
    opened_at: Instant,
    bytes_until_bulk: Option<usize>,
    first_byte_recorded: bool,
    close_recorded: bool,
}

impl State {
    pub fn new(args: cli::ProxyArgs) -> Arc<Self> {
        let pool_size = args
            .ssh_session_pool_size
            .unwrap_or_else(|| if args.tcp_target.is_some() { 1 } else { 2 })
            .max(1);
        Arc::new(Self {
            connect_gate: Arc::new(Mutex::new(None)),
            pool_size,
            args,
            sessions: Mutex::new(Vec::new()),
            started: Instant::now(),
            shutdown: AtomicBool::new(false),
            shutdown_notify: Notify::new(),
            next_session_id: AtomicU32::new(1),
            tcp_open_attempts: AtomicU64::new(0),
            tcp_open_successes: AtomicU64::new(0),
            tcp_open_failures: AtomicU64::new(0),
            last_tcp_open_latency_ms: AtomicU64::new(0),
            ssh_session_connect_attempts: AtomicU64::new(0),
            ssh_session_connect_failures: AtomicU64::new(0),
            ssh_channel_open_attempts: AtomicU64::new(0),
            ssh_channel_open_failures: AtomicU64::new(0),
            active_ssh_channels: AtomicU64::new(0),
            total_tcp: AtomicU64::new(0),
            active_tcp: AtomicU64::new(0),
            bytes_client_to_remote: AtomicU64::new(0),
            bytes_remote_to_client: AtomicU64::new(0),
            first_byte_samples: AtomicU64::new(0),
            first_byte_latency_total_ms: AtomicU64::new(0),
            last_first_byte_latency_ms: AtomicU64::new(0),
            max_first_byte_latency_ms: AtomicU64::new(0),
            first_byte_latency_buckets: empty_latency_buckets(),
            graceful_closes: AtomicU64::new(0),
            error_closes: AtomicU64::new(0),
            last_close_reason: StdMutex::new(None),
            session_growth_events: AtomicU64::new(0),
            session_growth_suppressed: AtomicU64::new(0),
            last_channel_queue_depth: AtomicU64::new(0),
            max_channel_queue_depth: AtomicU64::new(0),
            last_error: Mutex::new(None),
        })
    }

    pub async fn open_stream(self: &Arc<Self>, host: String, port: u16) -> Result<Stream> {
        let session = self.session().await?;
        let mut channel_guard = RuntimeCounterGuard::ssh_channel(self.clone(), session.clone());

        let started = Instant::now();
        let opened = time::timeout(
            Duration::from_secs(self.args.connect_timeout_secs.max(1)),
            session.client.direct_tcpip_stream(host.clone(), port),
        )
        .await
        .map_err(|_| {
            anyhow!(
                "ssh-native direct-tcpip to {host}:{port} timed out after {}s",
                self.args.connect_timeout_secs.max(1)
            )
        })
        .and_then(|result| result);

        match opened {
            Ok(inner) => {
                session.opened_channels.fetch_add(1, Ordering::Relaxed);
                session
                    .last_open_latency_ms
                    .store(duration_millis(started.elapsed()), Ordering::Relaxed);
                *self.last_error.lock().await = None;
                channel_guard.disarm();
                Ok(Stream {
                    bytes_until_bulk: self.track_bulk().then_some(BULK_THRESHOLD),
                    inner,
                    state: self.clone(),
                    session,
                    opened_at: Instant::now(),
                    first_byte_recorded: false,
                    close_recorded: false,
                })
            }
            Err(err) => {
                self.ssh_channel_open_failures
                    .fetch_add(1, Ordering::Relaxed);
                session.open_failures.fetch_add(1, Ordering::Relaxed);
                session.last_failure_elapsed_ms.store(
                    duration_millis(self.started.elapsed()).saturating_add(1),
                    Ordering::Relaxed,
                );
                *self.last_error.lock().await = Some(err.to_string());
                Err(err)
            }
        }
    }

    async fn session(self: &Arc<Self>) -> Result<Arc<Session>> {
        loop {
            let sessions = self.sessions.lock().await;
            let now_ms = duration_millis(self.started.elapsed());
            if let Some(best) = sessions.iter().min_by_key(|session| {
                let score = self.session_score_components(session, now_ms);
                let bulk = session.bulk_channels.load(Ordering::Relaxed);
                (
                    self.track_bulk() && score.recent_failure_penalty > 0,
                    bulk,
                    score.score(),
                )
            }) {
                if sessions.len() < self.pool_size {
                    let min_active = sessions
                        .iter()
                        .map(|s| s.active_channels.load(Ordering::Relaxed))
                        .min()
                        .unwrap_or(0);
                    let all_bulk = self.track_bulk()
                        && sessions
                            .iter()
                            .all(|s| s.bulk_channels.load(Ordering::Relaxed) > 0);
                    if all_bulk
                        || should_open_new_session(sessions.len(), self.pool_size, min_active)
                    {
                        self.start_background_connection();
                    } else if min_active > 0 {
                        self.session_growth_suppressed
                            .fetch_add(1, Ordering::Relaxed);
                    }
                }
                self.acquire_session_channel(best);
                return Ok(best.clone());
            }
            drop(sessions);
            let _gate = self.connect_gate.lock().await;
            if !self.sessions.lock().await.is_empty() {
                continue;
            }
            let session = self.connect_session().await?;
            let mut sessions = self.sessions.lock().await;
            sessions.push(session.clone());
            self.session_growth_events.fetch_add(1, Ordering::Relaxed);
            self.acquire_session_channel(&session);
            return Ok(session);
        }
    }

    // Called with the session list locked so that checking capacity and reserving a slot are atomic.
    fn start_background_connection(self: &Arc<Self>) {
        let Ok(mut gate) = self.connect_gate.clone().try_lock_owned() else {
            return;
        };
        if gate.is_some_and(|retry| Instant::now() < retry) {
            return;
        }
        let state = self.clone();
        tokio::spawn(async move {
            match state.connect_session().await {
                Ok(session) => {
                    state.sessions.lock().await.push(session);
                    state.session_growth_events.fetch_add(1, Ordering::Relaxed);
                    *gate = None;
                }
                Err(_) => {
                    let delay = Duration::from_secs(state.args.reconnect_delay_secs.clamp(1, 60));
                    *gate = Some(Instant::now() + delay);
                }
            }
        });
    }

    fn track_bulk(&self) -> bool {
        self.pool_size > 1 && self.args.workload_hint == Some(cli::RouteWorkloadHint::Mixed)
    }

    async fn connect_session(&self) -> Result<Arc<Session>> {
        self.ssh_session_connect_attempts
            .fetch_add(1, Ordering::Relaxed);
        let id = self.next_session_id.fetch_add(1, Ordering::Relaxed);
        let timeout = Duration::from_secs(self.args.connect_timeout_secs.max(1));
        let connected = tokio::select! {
            _ = self.shutdown_notified() => return Err(anyhow!("ssh-native shutting down")),
            result = time::timeout(timeout, Client::connect_proxy_args(&self.args)) =>
                result.map_err(|_| anyhow!("ssh-native session setup timed out after {timeout:?}")).and_then(|result| result),
        };
        let client = match connected {
            Ok(client) => client,
            Err(err) => {
                self.ssh_session_connect_failures
                    .fetch_add(1, Ordering::Relaxed);
                *self.last_error.lock().await = Some(err.to_string());
                return Err(err);
            }
        };
        Ok(Arc::new(Session {
            id,
            client,
            active_channels: AtomicU32::new(0),
            bulk_channels: AtomicU32::new(0),
            opened_channels: AtomicU64::new(0),
            open_failures: AtomicU64::new(0),
            last_open_latency_ms: AtomicU64::new(0),
            last_failure_elapsed_ms: AtomicU64::new(0),
            bytes_client_to_remote: AtomicU64::new(0),
            bytes_remote_to_client: AtomicU64::new(0),
            first_byte_samples: AtomicU64::new(0),
            first_byte_latency_total_ms: AtomicU64::new(0),
            last_first_byte_latency_ms: AtomicU64::new(0),
            max_first_byte_latency_ms: AtomicU64::new(0),
            first_byte_latency_buckets: empty_latency_buckets(),
            graceful_closes: AtomicU64::new(0),
            error_closes: AtomicU64::new(0),
            last_close_reason: StdMutex::new(None),
            last_channel_queue_depth: AtomicU64::new(0),
            max_channel_queue_depth: AtomicU64::new(0),
        }))
    }

    fn acquire_session_channel(&self, session: &Session) {
        let queue_depth = session.active_channels.fetch_add(1, Ordering::Relaxed) as u64;
        self.active_ssh_channels.fetch_add(1, Ordering::Relaxed);
        self.ssh_channel_open_attempts
            .fetch_add(1, Ordering::Relaxed);
        session
            .last_channel_queue_depth
            .store(queue_depth, Ordering::Relaxed);
        update_atomic_max(&session.max_channel_queue_depth, queue_depth);
        self.last_channel_queue_depth
            .store(queue_depth, Ordering::Relaxed);
        update_atomic_max(&self.max_channel_queue_depth, queue_depth);
    }

    fn session_score_components(&self, session: &Session, now_ms: u64) -> SessionScoreComponents {
        let active = session.active_channels.load(Ordering::Relaxed) as u64;
        let failures = session.open_failures.load(Ordering::Relaxed);
        let latency = session.last_open_latency_ms.load(Ordering::Relaxed);
        let first_byte_latency = last_sampled_u64(
            session.first_byte_samples.load(Ordering::Relaxed),
            session.last_first_byte_latency_ms.load(Ordering::Relaxed),
        )
        .unwrap_or(0);
        let error_closes = session.error_closes.load(Ordering::Relaxed);
        let bytes = session
            .bytes_client_to_remote
            .load(Ordering::Relaxed)
            .saturating_add(session.bytes_remote_to_client.load(Ordering::Relaxed));
        let recent_failure_penalty = session
            .failure_age_ms(now_ms)
            .filter(|age| *age < RECENT_FAILURE_WINDOW_MS)
            .map(|age| {
                RECENT_FAILURE_WINDOW_MS
                    .saturating_sub(age)
                    .saturating_add(10_000)
            })
            .unwrap_or(0);

        SessionScoreComponents {
            active_channels: active,
            open_failures: failures,
            last_open_latency_ms: latency,
            first_byte_latency_ms: first_byte_latency,
            bytes_in_flight: bytes,
            recent_failure_penalty,
            error_closes,
        }
    }

    pub fn record_tcp_open(&self) {
        self.total_tcp.fetch_add(1, Ordering::Relaxed);
        self.active_tcp.fetch_add(1, Ordering::Relaxed);
    }

    pub fn record_tcp_close(&self) {
        self.active_tcp.fetch_sub(1, Ordering::Relaxed);
    }

    pub fn record_tcp_open_attempt(&self) {
        self.tcp_open_attempts.fetch_add(1, Ordering::Relaxed);
    }

    pub async fn record_tcp_open_success(&self) {
        self.tcp_open_successes.fetch_add(1, Ordering::Relaxed);
        *self.last_error.lock().await = None;
    }

    pub async fn record_tcp_open_failure(&self, err: impl Into<String>) {
        self.tcp_open_failures.fetch_add(1, Ordering::Relaxed);
        *self.last_error.lock().await = Some(err.into());
    }

    pub fn record_tcp_open_latency(&self, latency: Duration) {
        self.last_tcp_open_latency_ms
            .store(duration_millis(latency), Ordering::Relaxed);
    }

    pub fn record_client_to_remote_bytes(&self, bytes: usize) {
        self.bytes_client_to_remote
            .fetch_add(bytes as u64, Ordering::Relaxed);
    }

    pub fn record_remote_to_client_bytes(&self, bytes: usize) {
        self.bytes_remote_to_client
            .fetch_add(bytes as u64, Ordering::Relaxed);
    }

    pub async fn status_value(&self) -> serde_json::Value {
        status::status_value(self).await
    }

    async fn status_json(&self) -> Result<String> {
        status::status_json(self).await
    }

    pub fn request_shutdown(&self) {
        self.shutdown.store(true, Ordering::Release);
        self.shutdown_notify.notify_waiters();
    }

    async fn shutdown_notified(&self) {
        crate::control_socket::wait_for_shutdown(&self.shutdown, &self.shutdown_notify).await;
    }
}

const FIRST_BYTE_LATENCY_BUCKETS: [u64; 8] = [10, 25, 50, 100, 250, 500, 1_000, 5_000];
const FIRST_BYTE_LATENCY_BUCKET_COUNT: usize = FIRST_BYTE_LATENCY_BUCKETS.len() + 1;

fn duration_millis(duration: Duration) -> u64 {
    duration.as_millis().try_into().unwrap_or(u64::MAX)
}

fn last_sampled_u64(sample_count: u64, value: u64) -> Option<u64> {
    (sample_count > 0).then_some(value)
}

fn average_sampled_u64(sample_count: u64, total: u64) -> Option<u64> {
    total.checked_div(sample_count)
}

fn workload_hint_name(hint: cli::RouteWorkloadHint) -> &'static str {
    match hint {
        cli::RouteWorkloadHint::Large => "large",
        cli::RouteWorkloadHint::Concurrent => "concurrent",
        cli::RouteWorkloadHint::Mixed => "mixed",
    }
}

fn empty_latency_buckets() -> [AtomicU64; FIRST_BYTE_LATENCY_BUCKET_COUNT] {
    std::array::from_fn(|_| AtomicU64::new(0))
}

fn record_latency_sample(
    samples: &AtomicU64,
    total: &AtomicU64,
    last: &AtomicU64,
    max: &AtomicU64,
    buckets: &[AtomicU64; FIRST_BYTE_LATENCY_BUCKET_COUNT],
    latency_ms: u64,
) {
    samples.fetch_add(1, Ordering::Relaxed);
    total.fetch_add(latency_ms, Ordering::Relaxed);
    last.store(latency_ms, Ordering::Relaxed);
    update_atomic_max(max, latency_ms);
    let bucket = FIRST_BYTE_LATENCY_BUCKETS
        .iter()
        .position(|limit| latency_ms <= *limit)
        .unwrap_or(FIRST_BYTE_LATENCY_BUCKETS.len());
    buckets[bucket].fetch_add(1, Ordering::Relaxed);
}

fn latency_percentile(
    buckets: &[AtomicU64; FIRST_BYTE_LATENCY_BUCKET_COUNT],
    sample_count: u64,
    percentile: u64,
) -> Option<u64> {
    if sample_count == 0 {
        return None;
    }
    let target = sample_count.saturating_mul(percentile).div_ceil(100);
    let mut seen = 0_u64;
    for (index, bucket) in buckets.iter().enumerate() {
        seen = seen.saturating_add(bucket.load(Ordering::Relaxed));
        if seen >= target {
            return Some(
                FIRST_BYTE_LATENCY_BUCKETS
                    .get(index)
                    .copied()
                    .unwrap_or(u64::MAX),
            );
        }
    }
    Some(u64::MAX)
}

impl Session {
    fn failure_age_ms(&self, now_ms: u64) -> Option<u64> {
        let failed_at = self.last_failure_elapsed_ms.load(Ordering::Relaxed);
        (failed_at > 0).then(|| now_ms.saturating_sub(failed_at.saturating_sub(1)))
    }
}

const BULK_THRESHOLD: usize = 1024 * 1024;

impl Stream {
    fn observe_transfer(&mut self, bytes: usize) {
        if let Some(left) = &mut self.bytes_until_bulk
            && *left != 0
        {
            *left = left.saturating_sub(bytes);
            if *left == 0 {
                self.session.bulk_channels.fetch_add(1, Ordering::Relaxed);
            }
        }
    }

    fn record_first_byte_latency(&self, latency: Duration) {
        let latency_ms = duration_millis(latency);
        record_latency_sample(
            &self.state.first_byte_samples,
            &self.state.first_byte_latency_total_ms,
            &self.state.last_first_byte_latency_ms,
            &self.state.max_first_byte_latency_ms,
            &self.state.first_byte_latency_buckets,
            latency_ms,
        );
        record_latency_sample(
            &self.session.first_byte_samples,
            &self.session.first_byte_latency_total_ms,
            &self.session.last_first_byte_latency_ms,
            &self.session.max_first_byte_latency_ms,
            &self.session.first_byte_latency_buckets,
            latency_ms,
        );
    }

    pub fn record_client_to_remote_bytes(&self, bytes: usize) {
        self.state.record_client_to_remote_bytes(bytes);
        self.session
            .bytes_client_to_remote
            .fetch_add(bytes as u64, Ordering::Relaxed);
    }

    pub fn record_remote_to_client_bytes(&self, bytes: usize) {
        self.state.record_remote_to_client_bytes(bytes);
        self.session
            .bytes_remote_to_client
            .fetch_add(bytes as u64, Ordering::Relaxed);
    }

    pub fn record_graceful_close(&mut self, reason: impl Into<String>) {
        self.record_close(CloseKind::Graceful, reason.into());
    }

    pub fn record_error_close(&mut self, reason: impl Into<String>) {
        self.record_close(CloseKind::Error, reason.into());
    }

    fn record_close(&mut self, kind: CloseKind, reason: String) {
        if self.close_recorded {
            return;
        }
        self.close_recorded = true;
        match kind {
            CloseKind::Graceful => {
                self.state.graceful_closes.fetch_add(1, Ordering::Relaxed);
                self.session.graceful_closes.fetch_add(1, Ordering::Relaxed);
            }
            CloseKind::Error => {
                self.state.error_closes.fetch_add(1, Ordering::Relaxed);
                self.session.error_closes.fetch_add(1, Ordering::Relaxed);
            }
        }
        if let Ok(mut last) = self.state.last_close_reason.lock() {
            *last = Some(reason.clone());
        }
        if let Ok(mut last) = self.session.last_close_reason.lock() {
            *last = Some(reason);
        }
    }
}

enum CloseKind {
    Graceful,
    Error,
}

impl Drop for Stream {
    fn drop(&mut self) {
        if !self.close_recorded {
            self.record_error_close("dropped before relay recorded close");
        }
        if self.bytes_until_bulk == Some(0) {
            self.session.bulk_channels.fetch_sub(1, Ordering::Relaxed);
        }
        self.session.active_channels.fetch_sub(1, Ordering::Relaxed);
        self.state
            .active_ssh_channels
            .fetch_sub(1, Ordering::Relaxed);
    }
}

impl AsyncRead for Stream {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut TaskContext<'_>,
        buf: &mut tokio::io::ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        let before = buf.filled().len();
        let result = Pin::new(&mut self.inner).poll_read(cx, buf);
        if let Poll::Ready(Ok(())) = &result {
            let after = buf.filled().len();
            self.observe_transfer(after - before);
            if after > before && !self.first_byte_recorded {
                self.first_byte_recorded = true;
                self.record_first_byte_latency(self.opened_at.elapsed());
            }
        }
        result
    }
}

impl AsyncWrite for Stream {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut TaskContext<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        let result = Pin::new(&mut self.inner).poll_write(cx, buf);
        if let Poll::Ready(Ok(bytes)) = &result {
            self.observe_transfer(*bytes);
        }
        result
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

#[cfg(test)]
mod tests {
    use super::*;

    fn proxy_args() -> cli::ProxyArgs {
        cli::ProxyArgs {
            target: "peer".to_string(),
            listen: "127.0.0.1:18080".parse().unwrap(),
            tcp_target: None,
            ssh_args: Vec::new(),
            ssh_command: None,
            user: None,
            port: None,
            identity: Vec::new(),
            config: None,
            known_hosts: None,
            accept_new: false,
            insecure_ignore_host_key: false,
            jump: Vec::new(),
            remote_path: None,
            remote_bin: None,
            deploy: cli::DeployMode::Auto,
            remote_os: cli::RemoteOs::Auto,
            remote_transport: cli::RemoteTransport::SshNative,
            remote_tcp: "127.0.0.1:19080".parse().unwrap(),
            remote_control: "127.0.0.1:19081".parse().unwrap(),
            remote_quic: None,
            allow_plain_tcp: false,
            remote_tls: None,
            remote_ca: None,
            remote_name: "localhost".to_string(),
            remote_client_cert: None,
            remote_client_key: None,
            remote_token: None,
            egress_proxy: None,
            reconnect_delay_secs: 5,
            reconnect_max_delay_secs: 60,
            connect_timeout_secs: 30,
            transport_pool_size: 1,
            pool_policy: None,
            workload_hint: None,
            quic_max_bidi_streams: crate::peer_transport::QUIC_MAX_BIDI_STREAMS,
            quic_stream_receive_window: crate::peer_transport::QUIC_STREAM_RECEIVE_WINDOW,
            quic_receive_window: crate::peer_transport::QUIC_RECEIVE_WINDOW,
            quic_keep_alive_interval_secs: crate::peer_transport::QUIC_KEEP_ALIVE_INTERVAL_SECS,
            quic_idle_timeout_secs: crate::peer_transport::QUIC_IDLE_TIMEOUT_SECS,
            ssh_session_pool_size: Some(2),
            ssh_session_pool_source: Some("implicit".to_string()),
            ssh_session_pool_reason: Some(
                "implicit ssh-native two-session default for multi-flow SOCKS/HTTP proxy routes"
                    .to_string(),
            ),
            ssh_session_pool_warning: None,
            transport_pool_source: Some("implicit".to_string()),
            transport_pool_reason: Some("test pool".to_string()),
            transport_selection_source: Some("topology".to_string()),
            transport_selection_reason: Some("test selection".to_string()),
            preflight_recommended_fallback: None,
            preflight_selected_reason: None,
            preflight_repair_hint: None,
            preflight_candidate_failures: Vec::new(),
            no_reconnect: false,
            control_listen: None,
        }
    }

    #[tokio::test]
    async fn bind_failure_signals_shutdown_to_native_tasks() {
        let occupied = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut args = proxy_args();
        args.listen = occupied.local_addr().unwrap();
        let state = State::new(args.clone());
        assert!(run_with_state(args, state.clone()).await.is_err());
        assert!(state.shutdown.load(Ordering::Acquire));
    }

    #[tokio::test]
    async fn pending_handshake_allows_status_and_deduplicates_cold_connections() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut args = proxy_args();
        args.target = "127.0.0.1".into();
        args.port = Some(listener.local_addr().unwrap().port());
        // An empty SSH config keeps the test independent of user-defined ProxyJump rules.
        args.config = Some(if cfg!(windows) { "NUL" } else { "/dev/null" }.into());
        let state = State::new(args);
        let connect =
            |state: Arc<State>| tokio::spawn(async move { state.session().await.is_ok() });
        let first = connect(state.clone());
        let (_socket, _) = time::timeout(Duration::from_secs(3), listener.accept())
            .await
            .unwrap()
            .unwrap();
        let second = connect(state.clone());
        tokio::task::yield_now().await;
        let status = time::timeout(Duration::from_secs(1), state.status_value())
            .await
            .unwrap();
        assert_eq!(status["active_ssh_sessions"], 0);
        assert_eq!(status["ssh_session_connect_attempts"], 1);
        state.request_shutdown();
        assert!(!first.await.unwrap());
        assert!(!second.await.unwrap());
    }

    #[test]
    fn ssh_session_pool_keeps_warm_primary_until_busy() {
        assert!(should_open_new_session(0, 4, 0));
        assert!(!should_open_new_session(1, 4, 0));
        assert!(!should_open_new_session(1, 4, 1));
        assert!(should_open_new_session(1, 4, 2));
        assert!(!should_open_new_session(4, 4, 8));
    }

    #[test]
    fn ssh_session_score_penalizes_busy_failed_and_slow_sessions() {
        let idle = calculate_session_score(SessionScoreComponents {
            active_channels: 0,
            open_failures: 0,
            last_open_latency_ms: 10,
            first_byte_latency_ms: 10,
            bytes_in_flight: 0,
            recent_failure_penalty: 0,
            error_closes: 0,
        });
        let busy = calculate_session_score(SessionScoreComponents {
            active_channels: 1,
            open_failures: 0,
            last_open_latency_ms: 10,
            first_byte_latency_ms: 10,
            bytes_in_flight: 0,
            recent_failure_penalty: 0,
            error_closes: 0,
        });
        let failed = calculate_session_score(SessionScoreComponents {
            active_channels: 0,
            open_failures: 1,
            last_open_latency_ms: 10,
            first_byte_latency_ms: 10,
            bytes_in_flight: 0,
            recent_failure_penalty: 20_000,
            error_closes: 0,
        });
        let loaded = calculate_session_score(SessionScoreComponents {
            active_channels: 0,
            open_failures: 0,
            last_open_latency_ms: 10,
            first_byte_latency_ms: 10,
            bytes_in_flight: 32 * 1024 * 1024,
            recent_failure_penalty: 0,
            error_closes: 0,
        });
        let slow_first_byte = calculate_session_score(SessionScoreComponents {
            active_channels: 0,
            open_failures: 0,
            last_open_latency_ms: 10,
            first_byte_latency_ms: 2_000,
            bytes_in_flight: 0,
            recent_failure_penalty: 0,
            error_closes: 0,
        });
        let error_closed = calculate_session_score(SessionScoreComponents {
            active_channels: 0,
            open_failures: 0,
            last_open_latency_ms: 10,
            first_byte_latency_ms: 10,
            bytes_in_flight: 0,
            recent_failure_penalty: 0,
            error_closes: 2,
        });

        assert!(idle < busy);
        assert!(idle < failed);
        assert!(idle < loaded);
        assert!(idle < slow_first_byte);
        assert!(idle < error_closed);
    }

    #[tokio::test]
    async fn ssh_status_exposes_first_byte_and_close_metrics() {
        let state = State::new(proxy_args());

        let status = state.status_value().await;

        assert_eq!(status["first_byte_samples"], 0);
        assert_eq!(
            status["last_first_byte_latency_ms"],
            serde_json::Value::Null
        );
        assert_eq!(status["graceful_closes"], 0);
        assert_eq!(status["error_closes"], 0);
        assert_eq!(status["last_close_reason"], serde_json::Value::Null);
        assert_eq!(status["avg_first_byte_latency_ms"], serde_json::Value::Null);
        assert_eq!(status["max_first_byte_latency_ms"], serde_json::Value::Null);
        assert_eq!(status["p50_first_byte_latency_ms"], serde_json::Value::Null);
        assert_eq!(status["p95_first_byte_latency_ms"], serde_json::Value::Null);
        assert_eq!(status["ssh_session_growth_active_threshold"], 2);
        assert_eq!(status["ssh_session_growth_events"], 0);
        assert_eq!(status["ssh_session_growth_suppressed"], 0);
        assert_eq!(
            status["ssh_session_scheduler"]["growth_active_threshold"],
            2
        );
        assert!(
            status["ssh_session_scheduler"]["score_components"]
                .as_array()
                .expect("score components")
                .contains(&serde_json::json!("first_byte_latency_ms"))
        );
        assert_eq!(status["max_channel_queue_depth"], 0);
        assert_eq!(status["link"]["health"]["selected_protocol"], "ssh-native");
        assert_eq!(status["link"]["health"]["active_connections"], 0);
        assert_eq!(status["link"]["health"]["active_streams"], 0);
        assert_eq!(status["link"]["health"]["active_channels"], 0);
        assert_eq!(status["link"]["health"]["open_attempts"], 0);
        assert_eq!(status["link"]["health"]["open_successes"], 0);
        assert_eq!(status["link"]["health"]["open_failures"], 0);
        assert_eq!(
            status["link"]["health"]["open_latency_ms"],
            serde_json::Value::Null
        );
        assert_eq!(status["link"]["health"]["first_byte_samples"], 0);
        assert_eq!(
            status["link"]["health"]["first_byte_latency_ms"],
            serde_json::Value::Null
        );
        assert_eq!(
            status["link"]["health"]["max_first_byte_latency_ms"],
            serde_json::Value::Null
        );
        assert_eq!(
            status["link"]["health"]["last_close_reason"],
            serde_json::Value::Null
        );
        assert_eq!(
            status["link"]["health"]["degraded_reason"],
            serde_json::Value::Null
        );
        assert_eq!(status["link"]["health"]["control_health"], "disconnected");
    }
}
