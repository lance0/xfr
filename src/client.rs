//! Client mode implementation
//!
//! Connects to a server and runs bandwidth tests.

use parking_lot::Mutex;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncWriteExt, BufReader};
use tokio::net::TcpStream;
use tokio::sync::{Semaphore, mpsc, watch};
use tracing::{debug, error, info, warn};
use uuid::Uuid;

/// Maximum control message line length to prevent memory DoS
const MAX_LINE_LENGTH: usize = 65536;
const STREAM_JOIN_TIMEOUT_BASE: Duration = Duration::from_secs(2);
const STREAM_JOIN_TIMEOUT_PER_STREAM_MS: u64 = 50;
const SINGLE_PORT_HANDSHAKE_FANOUT_MAX: usize = 16;
const CONTROL_CANCEL_RESULT_TIMEOUT: Duration = Duration::from_secs(3);
/// The server drops blocked clients without a reason, so list the likely ones.
const REJECTED_BEFORE_HANDSHAKE: &str = "connection closed by server before handshake (rejected by ACL, rate limit, or connection limit?)";

/// Cancel local traffic and abort the control reader when a timeout or select
/// drops this run's future. Client retains watch senders for its public controls,
/// so dropping the run future alone does not close the cancellation channel.
struct ClientRunCleanup {
    cancel_tx: watch::Sender<bool>,
    control_reader: Option<tokio::task::AbortHandle>,
}

impl Drop for ClientRunCleanup {
    fn drop(&mut self) {
        let _ = self.cancel_tx.send(true);
        if let Some(reader) = &self.control_reader {
            reader.abort();
        }
    }
}

/// The server's reply to an `AuthResponse` it rejected. Servers send exactly
/// "Authentication failed" when the PSK response does not verify.
fn auth_rejected_error(message: &str) -> anyhow::Error {
    if message == "Authentication failed" {
        anyhow::anyhow!(
            "authentication failed: the server rejected the pre-shared key (check --psk/--psk-file)"
        )
    } else {
        anyhow::anyhow!("authentication failed: {message}")
    }
}

/// The server's hello carried an auth challenge but this client has no PSK.
fn psk_required_error() -> anyhow::Error {
    anyhow::anyhow!(
        "authentication failed: the server requires a pre-shared key (set --psk/--psk-file)"
    )
}

/// This client has a PSK but the server's hello carried no auth challenge.
fn psk_not_used_error() -> anyhow::Error {
    anyhow::anyhow!(
        "the server does not use a pre-shared key; remove --psk/--psk-file or configure the server with one"
    )
}

fn stream_join_timeout(streams: u8) -> Duration {
    let scaled =
        Duration::from_millis(u64::from(streams).saturating_mul(STREAM_JOIN_TIMEOUT_PER_STREAM_MS));
    if scaled > STREAM_JOIN_TIMEOUT_BASE {
        scaled
    } else {
        STREAM_JOIN_TIMEOUT_BASE
    }
}

fn single_port_handshake_parallelism(streams: u8) -> usize {
    usize::from(streams).clamp(1, SINGLE_PORT_HANDSHAKE_FANOUT_MAX)
}

fn local_stop_deadline(
    start: tokio::time::Instant,
    duration: Duration,
) -> Option<tokio::time::Instant> {
    if duration == Duration::ZERO {
        None
    } else {
        Some(start + duration)
    }
}

/// Await one connect/handshake step unless the user cancels first. Until
/// TestStart is sent the server has no test to stop, so a cancel simply
/// ends the run. A closed request channel is not a cancel.
async fn unless_cancelled<T, E: Into<anyhow::Error>>(
    cancel_request: &watch::Receiver<bool>,
    step: impl std::future::Future<Output = Result<T, E>>,
) -> anyhow::Result<T> {
    let mut cancel_request = cancel_request.clone();
    tokio::select! {
        biased;
        Ok(_) = cancel_request.wait_for(|requested| *requested) => {
            Err(anyhow::anyhow!("Test cancelled before it started"))
        }
        result = step => result.map_err(Into::into),
    }
}

fn start_control_cancel_wait(
    now: tokio::time::Instant,
    deadline: &mut tokio::time::Instant,
    pause_started_at: &mut Option<tokio::time::Instant>,
) {
    *deadline = now + CONTROL_CANCEL_RESULT_TIMEOUT;
    // Cancel is no longer pause time: keep the post-cancel response wait
    // bounded even if the user cancels while the test is paused.
    *pause_started_at = None;
}

async fn send_control_cancel<W>(
    codec: &mut crate::control_crypto::ControlWriter,
    writer: &mut W,
    serialized: &str,
    cancel_tx: &watch::Sender<bool>,
    deadline: &mut tokio::time::Instant,
    pause_started_at: &mut Option<tokio::time::Instant>,
) where
    W: tokio::io::AsyncWrite + Unpin,
{
    // Stop local traffic before notifying the server. A dead TCP link or
    // flow-controlled QUIC stream must not delay cancellation, including
    // while paused (issue #159). The write and result share one deadline.
    start_control_cancel_wait(tokio::time::Instant::now(), deadline, pause_started_at);
    let _ = cancel_tx.send(true);
    let _ = tokio::time::timeout_at(*deadline, codec.write_message(writer, serialized)).await;
}

/// UDP stream setup failed (e.g. no single-port handshake ack), so the test
/// is over before any Result arrived. Cancel it and read the server's Result
/// anyway: its `server_udp_send_errors` can say why, such as the server
/// being unable to create its socket toward us. Bounded by
/// `CONTROL_CANCEL_RESULT_TIMEOUT`; `None` if the server reports nothing.
async fn cancel_and_fetch_server_udp_send_errors<R, W>(
    transport: &mut crate::control_crypto::ProtectedControl,
    reader: &mut R,
    writer: &mut W,
    test_id: &str,
) -> Option<crate::protocol::UdpSendErrors>
where
    R: tokio::io::AsyncBufRead + Unpin,
    W: tokio::io::AsyncWrite + Unpin,
{
    let cancel = ControlMessage::Cancel {
        id: test_id.to_string(),
        reason: "UDP stream setup failed".to_string(),
    }
    .serialize()
    .ok()?;
    tokio::time::timeout(CONTROL_CANCEL_RESULT_TIMEOUT, async {
        transport.write_message(writer, &cancel).await.ok()?;
        let mut line = String::new();
        loop {
            transport.read_message(reader, &mut line).await.ok()?;
            if line.is_empty() {
                return None; // EOF
            }
            // Skip the Intervals queued while we were handshaking.
            if let Ok(ControlMessage::Result(result)) = ControlMessage::deserialize(line.trim()) {
                return result.server_udp_send_errors;
            }
        }
    })
    .await
    .ok()
    .flatten()
    .map(|mut errors| {
        // Untrusted text bound for the terminal.
        errors.last_error = crate::protocol::UdpSendErrors::sanitize_message(&errors.last_error);
        errors
    })
}

/// Per-stream and total receive-byte deltas since the previous call,
/// advancing `last_recv_bytes` in place. Used in download mode to derive
/// interval throughput from the client's own receive counters instead of
/// the server's send-side counts (issue #81): a UDP sender's bytes_sent
/// climbs at the requested rate no matter what the wire delivers, so only
/// the receiver can report wire truth.
fn udp_recv_interval_deltas(
    stats: &crate::stats::TestStats,
    last_recv_bytes: &mut [u64],
) -> (u64, Vec<u64>) {
    let deltas: Vec<u64> = stats
        .streams
        .iter()
        .enumerate()
        .map(|(idx, stream)| {
            let cumulative = stream
                .bytes_received
                .load(std::sync::atomic::Ordering::Relaxed);
            let prev = match last_recv_bytes.get_mut(idx) {
                Some(slot) => std::mem::replace(slot, cumulative),
                None => 0,
            };
            cumulative.saturating_sub(prev)
        })
        .collect();
    let total = deltas.iter().sum();
    (total, deltas)
}

/// Download-mode per-stream intervals, built wholly from the client's own
/// receive-side readings. The server is the sender there, so its per-stream
/// bytes track send_to() acceptance (issue #81) and its `jitter_ms` is
/// always `None` — only the receiver measures jitter (issue #143). Since
/// every field is local, these intervals need no server `Interval` message
/// at all, which is what lets download-mode progress run on a local clock
/// while the control channel is clogged by the very saturation being
/// measured (issue #93).
fn local_udp_recv_intervals(
    deltas: &[u64],
    stats: &crate::stats::TestStats,
) -> Vec<crate::protocol::StreamInterval> {
    deltas
        .iter()
        .enumerate()
        .map(|(id, &bytes)| {
            let jitter_ms = stats
                .streams
                .get(id)
                .map(|s| s.udp_jitter_ms())
                .filter(|j| *j > 0.0);
            crate::protocol::StreamInterval {
                id: id as u8,
                bytes,
                retransmits: None,
                jitter_ms,
                lost: None,
                error: None,
                bytes_sent: None,
                bytes_received: None,
                throughput_send_mbps: None,
                throughput_recv_mbps: None,
                rtt_us: None,
                cwnd: None,
            }
        })
        .collect()
}

/// Cumulative UDP receive progress (packets received / lost) summed across
/// the client's own streams. In download mode the client is the receiver,
/// so this is the authoritative live-loss source; the server has no
/// receiver-side counters to report.
fn udp_local_progress(stats: &crate::stats::TestStats) -> crate::protocol::UdpIntervalProgress {
    stats.streams.iter().fold(
        crate::protocol::UdpIntervalProgress::default(),
        |mut acc, stream| {
            let p = stream.udp_progress_snapshot();
            acc.packets_received = acc.packets_received.saturating_add(p.packets_received);
            acc.packets_lost = acc.packets_lost.saturating_add(p.packets_lost);
            acc
        },
    )
}

/// Download-direction measurements come only from local UDP receivers. A
/// missing snapshot means no packets have been observed, not measured zero loss.
fn udp_local_direction_progress(
    stats: &crate::stats::TestStats,
) -> Option<crate::protocol::UdpDirectionProgress> {
    let progress = udp_local_progress(stats);
    if progress.packets_received == 0 && progress.packets_lost == 0 {
        return None;
    }
    let jitters: Vec<f64> = stats
        .streams
        .iter()
        .filter(|stream| stream.udp_progress_snapshot().packets_received > 0)
        .map(|stream| stream.udp_jitter_ms())
        .collect();
    Some(crate::protocol::UdpDirectionProgress {
        progress,
        jitter_ms: (!jitters.is_empty())
            .then(|| jitters.iter().sum::<f64>() / jitters.len() as f64),
    })
}

/// Overlay each download delta by stream id. Older servers cannot tell us the
/// upload split, so their combined row remains untouched rather than inferred
/// from sender counters or subtraction of mismatched sampling windows.
fn overlay_udp_bidir_intervals(
    streams: &mut [crate::protocol::StreamInterval],
    received: &[u64],
    duration_secs: f64,
) {
    for stream in streams {
        let Some(&bytes) = received.get(usize::from(stream.id)) else {
            continue;
        };
        stream.bytes_received = Some(bytes);
        stream.throughput_recv_mbps = Some(if duration_secs > 0.0 {
            bytes as f64 * 8.0 / duration_secs / 1_000_000.0
        } else {
            0.0
        });
        if let Some(sent) = stream.bytes_sent {
            stream.bytes = sent.saturating_add(bytes);
        }
    }
}

/// Replace the sender-side byte accounting in a download-mode UDP result
/// with the client's own receive counters (issue #81). The server's
/// `bytes_total` counts every `send_to` the kernel accepted — over a
/// constrained link that tracks the requested `-b` rate, not what arrived.
/// Also fills `udp_stats` (loss/jitter) from the client's receiver-side
/// trackers, which the server cannot know in download mode. Must run after
/// the receive tasks have been joined so their final `UdpStats` are
/// recorded.
fn overlay_udp_download_result(result: &mut TestResult, stats: &crate::stats::TestStats) {
    let mbps = |bytes: u64| {
        if result.duration_ms > 0 {
            (bytes as f64 * 8.0) / (result.duration_ms as f64 / 1000.0) / 1_000_000.0
        } else {
            0.0
        }
    };
    let received = stats.total_bytes_received();
    result.bytes_total = received;
    result.throughput_mbps = mbps(received);
    for stream_result in result.streams.iter_mut() {
        if let Some(local) = stats.streams.get(stream_result.id as usize) {
            let bytes = local
                .bytes_received
                .load(std::sync::atomic::Ordering::Relaxed);
            stream_result.bytes = bytes;
            stream_result.throughput_mbps = mbps(bytes);
        }
    }
    // Server-side aggregate is None in download mode (it received nothing);
    // keep it if a future server ever reports something rather than clobber.
    if result.udp_stats.is_none() {
        result.udp_stats = stats.aggregate_udp_stats();
    }
}

/// Bidir analog of [`overlay_udp_download_result`]: the download direction of
/// a bidirectional UDP result (`bytes_received` from the client's view) is
/// computed server-side from the server's *send* counters, which inflate the
/// same way issue #81 described — every kernel-accepted `send_to` counts,
/// whether or not it survived the wire. Replace it with the client's own
/// receive counters. The upload direction (`bytes_sent`) is already
/// receiver-truth — the server counts what actually arrived — so it is kept,
/// and the combined totals are recomputed from the two corrected halves.
/// Pre-split servers (no `bytes_sent` reported) only get the receive-side
/// fields filled in; the combined total is left alone rather than rebuilt
/// from a half-known pair.
fn overlay_udp_bidir_result(result: &mut TestResult, stats: &crate::stats::TestStats) {
    let mbps = |bytes: u64| {
        if result.duration_ms > 0 {
            (bytes as f64 * 8.0) / (result.duration_ms as f64 / 1000.0) / 1_000_000.0
        } else {
            0.0
        }
    };
    // A receiver with no observed packets has no loss/jitter measurement.
    // Keep the legacy aggregate intact, but omit empty directional readings.
    result.udp_stats_send = result
        .udp_stats_send
        .take()
        .filter(|stats| stats.packets_received > 0 || stats.lost > 0)
        .or_else(|| {
            result
                .udp_stats
                .clone()
                .filter(|stats| stats.packets_received > 0 || stats.lost > 0)
                .map(Box::new)
        });
    result.udp_stats_recv = stats.aggregate_udp_receiver_stats().map(Box::new);
    let received = stats.total_bytes_received();
    result.bytes_received = Some(received);
    result.throughput_recv_mbps = Some(mbps(received));
    if let Some(sent) = result.bytes_sent {
        result.bytes_total = sent + received;
        result.throughput_mbps = mbps(sent + received);
    }
    for stream in &mut result.streams {
        let Some(local) = stats.streams.get(usize::from(stream.id)) else {
            continue;
        };
        let received = local
            .bytes_received
            .load(std::sync::atomic::Ordering::Relaxed);
        stream.bytes_received = Some(received);
        stream.throughput_recv_mbps = Some(mbps(received));
        if let Some(sent) = stream.bytes_sent {
            stream.bytes = sent.saturating_add(received);
            stream.throughput_mbps = mbps(stream.bytes);
        }
    }
}

use crate::auth;
use crate::net::{self, AddressFamily};
use crate::protocol::{
    ControlMessage, Direction, PROTOCOL_VERSION, Protocol, StreamInterval, TestResult,
    versions_compatible,
};
use crate::quic;
use crate::stats::TestStats;
use crate::tcp::{self, TcpConfig};
use crate::udp;

/// Result of a pause toggle attempt
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PauseResult {
    /// Pause/resume applied to transport and server
    Applied,
    /// Server doesn't support pause/resume
    Unsupported,
    /// No active test running or channels not ready
    NotReady,
}

/// How zero-copy TCP sends (sendfile(2), issue #33) were selected.
///
/// `Auto` and `Requested` are identical on the wire and the send path; they
/// differ only in how loudly downgrades are reported. The default-on path
/// stays quiet when zero-copy isn't available (non-Linux, old kernels, old
/// servers), while an explicit `-Z` warns so the user knows their request
/// didn't take effect.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ZerocopyMode {
    /// Zero-copy disabled (`--no-zerocopy`, or non-TCP protocols).
    Off,
    /// On by default for TCP; downgrades are silent.
    Auto,
    /// Explicitly requested (`-Z`); downgrades warn.
    Requested,
}

impl ZerocopyMode {
    pub fn enabled(self) -> bool {
        !matches!(self, ZerocopyMode::Off)
    }
}

#[derive(Clone)]
pub struct ClientConfig {
    pub host: String,
    pub port: u16,
    pub protocol: Protocol,
    pub streams: u8,
    pub duration: Duration,
    pub direction: Direction,
    pub bitrate: Option<u64>,
    /// Complete UDP payload size (`-l`), including the xfr header.
    /// None preserves the 1400-byte default and compatibility with older servers.
    pub udp_payload_size: Option<u16>,
    pub tcp_nodelay: bool,
    pub tcp_congestion: Option<String>,
    pub window_size: Option<usize>,
    /// Pre-shared key for authentication
    pub psk: Option<String>,
    /// Address family preference
    pub address_family: AddressFamily,
    /// Local address to bind to for data sockets. For TCP with `--cport`,
    /// control still uses the same IP but an ephemeral port.
    pub bind_addr: Option<SocketAddr>,
    /// Use sequential ports for multi-stream (--cport with -P) on TCP/UDP
    pub sequential_ports: bool,
    /// Use MPTCP (Multi-Path TCP) instead of regular TCP
    pub mptcp: bool,
    /// Use random payload data for client-sent traffic
    pub random_payload: bool,
    /// Zero-copy TCP sends via sendfile(2) (Linux only, issue #33). Applies
    /// to client-sent traffic and is forwarded to the server for its sends
    /// in download/bidir modes. On by default for TCP ([`ZerocopyMode::Auto`]);
    /// falls back to regular writes when unsupported.
    pub zerocopy: ZerocopyMode,
    /// DSCP/TOS value for IP_TOS socket option
    pub dscp: Option<u8>,
    /// Run a path-MTU probe instead of a throughput test (issue #64,
    /// `--probe-mtu`). UDP only; requires a server advertising
    /// `mtu_probe_v1`.
    pub mtu_probe: bool,
    /// Bound on establishing the control connection (TCP connect or
    /// QUIC handshake). `None` leaves the OS defaults, which against a
    /// dead or filtered server can mean minutes — CI and scripted runs
    /// set this for a fast, clear failure instead.
    pub connect_timeout: Option<Duration>,
    /// Transfer this many payload bytes and stop, instead of running for
    /// `duration` (`-n`). Shared across all streams of the test, so the
    /// total is exactly this many bytes however they divide up. `duration`
    /// stays in force as an upper bound when the user passed an explicit
    /// `-t`. Requires a server advertising `byte_budget_v1`.
    pub byte_budget: Option<u64>,
}

impl Default for ClientConfig {
    fn default() -> Self {
        Self {
            host: "127.0.0.1".to_string(),
            port: crate::protocol::DEFAULT_PORT,
            protocol: Protocol::Tcp,
            streams: 1,
            duration: Duration::from_secs(10),
            direction: Direction::Upload,
            bitrate: None,
            udp_payload_size: None,
            tcp_nodelay: false,
            tcp_congestion: None,
            window_size: None,
            psk: None,
            address_family: AddressFamily::default(),
            bind_addr: None,
            sequential_ports: false,
            mptcp: false,
            random_payload: true,
            zerocopy: ZerocopyMode::Auto,
            dscp: None,
            mtu_probe: false,
            connect_timeout: None,
            byte_budget: None,
        }
    }
}

impl ClientConfig {
    /// Validate settings before DNS resolution or socket creation.
    pub fn validate(&self) -> anyhow::Result<()> {
        anyhow::ensure!(
            (1..=128).contains(&self.streams),
            "parallel stream count must be between 1 and 128 (got {})",
            self.streams
        );
        anyhow::ensure!(
            self.duration.as_secs() <= u64::from(u32::MAX),
            "test duration must be at most {} seconds (use 0 for infinite)",
            u32::MAX
        );
        // The protocol carries whole seconds, so a server would drop the rest
        // (and read a sub-second duration as 0, which means infinite).
        anyhow::ensure!(
            self.duration.subsec_nanos() == 0,
            "test duration must be a whole number of seconds (got {:?}), for example -t 2s; \
             use 0 for infinite",
            self.duration
        );
        if let Some(size) = self.udp_payload_size {
            anyhow::ensure!(
                !self.mtu_probe,
                "--length cannot be combined with --probe-mtu"
            );
            udp::validate_payload_size(usize::from(size))?;
        }
        anyhow::ensure!(
            !self.mtu_probe || self.streams == 1,
            "--probe-mtu cannot be combined with multiple streams"
        );
        if let Some(psk) = self.psk.as_deref() {
            auth::validate_psk(psk)?;
        }
        Ok(())
    }
}

#[derive(Clone)]
pub struct TestProgress {
    pub elapsed_ms: u64,
    pub total_bytes: u64,
    pub throughput_mbps: f64,
    pub streams: Vec<StreamInterval>,
    pub rtt_us: Option<u32>,
    pub cwnd: Option<u32>,
    /// Cumulative retransmits from local TCP_INFO (sender-side, for upload/bidir)
    pub total_retransmits: Option<u64>,
    /// Per-direction interval bytes (bidirectional tests only, from client's
    /// perspective). `bytes_sent` is what the client sent this interval.
    pub bytes_sent: Option<u64>,
    pub bytes_received: Option<u64>,
    pub throughput_send_mbps: Option<f64>,
    pub throughput_recv_mbps: Option<f64>,
    /// Cumulative UDP packet counts as of this interval. `None` means the
    /// server didn't ship the field (TCP run, no traffic yet, or paired with
    /// a pre-0.9.11 server). The TUI distinguishes None from a real zero so
    /// stale/unknown data renders as a freshness signal, not as "no loss".
    pub udp_progress: Option<crate::protocol::UdpIntervalProgress>,
    /// A quality-only update from upload UDP feedback or the locally clocked
    /// bidirectional download receiver. Consumers update any supplied UDP
    /// measurements and preserve throughput, byte deltas, streams, and TCP
    /// readings. Directional download updates can include measured jitter.
    pub udp_feedback_only: bool,
    /// Independent client-relative UDP receiver measurements.
    pub udp_send: Option<crate::protocol::UdpDirectionProgress>,
    pub udp_recv: Option<crate::protocol::UdpDirectionProgress>,
}

async fn send_progress_until_cancelled(
    tx: &mpsc::Sender<TestProgress>,
    progress: TestProgress,
    cancel_request: &watch::Receiver<bool>,
) {
    // Preserve backpressure for interval byte deltas, but let cancellation
    // interrupt a stalled consumer. Observe a clone so the control loop's
    // receiver still sees the request and can send Cancel to the server.
    let mut cancellation = cancel_request.clone();
    tokio::select! {
        biased;
        _ = async {
            if cancellation.wait_for(|requested| *requested).await.is_err() {
                // A closed request channel is not an affirmative cancel.
                std::future::pending::<()>().await;
            }
        } => {}
        _ = tx.send(progress) => {}
    }
}

/// Producer-side UDP progress filter. Both the TCP control
/// `udp_progress` decode path and the UDP feedback aggregator route
/// updates through this so a delayed TCP `Interval` message can never
/// clobber a fresher feedback reading (or vice versa). Both paths
/// report cumulative unique packets from the same `StreamStats` counters.
/// Received packets and the expected denominator grow monotonically;
/// lost packets can fall as reordered packets fill earlier gaps.
///
/// This also rejects an injected feedback packet that carries a lower
/// count than what we've seen — a minor anti-spoofing property.
pub struct UdpProgressFilter {
    latest: Mutex<Option<crate::protocol::UdpIntervalProgress>>,
}

impl UdpProgressFilter {
    pub fn new() -> Self {
        Self {
            latest: Mutex::new(None),
        }
    }

    /// Accept a snapshot only when both unique received packets and the
    /// expected denominator are at least as fresh as the previous snapshot.
    /// Equal snapshots remain valid so a full progress queue can retry them.
    ///
    /// TCP reports and UDP feedback can race. Compare and store the pair
    /// under one lock: a denominator-only maximum would allow a delayed
    /// snapshot to restore loss after a same-denominator gap repair.
    pub fn apply(
        &self,
        progress: crate::protocol::UdpIntervalProgress,
    ) -> Option<crate::protocol::UdpIntervalProgress> {
        let mut latest = self.latest.lock();
        if latest
            .as_ref()
            .is_some_and(|previous| !progress.is_at_least_as_fresh_as(previous))
        {
            return None;
        }
        *latest = Some(progress);
        Some(progress)
    }
}

impl Default for UdpProgressFilter {
    fn default() -> Self {
        Self::new()
    }
}

/// Per-test, per-stream UDP feedback aggregator. Each
/// `udp::receive_udp_feedback_only` task owns one slot (indexed by
/// stream_id) and writes its latest cumulative `(received, lost)`
/// snapshot whenever a feedback packet decodes. A 1 Hz consumer task
/// reads all slots, sums them into a single `UdpIntervalProgress`,
/// applies the producer-side filter, and emits a feedback-only
/// `TestProgress` to consumers.
pub type UdpFeedbackAggregator = Arc<Mutex<Vec<crate::protocol::UdpIntervalProgress>>>;

/// Spawn the per-test UDP-feedback consumer task. Once per second it
/// snapshots all per-stream feedback slots, sums them into a single
/// cumulative aggregate, runs it through the producer-side monotonic
/// filter, and sends a feedback-only `TestProgress` to consumers (TUI,
/// plain-text, JSON-stream). Exits when `cancel` becomes true.
///
/// The 1 Hz cadence matches the existing TCP-control interval cadence,
/// so consumers don't see double the update rate. The 2 Hz wire
/// cadence on the server emission side is the redundancy buffer for
/// dropped feedback packets — the consumer task always reads the
/// freshest slot and ignores the rest.
fn spawn_udp_feedback_consumer(
    aggregator: UdpFeedbackAggregator,
    filter: Arc<UdpProgressFilter>,
    progress_tx: Option<mpsc::Sender<TestProgress>>,
    mut cancel: watch::Receiver<bool>,
) {
    let Some(tx) = progress_tx else {
        // No consumer to feed — skip the task entirely.
        return;
    };
    tokio::spawn(async move {
        let start = std::time::Instant::now();
        let mut interval = tokio::time::interval(Duration::from_secs(1));
        // Skip stale ticks. Cumulative counts make the next tick
        // self-correcting; redelivering a backlog of stale snapshots
        // helps no one.
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            tokio::select! {
                _ = interval.tick() => {
                    let aggregate = {
                        let slots = aggregator.lock();
                        let mut total = crate::protocol::UdpIntervalProgress {
                            packets_received: 0,
                            packets_lost: 0,
                        };
                        for s in slots.iter() {
                            total.packets_received =
                                total.packets_received.saturating_add(s.packets_received);
                            total.packets_lost =
                                total.packets_lost.saturating_add(s.packets_lost);
                        }
                        total
                    };
                    // Skip empty aggregates — the consumer task starts
                    // before any feedback packet has arrived, and an
                    // all-zero update would mask a real prior value
                    // already in TUI state.
                    if aggregate.packets_received == 0 && aggregate.packets_lost == 0 {
                        continue;
                    }
                    if let Some(filtered) = filter.apply(aggregate) {
                        let elapsed_ms = start.elapsed().as_millis() as u64;
                        // Only udp_progress carries data in a feedback-only
                        // update. Its cumulative counters can be retried next
                        // tick if the queue is full; blocking here would keep
                        // cancellation from stopping a stalled consumer.
                        match tx.try_send(TestProgress {
                            elapsed_ms,
                            total_bytes: 0,
                            throughput_mbps: 0.0,
                            streams: Vec::new(),
                            rtt_us: None,
                            cwnd: None,
                            total_retransmits: None,
                            bytes_sent: None,
                            bytes_received: None,
                            throughput_send_mbps: None,
                            throughput_recv_mbps: None,
                            udp_progress: Some(filtered),
                            udp_feedback_only: true,
                            udp_send: None,
                            udp_recv: None,
                        }) {
                            Ok(()) | Err(mpsc::error::TrySendError::Full(_)) => {}
                            Err(mpsc::error::TrySendError::Closed(_)) => break,
                        }
                    }
                }
                result = cancel.changed() => {
                    // Treat sender-dropped (Err) as cancel: without this
                    // guard, a panic in the parent task would drop the
                    // watch sender, every subsequent cancel.changed()
                    // call would return Err immediately, and *borrow()
                    // would observe the last-known `false`, busy-looping
                    // through the select! arm forever.
                    if result.is_err() || *cancel.borrow() {
                        break;
                    }
                }
            }
        }
    });
}

pub struct Client {
    config: ClientConfig,
    /// Signals data stream handlers to stop
    cancel_tx: Arc<Mutex<Option<watch::Sender<bool>>>>,
    /// Signals the control loop to send a Cancel message to server
    cancel_request_tx: Arc<Mutex<Option<watch::Sender<bool>>>>,
    /// Signals data stream handlers to pause/resume
    pause_tx: Arc<Mutex<Option<watch::Sender<bool>>>>,
    /// Signals the control loop to send a Pause/Resume message to server
    pause_request_tx: Arc<Mutex<Option<watch::Sender<bool>>>>,
    /// Whether the server supports pause/resume capability
    server_supports_pause: Arc<Mutex<Option<bool>>>,
    /// Server's advertised version string (from ServerHello), exposed via
    /// [`Client::server_version`] for the TUI to display.
    server_version: Arc<Mutex<Option<String>>>,
}

impl Client {
    pub fn new(config: ClientConfig) -> Self {
        Self {
            config,
            cancel_tx: Arc::new(Mutex::new(None)),
            cancel_request_tx: Arc::new(Mutex::new(None)),
            pause_tx: Arc::new(Mutex::new(None)),
            pause_request_tx: Arc::new(Mutex::new(None)),
            server_supports_pause: Arc::new(Mutex::new(None)),
            server_version: Arc::new(Mutex::new(None)),
        }
    }

    /// Returns the server's advertised version string (from the `Hello`
    /// handshake) if it has been received, otherwise `None`.
    pub fn server_version(&self) -> Option<String> {
        self.server_version.lock().clone()
    }

    pub async fn run(
        &self,
        progress_tx: Option<mpsc::Sender<TestProgress>>,
    ) -> anyhow::Result<TestResult> {
        self.config.validate()?;
        // Accept a cancel from here on: a Ctrl-C during connect or the
        // handshake must not be dropped just because TestAck hasn't arrived.
        let (cancel_request_tx, cancel_request_rx) = watch::channel(false);
        *self.cancel_request_tx.lock() = Some(cancel_request_tx);
        info!(
            "Connecting to {}...",
            net::host_port(&self.config.host, self.config.port)
        );

        if self.config.protocol != Protocol::Tcp && self.config.tcp_congestion.is_some() {
            warn!(
                "--congestion is only supported for TCP; ignoring for {}",
                self.config.protocol
            );
        }
        // The TUI settings modal can switch a `-u -l` run to TCP or QUIC;
        // keep the size for a later switch back instead of failing the run.
        if self.config.protocol != Protocol::Udp && self.config.udp_payload_size.is_some() {
            warn!(
                "--length is only supported for UDP; ignoring for {}",
                self.config.protocol
            );
        }

        // Use QUIC transport if selected
        if self.config.protocol == Protocol::Quic {
            return self.run_quic(progress_tx, cancel_request_rx).await;
        }

        let control_bind_addr = control_bind_addr(&self.config);
        let connect = net::connect_tcp(
            &self.config.host,
            self.config.port,
            self.config.address_family,
            control_bind_addr,
            self.config.mptcp,
        );
        let connect = unless_cancelled(&cancel_request_rx, connect);
        let (stream, peer_addr) = match self.config.connect_timeout {
            Some(limit) => tokio::time::timeout(limit, connect).await.map_err(|_| {
                anyhow::anyhow!(
                    "Timed out connecting to {} after {:?} (--connect-timeout)",
                    net::host_port(&self.config.host, self.config.port),
                    limit
                )
            })??,
            None => connect.await?,
        };

        if self.config.protocol == Protocol::Tcp {
            validate_tcp_control_port(stream.local_addr()?, &self.config)?;
        }

        self.run_test(stream, peer_addr, progress_tx, cancel_request_rx)
            .await
    }

    async fn run_test(
        &self,
        stream: TcpStream,
        server_ip: SocketAddr,
        progress_tx: Option<mpsc::Sender<TestProgress>>,
        mut cancel_request_rx: watch::Receiver<bool>,
    ) -> anyhow::Result<TestResult> {
        // Reset pause state from any previous run
        *self.server_supports_pause.lock() = None;
        *self.pause_tx.lock() = None;
        *self.pause_request_tx.lock() = None;
        // Reset server version too — a reused Client connecting to a server
        // that doesn't advertise `server` in its Hello must not carry the
        // prior peer's string forward into the TUI display.
        *self.server_version.lock() = None;

        if let Err(e) = tcp::configure_control_stream(&stream) {
            warn!("Failed to set TCP_NODELAY on control stream: {}", e);
        }
        let (reader, mut writer) = stream.into_split();
        let mut reader = BufReader::new(reader);
        let mut line = String::new();

        // Send client hello — include client_nonce for PSK sessions so
        // both sides can derive AEAD keys from PSK + both nonces.
        let has_psk = self.config.psk.is_some();
        let client_nonce = if has_psk {
            Some(auth::generate_nonce())
        } else {
            None
        };
        let hello = match &client_nonce {
            Some(n) => ControlMessage::client_hello_with_nonce(n.clone()),
            None => ControlMessage::client_hello(),
        };
        let client_hello_json = hello.serialize()?;
        unless_cancelled(
            &cancel_request_rx,
            writer.write_all(format!("{}\n", client_hello_json).as_bytes()),
        )
        .await?;
        debug!(
            local = ?writer.as_ref().local_addr(),
            peer = ?writer.as_ref().peer_addr(),
            hello_bytes = client_hello_json.len() + 1,
            "Client Hello write completed"
        );

        // Read server hello (bounded to prevent DoS)
        if let Err(e) = unless_cancelled(
            &cancel_request_rx,
            read_bounded_line(&mut reader, &mut line),
        )
        .await
        {
            if matches!(
                e.downcast_ref::<std::io::Error>().map(std::io::Error::kind),
                Some(
                    std::io::ErrorKind::ConnectionReset
                        | std::io::ErrorKind::UnexpectedEof
                        | std::io::ErrorKind::BrokenPipe
                )
            ) {
                return Err(anyhow::anyhow!(REJECTED_BEFORE_HANDSHAKE));
            }
            return Err(e);
        }
        if line.trim().is_empty() {
            return Err(anyhow::anyhow!(REJECTED_BEFORE_HANDSHAKE));
        }
        let raw_server_hello = line.trim().to_string();
        let msg: ControlMessage = ControlMessage::deserialize(line.trim())?;

        // Track server capabilities for feature detection
        let server_capabilities;
        let mut server_nonce_var: Option<String> = None;

        match msg {
            ControlMessage::Hello {
                version,
                capabilities,
                auth,
                server,
                ..
            } => {
                if !versions_compatible(&version, PROTOCOL_VERSION) {
                    return Err(anyhow::anyhow!(
                        "Incompatible protocol version: {} (client: {})",
                        version,
                        PROTOCOL_VERSION
                    ));
                }
                debug!("Server capabilities: {:?}", capabilities);
                server_capabilities = capabilities;
                // Direct assignment (Option<String> → Option<String>) so that
                // a handshake with an absent `server` field clears any stale
                // value left over from a previous peer in the same process.
                *self.server_version.lock() = server;

                // Handle authentication if server requires it
                if let Some(challenge) = auth {
                    server_nonce_var = Some(challenge.nonce.clone());
                    debug!("Server requires {} authentication", challenge.method);

                    let psk = self.config.psk.as_ref().ok_or_else(psk_required_error)?;

                    // PSK sessions require protected_control_v1 — refuse to
                    // continue if the server doesn't advertise it.
                    if !crate::protocol::capability_advertised(
                        &server_capabilities,
                        crate::control_crypto::PROTECTED_CONTROL_CAPABILITY,
                    ) {
                        return Err(anyhow::anyhow!(
                            "Server does not support protected_control_v1 — refusing PSK session"
                        ));
                    }

                    let response = auth::compute_response(&challenge.nonce, psk);
                    let auth_msg = ControlMessage::auth_response(response);
                    unless_cancelled(
                        &cancel_request_rx,
                        writer.write_all(format!("{}\n", auth_msg.serialize()?).as_bytes()),
                    )
                    .await?;

                    // Read auth result
                    unless_cancelled(
                        &cancel_request_rx,
                        read_bounded_line(&mut reader, &mut line),
                    )
                    .await?;
                    if line.trim().is_empty() {
                        return Err(anyhow::anyhow!(
                            "connection closed by server during handshake"
                        ));
                    }
                    let auth_result: ControlMessage = ControlMessage::deserialize(line.trim())?;

                    match auth_result {
                        ControlMessage::AuthSuccess { server_proof } => {
                            info!("Authentication successful");
                            // Verify the server proof over the exact JSON
                            // bytes of both hellos to detect tampering.
                            let cn = client_nonce.as_ref().ok_or_else(|| {
                                anyhow::anyhow!("PSK session but client_nonce was not generated")
                            })?;
                            match server_proof {
                                Some(proof) => {
                                    if !crate::control_crypto::verify_server_proof(
                                        client_hello_json.as_bytes(),
                                        raw_server_hello.as_bytes(),
                                        cn,
                                        &challenge.nonce,
                                        psk,
                                        &proof,
                                    )? {
                                        return Err(anyhow::anyhow!(
                                            "Server proof verification failed — possible MITM"
                                        ));
                                    }
                                }
                                None => {
                                    return Err(anyhow::anyhow!(
                                        "PSK session requires server_proof in AuthSuccess"
                                    ));
                                }
                            }
                        }
                        ControlMessage::Error { message } => {
                            return Err(auth_rejected_error(&message));
                        }
                        _ => {
                            return Err(anyhow::anyhow!("Unexpected auth response"));
                        }
                    }
                } else if has_psk {
                    return Err(psk_not_used_error());
                }
            }
            ControlMessage::Error { message } => {
                return Err(anyhow::anyhow!("Server error: {}", message));
            }
            _ => {
                return Err(anyhow::anyhow!("Unexpected response from server"));
            }
        }

        // Install AEAD-protected control channel if PSK auth was used.
        // Both nonces and the PSK were bound into the server proof; now
        // derive the session keys for post-auth control message protection.
        let mut transport = crate::control_crypto::ProtectedControl::plaintext();
        if has_psk {
            let psk = self
                .config
                .psk
                .as_ref()
                .expect("has_psk implies PSK configured");
            let cn = client_nonce
                .as_ref()
                .ok_or_else(|| anyhow::anyhow!("PSK session but no client_nonce"))?;
            // The server_nonce was in the challenge; we stored it in
            // server_nonce_var during the auth handshake above.
            let sn = server_nonce_var
                .as_ref()
                .ok_or_else(|| anyhow::anyhow!("PSK session but no server nonce"))?;
            let (c2s, s2c) = crate::control_crypto::ControlCodec::derive_pair(cn, sn, psk)?;
            transport = crate::control_crypto::ProtectedControl::protected_client(c2s, s2c);
        }

        // Check server pause/resume capability
        let supports_pause = server_capabilities
            .as_ref()
            .map(|caps| caps.iter().any(|c| c == "pause_resume"))
            .unwrap_or(false);
        *self.server_supports_pause.lock() = Some(supports_pause);

        // Check server udp_feedback_v1 capability. We spawn the upload-mode
        // feedback receive path only when the server has advertised this —
        // otherwise the server isn't going to send anything for us to recv.
        let server_supports_udp_feedback =
            crate::protocol::capability_advertised(&server_capabilities, "udp_feedback_v1");

        let udp_payload_size = self
            .config
            .udp_payload_size
            .filter(|_| self.config.protocol == Protocol::Udp);
        if udp_payload_size.is_some()
            && !crate::protocol::capability_advertised(
                &server_capabilities,
                crate::protocol::UDP_PAYLOAD_SIZE_CAPABILITY,
            )
        {
            return Err(anyhow::anyhow!(
                "Server does not support UDP payload sizes (udp_payload_size_v1 capability missing); \
                 upgrade the server to use -l/--length"
            ));
        }

        // Zero-copy on the server's sends (download/bidir) rides on the
        // TestStart.zerocopy field; servers predating zerocopy_v1 silently
        // ignore it. Only an explicit -Z warns about that — with the
        // default-on mode the downgrade is invisible and harmless.
        if self.config.zerocopy == ZerocopyMode::Requested
            && matches!(
                self.config.direction,
                Direction::Download | Direction::Bidir
            )
            && !crate::protocol::capability_advertised(&server_capabilities, "zerocopy_v1")
        {
            warn!("Server does not support zero-copy; server-sent traffic will use regular writes");
        }

        // MTU probing needs active server cooperation (ack + echo per
        // probe); an old server would silently count probes as junk
        // data and the search would read as "everything blocked".
        // Refuse up front instead.
        if self.config.mtu_probe
            && !crate::protocol::capability_advertised(&server_capabilities, "mtu_probe_v1")
        {
            return Err(anyhow::anyhow!(
                "Server does not support MTU probing (mtu_probe_v1 capability missing); \
                 upgrade the server to use --probe-mtu"
            ));
        }
        // A byte budget is only meaningful if the server enforces it too:
        // it stops its own senders at N in download/bidir, and waits for
        // our Finish rather than its duration clock. An old server ignores
        // the field and runs a plain timed test, quietly answering a
        // different question — refuse instead, as with --probe-mtu.
        if self.config.byte_budget.is_some()
            && !crate::protocol::capability_advertised(
                &server_capabilities,
                crate::protocol::BYTE_BUDGET_CAPABILITY,
            )
        {
            return Err(anyhow::anyhow!(
                "Server does not support byte-budget tests (byte_budget_v1 capability missing); \
                 upgrade the server to use -n/--bytes"
            ));
        }
        // Validate congestion algorithm before starting test (TCP only)
        if self.config.protocol == Protocol::Tcp
            && let Some(ref algo) = self.config.tcp_congestion
        {
            tcp::validate_congestion(algo).map_err(|e| {
                anyhow::anyhow!("Unsupported congestion control algorithm '{}': {}", algo, e)
            })?;
        }

        // Send test start
        let test_id = Uuid::new_v4().to_string();
        let test_start = ControlMessage::TestStart {
            id: test_id.clone(),
            protocol: self.config.protocol,
            streams: self.config.streams,
            duration_secs: self.config.duration.as_secs() as u32,
            direction: self.config.direction,
            bitrate: self.config.bitrate,
            congestion: self.config.tcp_congestion.clone(),
            mptcp: self.config.mptcp,
            dscp: self.config.dscp,
            window_size: self.config.window_size.map(|w| w as u64),
            zerocopy: self.config.protocol == Protocol::Tcp && self.config.zerocopy.enabled(),
            mtu_probe: self.config.mtu_probe,
            tcp_nodelay: self.config.protocol == Protocol::Tcp && self.config.tcp_nodelay,
            byte_budget: self.config.byte_budget,
            udp_payload_size,
        };
        // Last point a cancel can end the run outright. Once TestStart is
        // out, the control loop below sends Cancel after TestAck instead.
        unless_cancelled(
            &cancel_request_rx,
            transport.write_message(&mut writer, &test_start.serialize()?),
        )
        .await?;

        // Read test ack
        transport.read_message(&mut reader, &mut line).await?;
        if line.trim().is_empty() {
            return Err(anyhow::anyhow!(
                "connection closed by server during handshake"
            ));
        }
        let msg: ControlMessage = ControlMessage::deserialize(line.trim())?;

        let (data_ports, udp_token) = match msg {
            ControlMessage::TestAck {
                data_ports,
                udp_token,
                ..
            } => {
                debug!("Server allocated ports: {:?}", data_ports);
                (data_ports, udp_token)
            }
            ControlMessage::Error { message } => {
                return Err(anyhow::anyhow!("Server error: {}", message));
            }
            _ => {
                return Err(anyhow::anyhow!("Expected test_ack"));
            }
        };

        // Validate single-port mode: empty data_ports requires server capability
        if data_ports.is_empty() && self.config.protocol == Protocol::Tcp {
            let has_single_port = server_capabilities
                .as_ref()
                .map(|caps| caps.iter().any(|c| c == "single_port_tcp"))
                .unwrap_or(false);

            if !has_single_port {
                return Err(anyhow::anyhow!(
                    "Server returned empty data_ports but doesn't support single_port_tcp capability. \
                    The server may be an older version that is incompatible with this client."
                ));
            }
        }

        // Single-port UDP (issue #63): the server signals the mode with an
        // empty port list plus a routing token, and must have advertised
        // the capability. Anything else with empty ports is a broken peer.
        let single_port_udp_token: Option<[u8; udp::UDP_HELLO_TOKEN_LEN]> =
            if self.config.protocol == Protocol::Udp && data_ports.is_empty() {
                let server_supports = crate::protocol::capability_advertised(
                    &server_capabilities,
                    crate::protocol::SINGLE_PORT_UDP_CAPABILITY,
                );
                match udp_token.as_deref().and_then(udp::parse_hello_token) {
                    Some(token) if server_supports => Some(token),
                    _ => {
                        return Err(anyhow::anyhow!(
                            "Server returned no UDP data ports but single-port UDP was not \
                             negotiated (missing {} capability or routing token). The server \
                             may be an incompatible version.",
                            crate::protocol::SINGLE_PORT_UDP_CAPABILITY
                        ));
                    }
                }
            } else {
                None
            };

        // --probe-mtu: the handshake above is shared with throughput
        // tests, but from here probe mode runs its own exchange on the
        // data socket instead of bulk streams, then cancels the test.
        if self.config.mtu_probe {
            return self
                .run_mtu_probe_exchange(
                    &mut reader,
                    &mut writer,
                    &mut transport,
                    &test_id,
                    server_ip,
                    &data_ports,
                    single_port_udp_token,
                )
                .await;
        }

        // Create stats
        let stats = Arc::new(TestStats::new(test_id.clone(), self.config.streams));
        let (cancel_tx, cancel_rx) = watch::channel(false);
        let mut run_cleanup = ClientRunCleanup {
            cancel_tx: cancel_tx.clone(),
            control_reader: None,
        };
        // Producer-side monotonic-denominator filter shared by the TCP
        // control udp_progress decode path and the UDP feedback aggregator.
        // Either source can update the consumer-visible loss reading; the
        // filter rejects out-of-order writes from whichever path arrives
        // late.
        let udp_progress_filter = Arc::new(UdpProgressFilter::new());

        // Store cancel sender for external cancellation
        *self.cancel_tx.lock() = Some(cancel_tx.clone());

        // Create pause channels
        let (pause_tx, pause_rx) = watch::channel(false);
        let (pause_request_tx, mut pause_request_rx) = watch::channel(false);
        *self.pause_tx.lock() = Some(pause_tx.clone());
        *self.pause_request_tx.lock() = Some(pause_request_tx);

        // `-n`: our send loops decide when the transfer is over. The channel
        // closes once the last stream task drops its sender, which is the cue
        // to tell the server (Finish) rather than waiting out a clock. Download
        // has no client senders — there the server's own budget ends the test.
        let finish_on_budget =
            self.config.byte_budget.is_some() && self.config.direction != Direction::Download;
        let (sending_done_tx, mut sending_done_rx) = tokio::sync::mpsc::channel::<()>(1);
        let sending_done_tx = finish_on_budget.then_some(sending_done_tx);
        let mut finish_sent = false;

        // Connect data streams using the resolved IP from control connection
        let stream_handles = match self.config.protocol {
            Protocol::Tcp => {
                self.spawn_tcp_streams(
                    &data_ports,
                    server_ip,
                    stats.clone(),
                    cancel_rx.clone(),
                    &test_id,
                    pause_rx.clone(),
                    sending_done_tx.clone(),
                )
                .await?
            }
            Protocol::Udp => {
                // Spawn the UDP feedback aggregator + 1 Hz consumer task
                // when both peers advertise the capability AND we're in
                // upload mode (download already has authoritative recv-side
                // stats locally; bidir's recv half also has local stats).
                let feedback_aggregator =
                    if server_supports_udp_feedback && self.config.direction == Direction::Upload {
                        let agg: UdpFeedbackAggregator = Arc::new(Mutex::new(vec![
                            crate::protocol::UdpIntervalProgress::default();
                            self.config.streams as usize
                        ]));
                        spawn_udp_feedback_consumer(
                            agg.clone(),
                            udp_progress_filter.clone(),
                            progress_tx.clone(),
                            cancel_rx.clone(),
                        );
                        Some(agg)
                    } else {
                        None
                    };
                match self
                    .spawn_udp_streams(
                        &data_ports,
                        server_ip,
                        stats.clone(),
                        cancel_rx.clone(),
                        pause_rx.clone(),
                        feedback_aggregator,
                        single_port_udp_token,
                        sending_done_tx.clone(),
                    )
                    .await
                {
                    Ok(handles) => handles,
                    Err(e) => {
                        return Err(
                            match cancel_and_fetch_server_udp_send_errors(
                                &mut transport,
                                &mut reader,
                                &mut writer,
                                &test_id,
                            )
                            .await
                            {
                                Some(errors) => {
                                    anyhow::anyhow!("{} {}", e, errors.describe("Server"))
                                }
                                None => e,
                            },
                        );
                    }
                }
            }
            Protocol::Quic => {
                // QUIC uses its own connection model - should not reach here
                return Err(anyhow::anyhow!(
                    "QUIC protocol uses run_quic(), not run_test()"
                ));
            }
        };

        // Our own sender would keep the channel open forever.
        drop(sending_done_tx);

        // Read interval updates and final result with timeout
        // For infinite duration, use 1 year timeout (effectively no timeout)
        let timeout_duration = if self.config.duration == Duration::ZERO {
            Duration::from_secs(365 * 24 * 3600) // 1 year
        } else {
            self.config.duration + Duration::from_secs(30)
        };
        let mut deadline = tokio::time::Instant::now() + timeout_duration;
        let mut local_end_deadline =
            local_stop_deadline(tokio::time::Instant::now(), self.config.duration);
        let mut local_stop_sent = false;
        // Pause-aware clocks (LAN-230): while paused, freeze the response
        // timeout and local-end deadline; on resume, extend both by the
        // paused duration so pause time isn't charged against them.
        let mut pause_started_at: Option<tokio::time::Instant> = None;

        let mut test_result: anyhow::Result<TestResult> =
            Err(anyhow::anyhow!("Connection closed without result"));

        // Receiver-side interval baselines for download-mode UDP (issue #81):
        // live throughput is derived from our own receive counters, not the
        // server's send-side counts.
        let udp_download =
            self.config.protocol == Protocol::Udp && self.config.direction == Direction::Download;
        // Bidir UDP has the same problem on its download half: the server
        // reports its own send counters as the client's `bytes_received`.
        let udp_bidir =
            self.config.protocol == Protocol::Udp && self.config.direction == Direction::Bidir;
        let mut last_recv_bytes: Vec<u64> = vec![0; stats.streams.len()];
        let mut last_recv_instant = tokio::time::Instant::now();
        // Download-mode display metronome (issue #93): the server's Interval
        // messages ride the same saturated server->client path as the UDP
        // data, so using their arrival to pace progress emission stalls the
        // display exactly when the link gets interesting. Every value we
        // show in `-u -R` is already receiver-side truth (#81/#143), so a
        // local 1 Hz clock drives emission instead and the server's
        // Intervals are ignored — they carry nothing the receiver doesn't
        // measure better itself.
        let mut local_interval = tokio::time::interval_at(
            tokio::time::Instant::now() + Duration::from_secs(1),
            Duration::from_secs(1),
        );
        local_interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let progress_start = tokio::time::Instant::now();
        let mut paused_total = Duration::ZERO;

        // Split the transport so a dedicated reader task can own the recv
        // codec independently of the control loop's select!. This prevents
        // the LAN-229 desync hazard where cancelling a partial read_message
        // (inside select!) loses buffered bytes from the AsyncBufRead reader.
        let (ctrl_reader_half, mut ctrl_writer) = transport.split();
        let (mut cmd_rx, control_handle) = spawn_client_control_reader(reader, ctrl_reader_half);
        run_cleanup.control_reader = Some(control_handle.abort_handle());
        let mut cancel_request_open = true;
        let mut pause_request_open = true;

        loop {
            // Select on the dedicated reader task's channel (not the raw
            // reader) so cancel/pause arms can fire without dropping a
            // partial read_message (LAN-229 desync hazard).
            tokio::select! {
                cmd = cmd_rx.recv() => {
                    match cmd {
                        Some(ClientControlEvent::Eof) => break,
                        Some(ClientControlEvent::Error(e)) => {
                            test_result = Err(e);
                            break;
                        }
                        Some(ClientControlEvent::Message(msg)) => {
                            match *msg {
                                ControlMessage::Interval {
                                    elapsed_ms,
                                    mut streams,
                                    aggregate,
                                    ..
                                } => {
                                    // `-u -R` progress is emitted by the local_interval
                                    // arm below (issue #93); the server's Intervals are
                                    // display-redundant there and stall under saturation.
                                    if !udp_download && let Some(ref tx) = progress_tx {
                                        // Only overlay local TCP_INFO for sender-side contexts (Upload/Bidir).
                                        // In Download mode, server is the sender and has the correct metrics.
                                        let is_sender =
                                            matches!(self.config.direction, Direction::Upload | Direction::Bidir);
                                        let (rtt_us, cwnd, total_retransmits) = if is_sender {
                                            if let Some((rtt, retrans, cw)) = stats.poll_local_tcp_info() {
                                                (Some(rtt), Some(cw), Some(retrans))
                                            } else {
                                                (aggregate.rtt_us, aggregate.cwnd, None)
                                            }
                                        } else {
                                            (aggregate.rtt_us, aggregate.cwnd, None)
                                        };
                                        let total_bytes = aggregate.bytes;
                                        let throughput_mbps = aggregate.throughput_mbps;
                                        // Bidir UDP: the download half of the server's split
                                        // (`bytes_received` from our view) is its send-side
                                        // counter — same inflation as above. Substitute our
                                        // own receive deltas; the upload half is already
                                        // receiver-truth (the server counts what arrived).
                                        // The combined totals are recomputed from the two
                                        // corrected halves when the server reported a split.
                                        let (bytes_received, throughput_recv_mbps, total_bytes, throughput_mbps) =
                                            if udp_bidir {
                                                let now = tokio::time::Instant::now();
                                                let dt = now.duration_since(last_recv_instant).as_secs_f64();
                                                last_recv_instant = now;
                                                let (interval_recv, deltas) =
                                                    udp_recv_interval_deltas(&stats, &mut last_recv_bytes);
                                                overlay_udp_bidir_intervals(&mut streams, &deltas, dt);
                                                let recv_mbps = if dt > 0.0 {
                                                    (interval_recv as f64 * 8.0) / dt / 1_000_000.0
                                                } else {
                                                    0.0
                                                };
                                                let (total, total_mbps) =
                                                    match (aggregate.bytes_sent, aggregate.throughput_send_mbps) {
                                                        (Some(sent), Some(send_mbps)) => {
                                                            (sent + interval_recv, send_mbps + recv_mbps)
                                                        }
                                                        _ => (total_bytes, throughput_mbps),
                                                    };
                                                (Some(interval_recv), Some(recv_mbps), total, total_mbps)
                                            } else {
                                                (
                                                    aggregate.bytes_received,
                                                    aggregate.throughput_recv_mbps,
                                                    total_bytes,
                                                    throughput_mbps,
                                                )
                                            };
                                        // Apply the producer-side monotonic-denominator
                                        // filter so a delayed TCP `Interval` cannot clobber
                                        // a fresher reading we already saw via UDP feedback.
                                        // Both paths feed the same filter; older-or-same
                                        // counts are silently rejected (None -> consumers
                                        // preserve their previous loss state).
                                        let filtered_udp_progress = aggregate
                                            .udp_progress
                                            .and_then(|p| udp_progress_filter.apply(p));
                                        send_progress_until_cancelled(
                                            tx,
                                            TestProgress {
                                                elapsed_ms,
                                                total_bytes,
                                                throughput_mbps,
                                                rtt_us,
                                                cwnd,
                                                total_retransmits,
                                                streams,
                                                bytes_sent: aggregate.bytes_sent,
                                                bytes_received,
                                                throughput_send_mbps: aggregate.throughput_send_mbps,
                                                throughput_recv_mbps,
                                                udp_progress: filtered_udp_progress,
                                                udp_feedback_only: false,
                                                udp_send: if udp_bidir {
                                                    filtered_udp_progress.map(|progress| crate::protocol::UdpDirectionProgress {
                                                        progress,
                                                        jitter_ms: aggregate.jitter_ms,
                                                    })
                                                } else { None },
                                                udp_recv: if udp_bidir { udp_local_direction_progress(&stats) } else { None },
                                            },
                                            &cancel_request_rx,
                                        ).await;
                                    }
                                }
                                ControlMessage::Result(mut result) => {
                                    // Server (receiver) can't report sender-side TCP_INFO metrics
                                    // (retransmits, RTT, cwnd are all 0 on receiver side).
                                    // Overlay client-side snapshots when we're the sender.
                                    let is_sender =
                                        matches!(self.config.direction, Direction::Upload | Direction::Bidir);
                                    if is_sender {
                                        for (i, stream_result) in result.streams.iter_mut().enumerate() {
                                            if let Some(info) =
                                                stats.streams.get(i).and_then(|s| s.final_tcp_info())
                                            {
                                                stream_result.retransmits = Some(info.retransmits);
                                            }
                                        }
                                        if let Some(info) = stats.final_local_tcp_info() {
                                            result.tcp_info = Some(info);
                                        }
                                    }
                                    test_result = Ok(result);
                                    break;
                                }
                                ControlMessage::Error { message } => {
                                    test_result = Err(anyhow::anyhow!("Server error: {}", message));
                                    break;
                                }
                                ControlMessage::Cancelled { .. } => {
                                    // Server acknowledged cancel — it will send Result next.
                                    // Tighten deadline to wait briefly for the final result.
                                    start_control_cancel_wait(
                                        tokio::time::Instant::now(),
                                        &mut deadline,
                                        &mut pause_started_at,
                                    );
                                    continue;
                                }
                                _ => {
                                    debug!("Unexpected message: {:?}", msg);
                                }
                            }
                        }
                        None => break, // Reader task exited
                    }
                }
                res = cancel_request_rx.changed(), if cancel_request_open => {
                    if res.is_err() {
                        // Sender dropped — disable this arm to avoid busy-loop
                        cancel_request_open = false;
                    } else if *cancel_request_rx.borrow() {
                        // Send cancel message to server
                        let cancel_msg = ControlMessage::Cancel {
                            id: test_id.clone(),
                            reason: "User requested cancellation".to_string(),
                        };
                        let serialized = match cancel_msg.serialize() {
                            Ok(s) => s,
                            Err(e) => {
                                test_result = Err(anyhow::anyhow!(
                                    "Failed to serialize cancel message: {}",
                                    e
                                ));
                                break;
                            }
                        };
                        send_control_cancel(
                            &mut ctrl_writer,
                            &mut writer,
                            &serialized,
                            &cancel_tx,
                            &mut deadline,
                            &mut pause_started_at,
                        )
                        .await;
                        // Continue loop to receive Cancelled response
                    }
                }
                res = pause_request_rx.changed(), if pause_request_open => {
                    if res.is_err() {
                        // Sender dropped — disable this arm to avoid busy-loop
                        pause_request_open = false;
                    } else {
                        let paused = *pause_request_rx.borrow();
                        if paused {
                            if pause_started_at.is_none() {
                                pause_started_at = Some(tokio::time::Instant::now());
                            }
                        } else if let Some(started) = pause_started_at.take() {
                            let paused_for = started.elapsed();
                            deadline += paused_for;
                            if let Some(local_end) = &mut local_end_deadline {
                                *local_end += paused_for;
                            }
                            paused_total += paused_for;
                        }
                        // Always pause local data loops
                        let _ = pause_tx.send(paused);
                        // Send protocol message only if server supports it
                        if supports_pause {
                            let msg = if paused {
                                ControlMessage::Pause { id: test_id.clone() }
                            } else {
                                ControlMessage::Resume { id: test_id.clone() }
                            };
                            let serialized = match msg.serialize() {
                                Ok(s) => s,
                                Err(e) => {
                                    test_result = Err(anyhow::anyhow!(
                                        "Failed to serialize pause/resume message: {}",
                                        e
                                    ));
                                    break;
                                }
                            };
                            if ctrl_writer
                                .write_message(&mut writer, &serialized)
                                .await
                                .is_err()
                            {
                                warn!("Failed to send pause/resume to server");
                            }
                        }
                    }
                }
                _ = async {
                    if let Some(local_end) = local_end_deadline {
                        tokio::time::sleep_until(local_end).await;
                    }
                }, if !local_stop_sent && local_end_deadline.is_some() && pause_started_at.is_none() => {
                    // Stop local data loops at local test end instead of waiting for Result.
                    // This narrows the race where server-side teardown can trigger RSTs while
                    // client send loops are still writing.
                    local_stop_sent = true;
                    let _ = cancel_tx.send(true);
                    debug!("Local test duration reached; stopping data streams while awaiting final control message");
                }
                _ = sending_done_rx.recv(), if finish_on_budget && !finish_sent => {
                    // Every client send loop has delivered its share of the
                    // `-n` budget (and, in bidir, its receive half is done
                    // too). Tell the server so it stops the clock and sends
                    // the final Result instead of running to its own
                    // duration cap.
                    finish_sent = true;
                    let finish = ControlMessage::Finish { id: test_id.clone() };
                    match finish.serialize() {
                        Ok(serialized) => {
                            debug!("Byte budget delivered; sent Finish to server");
                            let _ = ctrl_writer.write_message(&mut writer, &serialized).await;
                        }
                        Err(e) => warn!("Failed to serialize finish message: {}", e),
                    }
                }
                _ = local_interval.tick(), if (udp_download || udp_bidir) && !local_stop_sent && pause_started_at.is_none() => {
                    // (`local_stop_sent` gate: once the timed test has ended
                    // locally, don't print zero-rate rows while the final
                    // Result crosses a possibly-lossy control channel.)
                    // Local display metronome for `-u -R` (issue #93): emit a
                    // full progress update from our own receive counters,
                    // independent of the (saturation-prone) control channel.
                    if let Some(ref tx) = progress_tx {
                        if udp_bidir {
                            // A directional-only snapshot does not advance byte
                            // baselines or replace stale/unknown upload readings.
                            let _ = tx.try_send(TestProgress {
                                elapsed_ms: progress_start.elapsed().saturating_sub(paused_total).as_millis() as u64,
                                total_bytes: 0,
                                throughput_mbps: 0.0,
                                streams: Vec::new(),
                                rtt_us: None, cwnd: None, total_retransmits: None,
                                bytes_sent: None, bytes_received: None,
                                throughput_send_mbps: None, throughput_recv_mbps: None,
                                udp_progress: None,
                                udp_feedback_only: true,
                                udp_send: None,
                                udp_recv: udp_local_direction_progress(&stats),
                            });
                            continue;
                        }
                        let now = tokio::time::Instant::now();
                        let dt = now.duration_since(last_recv_instant).as_secs_f64();
                        last_recv_instant = now;
                        let (interval_total, deltas) =
                            udp_recv_interval_deltas(&stats, &mut last_recv_bytes);
                        let throughput_mbps = if dt > 0.0 {
                            (interval_total as f64 * 8.0) / dt / 1_000_000.0
                        } else {
                            0.0
                        };
                        let elapsed_ms = progress_start
                            .elapsed()
                            .saturating_sub(paused_total)
                            .as_millis() as u64;
                        send_progress_until_cancelled(
                            tx,
                            TestProgress {
                                elapsed_ms,
                                total_bytes: interval_total,
                                throughput_mbps,
                                streams: local_udp_recv_intervals(&deltas, &stats),
                                rtt_us: None,
                                cwnd: None,
                                total_retransmits: None,
                                bytes_sent: None,
                                bytes_received: None,
                                throughput_send_mbps: None,
                                throughput_recv_mbps: None,
                                udp_progress: udp_progress_filter
                                    .apply(udp_local_progress(&stats)),
                                udp_feedback_only: false,
                                udp_send: None,
                                udp_recv: None,
                            },
                            &cancel_request_rx,
                        ).await;
                    }
                }
                _ = tokio::time::sleep_until(deadline), if pause_started_at.is_none() => {
                    // Overall response timeout — the old loop wrapped
                    // read_message in timeout_at(deadline, ...).  Now that
                    // the reader task owns the read, we enforce the deadline
                    // here so the loop cannot hang waiting for the channel.
                    // Gated off while paused (LAN-230) so pause time isn't
                    // charged against the server-response budget.
                    test_result = Err(anyhow::anyhow!(
                        "Timeout waiting for server response"
                    ));
                    break;
                }
            }
        }
        control_handle.abort();

        // Signal stream tasks to stop and wait for them to finish cleanly
        let _ = cancel_tx.send(true);
        let mut stream_handles = stream_handles;
        let join_timeout = stream_join_timeout(self.config.streams);
        match tokio::time::timeout(
            join_timeout,
            futures::future::join_all(stream_handles.iter_mut()),
        )
        .await
        {
            Ok(results) => {
                for result in results {
                    if let Err(e) = result
                        && e.is_panic()
                    {
                        error!("Data stream task panicked: {:?}", e);
                    }
                }
            }
            Err(_) => {
                warn!(
                    "Timed out waiting {:?} for {} data streams to stop; aborting remaining tasks",
                    join_timeout, self.config.streams
                );
                for handle in &stream_handles {
                    handle.abort();
                }
            }
        }

        // Issue #81: the server's Result carries sender-side byte counts in
        // download mode; overlay receiver-side truth. After the join above so
        // the receive tasks have recorded their final UdpStats (loss/jitter).
        if udp_download && let Ok(ref mut result) = test_result {
            overlay_udp_download_result(result, &stats);
        }
        // Bidir UDP: same receiver-truth substitution, scoped to the
        // download half of the split (upload is already receiver-truth).
        if udp_bidir && let Ok(ref mut result) = test_result {
            overlay_udp_bidir_result(result, &stats);
        }
        if let Ok(ref mut result) = test_result {
            // The server's message is untrusted text bound for the terminal.
            if let Some(errors) = result.server_udp_send_errors.as_mut() {
                errors.last_error =
                    crate::protocol::UdpSendErrors::sanitize_message(&errors.last_error);
            }
            result.client_udp_send_errors = stats.udp_send_errors();
            // An empty stream means part of the requested parallelism never
            // ran, so the totals are not the test that was asked for. `-n`
            // is exempt: a budget smaller than one chunk per stream leaves
            // streams empty by design.
            if self.config.protocol == Protocol::Tcp && self.config.byte_budget.is_none() {
                result.zero_byte_streams =
                    Some(result.count_zero_byte_streams()).filter(|&n| n > 0);
                if let Some(msg) = result.describe_zero_byte_streams() {
                    warn!("{}", msg);
                }
            }
        }

        test_result
    }

    #[allow(clippy::too_many_arguments)]
    async fn spawn_tcp_streams(
        &self,
        data_ports: &[u16],
        server_addr: SocketAddr,
        stats: Arc<TestStats>,
        cancel: watch::Receiver<bool>,
        test_id: &str,
        pause: watch::Receiver<bool>,
        sending_done: Option<tokio::sync::mpsc::Sender<()>>,
    ) -> anyhow::Result<Vec<tokio::task::JoinHandle<()>>> {
        // Single-port mode: connect all streams to control port with DataHello
        let single_port_mode = data_ports.is_empty();
        let control_port = self.config.port;
        let test_id = test_id.to_string();

        if !single_port_mode && data_ports.len() != self.config.streams as usize {
            return Err(anyhow::anyhow!(
                "Server returned {} data ports but {} streams were requested",
                data_ports.len(),
                self.config.streams
            ));
        }

        let per_stream_bitrate = self.config.bitrate.map(|b| {
            if b == 0 {
                0
            } else {
                (b / self.config.streams as u64).max(1)
            }
        });

        let base_bind_addr = sequential_bind_base(
            self.config.bind_addr,
            self.config.sequential_ports,
            self.config.streams as usize,
        )?;

        let mut handles = Vec::new();
        let handshake_limiter = if single_port_mode {
            Some(Arc::new(Semaphore::new(single_port_handshake_parallelism(
                self.config.streams,
            ))))
        } else {
            None
        };
        // One budget for the whole test (`-n`): streams claim from it as
        // they write, so the total is exactly N however the bytes divide.
        let budget = self.config.byte_budget.map(crate::budget::ByteBudget::new);

        #[allow(clippy::needless_range_loop)] // Intentional: single-port mode has empty data_ports
        for i in 0..self.config.streams as usize {
            let port = if single_port_mode {
                control_port
            } else {
                data_ports[i]
            };
            let addr = net::with_port(server_addr, port);
            let stream_stats = stats.streams[i].clone();
            let cancel = cancel.clone();
            let pause = pause.clone();
            let direction = self.config.direction;
            let duration = self.config.duration;
            let bind_addr = stream_bind_addr(base_bind_addr, self.config.sequential_ports, i);
            let mptcp = self.config.mptcp;
            let dscp = self.config.dscp;
            let test_id = test_id.clone();
            let stream_index = i as u16;
            let handshake_limiter = handshake_limiter.clone();
            let budget = budget.clone();
            // Dropped when this task ends; the run loop learns every send
            // loop is finished once the last clone goes.
            let sending_done = sending_done.clone();

            let config = TcpConfig {
                nodelay: self.config.tcp_nodelay,
                window_size: self.config.window_size,
                congestion: self.config.tcp_congestion.clone(),
                random_payload: self.config.random_payload,
                zerocopy: self.config.zerocopy.enabled(),
                ..Default::default()
            };

            handles.push(tokio::spawn(async move {
                // Held for the whole task, including the early-return paths:
                // the run loop watches for the last clone to drop as its
                // "all send loops finished" signal (`-n`).
                let _sending_done = sending_done;
                // In single-port mode, limit concurrent connect+DataHello handshakes
                // to avoid control-port burst loss under high stream counts.
                let handshake_permit = if let Some(limiter) = handshake_limiter {
                    match limiter.acquire_owned().await {
                        Ok(permit) => Some(permit),
                        Err(_) => {
                            error!("Handshake limiter closed unexpectedly");
                            return;
                        }
                    }
                } else {
                    None
                };

                let local_bind = bind_addr.map(|local| net::match_bind_family(local, addr));
                match net::connect_tcp_with_bind(addr, local_bind, mptcp).await {
                    Ok(mut stream) => {
                        debug!("Connected to data port {}", port);

                        // Set DSCP/TOS marking if requested
                        if let Some(tos) = dscp
                            && let Err(e) = net::set_tos_on_tcp(&stream, tos)
                        {
                            warn!("Failed to set IP_TOS: {}", e);
                        }

                        // Single-port mode: send DataHello to identify stream
                        if single_port_mode {
                            let hello = ControlMessage::DataHello {
                                test_id,
                                stream_index,
                            };
                            let serialized = match hello.serialize() {
                                Ok(s) => s,
                                Err(e) => {
                                    error!("Failed to serialize DataHello: {}", e);
                                    return;
                                }
                            };
                            if let Err(e) = stream
                                .write_all(format!("{}\n", serialized).as_bytes())
                                .await
                            {
                                error!("Failed to send DataHello: {}", e);
                                return;
                            }
                        }
                        // Handshake is complete; release permit before data transfer.
                        drop(handshake_permit);

                        // Store fd for local TCP_INFO polling (sender-side only)
                        #[cfg(unix)]
                        if matches!(direction, Direction::Upload | Direction::Bidir) {
                            use std::os::unix::io::AsRawFd;
                            stream_stats.set_tcp_info_fd(stream.as_raw_fd());
                        }

                        match direction {
                            Direction::Upload => {
                                // Client sends data
                                match tcp::send_data(
                                    stream,
                                    stream_stats.clone(),
                                    duration,
                                    config,
                                    cancel,
                                    per_stream_bitrate,
                                    pause,
                                    budget,
                                )
                                .await
                                {
                                    Ok(Some(info)) => stream_stats.set_final_tcp_info(info),
                                    Ok(None) => {}
                                    Err(e) => error!("Send error: {}", e),
                                }
                            }
                            Direction::Download => {
                                // Client receives data
                                if let Err(e) = tcp::receive_data(
                                    stream,
                                    stream_stats.clone(),
                                    duration,
                                    cancel,
                                    config,
                                )
                                .await
                                {
                                    error!("Receive error: {}", e);
                                }
                            }
                            Direction::Bidir => {
                                // Configure socket BEFORE splitting (nodelay, window, buffers)
                                if let Err(e) = tcp::configure_stream(&stream, &config) {
                                    error!("Failed to configure TCP socket: {}", e);
                                    stream_stats.clear_tcp_info_fd();
                                    return;
                                }

                                // Split socket for concurrent send/receive
                                let (read_half, write_half) = stream.into_split();

                                let send_stats = stream_stats.clone();
                                let recv_stats = stream_stats.clone();
                                let send_cancel = cancel.clone();
                                let recv_cancel = cancel;
                                let send_pause = pause;

                                let send_config = TcpConfig {
                                    buffer_size: config.buffer_size,
                                    nodelay: config.nodelay,
                                    window_size: config.window_size,
                                    congestion: config.congestion.clone(),
                                    random_payload: config.random_payload,
                                    zerocopy: config.zerocopy,
                                };
                                let recv_config = config;

                                let (send_result, recv_result) = tokio::join!(
                                    tcp::send_data_half(
                                        write_half,
                                        send_stats,
                                        duration,
                                        send_config,
                                        send_cancel,
                                        per_stream_bitrate,
                                        send_pause,
                                        budget,
                                    ),
                                    tcp::receive_data_half(
                                        read_half,
                                        recv_stats,
                                        duration,
                                        recv_cancel,
                                        recv_config,
                                    )
                                );

                                if let Err(e) = &send_result {
                                    error!("Bidir send error: {}", e);
                                }
                                if let Err(e) = &recv_result {
                                    error!("Bidir receive error: {}", e);
                                }

                                // Reunited socket (if any) is dropped right away.
                                tcp::finish_bidir_halves(
                                    &stream_stats,
                                    send_result.ok(),
                                    recv_result.ok(),
                                );
                            }
                        }
                        stream_stats.clear_tcp_info_fd();
                    }
                    Err(e) => {
                        error!("Failed to connect to data port {}: {}", port, e);
                    }
                }
            }));
        }

        // Give streams time to connect
        tokio::time::sleep(Duration::from_millis(100)).await;
        Ok(handles)
    }

    /// The `--probe-mtu` data exchange (issue #64): walk payload sizes
    /// against the server's probe responder on the (single) UDP data
    /// socket, then cancel the test on the control channel and wait for
    /// the server's Result so the connection closes out the normal way.
    /// The probe report rides home on the result's `mtu_probe` field.
    #[allow(clippy::too_many_arguments)]
    async fn run_mtu_probe_exchange(
        &self,
        reader: &mut BufReader<tokio::net::tcp::OwnedReadHalf>,
        writer: &mut tokio::net::tcp::OwnedWriteHalf,
        transport: &mut crate::control_crypto::ProtectedControl,
        test_id: &str,
        server_ip: SocketAddr,
        data_ports: &[u16],
        single_port_token: Option<[u8; udp::UDP_HELLO_TOKEN_LEN]>,
    ) -> anyhow::Result<TestResult> {
        // Single-port mode probes the main port after a hello/ack
        // handshake; legacy mode uses the allocated ephemeral port.
        let port = match single_port_token {
            Some(_) => self.config.port,
            None => data_ports
                .first()
                .copied()
                .ok_or_else(|| anyhow::anyhow!("Server allocated no UDP port for the MTU probe"))?,
        };
        let server_addr = net::with_port(server_ip, port);

        let socket = net::create_udp_socket_for_remote(server_addr).await?;
        socket.connect(server_addr).await?;
        let ipv6 = socket.local_addr().map(|a| a.is_ipv6()).unwrap_or(false);
        // Without DF the kernel fragments oversized probes and every
        // size "passes" — the forward results would be meaningless.
        // Reverse stays valid (the server sets DF on its echoes), so
        // degrade with a warning rather than refuse.
        if let Err(e) = net::set_dont_fragment(&socket, ipv6) {
            warn!(
                "Could not set don't-fragment on probe socket: {} \
                 (client-to-server results may overstate the path)",
                e
            );
        }

        // Hello/ack first so the server's connected socket and probe
        // responder exist before the first probe flies (issue #63).
        if let Some(token) = single_port_token {
            udp::single_port_udp_handshake(&socket, &token, 0).await?;
        }

        let report = crate::probe::run_probe(&socket, ipv6).await?;

        // The probe converged well before the test duration; cancel so
        // the server sends its Result now instead of at the deadline.
        let cancel_msg = ControlMessage::Cancel {
            id: test_id.to_string(),
            reason: "MTU probe complete".to_string(),
        };
        let cancel_json = cancel_msg.serialize()?;
        transport.write_message(writer, &cancel_json).await?;

        // Drain control messages (Intervals that accumulated during the
        // probe, the Cancelled ack) until the Result lands. If the test
        // deadline beat our cancel, the Result may already be queued.
        let mut line = String::new();
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        let mut result = loop {
            line.clear();
            tokio::time::timeout_at(deadline, transport.read_message(reader, &mut line))
                .await
                .map_err(|_| anyhow::anyhow!("Timeout waiting for probe result"))??;
            if line.trim().is_empty() {
                return Err(anyhow::anyhow!("Connection closed before probe result"));
            }
            match ControlMessage::deserialize(line.trim())? {
                ControlMessage::Result(result) => break result,
                ControlMessage::Error { message } => {
                    return Err(anyhow::anyhow!("Server error: {}", message));
                }
                _ => continue,
            }
        };

        result.mtu_probe = Some(Box::new(report));
        Ok(result)
    }

    #[allow(clippy::too_many_arguments)]
    async fn spawn_udp_streams(
        &self,
        data_ports: &[u16],
        server_addr: SocketAddr,
        stats: Arc<TestStats>,
        cancel: watch::Receiver<bool>,
        pause: watch::Receiver<bool>,
        feedback_aggregator: Option<UdpFeedbackAggregator>,
        single_port_token: Option<[u8; udp::UDP_HELLO_TOKEN_LEN]>,
        sending_done: Option<tokio::sync::mpsc::Sender<()>>,
    ) -> anyhow::Result<Vec<tokio::task::JoinHandle<()>>> {
        let single_port = single_port_token.is_some();
        // One budget shared by every stream of this test — see spawn_tcp_streams.
        let budget = self.config.byte_budget.map(crate::budget::ByteBudget::new);
        let stream_count = self.config.streams as usize;
        let base_bind_addr = sequential_bind_base(
            self.config.bind_addr,
            self.config.sequential_ports,
            stream_count,
        )?;

        let bitrate = self.config.bitrate.unwrap_or(1_000_000_000); // 1 Gbps default
        let packet_size = self
            .config
            .udp_payload_size
            .map_or(udp::UDP_PAYLOAD_SIZE, usize::from);

        // Calculate per-stream bitrate, clamping to at least 1 bps to prevent
        // integer division underflow (e.g., 100 bps / 8 streams = 12 bps, not 0)
        // Only bitrate=0 means unlimited (explicit -b 0)
        let stream_bitrate = if bitrate == 0 {
            0 // Unlimited mode (explicit -b 0)
        } else {
            (bitrate / self.config.streams as u64).max(1)
        };

        if !single_port && data_ports.len() != stream_count {
            return Err(anyhow::anyhow!(
                "Server returned {} data ports but {} streams were requested",
                data_ports.len(),
                self.config.streams
            ));
        }

        // Single-port mode (issue #63): set up every socket and complete
        // every hello/ack handshake BEFORE any data task starts. The ack
        // proves the server's connected same-port socket exists, which is
        // what keeps line-rate data off the shared QUIC socket; a missing
        // ack fails the whole test loudly instead of degrading quietly.
        if let Some(token) = single_port_token {
            let server_port = net::with_port(server_addr, self.config.port);
            let mut sockets = Vec::with_capacity(stream_count);
            for i in 0..stream_count {
                let bind_addr = stream_bind_addr(base_bind_addr, self.config.sequential_ports, i);
                let socket = self
                    .create_udp_stream_socket(bind_addr, server_port)
                    .await?;
                sockets.push(socket);
            }
            futures::future::try_join_all(
                sockets
                    .iter()
                    .enumerate()
                    .map(|(i, socket)| udp::single_port_udp_handshake(socket, &token, i as u16)),
            )
            .await?;

            let mut handles = Vec::with_capacity(stream_count);
            let direction = self.config.direction;
            let duration = self.config.duration;
            let random_payload = self.config.random_payload;
            for (i, socket) in sockets.into_iter().enumerate() {
                let sending_done = sending_done.clone();
                let stream_stats = stats.streams[i].clone();
                let test_stats = stats.clone();
                let cancel = cancel.clone();
                let pause = pause.clone();
                let feedback_aggregator = feedback_aggregator.clone();
                let budget = budget.clone();
                handles.push(tokio::spawn(async move {
                    run_udp_stream_io(
                        socket,
                        direction,
                        duration,
                        stream_bitrate,
                        packet_size,
                        random_payload,
                        stream_stats,
                        test_stats,
                        cancel,
                        pause,
                        feedback_aggregator,
                        i,
                        true,
                        budget,
                        sending_done,
                    )
                    .await;
                }));
            }
            return Ok(handles);
        }

        let mut handles = Vec::new();

        for (i, &port) in data_ports.iter().enumerate() {
            let server_port = net::with_port(server_addr, port);
            let stream_stats = stats.streams[i].clone();
            let test_stats = stats.clone();
            let cancel = cancel.clone();
            let pause = pause.clone();
            let direction = self.config.direction;
            let duration = self.config.duration;
            let random_payload = self.config.random_payload;
            let bind_addr = stream_bind_addr(base_bind_addr, self.config.sequential_ports, i);
            let dscp = self.config.dscp;
            let address_family = self.config.address_family;
            let window_size = self.config.window_size;
            let feedback_aggregator = feedback_aggregator.clone();
            let stream_index = i;
            let budget = budget.clone();
            let sending_done = sending_done.clone();

            handles.push(tokio::spawn(async move {
                // Create UDP socket matching the server's address family for cross-platform compatibility.
                // macOS dual-stack sockets behave differently than Linux, so we match the server's family.
                let socket = if let Some(local) = bind_addr {
                    let local = net::match_bind_family(local, server_port);
                    match net::create_udp_socket_bound(local, address_family).await {
                        Ok(s) => Arc::new(s),
                        Err(e) => {
                            error!("Failed to bind UDP socket to {}: {}", local, e);
                            return;
                        }
                    }
                } else {
                    match net::create_udp_socket_for_remote(server_port).await {
                        Ok(s) => Arc::new(s),
                        Err(e) => {
                            error!("Failed to create UDP socket: {}", e);
                            return;
                        }
                    }
                };

                if let Err(e) = socket.connect(server_port).await {
                    error!("Failed to connect UDP socket: {}", e);
                    return;
                }

                debug!("UDP connected to {}", server_port);

                // Set DSCP/TOS marking if requested
                if let Some(tos) = dscp
                    && let Err(e) = net::set_tos_on_udp(&socket, tos)
                {
                    warn!("Failed to set IP_TOS on UDP socket: {}", e);
                }

                // Apply -w / --window to the UDP socket. Symmetric with the
                // server side; primarily affects SO_SNDBUF on the sender so
                // a fast client doesn't block on a small kernel send queue
                // when the network can absorb the traffic. Set both buffers
                // to keep the bidir path consistent.
                if let Some(size) = window_size
                    && let Err(e) = net::set_udp_buffer_size(&socket, size)
                {
                    warn!("Failed to set UDP buffer size to {}: {}", size, e);
                }

                run_udp_stream_io(
                    socket,
                    direction,
                    duration,
                    stream_bitrate,
                    packet_size,
                    random_payload,
                    stream_stats,
                    test_stats,
                    cancel,
                    pause,
                    feedback_aggregator,
                    stream_index,
                    false,
                    budget,
                    sending_done,
                )
                .await;
            }));
        }

        tokio::time::sleep(Duration::from_millis(100)).await;
        Ok(handles)
    }

    /// Create, connect, and configure one client-side UDP data socket
    /// (single-port mode, where socket setup happens before the spawned
    /// task so handshake failures can fail the test loudly).
    async fn create_udp_stream_socket(
        &self,
        bind_addr: Option<SocketAddr>,
        server_port: SocketAddr,
    ) -> anyhow::Result<Arc<tokio::net::UdpSocket>> {
        let socket = if let Some(local) = bind_addr {
            let local = net::match_bind_family(local, server_port);
            net::create_udp_socket_bound(local, self.config.address_family)
                .await
                .map_err(|e| anyhow::anyhow!("Failed to bind UDP socket to {}: {}", local, e))?
        } else {
            net::create_udp_socket_for_remote(server_port)
                .await
                .map_err(|e| anyhow::anyhow!("Failed to create UDP socket: {}", e))?
        };
        socket
            .connect(server_port)
            .await
            .map_err(|e| anyhow::anyhow!("Failed to connect UDP socket: {}", e))?;
        debug!("UDP connected to {}", server_port);

        if let Some(tos) = self.config.dscp
            && let Err(e) = net::set_tos_on_udp(&socket, tos)
        {
            warn!("Failed to set IP_TOS on UDP socket: {}", e);
        }
        // See spawn_udp_streams for why both buffers are set.
        if let Some(size) = self.config.window_size
            && let Err(e) = net::set_udp_buffer_size(&socket, size)
        {
            warn!("Failed to set UDP buffer size to {}: {}", size, e);
        }
        Ok(Arc::new(socket))
    }

    /// Run a test using QUIC transport
    async fn run_quic(
        &self,
        progress_tx: Option<mpsc::Sender<TestProgress>>,
        cancel_request_rx: watch::Receiver<bool>,
    ) -> anyhow::Result<TestResult> {
        // Reset pause state from any previous run
        *self.server_supports_pause.lock() = None;
        *self.pause_tx.lock() = None;
        *self.pause_request_tx.lock() = None;
        // Reset server version too — a reused Client connecting to a server
        // that doesn't advertise `server` in its Hello must not carry the
        // prior peer's string forward into the TUI display.
        *self.server_version.lock() = None;

        // Resolve inside the connect deadline so --connect-timeout bounds DNS too.
        let connect = async {
            // Resolve target address first, then create endpoint with matching address family
            let addr = net::resolve_host(
                &self.config.host,
                self.config.port,
                self.config.address_family,
            )
            .await?
            .into_iter()
            .next()
            .ok_or_else(|| anyhow::anyhow!("No address found for {}", self.config.host))?;

            // Create QUIC endpoint with address family matching the target
            let endpoint = quic::create_client_endpoint(addr, self.config.bind_addr)?;

            info!("Connecting via QUIC to {}...", addr);
            // The server refuses blocked QUIC peers before the handshake.
            let connection = quic::connect(&endpoint, addr).await.map_err(|error| {
                match error.downcast_ref() {
                    Some(quinn::ConnectionError::ConnectionClosed(close))
                        if close.error_code == quinn::TransportErrorCode::CONNECTION_REFUSED =>
                    {
                        anyhow::anyhow!(REJECTED_BEFORE_HANDSHAKE)
                    }
                    _ => error,
                }
            })?;
            anyhow::Ok((endpoint, connection))
        };
        let connect = unless_cancelled(&cancel_request_rx, connect);
        let (endpoint, connection) = match self.config.connect_timeout {
            Some(limit) => tokio::time::timeout(limit, connect).await.map_err(|_| {
                anyhow::anyhow!(
                    "Timed out connecting to {} after {:?} (--connect-timeout)",
                    net::host_port(&self.config.host, self.config.port),
                    limit
                )
            })??,
            None => connect.await?,
        };

        let result = self
            .run_quic_session(&endpoint, &connection, progress_tx, cancel_request_rx)
            .await;
        // Whatever phase noticed it (control handshake, data, or waiting
        // for the result), a silent server surfaces as quinn's bare
        // "timed out"; say what happened instead.
        match connection.close_reason() {
            Some(quinn::ConnectionError::TimedOut) if result.is_err() => Err(anyhow::anyhow!(
                "connection lost: the server stopped responding (nothing heard for {}s)",
                quic::QUIC_IDLE_TIMEOUT.as_secs()
            )),
            _ => result,
        }
    }

    /// Everything after the QUIC connection is up: control handshake, data
    /// streams, and the result.
    async fn run_quic_session(
        &self,
        endpoint: &quinn::Endpoint,
        connection: &quinn::Connection,
        progress_tx: Option<mpsc::Sender<TestProgress>>,
        mut cancel_request_rx: watch::Receiver<bool>,
    ) -> anyhow::Result<TestResult> {
        use tokio::io::BufReader;

        // Open control stream (bidirectional)
        let (mut ctrl_send, ctrl_recv) =
            unless_cancelled(&cancel_request_rx, connection.open_bi()).await?;
        let mut ctrl_reader = BufReader::new(ctrl_recv);
        let mut line = String::new();

        // Send client hello — include client_nonce for PSK sessions.
        let has_psk = self.config.psk.is_some();
        let client_nonce = if has_psk {
            Some(auth::generate_nonce())
        } else {
            None
        };
        let hello = match &client_nonce {
            Some(n) => ControlMessage::client_hello_with_nonce(n.clone()),
            None => ControlMessage::client_hello(),
        };
        let client_hello_json = hello.serialize()?;
        unless_cancelled(
            &cancel_request_rx,
            ctrl_send.write_all(format!("{}\n", client_hello_json).as_bytes()),
        )
        .await?;

        // Read server hello (bounded to prevent DoS)
        unless_cancelled(
            &cancel_request_rx,
            read_bounded_line(&mut ctrl_reader, &mut line),
        )
        .await?;
        if line.trim().is_empty() {
            return Err(anyhow::anyhow!(REJECTED_BEFORE_HANDSHAKE));
        }
        let raw_server_hello = line.trim().to_string();
        let msg: ControlMessage = ControlMessage::deserialize(line.trim())?;

        let server_capabilities;
        let mut server_nonce_var: Option<String> = None;
        let mut quic_session_psk: Option<[u8; 32]> = None;
        match msg {
            ControlMessage::Hello {
                version,
                capabilities,
                auth,
                server,
                ..
            } => {
                if !versions_compatible(&version, PROTOCOL_VERSION) {
                    return Err(anyhow::anyhow!(
                        "Incompatible protocol version: {} (client: {})",
                        version,
                        PROTOCOL_VERSION
                    ));
                }
                debug!("Server capabilities: {:?}", capabilities);
                server_capabilities = capabilities;
                *self.server_version.lock() = server;

                // Handle authentication if server requires it
                if let Some(challenge) = auth {
                    server_nonce_var = Some(challenge.nonce.clone());
                    debug!("Server requires {} authentication", challenge.method);

                    let psk = self.config.psk.as_ref().ok_or_else(psk_required_error)?;

                    // PSK sessions require protected_control_v1 — refuse if
                    // the server doesn't advertise it.
                    if !crate::protocol::capability_advertised(
                        &server_capabilities,
                        crate::control_crypto::PROTECTED_CONTROL_CAPABILITY,
                    ) {
                        return Err(anyhow::anyhow!(
                            "Server does not support protected_control_v1 — refusing PSK session"
                        ));
                    }

                    // QUIC PSK auth must be bound to this exact TLS session.
                    // Without this mandatory capability, an active relay can
                    // forward the application handshake across two QUIC legs.
                    if !crate::protocol::capability_advertised(
                        &server_capabilities,
                        crate::protocol::QUIC_CHANNEL_BINDING_CAPABILITY,
                    ) {
                        return Err(anyhow::anyhow!(
                            "Server does not support quic_channel_binding_v1 — refusing QUIC PSK session"
                        ));
                    }
                    let session_psk = quic::derive_psk_session_key(connection, psk)?;

                    let response = auth::compute_response_with_key(&challenge.nonce, &session_psk);
                    let auth_msg = ControlMessage::auth_response(response);
                    unless_cancelled(
                        &cancel_request_rx,
                        ctrl_send.write_all(format!("{}\n", auth_msg.serialize()?).as_bytes()),
                    )
                    .await?;

                    // Read auth result
                    unless_cancelled(
                        &cancel_request_rx,
                        read_bounded_line(&mut ctrl_reader, &mut line),
                    )
                    .await?;
                    if line.trim().is_empty() {
                        return Err(anyhow::anyhow!(
                            "connection closed by server during handshake"
                        ));
                    }
                    let auth_result: ControlMessage = ControlMessage::deserialize(line.trim())?;

                    match auth_result {
                        ControlMessage::AuthSuccess { server_proof } => {
                            info!("Authentication successful");
                            let cn = client_nonce.as_ref().ok_or_else(|| {
                                anyhow::anyhow!("PSK session but client_nonce was not generated")
                            })?;
                            match server_proof {
                                Some(proof) => {
                                    if !crate::control_crypto::verify_server_proof_with_key(
                                        client_hello_json.as_bytes(),
                                        raw_server_hello.as_bytes(),
                                        cn,
                                        &challenge.nonce,
                                        &session_psk,
                                        &proof,
                                    )? {
                                        return Err(anyhow::anyhow!(
                                            "Server proof verification failed — possible MITM"
                                        ));
                                    }
                                }
                                None => {
                                    return Err(anyhow::anyhow!(
                                        "PSK session requires server_proof in AuthSuccess"
                                    ));
                                }
                            }
                        }
                        ControlMessage::Error { message } => {
                            return Err(auth_rejected_error(&message));
                        }
                        _ => {
                            return Err(anyhow::anyhow!("Unexpected auth response"));
                        }
                    }
                    quic_session_psk = Some(session_psk);
                } else if has_psk {
                    return Err(psk_not_used_error());
                }
            }
            ControlMessage::Error { message } => {
                return Err(anyhow::anyhow!("Server error: {}", message));
            }
            _ => {
                return Err(anyhow::anyhow!("Unexpected response from server"));
            }
        }

        // Install AEAD-protected control channel if PSK auth was used.
        let mut transport = crate::control_crypto::ProtectedControl::plaintext();
        if has_psk {
            let session_psk = quic_session_psk
                .as_ref()
                .ok_or_else(|| anyhow::anyhow!("QUIC PSK session key was not derived"))?;
            let cn = client_nonce
                .as_ref()
                .ok_or_else(|| anyhow::anyhow!("PSK session but no client_nonce"))?;
            let sn = server_nonce_var
                .as_ref()
                .ok_or_else(|| anyhow::anyhow!("PSK session but no server nonce"))?;
            let (c2s, s2c) =
                crate::control_crypto::ControlCodec::derive_pair_with_key(cn, sn, session_psk)?;
            transport = crate::control_crypto::ProtectedControl::protected_client(c2s, s2c);
        }

        // Check server pause/resume capability
        let supports_pause = server_capabilities
            .as_ref()
            .map(|caps| caps.iter().any(|c| c == "pause_resume"))
            .unwrap_or(false);
        *self.server_supports_pause.lock() = Some(supports_pause);

        // Byte-budget tests need server enforcement; see run_test().
        if self.config.byte_budget.is_some()
            && !crate::protocol::capability_advertised(
                &server_capabilities,
                crate::protocol::BYTE_BUDGET_CAPABILITY,
            )
        {
            return Err(anyhow::anyhow!(
                "Server does not support byte-budget tests (byte_budget_v1 capability missing); \
                 upgrade the server to use -n/--bytes"
            ));
        }

        // Send test start
        let test_id = Uuid::new_v4().to_string();
        let test_start = ControlMessage::TestStart {
            id: test_id.clone(),
            protocol: Protocol::Quic,
            streams: self.config.streams,
            duration_secs: self.config.duration.as_secs() as u32,
            direction: self.config.direction,
            bitrate: self.config.bitrate,
            congestion: None,
            mptcp: false,
            dscp: None,         // QUIC manages its own TOS via the transport layer
            window_size: None,  // QUIC flow control is handled at the transport layer
            zerocopy: false,    // sendfile is incompatible with QUIC's userspace encryption
            mtu_probe: false,   // probe mode is UDP-only
            tcp_nodelay: false, // QUIC manages its own transport; Nagle is a TCP concept
            byte_budget: self.config.byte_budget,
            udp_payload_size: None,
        };
        // Last point a cancel can end the run outright; see run_test().
        unless_cancelled(
            &cancel_request_rx,
            transport.write_message(&mut ctrl_send, &test_start.serialize()?),
        )
        .await?;

        // Read test ack
        transport.read_message(&mut ctrl_reader, &mut line).await?;
        if line.trim().is_empty() {
            return Err(anyhow::anyhow!(
                "connection closed by server during handshake"
            ));
        }
        let msg: ControlMessage = ControlMessage::deserialize(line.trim())?;

        match msg {
            ControlMessage::TestAck { .. } => {
                debug!("Server acknowledged QUIC test");
            }
            ControlMessage::Error { message } => {
                return Err(anyhow::anyhow!("Server error: {}", message));
            }
            _ => {
                return Err(anyhow::anyhow!("Expected test_ack"));
            }
        }

        // Create stats and cancel channels
        let stats = Arc::new(TestStats::new(test_id.clone(), self.config.streams));
        let (cancel_tx, cancel_rx) = watch::channel(false);
        let mut run_cleanup = ClientRunCleanup {
            cancel_tx: cancel_tx.clone(),
            control_reader: None,
        };

        *self.cancel_tx.lock() = Some(cancel_tx.clone());

        // Create pause channels
        let (pause_tx, pause_rx) = watch::channel(false);
        let (pause_request_tx, mut pause_request_rx) = watch::channel(false);
        *self.pause_tx.lock() = Some(pause_tx.clone());
        *self.pause_request_tx.lock() = Some(pause_request_tx);

        let mut quic_handles: Vec<tokio::task::JoinHandle<()>> =
            Vec::with_capacity(self.config.streams as usize);

        // One budget shared by every stream of this test (`-n`), plus the
        // channel that reports when the client's send loops are done with
        // it — see run_test() for the full rationale.
        let budget = self.config.byte_budget.map(crate::budget::ByteBudget::new);
        let finish_on_budget =
            self.config.byte_budget.is_some() && self.config.direction != Direction::Download;
        let (quic_sending_done, mut sending_done_rx) = tokio::sync::mpsc::channel::<()>(1);
        let quic_sending_done = finish_on_budget.then_some(quic_sending_done);
        let mut finish_sent = false;

        let per_stream_bitrate = self.config.bitrate.map(|b| {
            if b == 0 {
                0
            } else {
                (b / self.config.streams as u64).max(1)
            }
        });

        // Spawn data streams based on direction
        for i in 0..self.config.streams {
            let stream_stats = stats.streams[i as usize].clone();
            let cancel = cancel_rx.clone();
            let pause = pause_rx.clone();
            let duration = self.config.duration;
            let direction = self.config.direction;
            let conn = connection.clone();
            let budget = budget.clone();
            let sending_done = quic_sending_done.clone();
            let bitrate = per_stream_bitrate;
            quic_handles.push(tokio::spawn(async move {
                // See spawn_tcp_streams: the "send loops finished" signal.
                let _sending_done = sending_done;
                match direction {
                    Direction::Upload => {
                        // Open unidirectional stream for sending
                        match conn.open_uni().await {
                            Ok(send) => {
                                if let Err(e) = quic::send_quic_data(
                                    send,
                                    stream_stats,
                                    duration,
                                    bitrate,
                                    cancel,
                                    pause,
                                    budget,
                                )
                                .await
                                {
                                    quic::log_stream_error(&conn, "QUIC send error", e);
                                }
                            }
                            Err(e) => {
                                quic::log_stream_error(&conn, "Failed to open send stream", e)
                            }
                        }
                    }
                    Direction::Download => {
                        // Accept unidirectional stream from server
                        match conn.accept_uni().await {
                            Ok(recv) => {
                                if let Err(e) =
                                    quic::receive_quic_data(recv, stream_stats, cancel).await
                                {
                                    quic::log_stream_error(&conn, "QUIC receive error", e);
                                }
                            }
                            Err(e) => {
                                quic::log_stream_error(&conn, "Failed to accept receive stream", e)
                            }
                        }
                    }
                    Direction::Bidir => {
                        // Open bidirectional stream for both directions
                        match conn.open_bi().await {
                            Ok((send, recv)) => {
                                let send_stats = stream_stats.clone();
                                let recv_stats = stream_stats;
                                let send_cancel = cancel.clone();
                                let recv_cancel = cancel;
                                let send_pause = pause;
                                let send_conn = conn.clone();
                                let recv_conn = conn.clone();

                                let send_handle = tokio::spawn(async move {
                                    if let Err(e) = quic::send_quic_data(
                                        send,
                                        send_stats,
                                        duration,
                                        bitrate,
                                        send_cancel,
                                        send_pause,
                                        budget,
                                    )
                                    .await
                                    {
                                        quic::log_stream_error(
                                            &send_conn,
                                            "QUIC bidir send error",
                                            e,
                                        );
                                    }
                                });

                                let recv_handle = tokio::spawn(async move {
                                    if let Err(e) =
                                        quic::receive_quic_data(recv, recv_stats, recv_cancel).await
                                    {
                                        quic::log_stream_error(
                                            &recv_conn,
                                            "QUIC bidir receive error",
                                            e,
                                        );
                                    }
                                });

                                let _ = tokio::join!(send_handle, recv_handle);
                            }
                            Err(e) => {
                                quic::log_stream_error(&conn, "Failed to open bidir stream", e)
                            }
                        }
                    }
                }
            }));
        }

        // Our own sender would keep the channel open forever.
        drop(quic_sending_done);

        // Split the transport so a dedicated reader task can own the recv
        // codec independently of the control loop's select!. This prevents
        // the LAN-229 desync hazard where cancelling a partial read_message
        // (inside select!) loses buffered bytes from the AsyncBufRead reader.
        let (ctrl_reader_half, mut ctrl_writer) = transport.split();
        let (mut cmd_rx, control_handle) =
            spawn_client_control_reader(ctrl_reader, ctrl_reader_half);
        run_cleanup.control_reader = Some(control_handle.abort_handle());
        let mut cancel_request_open = true;
        let mut pause_request_open = true;

        // Read interval updates and final result
        let test_result: anyhow::Result<TestResult> = 'control: {
            // For infinite duration, use 1 year timeout (effectively no timeout)
            let timeout_duration = if self.config.duration == Duration::ZERO {
                Duration::from_secs(365 * 24 * 3600) // 1 year
            } else {
                self.config.duration + Duration::from_secs(30)
            };
            let mut deadline = tokio::time::Instant::now() + timeout_duration;
            // Pause-aware response timeout (LAN-230): frozen while paused,
            // extended by the paused duration on resume.
            let mut pause_started_at: Option<tokio::time::Instant> = None;

            loop {
                // Select on the dedicated reader task's channel (not the raw
                // reader) so cancel/pause arms can fire without dropping a
                // partial read_message (LAN-229 desync hazard).
                tokio::select! {
                    cmd = cmd_rx.recv() => {
                        match cmd {
                            Some(ClientControlEvent::Eof) => {
                                let _ = cancel_tx.send(true);
                                break;
                            }
                            Some(ClientControlEvent::Error(e)) => {
                                let _ = cancel_tx.send(true);
                                break 'control Err(e);
                            }
                            Some(ClientControlEvent::Message(msg)) => {
                                match *msg {
                                    ControlMessage::Interval {
                                        elapsed_ms,
                                        streams,
                                        aggregate,
                                        ..
                                    } => {
                                        if let Some(ref tx) = progress_tx {
                                            send_progress_until_cancelled(
                                                tx,
                                                TestProgress {
                                                    elapsed_ms,
                                                    total_bytes: aggregate.bytes,
                                                    throughput_mbps: aggregate.throughput_mbps,
                                                    rtt_us: aggregate.rtt_us,
                                                    cwnd: aggregate.cwnd,
                                                    total_retransmits: None,
                                                    streams,
                                                    bytes_sent: aggregate.bytes_sent,
                                                    bytes_received: aggregate.bytes_received,
                                                    throughput_send_mbps: aggregate.throughput_send_mbps,
                                                    throughput_recv_mbps: aggregate.throughput_recv_mbps,
                                                    udp_progress: aggregate.udp_progress,
                                                    udp_feedback_only: false,
                                                    udp_send: None,
                                                    udp_recv: None,
                                                },
                                                &cancel_request_rx,
                                            ).await;
                                        }
                                    }
                                    ControlMessage::Result(result) => {
                                        let _ = cancel_tx.send(true);
                                        break 'control Ok(result);
                                    }
                                    ControlMessage::Error { message } => {
                                        let _ = cancel_tx.send(true);
                                        break 'control Err(anyhow::anyhow!("Server error: {}", message));
                                    }
                                    ControlMessage::Cancelled { .. } => {
                                        // Server acknowledged cancel — it will send Result next.
                                        // Tighten deadline to wait briefly for the final result.
                                        let _ = cancel_tx.send(true);
                                        start_control_cancel_wait(
                                            tokio::time::Instant::now(),
                                            &mut deadline,
                                            &mut pause_started_at,
                                        );
                                        continue;
                                    }
                                    _ => {
                                        debug!("Unexpected message: {:?}", msg);
                                    }
                                }
                            }
                            None => {
                                // Reader task exited
                                let _ = cancel_tx.send(true);
                                break;
                            }
                        }
                    }
                    res = cancel_request_rx.changed(), if cancel_request_open => {
                        if res.is_err() {
                            // Sender dropped — disable this arm to avoid busy-loop
                            cancel_request_open = false;
                        } else if *cancel_request_rx.borrow() {
                            let cancel_msg = ControlMessage::Cancel {
                                id: test_id.clone(),
                                reason: "User requested cancellation".to_string(),
                            };
                            let serialized = match cancel_msg.serialize() {
                                Ok(v) => v,
                                Err(e) => {
                                    let _ = cancel_tx.send(true);
                                    break 'control Err(e);
                                }
                            };
                            send_control_cancel(
                                &mut ctrl_writer,
                                &mut ctrl_send,
                                &serialized,
                                &cancel_tx,
                                &mut deadline,
                                &mut pause_started_at,
                            ).await;
                        }
                    }
                    res = pause_request_rx.changed(), if pause_request_open => {
                        if res.is_err() {
                            // Sender dropped — disable this arm to avoid busy-loop
                            pause_request_open = false;
                        } else {
                            let paused = *pause_request_rx.borrow();
                            if paused {
                                if pause_started_at.is_none() {
                                    pause_started_at = Some(tokio::time::Instant::now());
                                }
                            } else if let Some(started) = pause_started_at.take() {
                                deadline += started.elapsed();
                            }
                            let _ = pause_tx.send(paused);
                            if supports_pause {
                                let msg = if paused {
                                    ControlMessage::Pause { id: test_id.clone() }
                                } else {
                                    ControlMessage::Resume { id: test_id.clone() }
                                };
                                let serialized = match msg.serialize() {
                                    Ok(v) => v,
                                    Err(e) => {
                                        let _ = cancel_tx.send(true);
                                        break 'control Err(e);
                                    }
                                };
                                if ctrl_writer.write_message(&mut ctrl_send, &serialized).await.is_err() {
                                    warn!("Failed to send pause/resume to server");
                                }
                            }
                        }
                    }
                    _ = sending_done_rx.recv(), if finish_on_budget && !finish_sent => {
                        // All client send loops delivered their share of the
                        // `-n` budget; tell the server to wrap up (see run_test).
                        finish_sent = true;
                        let finish = ControlMessage::Finish { id: test_id.clone() };
                        match finish.serialize() {
                            Ok(serialized) => {
                                debug!("Byte budget delivered; sent Finish to server");
                                let _ = ctrl_writer.write_message(&mut ctrl_send, &serialized).await;
                            }
                            Err(e) => warn!("Failed to serialize finish message: {}", e),
                        }
                    }
                    _ = tokio::time::sleep_until(deadline), if pause_started_at.is_none() => {
                        // Overall response timeout — the old loop wrapped
                        // read_message in timeout_at(deadline, ...).  Now
                        // the reader task owns the read, so we enforce the
                        // deadline here to prevent hanging on the channel.
                        // Gated off while paused (LAN-230).
                        let _ = cancel_tx.send(true);
                        break 'control Err(anyhow::anyhow!(
                            "Timeout waiting for server response"
                        ));
                    }
                }
            }

            break 'control Err(anyhow::anyhow!("Connection closed without result"));
        };
        control_handle.abort();

        // Cancel any stream work that may still be in flight
        let _ = cancel_tx.send(true);

        // Wait for QUIC data streams to finish (mirrors TCP/UDP path)
        let join_timeout = stream_join_timeout(self.config.streams);
        match tokio::time::timeout(
            join_timeout,
            futures::future::join_all(quic_handles.iter_mut()), // iter_mut(), not into_iter() — we need handles for .abort() on timeout
        )
        .await
        {
            Ok(results) => {
                for result in results {
                    if let Err(e) = result
                        && e.is_panic()
                    {
                        error!("QUIC stream task panicked: {:?}", e);
                    }
                }
            }
            Err(_) => {
                warn!(
                    "Timed out waiting {:?} for {} QUIC streams to stop; aborting remaining tasks",
                    join_timeout,
                    quic_handles.len()
                );
                for handle in &quic_handles {
                    handle.abort();
                }
            }
        }

        if test_result.is_ok() {
            // Closing on receipt of the Result can lose its ACK: the ACK would
            // ride in our CONNECTION_CLOSE, which quinn holds back while an
            // upload has the congestion window full, and the server waits on
            // that ACK before it lets go of the test. Stay connected until the
            // server closes, so a normal ACK goes out, bounded in case its
            // close is the packet that gets held back.
            let _ = tokio::time::timeout(quic::QUIC_CLOSE_GRACE, connection.closed()).await;
        }
        endpoint.close(quic::QUIC_CLOSE_DONE, b"done");

        test_result
    }

    /// Cancel a running test.
    ///
    /// This sends a Cancel message to the server and signals local data stream
    /// handlers to stop. The server will respond with a Cancelled message.
    /// Returns an error if no active run can receive the request.
    pub fn cancel(&self) -> anyhow::Result<()> {
        // Signal the control loop to send a Cancel message to server
        if let Some(tx) = self.cancel_request_tx.lock().as_ref() {
            tx.send(true)
                .map_err(|_| anyhow::anyhow!("No test is currently running"))
        } else {
            Err(anyhow::anyhow!("No test is currently running"))
        }
    }

    /// Toggle pause on a running test.
    /// Returns Applied if pause was toggled, Unsupported if server lacks capability,
    /// or NotReady if capabilities aren't negotiated yet or no active channel exists.
    pub fn pause(&self) -> PauseResult {
        match *self.server_supports_pause.lock() {
            None => return PauseResult::NotReady,
            Some(false) => return PauseResult::Unsupported,
            Some(true) => {}
        }
        if let Some(tx) = self.pause_request_tx.lock().as_ref() {
            let current = *tx.borrow();
            if tx.send(!current).is_ok() {
                return PauseResult::Applied;
            }
        }
        PauseResult::NotReady
    }
}

/// Per-direction client-side UDP stream IO on an already-connected,
/// already-configured socket. Shared by the legacy per-port path and the
/// single-port path (issue #63); `single_port` only suppresses the
/// legacy 1-byte address-discovery hellos in download mode — the
/// token-bearing handshake has already told the server where we are.
#[allow(clippy::too_many_arguments)]
async fn run_udp_stream_io(
    socket: Arc<tokio::net::UdpSocket>,
    direction: Direction,
    duration: Duration,
    stream_bitrate: u64,
    packet_size: usize,
    random_payload: bool,
    stream_stats: Arc<crate::stats::StreamStats>,
    test_stats: Arc<TestStats>,
    cancel: watch::Receiver<bool>,
    pause: watch::Receiver<bool>,
    feedback_aggregator: Option<UdpFeedbackAggregator>,
    stream_index: usize,
    single_port: bool,
    budget: Option<Arc<crate::budget::ByteBudget>>,
    sending_done: Option<tokio::sync::mpsc::Sender<()>>,
) {
    // Scoped to the send loops below, never to a receive loop: the UDP
    // feedback receiver and the bidir receive half both run until the test
    // ends, so holding the guard across them would mean the budget is never
    // reported as delivered and the test would never finish.
    match direction {
        Direction::Upload => {
            if let Some(aggregator) = feedback_aggregator {
                // Server advertised udp_feedback_v1: spawn the
                // feedback recv task alongside the sender so
                // live UDP loss can be reported back without
                // riding the TCP control channel that competes
                // with the saturated upload.
                let send_socket = socket.clone();
                let recv_socket = socket;
                let send_cancel = cancel.clone();
                let recv_cancel = cancel;
                let send_handle = tokio::spawn(async move {
                    let _sending_done = sending_done;
                    if let Err(e) = udp::send_udp_paced(
                        send_socket,
                        None,
                        stream_bitrate,
                        packet_size,
                        duration,
                        stream_stats,
                        send_cancel,
                        pause,
                        random_payload,
                        budget,
                    )
                    .await
                    {
                        error!("UDP send error: {}", e);
                    }
                });
                let recv_handle = tokio::spawn(async move {
                    if let Err(e) = udp::receive_udp_feedback_only(
                        recv_socket,
                        aggregator,
                        stream_index,
                        recv_cancel,
                    )
                    .await
                    {
                        debug!("UDP feedback recv error on stream {}: {}", stream_index, e);
                    }
                });
                let _ = tokio::join!(send_handle, recv_handle);
            } else if let Err(e) = udp::send_udp_paced(
                socket,
                None, // Connected socket, no target needed
                stream_bitrate,
                packet_size,
                duration,
                stream_stats,
                cancel,
                pause,
                random_payload,
                budget,
            )
            .await
            {
                error!("UDP send error: {}", e);
            }
        }
        Direction::Download => {
            // Legacy mode: send hello packets concurrently with receiving
            // so the server learns our address even if first packets are
            // missed. Single-port mode already did a token handshake.
            let hello_handle = if single_port {
                None
            } else {
                let hello_socket = socket.clone();
                let hello_cancel = cancel.clone();
                Some(tokio::spawn(async move {
                    // Send hello packets every 100ms until cancelled or 5 seconds
                    for _ in 0..50 {
                        if *hello_cancel.borrow() {
                            break;
                        }
                        let _ = hello_socket.send(&[0u8; 1]).await;
                        tokio::time::sleep(Duration::from_millis(100)).await;
                    }
                }))
            };

            // Keep the receiver-side UdpStats (loss/jitter):
            // run_test overlays them onto the server's
            // sender-side Result (issue #81).
            match udp::receive_udp(socket, stream_stats, cancel, pause, false, None).await {
                Ok((udp_stats, _bytes)) => test_stats.add_udp_stats(udp_stats),
                Err(e) => error!("UDP receive error: {}", e),
            }
            if let Some(handle) = hello_handle {
                handle.abort();
            }
        }
        Direction::Bidir => {
            // UDP can send/receive concurrently on same socket
            let send_socket = socket.clone();
            let recv_socket = socket;
            let send_stats = stream_stats.clone();
            let recv_stats = stream_stats;
            let send_cancel = cancel.clone();
            let recv_cancel = cancel;
            let send_pause = pause.clone();
            let recv_pause = pause;

            let send_handle = tokio::spawn(async move {
                let _sending_done = sending_done;
                if let Err(e) = udp::send_udp_paced(
                    send_socket,
                    None, // Connected socket, no target needed
                    stream_bitrate,
                    packet_size,
                    duration,
                    send_stats,
                    send_cancel,
                    send_pause,
                    random_payload,
                    budget,
                )
                .await
                {
                    error!("UDP bidir send error: {}", e);
                }
            });

            let recv_handle = tokio::spawn(async move {
                match udp::receive_udp(
                    recv_socket,
                    recv_stats,
                    recv_cancel,
                    recv_pause,
                    false,
                    None,
                )
                .await
                {
                    Ok((udp_stats, _bytes)) => test_stats.add_udp_stats(udp_stats),
                    Err(e) => error!("UDP bidir receive error: {}", e),
                }
            });

            let _ = tokio::join!(send_handle, recv_handle);
        }
    }
}

/// Read a line with bounded length to prevent memory DoS from malicious server
async fn read_bounded_line<R: tokio::io::AsyncBufRead + Unpin>(
    reader: &mut R,
    buf: &mut String,
) -> anyhow::Result<()> {
    crate::control_crypto::read_bounded_line(reader, buf, MAX_LINE_LENGTH).await
}

/// Message from the dedicated control-reader task to the client control loop.
///
/// This decouples reading complete control messages from the `select!`
/// that also polls cancel/pause watch channels, preventing the LAN-229
/// desync hazard where cancelling a partial `read_message` loses buffered
/// bytes from the `AsyncBufRead` reader.
enum ClientControlEvent {
    /// A complete control message was read and parsed.
    Message(Box<ControlMessage>),
    /// EOF — the server closed the control stream cleanly.
    Eof,
    /// A read or parse error occurred.
    Error(anyhow::Error),
}

/// Spawn a dedicated task that owns the read half of the transport and the
/// `ControlReader` codec, reads complete control messages, and sends them
/// over an mpsc channel as [`ClientControlEvent`]s.
///
/// The control loop `select!`s on the channel receiver (not the raw
/// reader), so cancel/pause watch arms can fire without dropping a
/// partially-consumed read — the reader task keeps reading independently.
///
/// The returned `JoinHandle` must be aborted on every exit path.
fn spawn_client_control_reader<R>(
    reader: R,
    mut ctrl_reader: crate::control_crypto::ControlReader,
) -> (
    mpsc::Receiver<ClientControlEvent>,
    tokio::task::JoinHandle<()>,
)
where
    R: tokio::io::AsyncBufRead + Unpin + Send + 'static,
{
    let (tx, rx) = mpsc::channel::<ClientControlEvent>(16);
    let handle = tokio::spawn(async move {
        let mut reader = reader;
        let mut line = String::new();
        loop {
            line.clear();
            match ctrl_reader.read_message(&mut reader, &mut line).await {
                Ok(()) => {
                    if line.trim().is_empty() {
                        let _ = tx.send(ClientControlEvent::Eof).await;
                        break;
                    }
                    match ControlMessage::deserialize(line.trim()) {
                        Ok(msg) => {
                            if tx
                                .send(ClientControlEvent::Message(Box::new(msg)))
                                .await
                                .is_err()
                            {
                                // Control loop dropped the receiver — exit.
                                break;
                            }
                        }
                        Err(e) => {
                            let _ = tx
                                .send(ClientControlEvent::Error(anyhow::anyhow!(
                                    "Failed to parse server message: {}",
                                    e
                                )))
                                .await;
                            break;
                        }
                    }
                }
                Err(e) => {
                    let _ = tx.send(ClientControlEvent::Error(e)).await;
                    break;
                }
            }
        }
    });
    (rx, handle)
}

fn control_bind_addr(config: &ClientConfig) -> Option<SocketAddr> {
    if config.protocol != Protocol::Tcp {
        return config.bind_addr;
    }

    config.bind_addr.map(|mut addr| {
        if addr.port() != 0 {
            addr.set_port(0);
        }
        addr
    })
}

fn sequential_bind_base(
    bind_addr: Option<SocketAddr>,
    sequential_ports: bool,
    stream_count: usize,
) -> anyhow::Result<Option<SocketAddr>> {
    if sequential_ports {
        let addr = bind_addr.ok_or_else(|| {
            anyhow::anyhow!(
                "Invalid client config: sequential_ports requires bind_addr with a fixed port"
            )
        })?;
        if addr.port() == 0 {
            return Err(anyhow::anyhow!(
                "Invalid client config: sequential_ports requires a non-zero bind port"
            ));
        }
        let max_port = u32::from(addr.port()) + stream_count.saturating_sub(1) as u32;
        if max_port > u16::MAX as u32 {
            return Err(anyhow::anyhow!(
                "Invalid client config: sequential_ports requires ports {}-{}, which exceeds {}",
                addr.port(),
                max_port,
                u16::MAX
            ));
        }
        Ok(Some(addr))
    } else {
        Ok(bind_addr)
    }
}

fn stream_bind_addr(
    base_bind_addr: Option<SocketAddr>,
    sequential_ports: bool,
    stream_index: usize,
) -> Option<SocketAddr> {
    if sequential_ports {
        base_bind_addr.map(|mut addr| {
            let stream_offset = stream_index as u16;
            addr.set_port(addr.port() + stream_offset);
            addr
        })
    } else {
        base_bind_addr
    }
}

fn tcp_data_port_range(config: &ClientConfig) -> Option<(u16, u16)> {
    if config.protocol != Protocol::Tcp {
        return None;
    }

    let bind_addr = config.bind_addr?;
    if bind_addr.port() == 0 {
        return None;
    }

    let start = bind_addr.port();
    let end = if config.sequential_ports {
        start.saturating_add(u16::from(config.streams).saturating_sub(1))
    } else {
        start
    };
    Some((start, end))
}

fn validate_tcp_control_port(
    control_local_addr: SocketAddr,
    config: &ClientConfig,
) -> anyhow::Result<()> {
    if let Some((start, end)) = tcp_data_port_range(config) {
        let port = control_local_addr.port();
        if (start..=end).contains(&port) {
            anyhow::bail!(
                "TCP control connection used local port {}, which overlaps requested data source ports {}-{}. \
                 Choose a different --cport range (preferably outside the OS ephemeral range) and retry.",
                port,
                start,
                end
            );
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::UdpIntervalProgress;

    #[tokio::test]
    async fn handshake_line_keeps_multibyte_char_split_across_reads() {
        // A one-byte buffer forces every UTF-8 continuation byte into its own fill.
        let mut reader =
            tokio::io::BufReader::with_capacity(1, "h\u{e9}llo \u{1f600}\nnext".as_bytes());
        let mut line = String::new();
        super::read_bounded_line(&mut reader, &mut line)
            .await
            .unwrap();
        assert_eq!(line, "h\u{e9}llo \u{1f600}\n");
    }

    fn test_stats_with_recv_bytes(per_stream: &[u64]) -> TestStats {
        let stats = TestStats::new("t".to_string(), per_stream.len() as u8);
        for (stream, &bytes) in stats.streams.iter().zip(per_stream) {
            stream
                .bytes_received
                .store(bytes, std::sync::atomic::Ordering::Relaxed);
        }
        stats
    }

    #[test]
    fn udp_recv_interval_deltas_advance_baseline() {
        let stats = test_stats_with_recv_bytes(&[1000, 500]);
        let mut last = vec![0u64; 2];

        let (total, deltas) = udp_recv_interval_deltas(&stats, &mut last);
        assert_eq!(total, 1500);
        assert_eq!(deltas, vec![1000, 500]);

        // No traffic since: deltas must be zero, not re-counted cumulatives.
        let (total, deltas) = udp_recv_interval_deltas(&stats, &mut last);
        assert_eq!(total, 0);
        assert_eq!(deltas, vec![0, 0]);

        stats.streams[1]
            .bytes_received
            .store(800, std::sync::atomic::Ordering::Relaxed);
        let (total, deltas) = udp_recv_interval_deltas(&stats, &mut last);
        assert_eq!(total, 300);
        assert_eq!(deltas, vec![0, 300]);
    }

    #[test]
    fn local_udp_recv_intervals_carry_receiver_bytes_and_jitter() {
        let stats = test_stats_with_recv_bytes(&[0, 0]);
        stats.streams[0].set_udp_jitter_us(2500); // 2.5 ms measured locally
        // stream 1 has no jitter reading yet -> must stay None, not Some(0.0)

        let out = local_udp_recv_intervals(&[1000, 500], &stats);
        assert_eq!(out.len(), 2);
        assert_eq!((out[0].id, out[1].id), (0, 1));
        assert_eq!(out[0].bytes, 1000);
        assert_eq!(out[1].bytes, 500);
        assert_eq!(out[0].jitter_ms, Some(2.5));
        assert_eq!(out[1].jitter_ms, None);
    }

    #[test]
    fn udp_local_progress_sums_across_streams() {
        let stats = test_stats_with_recv_bytes(&[0, 0]);
        stats.streams[0].set_udp_progress(100, 7);
        stats.streams[1].set_udp_progress(50, 3);

        let p = udp_local_progress(&stats);
        assert_eq!(p.packets_received, 150);
        assert_eq!(p.packets_lost, 10);
    }

    /// Issue #81: a download-mode UDP result carrying the server's send-side
    /// counts (which track the requested -b rate, not the wire) must be
    /// replaced with the client's own receive totals, and the receiver-side
    /// UdpStats (loss/jitter) must be attached.
    #[test]
    fn overlay_udp_download_result_replaces_sender_counts() {
        use crate::protocol::{StreamResult, UdpStats};

        // Client actually received 30 MB across two streams...
        let stats = test_stats_with_recv_bytes(&[20_000_000, 10_000_000]);
        stats.add_udp_stats(UdpStats {
            packets_sent: 0,
            packets_received: 21_000,
            lost: 9_000,
            lost_percent: 30.0,
            jitter_ms: 0.4,
            out_of_order: 2,
            jitter_max_ms: Some(1.2),
            packet_size: Some(1400),
        });

        // ...but the server reported 300 MB of send-side attempts.
        let mut result = TestResult {
            udp_stats_send: None,
            udp_stats_recv: None,
            id: "t".to_string(),
            bytes_total: 300_000_000,
            duration_ms: 1_000,
            throughput_mbps: 2_400.0,
            streams: vec![
                StreamResult {
                    bytes_sent: None,
                    bytes_received: None,
                    throughput_send_mbps: None,
                    throughput_recv_mbps: None,
                    id: 0,
                    bytes: 200_000_000,
                    throughput_mbps: 1_600.0,
                    retransmits: None,
                    jitter_ms: None,
                    lost: None,
                },
                StreamResult {
                    bytes_sent: None,
                    bytes_received: None,
                    throughput_send_mbps: None,
                    throughput_recv_mbps: None,
                    id: 1,
                    bytes: 100_000_000,
                    throughput_mbps: 800.0,
                    retransmits: None,
                    jitter_ms: None,
                    lost: None,
                },
            ],
            tcp_info: None,
            udp_stats: None,
            bytes_sent: None,
            bytes_received: None,
            throughput_send_mbps: None,
            throughput_recv_mbps: None,
            mtu_probe: None,
            server_udp_send_errors: None,
            client_udp_send_errors: None,
            zero_byte_streams: None,
        };

        overlay_udp_download_result(&mut result, &stats);

        assert_eq!(result.bytes_total, 30_000_000);
        assert!((result.throughput_mbps - 240.0).abs() < 0.001);
        assert_eq!(result.streams[0].bytes, 20_000_000);
        assert!((result.streams[0].throughput_mbps - 160.0).abs() < 0.001);
        assert_eq!(result.streams[1].bytes, 10_000_000);
        let udp = result.udp_stats.expect("receiver-side UdpStats attached");
        assert_eq!(udp.lost, 9_000);
        assert!((udp.jitter_ms - 0.4).abs() < f64::EPSILON);
    }

    #[test]
    fn overlay_udp_download_result_zero_duration_yields_zero_mbps() {
        let stats = test_stats_with_recv_bytes(&[1_000]);
        let mut result = TestResult {
            udp_stats_send: None,
            udp_stats_recv: None,
            id: "t".to_string(),
            bytes_total: 5_000,
            duration_ms: 0,
            throughput_mbps: 99.0,
            streams: vec![],
            tcp_info: None,
            udp_stats: None,
            bytes_sent: None,
            bytes_received: None,
            throughput_send_mbps: None,
            throughput_recv_mbps: None,
            mtu_probe: None,
            server_udp_send_errors: None,
            client_udp_send_errors: None,
            zero_byte_streams: None,
        };
        overlay_udp_download_result(&mut result, &stats);
        assert_eq!(result.bytes_total, 1_000);
        assert_eq!(result.throughput_mbps, 0.0);
    }

    #[test]
    fn bidir_stream_overlay_uses_ids_and_keeps_unknown_upload_unknown() {
        let mut streams = vec![
            crate::protocol::StreamInterval {
                id: 1,
                bytes: 9000,
                bytes_sent: Some(200),
                bytes_received: Some(8800),
                throughput_send_mbps: Some(0.0008),
                throughput_recv_mbps: Some(99.0),
                retransmits: None,
                jitter_ms: None,
                lost: None,
                error: None,
                rtt_us: None,
                cwnd: None,
            },
            crate::protocol::StreamInterval {
                id: 0,
                bytes: 7000,
                bytes_sent: None,
                bytes_received: None,
                throughput_send_mbps: None,
                throughput_recv_mbps: None,
                retransmits: None,
                jitter_ms: None,
                lost: None,
                error: None,
                rtt_us: None,
                cwnd: None,
            },
        ];
        overlay_udp_bidir_intervals(&mut streams, &[100, 300], 2.0);
        assert_eq!(streams[0].bytes, 500);
        assert_eq!(streams[0].bytes_sent, Some(200));
        assert_eq!(streams[0].bytes_received, Some(300));
        assert_eq!(streams[0].throughput_recv_mbps, Some(0.0012));
        assert_eq!(streams[1].bytes, 7000);
        assert_eq!(streams[1].bytes_sent, None);
        assert_eq!(streams[1].throughput_send_mbps, None);
        assert_eq!(streams[1].bytes_received, Some(100));
        overlay_udp_bidir_intervals(&mut streams, &[100, 300], 0.0);
        assert_eq!(streams[0].throughput_recv_mbps, Some(0.0));
    }

    #[test]
    fn directional_local_progress_distinguishes_no_packets_from_zero_jitter() {
        let stats = TestStats::new("directions".into(), 2);
        assert!(udp_local_direction_progress(&stats).is_none());
        stats.streams[0].set_udp_progress(8, 0);
        let progress = udp_local_direction_progress(&stats).unwrap();
        assert_eq!(progress.progress.packets_received, 8);
        assert_eq!(progress.progress.lost_percent(), Some(0.0));
        assert_eq!(progress.jitter_ms, Some(0.0));
        stats.streams[1].set_udp_progress(2, 5);
        stats.streams[1].set_udp_jitter_us(6000);
        let progress = udp_local_direction_progress(&stats).unwrap();
        assert_eq!(progress.progress.packets_received, 10);
        assert_eq!(progress.progress.packets_lost, 5);
        assert_eq!(progress.jitter_ms, Some(3.0));
    }

    #[test]
    fn final_bidir_without_observed_packets_omits_quality_measurements() {
        let stats = test_stats_with_recv_bytes(&[0]);
        let empty = crate::protocol::UdpStats {
            packets_sent: 0,
            packets_received: 0,
            lost: 0,
            lost_percent: 0.0,
            jitter_ms: 0.0,
            out_of_order: 0,
            jitter_max_ms: None,
            packet_size: None,
        };
        stats.add_udp_stats(empty.clone());
        let mut result: TestResult = serde_json::from_value(serde_json::json!({
            "id": "empty", "bytes_total": 0, "duration_ms": 2000,
            "throughput_mbps": 0.0, "streams": [], "udp_stats": empty,
            "udp_stats_send": empty, "bytes_sent": 0,
        }))
        .unwrap();
        overlay_udp_bidir_result(&mut result, &stats);
        assert!(result.udp_stats.is_some());
        assert!(result.udp_stats_send.is_none());
        assert!(result.udp_stats_recv.is_none());
    }

    #[test]
    fn final_bidir_overlay_retains_both_receiver_stats_and_corrects_each_stream() {
        let stats = test_stats_with_recv_bytes(&[100, 300]);
        let upload = crate::protocol::UdpStats {
            packets_sent: 1000,
            packets_received: 900,
            lost: 100,
            lost_percent: 10.0,
            jitter_ms: 1.25,
            out_of_order: 2,
            jitter_max_ms: Some(2.0),
            packet_size: Some(100),
        };
        let download = crate::protocol::UdpStats {
            packets_sent: 200,
            packets_received: 100,
            lost: 100,
            lost_percent: 50.0,
            jitter_ms: 7.5,
            out_of_order: 4,
            jitter_max_ms: Some(12.0),
            packet_size: Some(200),
        };
        stats.add_udp_stats(download.clone());
        let mut result: TestResult = serde_json::from_value(serde_json::json!({
            "id": "bidir", "bytes_total": 10000, "duration_ms": 2000,
            "throughput_mbps": 99.0, "bytes_sent": 600,
            "udp_stats": upload,
            "streams": [
                {"id": 1, "bytes": 9000, "throughput_mbps": 90.0, "bytes_sent": 400},
                {"id": 0, "bytes": 7000, "throughput_mbps": 70.0, "bytes_sent": 200}
            ]
        }))
        .unwrap();
        overlay_udp_bidir_result(&mut result, &stats);
        assert_eq!(result.bytes_total, 1000);
        assert_eq!(result.bytes_received, Some(400));
        assert_eq!(result.streams[0].bytes, 700);
        assert_eq!(result.streams[0].bytes_received, Some(300));
        assert_eq!(result.streams[1].bytes, 300);
        assert_eq!(
            result
                .streams
                .iter()
                .map(|stream| stream.bytes)
                .sum::<u64>(),
            result.bytes_total
        );
        let send = result.udp_stats_send.unwrap();
        let recv = result.udp_stats_recv.unwrap();
        assert_eq!(send.lost_percent, 10.0);
        assert_eq!(send.jitter_ms, 1.25);
        assert_eq!(recv.lost_percent, 50.0);
        assert_eq!(recv.jitter_ms, 7.5);
        assert_eq!(result.udp_stats.unwrap().lost_percent, 10.0);
    }

    /// Bidir UDP: the download half of the server's split is its send-side
    /// counter and must be replaced with the client's receive totals. The
    /// upload half is already receiver-truth (counted by the server as it
    /// arrived) and must be preserved; the combined totals are rebuilt from
    /// the corrected pair.
    #[test]
    fn overlay_udp_bidir_result_replaces_download_half_only() {
        let stats = test_stats_with_recv_bytes(&[10_000_000, 5_000_000]);

        let mut result = TestResult {
            udp_stats_send: None,
            udp_stats_recv: None,
            id: "t".to_string(),
            // Server combined: 20 MB upload truth + 300 MB send-side attempts.
            bytes_total: 320_000_000,
            duration_ms: 1_000,
            throughput_mbps: 2_560.0,
            streams: vec![],
            tcp_info: None,
            udp_stats: None,
            bytes_sent: Some(20_000_000),
            bytes_received: Some(300_000_000),
            throughput_send_mbps: Some(160.0),
            throughput_recv_mbps: Some(2_400.0),
            mtu_probe: None,
            server_udp_send_errors: None,
            client_udp_send_errors: None,
            zero_byte_streams: None,
        };

        overlay_udp_bidir_result(&mut result, &stats);

        // Upload half untouched.
        assert_eq!(result.bytes_sent, Some(20_000_000));
        assert_eq!(result.throughput_send_mbps, Some(160.0));
        // Download half replaced with our 15 MB receive truth.
        assert_eq!(result.bytes_received, Some(15_000_000));
        assert!((result.throughput_recv_mbps.unwrap() - 120.0).abs() < 0.001);
        // Combined rebuilt from the corrected halves.
        assert_eq!(result.bytes_total, 35_000_000);
        assert!((result.throughput_mbps - 280.0).abs() < 0.001);
    }

    /// A pre-split server (no bytes_sent in the result) gives us no trusted
    /// upload number, so only the receive-side fields are filled in; the
    /// combined total is left as reported rather than rebuilt from a
    /// half-known pair.
    #[test]
    fn overlay_udp_bidir_result_without_server_split_keeps_total() {
        let stats = test_stats_with_recv_bytes(&[15_000_000]);

        let mut result = TestResult {
            udp_stats_send: None,
            udp_stats_recv: None,
            id: "t".to_string(),
            bytes_total: 320_000_000,
            duration_ms: 1_000,
            throughput_mbps: 2_560.0,
            streams: vec![],
            tcp_info: None,
            udp_stats: None,
            bytes_sent: None,
            bytes_received: None,
            throughput_send_mbps: None,
            throughput_recv_mbps: None,
            mtu_probe: None,
            server_udp_send_errors: None,
            client_udp_send_errors: None,
            zero_byte_streams: None,
        };

        overlay_udp_bidir_result(&mut result, &stats);

        assert_eq!(result.bytes_received, Some(15_000_000));
        assert!((result.throughput_recv_mbps.unwrap() - 120.0).abs() < 0.001);
        assert_eq!(result.bytes_total, 320_000_000);
        assert!((result.throughput_mbps - 2_560.0).abs() < 0.001);
    }

    #[test]
    fn cancel_rejects_a_finished_run() {
        let client = Client::new(ClientConfig::default());
        let (tx, rx) = watch::channel(false);
        *client.cancel_request_tx.lock() = Some(tx);
        // Finishing or dropping run() closes its request receiver while
        // Client remains alive with the sender for its public controls.
        drop(rx);

        let error = client.cancel().expect_err("no run can receive this cancel");
        assert_eq!(error.to_string(), "No test is currently running");
    }

    #[tokio::test(start_paused = true)]
    async fn udp_feedback_consumer_retries_latest_counters_and_cancels_when_full() {
        let aggregator = Arc::new(Mutex::new(vec![crate::protocol::UdpIntervalProgress {
            packets_received: 10,
            packets_lost: 1,
        }]));
        let filter = Arc::new(UdpProgressFilter::new());
        let (progress_tx, mut progress_rx) = mpsc::channel(1);
        let (cancel_tx, cancel_rx) = watch::channel(false);
        spawn_udp_feedback_consumer(aggregator.clone(), filter, Some(progress_tx), cancel_rx);

        // Fill the queue, then let a second feedback tick encounter pressure.
        tokio::task::yield_now().await;
        aggregator.lock()[0].packets_received = 20;
        tokio::time::advance(Duration::from_secs(1)).await;
        tokio::task::yield_now().await;

        let first = progress_rx.recv().await.unwrap();
        assert_eq!(first.udp_progress.unwrap().packets_received, 10);
        tokio::time::advance(Duration::from_secs(1)).await;
        tokio::task::yield_now().await;
        // The next cumulative update fills the queue. Leave it full for
        // another tick, then cancel without making room for a new update.
        tokio::time::advance(Duration::from_secs(1)).await;
        tokio::task::yield_now().await;
        cancel_tx.send(true).unwrap();
        tokio::task::yield_now().await;

        let latest = progress_rx.recv().await.unwrap();
        assert!(latest.udp_feedback_only);
        assert_eq!(latest.udp_progress.unwrap().packets_received, 20);
        let next = tokio::time::timeout(Duration::from_secs(1), progress_rx.recv())
            .await
            .expect("cancelled feedback consumer should release its progress sender");
        assert!(
            next.is_none(),
            "no feedback should be queued after cancellation"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn interval_progress_preserves_backpressure_and_leaves_cancel_unseen() {
        let progress = TestProgress {
            elapsed_ms: 1_000,
            total_bytes: 10,
            throughput_mbps: 0.00008,
            streams: Vec::new(),
            rtt_us: None,
            cwnd: None,
            total_retransmits: None,
            bytes_sent: None,
            bytes_received: None,
            throughput_send_mbps: None,
            throughput_recv_mbps: None,
            udp_progress: None,
            udp_feedback_only: false,
            udp_send: None,
            udp_recv: None,
        };
        let (tx, mut rx) = mpsc::channel(1);
        let (cancel_tx, mut cancel_rx) = watch::channel(false);
        tx.send(progress.clone()).await.unwrap();
        let next_progress = TestProgress {
            elapsed_ms: 2_000,
            total_bytes: 20,
            throughput_mbps: 0.00016,
            ..progress.clone()
        };

        {
            let send = send_progress_until_cancelled(&tx, next_progress.clone(), &cancel_rx);
            tokio::pin!(send);
            tokio::select! {
                _ = &mut send => panic!("full interval queue should apply backpressure"),
                _ = tokio::time::sleep(Duration::from_secs(1)) => {}
            }
            assert_eq!(rx.recv().await.unwrap().total_bytes, 10);
            send.await;
            assert_eq!(rx.recv().await.unwrap().total_bytes, 20);
        }

        tx.send(progress.clone()).await.unwrap();
        {
            let send = send_progress_until_cancelled(&tx, next_progress, &cancel_rx);
            tokio::pin!(send);
            tokio::select! {
                _ = &mut send => panic!("full interval queue should apply backpressure"),
                _ = tokio::time::sleep(Duration::from_secs(1)) => {}
            }
            cancel_tx.send(true).unwrap();
            tokio::time::timeout(Duration::from_secs(1), send)
                .await
                .expect("cancellation should unblock interval delivery");
        }
        assert!(cancel_rx.has_changed().unwrap());
        cancel_rx.changed().await.unwrap();
        assert!(*cancel_rx.borrow());
        assert_eq!(rx.recv().await.unwrap().total_bytes, 10);
        assert!(matches!(
            rx.try_recv(),
            Err(mpsc::error::TryRecvError::Empty)
        ));
    }

    #[test]
    fn udp_progress_filter_accepts_first_update() {
        let f = UdpProgressFilter::new();
        let p = UdpIntervalProgress {
            packets_received: 100,
            packets_lost: 5,
        };
        assert!(f.apply(p).is_some());
    }

    #[test]
    fn udp_local_progress_saturates_extreme_multistream_counters() {
        let stats = TestStats::new("extreme-progress".to_string(), 3);
        stats.streams[0].set_udp_progress(u64::MAX - 1, 1);
        stats.streams[1].set_udp_progress(1, u64::MAX - 1);
        stats.streams[2].set_udp_progress(1, 1);
        let aggregate = udp_local_progress(&stats);
        assert_eq!(aggregate.packets_received, u64::MAX);
        assert_eq!(aggregate.packets_lost, u64::MAX);
    }

    #[test]
    fn udp_progress_filter_accepts_higher_denominator() {
        let f = UdpProgressFilter::new();
        f.apply(UdpIntervalProgress {
            packets_received: 100,
            packets_lost: 5,
        });
        let p2 = UdpIntervalProgress {
            packets_received: 200,
            packets_lost: 10,
        };
        assert!(f.apply(p2).is_some());
    }

    #[test]
    fn udp_progress_filter_rejects_lower_denominator() {
        let f = UdpProgressFilter::new();
        f.apply(UdpIntervalProgress {
            packets_received: 200,
            packets_lost: 10,
        });
        let stale = UdpIntervalProgress {
            packets_received: 150,
            packets_lost: 8,
        };
        assert!(f.apply(stale).is_none());
    }

    #[test]
    fn udp_progress_filter_accepts_equal_denominator() {
        // An unchanged pair should pass through so feedback consumers can
        // retry the same cumulative snapshot after their queue was full.
        let f = UdpProgressFilter::new();
        f.apply(UdpIntervalProgress {
            packets_received: 100,
            packets_lost: 5,
        });
        let same = UdpIntervalProgress {
            packets_received: 100,
            packets_lost: 5,
        };
        assert!(f.apply(same).is_some());
    }

    #[test]
    fn udp_progress_filter_accepts_gap_repair_and_rejects_older_loss() {
        let filter = UdpProgressFilter::new();
        let gap = UdpIntervalProgress {
            packets_received: 2,
            packets_lost: 2,
        };
        let repaired = UdpIntervalProgress {
            packets_received: 4,
            packets_lost: 0,
        };
        assert!(filter.apply(gap).is_some());
        let accepted = filter
            .apply(repaired)
            .expect("late packets repair gaps without advancing the denominator");
        assert_eq!(accepted.lost_percent(), Some(0.0));
        assert!(
            filter.apply(gap).is_none(),
            "delayed TCP/UDP reports must not restore repaired loss"
        );
        assert!(
            filter.apply(repaired).is_some(),
            "unchanged corrected counts must remain retryable"
        );
    }

    #[test]
    fn udp_progress_filter_rejects_backwards_received_with_larger_denominator() {
        let filter = UdpProgressFilter::new();
        filter.apply(UdpIntervalProgress {
            packets_received: 100,
            packets_lost: 0,
        });
        assert!(
            filter
                .apply(UdpIntervalProgress {
                    packets_received: 90,
                    packets_lost: 20
                })
                .is_none()
        );
        assert!(
            filter
                .apply(UdpIntervalProgress {
                    packets_received: 100,
                    packets_lost: 20
                })
                .is_some()
        );
    }

    #[test]
    fn udp_progress_filter_concurrent_gap_repair_cannot_be_undone() {
        for _ in 0..64 {
            let filter = Arc::new(UdpProgressFilter::new());
            let gate = Arc::new(std::sync::Barrier::new(3));
            let mut threads = Vec::new();
            for progress in [
                UdpIntervalProgress {
                    packets_received: 2,
                    packets_lost: 2,
                },
                UdpIntervalProgress {
                    packets_received: 4,
                    packets_lost: 0,
                },
            ] {
                let filter = filter.clone();
                let gate = gate.clone();
                threads.push(std::thread::spawn(move || {
                    gate.wait();
                    filter.apply(progress);
                }));
            }
            gate.wait();
            for thread in threads {
                thread.join().unwrap();
            }
            let latest = filter.latest.lock().unwrap();
            assert_eq!(latest.packets_received, 4);
            assert_eq!(latest.packets_lost, 0);
        }
    }

    #[test]
    fn udp_progress_filter_concurrent_max_holds() {
        // Both monotonic coordinates must remain at the freshest snapshot
        // when TCP reports and UDP feedback race.
        use std::sync::Arc;
        use std::thread;

        for _ in 0..256 {
            let f = Arc::new(UdpProgressFilter::new());
            let f1 = f.clone();
            let f2 = f.clone();
            let h1 = thread::spawn(move || {
                f1.apply(UdpIntervalProgress {
                    packets_received: 1_000_000,
                    packets_lost: 0,
                });
            });
            let h2 = thread::spawn(move || {
                f2.apply(UdpIntervalProgress {
                    packets_received: 500_000,
                    packets_lost: 0,
                });
            });
            h1.join().unwrap();
            h2.join().unwrap();
            assert_eq!(
                f.latest.lock().unwrap().packets_received,
                1_000_000,
                "lower-denominator producer must not clobber higher"
            );
        }
    }

    #[test]
    fn test_stream_join_timeout_scaling() {
        assert_eq!(stream_join_timeout(1), Duration::from_secs(2));
        assert_eq!(stream_join_timeout(40), Duration::from_secs(2));
        assert_eq!(stream_join_timeout(128), Duration::from_millis(6400));
    }

    #[test]
    fn test_single_port_handshake_parallelism() {
        assert_eq!(single_port_handshake_parallelism(1), 1);
        assert_eq!(single_port_handshake_parallelism(8), 8);
        assert_eq!(single_port_handshake_parallelism(16), 16);
        assert_eq!(single_port_handshake_parallelism(32), 16);
        assert_eq!(single_port_handshake_parallelism(128), 16);
    }

    #[test]
    fn test_local_stop_deadline_none_for_infinite_duration() {
        let start = tokio::time::Instant::now();
        assert!(local_stop_deadline(start, Duration::ZERO).is_none());
    }

    #[test]
    fn test_local_stop_deadline_set_for_finite_duration() {
        let start = tokio::time::Instant::now();
        let duration = Duration::from_secs(10);
        assert_eq!(local_stop_deadline(start, duration), Some(start + duration));
    }

    /// A failed UDP setup must still surface the server's send-error report:
    /// the helper cancels the test, skips other control messages, and takes
    /// the (sanitized) errors from the server's Result.
    #[tokio::test]
    async fn failed_udp_setup_fetches_server_send_errors() {
        let (client, server) = tokio::io::duplex(4096);
        let (client_r, mut client_w) = tokio::io::split(client);
        let (server_r, mut server_w) = tokio::io::split(server);
        let peer = tokio::spawn(async move {
            use tokio::io::AsyncBufReadExt;
            let mut line = String::new();
            BufReader::new(server_r).read_line(&mut line).await.unwrap();
            assert!(matches!(
                ControlMessage::deserialize(line.trim()),
                Ok(ControlMessage::Cancel { ref id, .. }) if id == "t"
            ));
            let result = TestResult {
                id: "t".to_string(),
                bytes_total: 0,
                duration_ms: 0,
                throughput_mbps: 0.0,
                streams: vec![],
                tcp_info: None,
                udp_stats: None,
                bytes_sent: None,
                bytes_received: None,
                throughput_send_mbps: None,
                throughput_recv_mbps: None,
                mtu_probe: None,
                udp_stats_send: None,
                udp_stats_recv: None,
                server_udp_send_errors: Some(crate::protocol::UdpSendErrors {
                    count: 30,
                    last_error: "failed to create UDP socket to 10.9.0.2:4000:\x1b[2J \
                                 Permission denied (os error 13)"
                        .to_string(),
                }),
                client_udp_send_errors: None,
                zero_byte_streams: None,
            };
            for msg in [
                ControlMessage::Cancelled {
                    id: "t".to_string(),
                },
                ControlMessage::Result(result),
            ] {
                let line = format!("{}\n", msg.serialize().unwrap());
                server_w.write_all(line.as_bytes()).await.unwrap();
            }
        });
        let errors = cancel_and_fetch_server_udp_send_errors(
            &mut crate::control_crypto::ProtectedControl::plaintext(),
            &mut BufReader::new(client_r),
            &mut client_w,
            "t",
        )
        .await;
        peer.await.unwrap();
        assert_eq!(
            errors,
            Some(crate::protocol::UdpSendErrors {
                count: 30,
                last_error: "failed to create UDP socket to 10.9.0.2:4000:[2J \
                             Permission denied (os error 13)"
                    .to_string(),
            })
        );
    }

    #[test]
    fn start_control_cancel_wait_unfreezes_paused_timeout() {
        let now = tokio::time::Instant::now();
        let mut deadline = now + Duration::from_secs(60);
        let mut pause_started_at = Some(now - Duration::from_secs(5));

        start_control_cancel_wait(now, &mut deadline, &mut pause_started_at);

        assert_eq!(deadline, now + CONTROL_CANCEL_RESULT_TIMEOUT);
        assert!(
            pause_started_at.is_none(),
            "cancel wait must not remain frozen by a prior pause"
        );
    }

    async fn assert_stalled_cancel_is_bounded(mut codec: crate::control_crypto::ControlWriter) {
        // One byte of capacity forces both plaintext and protected frames
        // to block mid-write, as a QUIC stream with exhausted credit does.
        let (mut writer, _unread_peer) = tokio::io::duplex(1);
        let (cancel_tx, mut cancel_rx) = watch::channel(false);
        let started = tokio::time::Instant::now();
        let mut deadline = started + Duration::from_secs(60);
        let mut pause_started_at = Some(started);
        let serialized = ControlMessage::Cancel {
            id: "test-id".to_string(),
            reason: "User requested cancellation".to_string(),
        }
        .serialize()
        .unwrap();

        {
            let send = send_control_cancel(
                &mut codec,
                &mut writer,
                &serialized,
                &cancel_tx,
                &mut deadline,
                &mut pause_started_at,
            );
            tokio::pin!(send);
            tokio::time::timeout(CONTROL_CANCEL_RESULT_TIMEOUT + Duration::from_secs(1), async {
                tokio::select! {
                    result = cancel_rx.changed() => result.unwrap(),
                    _ = &mut send => panic!("stalled write returned before stopping data streams"),
                }
                assert!(*cancel_rx.borrow());
                assert_eq!(started.elapsed(), Duration::ZERO);
                send.await;
            })
            .await
            .expect("cancel write should be bounded even when the peer stops reading");
        }

        assert_eq!(started.elapsed(), CONTROL_CANCEL_RESULT_TIMEOUT);
        assert_eq!(deadline, started + CONTROL_CANCEL_RESULT_TIMEOUT);
        assert!(pause_started_at.is_none());
    }

    #[tokio::test(start_paused = true)]
    async fn stalled_plaintext_cancel_stops_streams_and_times_out() {
        assert_stalled_cancel_is_bounded(crate::control_crypto::ControlWriter::Plaintext).await;
    }

    #[tokio::test(start_paused = true)]
    async fn stalled_protected_cancel_stops_streams_and_times_out() {
        let (send, _) = crate::control_crypto::ControlCodec::derive_pair(
            "deadbeef",
            "cafebabe",
            "shared-secret",
        )
        .unwrap();
        assert_stalled_cancel_is_bounded(crate::control_crypto::ControlWriter::Protected { send })
            .await;
    }

    #[test]
    fn test_control_bind_addr_uses_ephemeral_port_for_tcp_cport() {
        let config = ClientConfig {
            protocol: Protocol::Tcp,
            bind_addr: Some("0.0.0.0:5300".parse().unwrap()),
            ..Default::default()
        };

        assert_eq!(
            control_bind_addr(&config),
            Some("0.0.0.0:0".parse().unwrap())
        );
    }

    #[test]
    fn test_stream_bind_addr_assigns_sequential_ports() {
        let base = Some("0.0.0.0:5300".parse().unwrap());

        assert_eq!(
            stream_bind_addr(base, true, 2),
            Some("0.0.0.0:5302".parse().unwrap())
        );
        assert_eq!(stream_bind_addr(base, false, 2), base);
    }

    #[test]
    fn test_validate_tcp_control_port_detects_overlap() {
        let config = ClientConfig {
            protocol: Protocol::Tcp,
            streams: 4,
            bind_addr: Some("0.0.0.0:5300".parse().unwrap()),
            sequential_ports: true,
            ..Default::default()
        };

        let err = validate_tcp_control_port("127.0.0.1:5302".parse().unwrap(), &config)
            .unwrap_err()
            .to_string();
        assert!(err.contains("overlaps requested data source ports 5300-5303"));
    }

    #[tokio::test]
    async fn run_rejects_invalid_psk_before_network_io() {
        let config = ClientConfig {
            host: "this-host-must-not-be-resolved.invalid".to_string(),
            psk: Some(String::new()),
            ..Default::default()
        };

        let error = Client::new(config).run(None).await.unwrap_err();

        assert!(error.to_string().contains("PSK cannot be empty"));
    }

    #[test]
    fn config_rejects_invalid_parallel_stream_count() {
        for protocol in [Protocol::Tcp, Protocol::Udp, Protocol::Quic] {
            for streams in [0, 129, 255] {
                let config = ClientConfig {
                    protocol,
                    streams,
                    ..Default::default()
                };
                assert!(config.validate().is_err(), "accepted {streams} streams");
            }
            for streams in [1, 128] {
                let config = ClientConfig {
                    protocol,
                    streams,
                    ..Default::default()
                };
                assert!(config.validate().is_ok());
            }
        }
    }

    #[test]
    fn config_rejects_wrapping_protocol_duration() {
        for protocol in [Protocol::Tcp, Protocol::Udp, Protocol::Quic] {
            for seconds in [u64::from(u32::MAX) + 1, u64::MAX] {
                let config = ClientConfig {
                    protocol,
                    duration: Duration::from_secs(seconds),
                    ..Default::default()
                };
                assert!(config.validate().is_err());
            }
            for duration in [Duration::ZERO, Duration::from_secs(u64::from(u32::MAX))] {
                let config = ClientConfig {
                    protocol,
                    duration,
                    ..Default::default()
                };
                assert!(config.validate().is_ok());
            }
        }
    }

    #[test]
    fn config_rejects_durations_the_protocol_would_truncate() {
        for duration in [
            Duration::from_millis(500),
            Duration::from_millis(1500),
            Duration::new(u64::from(u32::MAX), 999_999_999),
        ] {
            let error = ClientConfig {
                duration,
                ..Default::default()
            }
            .validate()
            .unwrap_err()
            .to_string();
            assert!(error.contains("whole number of seconds"), "{error}");
        }
    }

    /// A server that goes silent during the control handshake must get the
    /// same "stopped responding" error as one that goes silent mid-test, not
    /// quinn's bare "connection lost: timed out" (LAN-2745).
    #[tokio::test]
    async fn quic_server_silent_during_handshake_reports_stopped_responding() {
        let (cert, key) = quic::generate_self_signed_cert().unwrap();
        let mut crypto = rustls::ServerConfig::builder()
            .with_no_client_auth()
            .with_single_cert(cert, key)
            .unwrap();
        crypto.alpn_protocols = vec![b"xfr".to_vec()];
        let mut server_config = quinn::ServerConfig::with_crypto(Arc::new(
            quinn::crypto::rustls::QuicServerConfig::try_from(crypto).unwrap(),
        ));
        // QUIC uses the smaller idle timeout of the two peers; keep it short.
        let mut transport = quinn::TransportConfig::default();
        transport.max_idle_timeout(Some(Duration::from_secs(1).try_into().unwrap()));
        server_config.transport_config(Arc::new(transport));

        let (addr_tx, addr_rx) = tokio::sync::oneshot::channel();
        // The fake server gets its own runtime so it can freeze it outright:
        // once the client's Hello arrives, nothing (not even an ACK) goes back.
        let server = std::thread::spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            runtime.block_on(async move {
                let endpoint =
                    quinn::Endpoint::server(server_config, "127.0.0.1:0".parse().unwrap()).unwrap();
                addr_tx.send(endpoint.local_addr().unwrap()).unwrap();
                let connection = endpoint.accept().await.unwrap().await.unwrap();
                let (_send, recv) = connection.accept_bi().await.unwrap();
                let mut line = String::new();
                read_bounded_line(&mut tokio::io::BufReader::new(recv), &mut line)
                    .await
                    .unwrap();
                std::thread::sleep(Duration::from_secs(3));
            });
        });

        let addr = addr_rx.await.unwrap();
        let client = Client::new(ClientConfig {
            host: addr.ip().to_string(),
            port: addr.port(),
            protocol: Protocol::Quic,
            ..Default::default()
        });
        let error = tokio::time::timeout(Duration::from_secs(8), client.run(None))
            .await
            .expect("client must give up on a silent server")
            .unwrap_err()
            .to_string();
        assert!(
            error.starts_with("connection lost: the server stopped responding"),
            "{error}"
        );
        server.join().unwrap();
    }
}
