//! High-level PACE Android client core: Iroh QUIC transport, QR pairing,
//! authenticated control RPC/events, and real-time Opus/APM audio streaming.

use crate::audio_dsp::{
    AndroidAudioProcessor, ClientOpusDownlink, ClientOpusUplink, HardwareDspState,
};
use crate::identity::{ClientIdentity, PairedHostRecord, ParsedPairingUri};
use crate::jitter::{AdaptiveJitterBuffer, JitterPop};
use crate::protocol::{
    AUDIO_FLAG_CLIENT_NS_ACTIVE, AUDIO_FLAG_DOWNLINK, AUDIO_HEADER_LEN, AudioDatagramHeader,
    CLOSE_PAIR_OR_AUTH_FAILED, CLOSE_REVOKED, CLOSE_UNAUTHORIZED, ControlFrame, DevicePlatform,
    PACE_APP_ALPN, PROTOCOL_VERSION, RpcEvent, RpcRequest, RpcResponse, read_control_frame,
    write_control_frame,
};
use bytes::Bytes;
use iroh::endpoint::{Connection, ConnectionError, VarInt, presets};
use iroh::{Endpoint, RelayMap, RelayMode, RelayUrl};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::str::FromStr;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, RwLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::sync::{mpsc, oneshot, watch};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

pub const DEFAULT_CAPTURE_SAMPLE_RATE_HZ: u32 = 48_000;
pub const DEFAULT_RPC_TIMEOUT_MS: u64 = 15_000;

const CONTROL_CHANNEL_CAPACITY: usize = 256;
const FRAME_MS: u32 = 20;
const FRAME_RATE_DIVISOR: usize = 50; // 20 ms frames = sample_rate_hz / 50
const CLOSE_REASON_GRACE_MS: u64 = 75;
const DISCONNECT_TASK_JOIN_TIMEOUT_MS: u64 = 1_000;

static RUSTLS_PROVIDER_INIT: OnceLock<()> = OnceLock::new();

/// Installs the `rustls` ring crypto provider at most once per process.
///
/// Safe to call repeatedly across threads; ignores `Err` if another caller
/// already installed a default provider.
pub fn ensure_rustls_crypto_provider() {
    RUSTLS_PROVIDER_INIT.get_or_init(|| {
        // `pace-client-core` intentionally enables `rustls/ring` + `iroh/tls-ring`
        // for Android NDK portability (no CMake/NASM aws-lc-rs dependency).
        #[allow(deprecated)]
        let _ = rustls::crypto::ring::default_provider().install_default();
    });
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ConnectionState {
    Disconnected,
    Connecting,
    Pairing,
    Connected,
    Revoked,
}

/// Permitted approval actions for `approval.respond`.
///
/// Type-level enforcement guarantees that `acceptAlways` and `acceptForSession`
/// are unrepresentable in the client core.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ApprovalAction {
    Accept,
    Decline,
}

impl ApprovalAction {
    pub fn as_wire_str(self) -> &'static str {
        match self {
            Self::Accept => "accept",
            Self::Decline => "decline",
        }
    }
}

/// Permitted voice pipeline state transitions for `voice.set_state`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VoiceAction {
    Listen,
    Standby,
    Mute,
    Unmute,
    BargeInStop,
}

impl VoiceAction {
    pub fn as_wire_str(self) -> &'static str {
        match self {
            Self::Listen => "listen",
            Self::Standby => "standby",
            Self::Mute => "mute",
            Self::Unmute => "unmute",
            Self::BargeInStop => "barge_in_stop",
        }
    }
}

/// Permitted listening modes for `voice.set_mode`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ListeningMode {
    VoiceprintSmart,
    WakeWindow,
    OpenFiltered,
}

impl ListeningMode {
    pub fn as_wire_str(self) -> &'static str {
        match self {
            Self::VoiceprintSmart => "voiceprint-smart",
            Self::WakeWindow => "wake-window",
            Self::OpenFiltered => "open-filtered",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct AudioStatsSnapshot {
    pub jitter_ms: f64,
    pub target_delay_ms: u32,
    pub buffered_frames: usize,
    pub packets_received: u64,
    pub packets_lost: u64,
    pub packets_dropped_late: u64,
    pub packets_dropped_overflow: u64,
    pub plc_frames: u64,
    pub fec_recovered: u64,
    pub uplink_frames_sent: u64,
    pub downlink_frames_received: u64,
    pub client_ns_active: bool,
    pub software_aec_active: bool,
    pub software_agc_active: bool,
    pub software_ns_active: bool,
    pub stream_delay_ms: i32,
    pub capture_sample_rate_hz: u32,
}

pub trait PaceClientCallbacks: Send + Sync {
    fn on_connection_state_changed(&self, state: ConnectionState);
    fn on_event(&self, event: RpcEvent);
    fn on_error(&self, message: String);
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClientConfig {
    pub capture_sample_rate_hz: u32,
    pub use_n0_discovery: bool,
    pub relay_url: Option<String>,
    pub rpc_timeout_ms: u64,
}

impl Default for ClientConfig {
    fn default() -> Self {
        Self {
            capture_sample_rate_hz: DEFAULT_CAPTURE_SAMPLE_RATE_HZ,
            use_n0_discovery: true,
            relay_url: None,
            rpc_timeout_ms: DEFAULT_RPC_TIMEOUT_MS,
        }
    }
}

impl ClientConfig {
    /// Offline LAN/loopback configuration that avoids external N0 discovery and relays.
    pub fn local_only() -> Self {
        Self {
            capture_sample_rate_hz: DEFAULT_CAPTURE_SAMPLE_RATE_HZ,
            use_n0_discovery: false,
            relay_url: None,
            rpc_timeout_ms: DEFAULT_RPC_TIMEOUT_MS,
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum ClientError {
    #[error("invalid input: {0}")]
    InvalidInput(String),
    #[error("client is not connected")]
    NotConnected,
    #[error("device has been revoked by host")]
    Revoked,
    #[error("pairing failed: {0}")]
    PairingFailed(String),
    #[error("authentication failed: {0}")]
    AuthFailed(String),
    #[error("RPC request timed out after {timeout_ms} ms: {method}")]
    Timeout { method: String, timeout_ms: u64 },
    #[error("RPC error ({code}): {message}")]
    Rpc { code: String, message: String },
    #[error("transport error: {0}")]
    Transport(String),
    #[error("audio error: {0}")]
    Audio(String),
}

enum RpcOutcome {
    Response(RpcResponse),
    Disconnected { revoked: bool },
}

struct PendingRpcState {
    /// `None` while the session accepts RPCs; `Some(revoked)` once closed and drained.
    closed: Option<bool>,
    waiters: HashMap<String, oneshot::Sender<RpcOutcome>>,
}

impl PendingRpcState {
    fn new() -> Self {
        Self {
            closed: None,
            waiters: HashMap::new(),
        }
    }
}

type PendingRpcMap = Arc<Mutex<PendingRpcState>>;

struct PendingRpcGuard {
    pending: PendingRpcMap,
    id: Option<String>,
}

impl PendingRpcGuard {
    fn new(pending: PendingRpcMap, id: String) -> Self {
        Self {
            pending,
            id: Some(id),
        }
    }

    fn disarm(&mut self) {
        self.id = None;
    }
}

impl Drop for PendingRpcGuard {
    fn drop(&mut self) {
        if let Some(id) = self.id.take()
            && let Ok(mut state) = self.pending.lock()
        {
            state.waiters.remove(&id);
        }
    }
}

struct ActiveSession {
    generation: u64,
    endpoint: Endpoint,
    conn: Connection,
    cancel: CancellationToken,
    control_tx: mpsc::Sender<ControlFrame>,
    pending_rpcs: PendingRpcMap,
    closed_tx: watch::Sender<Option<bool>>,
    closed_rx: watch::Receiver<Option<bool>>,
    explicit_disconnect: AtomicBool,
    teardown_started: AtomicBool,
    uplink_seq: AtomicU32,
    uplink_timestamp_ms: AtomicU32,
    tasks: tokio::sync::Mutex<Vec<JoinHandle<()>>>,
}

impl ActiveSession {
    fn drain_pending_rpcs(&self, revoked: bool) {
        let (effective_revoked, drained): (bool, Vec<oneshot::Sender<RpcOutcome>>) = {
            let mut state = self
                .pending_rpcs
                .lock()
                .expect("pending_rpcs lock poisoned");
            let effective_revoked = state.closed.unwrap_or(false) || revoked;
            state.closed = Some(effective_revoked);
            let drained = state.waiters.drain().map(|(_, tx)| tx).collect();
            (effective_revoked, drained)
        };
        let _ = self.closed_tx.send(Some(effective_revoked));
        for tx in drained {
            let _ = tx.send(RpcOutcome::Disconnected {
                revoked: effective_revoked,
            });
        }
    }
}

struct AudioEngineState {
    processor: AndroidAudioProcessor,
    uplink: ClientOpusUplink,
    downlink: ClientOpusDownlink,
    capture_sample_rate_hz: u32,
    stream_delay_ms: i32,
}

impl AudioEngineState {
    fn new(capture_sample_rate_hz: u32, client_ns_active: bool) -> Result<Self, ClientError> {
        let processor = AndroidAudioProcessor::new(
            capture_sample_rate_hz,
            ClientOpusDownlink::OUTPUT_SAMPLE_RATE_HZ,
            client_ns_active,
        )
        .map_err(|e| ClientError::Audio(e.to_string()))?;
        let uplink = ClientOpusUplink::new(capture_sample_rate_hz)
            .map_err(|e| ClientError::Audio(e.to_string()))?;
        let downlink = ClientOpusDownlink::new().map_err(|e| ClientError::Audio(e.to_string()))?;
        Ok(Self {
            stream_delay_ms: processor.stream_delay_ms(),
            processor,
            uplink,
            downlink,
            capture_sample_rate_hz,
        })
    }

    fn ensure_capture_rate(
        &mut self,
        sample_rate_hz: u32,
        client_ns_active: bool,
    ) -> Result<(), ClientError> {
        if self.capture_sample_rate_hz == sample_rate_hz {
            self.processor.set_client_ns_active(client_ns_active);
            return Ok(());
        }

        let hardware_dsp = self.processor.hardware_dsp();
        let mut processor = AndroidAudioProcessor::with_hardware_dsp(
            sample_rate_hz,
            ClientOpusDownlink::OUTPUT_SAMPLE_RATE_HZ,
            client_ns_active,
            hardware_dsp,
        )
        .map_err(|e| ClientError::Audio(e.to_string()))?;
        if self.stream_delay_ms > 0 {
            let _ = processor.set_stream_delay_ms(self.stream_delay_ms);
        }
        let uplink =
            ClientOpusUplink::new(sample_rate_hz).map_err(|e| ClientError::Audio(e.to_string()))?;

        self.stream_delay_ms = processor.stream_delay_ms();
        self.processor = processor;
        self.uplink = uplink;
        self.capture_sample_rate_hz = sample_rate_hz;
        Ok(())
    }
}

struct StateSlot {
    state: ConnectionState,
    generation: u64,
}

struct ClientShared {
    state: Mutex<StateSlot>,
    callbacks: RwLock<Option<Arc<dyn PaceClientCallbacks>>>,
    session: Mutex<Option<Arc<ActiveSession>>>,
    jitter_buffer: Mutex<AdaptiveJitterBuffer>,
    client_ns_active: AtomicBool,
    uplink_frames_sent: AtomicU64,
    downlink_frames_received: AtomicU64,
}

impl ClientShared {
    fn state(&self) -> ConnectionState {
        self.state.lock().expect("state lock poisoned").state
    }

    /// Increments the state generation without emitting a state transition, fencing any
    /// older session's teardown from modifying state.
    fn bump_generation(&self) -> u64 {
        let mut guard = self.state.lock().expect("state lock poisoned");
        guard.generation += 1;
        guard.generation
    }

    /// Increments the state generation and transitions to `new_state`.
    fn advance_state(&self, new_state: ConnectionState) -> u64 {
        let (generation, changed) = {
            let mut guard = self.state.lock().expect("state lock poisoned");
            guard.generation += 1;
            let changed = guard.state != new_state;
            guard.state = new_state;
            (guard.generation, changed)
        };
        if changed && let Some(cb) = self.callbacks() {
            cb.on_connection_state_changed(new_state);
        }
        generation
    }

    /// Transitions to `new_state` only if the current state generation still matches `expected_gen`.
    fn set_state_if_generation(&self, expected_gen: u64, new_state: ConnectionState) -> bool {
        let (applied, changed) = {
            let mut guard = self.state.lock().expect("state lock poisoned");
            if guard.generation != expected_gen {
                (false, false)
            } else {
                let changed = guard.state != new_state;
                guard.state = new_state;
                (true, changed)
            }
        };
        if applied
            && changed
            && let Some(cb) = self.callbacks()
        {
            cb.on_connection_state_changed(new_state);
        }
        applied
    }

    fn callbacks(&self) -> Option<Arc<dyn PaceClientCallbacks>> {
        self.callbacks
            .read()
            .expect("callbacks lock poisoned")
            .clone()
    }

    fn active_session(&self) -> Option<Arc<ActiveSession>> {
        self.session.lock().expect("session lock poisoned").clone()
    }

    fn emit_event(&self, event: RpcEvent) {
        if let Some(cb) = self.callbacks() {
            cb.on_event(event);
        }
    }

    fn emit_error(&self, message: String) {
        if let Some(cb) = self.callbacks() {
            cb.on_error(message);
        }
    }
}

pub struct PaceClientCore {
    identity: ClientIdentity,
    config: ClientConfig,
    shared: Arc<ClientShared>,
    audio: Mutex<AudioEngineState>,
    lifecycle_mutex: tokio::sync::Mutex<()>,
}

impl PaceClientCore {
    pub fn new(
        identity: ClientIdentity,
        config: ClientConfig,
        callbacks: Option<Arc<dyn PaceClientCallbacks>>,
    ) -> Result<Self, ClientError> {
        ensure_rustls_crypto_provider();

        if !matches!(config.capture_sample_rate_hz, 16_000 | 32_000 | 48_000) {
            return Err(ClientError::InvalidInput(format!(
                "Unsupported capture_sample_rate_hz={}: expected 16000, 32000, or 48000",
                config.capture_sample_rate_hz
            )));
        }
        if config.rpc_timeout_ms == 0 {
            return Err(ClientError::InvalidInput(
                "rpc_timeout_ms must be greater than 0".to_string(),
            ));
        }
        if let Some(raw_relay) = config
            .relay_url
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            parse_relay_url(raw_relay)?;
        }

        let audio = AudioEngineState::new(config.capture_sample_rate_hz, false)?;

        let shared = Arc::new(ClientShared {
            state: Mutex::new(StateSlot {
                state: ConnectionState::Disconnected,
                generation: 0,
            }),
            callbacks: RwLock::new(callbacks),
            session: Mutex::new(None),
            jitter_buffer: Mutex::new(AdaptiveJitterBuffer::new()),
            client_ns_active: AtomicBool::new(false),
            uplink_frames_sent: AtomicU64::new(0),
            downlink_frames_received: AtomicU64::new(0),
        });

        Ok(Self {
            identity,
            config,
            shared,
            audio: Mutex::new(audio),
            lifecycle_mutex: tokio::sync::Mutex::new(()),
        })
    }

    pub fn set_callbacks(&self, callbacks: Option<Arc<dyn PaceClientCallbacks>>) {
        let mut guard = self
            .shared
            .callbacks
            .write()
            .expect("callbacks lock poisoned");
        *guard = callbacks;
    }

    pub fn state(&self) -> ConnectionState {
        self.shared.state()
    }

    pub fn endpoint_id(&self) -> String {
        self.identity.endpoint_id_string()
    }

    /// Pairs this client identity with a PACE host using a scanned/pasted `pace://p1?...` URI.
    ///
    /// Performs the `PairComplete` -> `PairOk` handshake and cleanly closes the pairing
    /// connection so the caller can persist [`PairedHostRecord`] and subsequently establish
    /// a full authenticated audio/control session via [`Self::connect`].
    pub async fn pair_with_qr(
        &self,
        pairing_uri: &str,
        device_name: &str,
    ) -> Result<PairedHostRecord, ClientError> {
        let trimmed_name = device_name.trim();
        if trimmed_name.is_empty() {
            return Err(ClientError::InvalidInput(
                "device_name must not be empty".to_string(),
            ));
        }

        let parsed = ParsedPairingUri::parse(pairing_uri)
            .map_err(|e| ClientError::InvalidInput(e.to_string()))?;

        let _lifecycle_guard = self.lifecycle_mutex.lock().await;
        self.disconnect_locked(false).await;
        let op_gen = self.shared.advance_state(ConnectionState::Pairing);

        let timeout = self.rpc_timeout();
        let endpoint = match self.bind_endpoint().await {
            Ok(ep) => ep,
            Err(e) => {
                self.shared
                    .set_state_if_generation(op_gen, ConnectionState::Disconnected);
                return Err(e);
            }
        };

        let target_addr = parsed.to_endpoint_addr();
        let conn = match tokio::time::timeout(timeout, endpoint.connect(target_addr, PACE_APP_ALPN))
            .await
        {
            Ok(Ok(conn)) => conn,
            Ok(Err(e)) => {
                endpoint.close().await;
                self.shared
                    .set_state_if_generation(op_gen, ConnectionState::Disconnected);
                return Err(ClientError::Transport(format!("QUIC connect failed: {e}")));
            }
            Err(_) => {
                endpoint.close().await;
                self.shared
                    .set_state_if_generation(op_gen, ConnectionState::Disconnected);
                return Err(ClientError::Transport(format!(
                    "Timed out connecting to host after {} ms",
                    self.config.rpc_timeout_ms
                )));
            }
        };

        let open_res = tokio::time::timeout(timeout, conn.open_bi()).await;
        let (mut send_stream, mut recv_stream) = match open_res {
            Ok(Ok(streams)) => streams,
            Ok(Err(e)) => {
                let err = self
                    .classify_handshake_failure(
                        &conn,
                        op_gen,
                        true,
                        false,
                        format!("open_bi failed: {e}"),
                    )
                    .await;
                endpoint.close().await;
                return Err(err);
            }
            Err(_) => {
                conn.close(VarInt::from_u32(0), b"pair_timeout");
                endpoint.close().await;
                self.shared
                    .set_state_if_generation(op_gen, ConnectionState::Disconnected);
                return Err(ClientError::Transport(format!(
                    "Timed out opening pairing stream after {} ms",
                    self.config.rpc_timeout_ms
                )));
            }
        };

        let pair_req = ControlFrame::PairComplete {
            pair_token: parsed.token.clone(),
            device_name: trimmed_name.to_string(),
            platform: DevicePlatform::Android,
        };
        match tokio::time::timeout(timeout, write_control_frame(&mut send_stream, &pair_req)).await
        {
            Ok(Ok(())) => {}
            Ok(Err(e)) => {
                let err = self
                    .classify_handshake_failure(&conn, op_gen, true, false, e.to_string())
                    .await;
                endpoint.close().await;
                return Err(err);
            }
            Err(_) => {
                conn.close(VarInt::from_u32(0), b"pair_timeout");
                endpoint.close().await;
                self.shared
                    .set_state_if_generation(op_gen, ConnectionState::Disconnected);
                return Err(ClientError::Transport(format!(
                    "Timed out sending pair_complete after {} ms",
                    self.config.rpc_timeout_ms
                )));
            }
        }

        let reply = match tokio::time::timeout(timeout, read_control_frame(&mut recv_stream)).await
        {
            Ok(Ok(frame)) => frame,
            Ok(Err(e)) => {
                let err = self
                    .classify_handshake_failure(&conn, op_gen, true, false, e.to_string())
                    .await;
                endpoint.close().await;
                return Err(err);
            }
            Err(_) => {
                conn.close(VarInt::from_u32(0), b"pair_timeout");
                endpoint.close().await;
                self.shared
                    .set_state_if_generation(op_gen, ConnectionState::Disconnected);
                return Err(ClientError::Transport(format!(
                    "Timed out awaiting pair_ok after {} ms",
                    self.config.rpc_timeout_ms
                )));
            }
        };

        match reply {
            ControlFrame::PairOk {
                device_id,
                host_name,
            } => {
                conn.close(VarInt::from_u32(0), b"pair_done");
                endpoint.close().await;
                self.shared
                    .set_state_if_generation(op_gen, ConnectionState::Disconnected);

                Ok(PairedHostRecord {
                    host_endpoint_id: parsed.endpoint_id.to_string(),
                    device_id,
                    host_name,
                    relay_url: parsed.relay_url.map(|u| u.to_string()),
                    direct_addrs: parsed
                        .direct_addrs
                        .into_iter()
                        .map(|a| a.to_string())
                        .collect(),
                    paired_at_ms: now_epoch_ms(),
                })
            }
            ControlFrame::Error { code, message } => {
                let err = self
                    .classify_handshake_failure(
                        &conn,
                        op_gen,
                        true,
                        true,
                        format!("{code}: {message}"),
                    )
                    .await;
                conn.close(VarInt::from_u32(0), b"pair_error");
                endpoint.close().await;
                Err(err)
            }
            other => {
                conn.close(VarInt::from_u32(0), b"pair_unexpected_frame");
                endpoint.close().await;
                self.shared
                    .set_state_if_generation(op_gen, ConnectionState::Disconnected);
                Err(ClientError::PairingFailed(format!(
                    "Unexpected pairing response frame: {other:?}"
                )))
            }
        }
    }

    /// Connects to a previously paired host, authenticates via `AuthHello`, resets the
    /// downlink jitter buffer, and starts supervised control and audio tasks.
    pub async fn connect(
        &self,
        host: &PairedHostRecord,
        client_ns_active: bool,
    ) -> Result<(), ClientError> {
        let target_addr = host
            .to_endpoint_addr()
            .map_err(|e| ClientError::InvalidInput(e.to_string()))?;

        let _lifecycle_guard = self.lifecycle_mutex.lock().await;
        self.disconnect_locked(false).await;
        self.set_client_ns_active(client_ns_active);
        let session_gen = self.shared.advance_state(ConnectionState::Connecting);

        let timeout = self.rpc_timeout();
        let endpoint = match self.bind_endpoint().await {
            Ok(ep) => ep,
            Err(e) => {
                self.shared
                    .set_state_if_generation(session_gen, ConnectionState::Disconnected);
                return Err(e);
            }
        };

        let conn = match tokio::time::timeout(timeout, endpoint.connect(target_addr, PACE_APP_ALPN))
            .await
        {
            Ok(Ok(conn)) => conn,
            Ok(Err(e)) => {
                endpoint.close().await;
                self.shared
                    .set_state_if_generation(session_gen, ConnectionState::Disconnected);
                return Err(ClientError::Transport(format!("QUIC connect failed: {e}")));
            }
            Err(_) => {
                endpoint.close().await;
                self.shared
                    .set_state_if_generation(session_gen, ConnectionState::Disconnected);
                return Err(ClientError::Transport(format!(
                    "Timed out connecting to host after {} ms",
                    self.config.rpc_timeout_ms
                )));
            }
        };

        let (mut send_stream, mut recv_stream) =
            match tokio::time::timeout(timeout, conn.open_bi()).await {
                Ok(Ok(streams)) => streams,
                Ok(Err(e)) => {
                    let err = self
                        .classify_handshake_failure(
                            &conn,
                            session_gen,
                            false,
                            false,
                            format!("open_bi failed: {e}"),
                        )
                        .await;
                    endpoint.close().await;
                    return Err(err);
                }
                Err(_) => {
                    conn.close(VarInt::from_u32(0), b"auth_timeout");
                    endpoint.close().await;
                    self.shared
                        .set_state_if_generation(session_gen, ConnectionState::Disconnected);
                    return Err(ClientError::Transport(format!(
                        "Timed out opening control stream after {} ms",
                        self.config.rpc_timeout_ms
                    )));
                }
            };

        let effective_client_ns_active = {
            let audio = self.audio.lock().expect("audio lock poisoned");
            audio.processor.effective_client_ns_active()
        };
        let auth_hello = ControlFrame::AuthHello {
            protocol_version: PROTOCOL_VERSION,
            client_ns_active: effective_client_ns_active,
        };
        match tokio::time::timeout(timeout, write_control_frame(&mut send_stream, &auth_hello))
            .await
        {
            Ok(Ok(())) => {}
            Ok(Err(e)) => {
                let err = self
                    .classify_handshake_failure(&conn, session_gen, false, false, e.to_string())
                    .await;
                endpoint.close().await;
                return Err(err);
            }
            Err(_) => {
                conn.close(VarInt::from_u32(0), b"auth_timeout");
                endpoint.close().await;
                self.shared
                    .set_state_if_generation(session_gen, ConnectionState::Disconnected);
                return Err(ClientError::Transport(format!(
                    "Timed out sending auth_hello after {} ms",
                    self.config.rpc_timeout_ms
                )));
            }
        }

        let reply = match tokio::time::timeout(timeout, read_control_frame(&mut recv_stream)).await
        {
            Ok(Ok(frame)) => frame,
            Ok(Err(e)) => {
                let err = self
                    .classify_handshake_failure(&conn, session_gen, false, false, e.to_string())
                    .await;
                endpoint.close().await;
                return Err(err);
            }
            Err(_) => {
                conn.close(VarInt::from_u32(0), b"auth_timeout");
                endpoint.close().await;
                self.shared
                    .set_state_if_generation(session_gen, ConnectionState::Disconnected);
                return Err(ClientError::Transport(format!(
                    "Timed out awaiting auth_ok after {} ms",
                    self.config.rpc_timeout_ms
                )));
            }
        };

        match reply {
            ControlFrame::AuthOk { .. } => {}
            ControlFrame::Error { code, message } => {
                let err = self
                    .classify_handshake_failure(
                        &conn,
                        session_gen,
                        false,
                        true,
                        format!("{code}: {message}"),
                    )
                    .await;
                conn.close(VarInt::from_u32(0), b"auth_error");
                endpoint.close().await;
                return Err(err);
            }
            other => {
                conn.close(VarInt::from_u32(0), b"auth_unexpected_frame");
                endpoint.close().await;
                self.shared
                    .set_state_if_generation(session_gen, ConnectionState::Disconnected);
                return Err(ClientError::AuthFailed(format!(
                    "Unexpected auth response frame: {other:?}"
                )));
            }
        }

        // Reset downlink jitter buffer cleanly for the fresh session.
        {
            let mut jb = self
                .shared
                .jitter_buffer
                .lock()
                .expect("jitter_buffer lock poisoned");
            jb.reset();
        }

        let cancel = CancellationToken::new();
        let (control_tx, mut control_rx) = mpsc::channel::<ControlFrame>(CONTROL_CHANNEL_CAPACITY);
        let (closed_tx, closed_rx) = watch::channel(None);
        let session = Arc::new(ActiveSession {
            generation: session_gen,
            endpoint,
            conn,
            cancel: cancel.clone(),
            control_tx,
            pending_rpcs: Arc::new(Mutex::new(PendingRpcState::new())),
            closed_tx,
            closed_rx,
            explicit_disconnect: AtomicBool::new(false),
            teardown_started: AtomicBool::new(false),
            uplink_seq: AtomicU32::new(0),
            uplink_timestamp_ms: AtomicU32::new(0),
            tasks: tokio::sync::Mutex::new(Vec::with_capacity(3)),
        });

        {
            let mut slot = self.shared.session.lock().expect("session lock poisoned");
            *slot = Some(Arc::clone(&session));
        }

        // Publish `Connected` BEFORE spawning background tasks so an immediate post-AuthOk
        // close/revoke from a background task can never be overwritten back to `Connected`.
        self.shared
            .set_state_if_generation(session_gen, ConnectionState::Connected);

        // 1. Serialized control writer task.
        let writer_shared = Arc::clone(&self.shared);
        let writer_session = Arc::clone(&session);
        let writer_cancel = cancel.clone();
        let writer_handle = tokio::spawn(async move {
            loop {
                tokio::select! {
                    biased;
                    _ = writer_cancel.cancelled() => break,
                    maybe_frame = control_rx.recv() => {
                        let Some(frame) = maybe_frame else { break };
                        let write_res = tokio::select! {
                            biased;
                            _ = writer_cancel.cancelled() => break,
                            res = write_control_frame(&mut send_stream, &frame) => res,
                        };
                        if let Err(e) = write_res {
                            teardown_session(
                                &writer_shared,
                                &writer_session,
                                Some(format!("Control write failed: {e}")),
                            )
                            .await;
                            break;
                        }
                    }
                }
            }
        });

        // 2. Control reader task (correlates RpcResponse and dispatches RpcEvent).
        let reader_shared = Arc::clone(&self.shared);
        let reader_session = Arc::clone(&session);
        let reader_cancel = cancel.clone();
        let reader_handle = tokio::spawn(async move {
            loop {
                let frame_res = tokio::select! {
                    biased;
                    _ = reader_cancel.cancelled() => break,
                    res = read_control_frame(&mut recv_stream) => res,
                };
                match frame_res {
                    Ok(ControlFrame::Response(resp)) => {
                        let tx = {
                            let mut state = reader_session
                                .pending_rpcs
                                .lock()
                                .expect("pending_rpcs lock poisoned");
                            state.waiters.remove(&resp.id)
                        };
                        if let Some(tx) = tx {
                            let _ = tx.send(RpcOutcome::Response(resp));
                        }
                    }
                    Ok(ControlFrame::Event(event)) => {
                        reader_shared.emit_event(event);
                    }
                    Ok(ControlFrame::Error { code, message }) => {
                        reader_shared.emit_error(format!("{code}: {message}"));
                    }
                    Ok(other) => {
                        reader_shared.emit_error(format!(
                            "Unexpected control frame on live session: {other:?}"
                        ));
                    }
                    Err(e) => {
                        teardown_session(
                            &reader_shared,
                            &reader_session,
                            Some(format!("Control stream closed: {e}")),
                        )
                        .await;
                        break;
                    }
                }
            }
        });

        // 3. Downlink audio datagram pump.
        let dl_shared = Arc::clone(&self.shared);
        let dl_session = Arc::clone(&session);
        let dl_cancel = cancel.clone();
        let dl_conn = session.conn.clone();
        let downlink_handle = tokio::spawn(async move {
            loop {
                let datagram = tokio::select! {
                    biased;
                    _ = dl_cancel.cancelled() => break,
                    res = dl_conn.read_datagram() => res,
                };
                match datagram {
                    Ok(bytes) => {
                        let Ok((header, payload)) = AudioDatagramHeader::decode(&bytes) else {
                            continue;
                        };
                        if (header.flags & AUDIO_FLAG_DOWNLINK) == 0 {
                            continue;
                        }
                        dl_shared
                            .downlink_frames_received
                            .fetch_add(1, Ordering::Relaxed);
                        let mut jb = dl_shared
                            .jitter_buffer
                            .lock()
                            .expect("jitter_buffer lock poisoned");
                        jb.push(
                            header.seq,
                            header.timestamp_ms,
                            header.flags,
                            payload.to_vec(),
                        );
                    }
                    Err(e) => {
                        teardown_session(
                            &dl_shared,
                            &dl_session,
                            Some(format!("Downlink datagram stream closed: {e}")),
                        )
                        .await;
                        break;
                    }
                }
            }
        });

        {
            let mut tasks = session.tasks.lock().await;
            tasks.push(writer_handle);
            tasks.push(reader_handle);
            tasks.push(downlink_handle);
        }

        Ok(())
    }

    /// Cleanly disconnects the active session, cancels supervised tasks, drains pending RPCs,
    /// and transitions state to [`ConnectionState::Disconnected`].
    pub async fn disconnect(&self) {
        let _lifecycle_guard = self.lifecycle_mutex.lock().await;
        self.disconnect_locked(true).await;
    }

    /// Notifies the active Iroh endpoint that the underlying OS network interfaces changed
    /// (e.g., Wi-Fi <-> cellular handoff) so it rebinds sockets and refreshes transport paths.
    ///
    /// Safe no-op when disconnected and never acquires `lifecycle_mutex`.
    pub async fn notify_network_change(&self) {
        if let Some(session) = self.shared.active_session() {
            session.endpoint.network_change().await;
        }
    }

    async fn disconnect_locked(&self, emit_disconnected: bool) {
        // Fence any prior session's teardown from modifying state before we cancel it.
        let _ = self.shared.bump_generation();

        let prev = {
            let mut slot = self.shared.session.lock().expect("session lock poisoned");
            slot.take()
        };

        if let Some(session) = prev {
            session.explicit_disconnect.store(true, Ordering::SeqCst);
            session.teardown_started.store(true, Ordering::SeqCst);
            session.cancel.cancel();
            session.drain_pending_rpcs(false);
            session
                .conn
                .close(VarInt::from_u32(0), b"client_disconnect");

            let handles = {
                let mut tasks = session.tasks.lock().await;
                std::mem::take(&mut *tasks)
            };
            for mut handle in handles {
                if tokio::time::timeout(
                    Duration::from_millis(DISCONNECT_TASK_JOIN_TIMEOUT_MS),
                    &mut handle,
                )
                .await
                .is_err()
                {
                    handle.abort();
                }
            }
            session.endpoint.close().await;
        }

        if emit_disconnected {
            self.shared.advance_state(ConnectionState::Disconnected);
        }
    }

    /// Sends a raw JSON-RPC request over the active control stream and awaits its correlated response.
    pub async fn call_rpc(&self, method: &str, params: Value) -> Result<Value, ClientError> {
        let trimmed_method = method.trim();
        if trimmed_method.is_empty() {
            return Err(ClientError::InvalidInput(
                "RPC method must not be empty".to_string(),
            ));
        }

        let Some(session) = self.shared.active_session() else {
            return Err(if self.state() == ConnectionState::Revoked {
                ClientError::Revoked
            } else {
                ClientError::NotConnected
            });
        };

        let req_id = format!("rpc_{}", Uuid::new_v4().simple());
        let (tx, rx) = oneshot::channel::<RpcOutcome>();
        {
            let mut state = session
                .pending_rpcs
                .lock()
                .expect("pending_rpcs lock poisoned");
            if let Some(revoked) = state.closed {
                return Err(if revoked {
                    ClientError::Revoked
                } else {
                    ClientError::NotConnected
                });
            }
            state.waiters.insert(req_id.clone(), tx);
        }
        let mut guard = PendingRpcGuard::new(Arc::clone(&session.pending_rpcs), req_id.clone());

        let frame = ControlFrame::Request(RpcRequest::new(req_id, trimmed_method, params));
        if session.control_tx.send(frame).await.is_err() {
            let revoked = await_session_revoked(&session, self.state()).await;
            return Err(if revoked {
                ClientError::Revoked
            } else {
                ClientError::NotConnected
            });
        }

        let timeout = self.rpc_timeout();
        match tokio::time::timeout(timeout, rx).await {
            Ok(Ok(RpcOutcome::Response(resp))) => {
                guard.disarm();
                if resp.ok {
                    Ok(resp.result.unwrap_or(Value::Null))
                } else {
                    let (code, message) = resp.error.map_or_else(
                        || {
                            (
                                "UNKNOWN".to_string(),
                                "RPC failed without error details".to_string(),
                            )
                        },
                        |err| (err.code, err.message),
                    );
                    Err(ClientError::Rpc { code, message })
                }
            }
            Ok(Ok(RpcOutcome::Disconnected { revoked })) => {
                guard.disarm();
                Err(if revoked {
                    ClientError::Revoked
                } else {
                    ClientError::NotConnected
                })
            }
            Ok(Err(_)) => {
                let revoked = await_session_revoked(&session, self.state()).await;
                Err(if revoked {
                    ClientError::Revoked
                } else {
                    ClientError::NotConnected
                })
            }
            Err(_) => Err(ClientError::Timeout {
                method: trimmed_method.to_string(),
                timeout_ms: self.config.rpc_timeout_ms,
            }),
        }
    }

    // ── Typed RPC Wrappers (all 17 host ControlPlane methods across 9 families) ──

    /// 1. `host.get_snapshot`
    pub async fn get_snapshot(&self) -> Result<Value, ClientError> {
        self.call_rpc("host.get_snapshot", json!({})).await
    }

    /// 2. `devices.list`
    pub async fn list_devices(&self) -> Result<Value, ClientError> {
        self.call_rpc("devices.list", json!({})).await
    }

    /// 3. `devices.revoke`
    pub async fn revoke_device(&self, device_id: &str) -> Result<Value, ClientError> {
        let trimmed = device_id.trim();
        if trimmed.is_empty() {
            return Err(ClientError::InvalidInput(
                "device_id must not be empty".to_string(),
            ));
        }
        self.call_rpc("devices.revoke", json!({ "device_id": trimmed }))
            .await
    }

    /// 4. `keys.list`
    pub async fn list_keys(&self) -> Result<Value, ClientError> {
        self.call_rpc("keys.list", json!({})).await
    }

    /// 5. `keys.set` (`provider`: `"auto"` or provider id; `api_key`: secret; `validate`: bool)
    pub async fn set_api_key(
        &self,
        provider: &str,
        api_key: &str,
        validate: bool,
    ) -> Result<Value, ClientError> {
        let trimmed_key = api_key.trim();
        if trimmed_key.is_empty() {
            return Err(ClientError::InvalidInput(
                "api_key must not be empty".to_string(),
            ));
        }
        let provider_val = match provider.trim() {
            "" => "auto",
            other => other,
        };
        self.call_rpc(
            "keys.set",
            json!({
                "provider": provider_val,
                "api_key": trimmed_key,
                "validate": validate,
            }),
        )
        .await
    }

    /// 6. `keys.delete`
    pub async fn delete_api_key(&self, provider: &str) -> Result<Value, ClientError> {
        let trimmed = provider.trim();
        if trimmed.is_empty() {
            return Err(ClientError::InvalidInput(
                "provider must not be empty".to_string(),
            ));
        }
        self.call_rpc("keys.delete", json!({ "provider": trimmed }))
            .await
    }

    /// 7. `models.catalog` (default `refresh_live = false`)
    pub async fn get_models_catalog(&self) -> Result<Value, ClientError> {
        self.get_models_catalog_with_refresh(false).await
    }

    /// 7b. `models.catalog` with explicit `refresh_live` flag.
    pub async fn get_models_catalog_with_refresh(
        &self,
        refresh_live: bool,
    ) -> Result<Value, ClientError> {
        self.call_rpc("models.catalog", json!({ "refresh_live": refresh_live }))
            .await
    }

    /// 8. `workspaces.browse` (`path`: optional directory path; host defaults to home dir)
    pub async fn browse_workspaces(&self, path: Option<&str>) -> Result<Value, ClientError> {
        let params = match path {
            Some(raw) => {
                if raw.contains('\0') {
                    return Err(ClientError::InvalidInput(
                        "workspace path must not contain NUL bytes".to_string(),
                    ));
                }
                json!({ "path": raw })
            }
            None => json!({}),
        };
        self.call_rpc("workspaces.browse", params).await
    }

    /// 9. `config.apply` (params MUST be a top-level JSON object matching the host patch schema)
    pub async fn apply_config(&self, patch: Value) -> Result<Value, ClientError> {
        if !patch.is_object() {
            return Err(ClientError::InvalidInput(
                "config.apply patch must be a JSON object".to_string(),
            ));
        }
        self.call_rpc("config.apply", patch).await
    }

    /// 10. `assets.ensure` (optional `asset_ids` filter; host ensures all missing config assets when omitted)
    pub async fn ensure_assets(&self, asset_ids: Option<&[String]>) -> Result<Value, ClientError> {
        let params = match asset_ids {
            Some(ids) if !ids.is_empty() => json!({ "asset_ids": ids }),
            _ => json!({}),
        };
        self.call_rpc("assets.ensure", params).await
    }

    /// 11. `assets.cancel` (optional `job_id`; host cancels all active download jobs when omitted)
    pub async fn cancel_assets(&self, job_id: Option<&str>) -> Result<Value, ClientError> {
        let params = match job_id.map(str::trim).filter(|s| !s.is_empty()) {
            Some(id) => json!({ "job_id": id }),
            None => json!({}),
        };
        self.call_rpc("assets.cancel", params).await
    }

    /// 12. `voice.set_state`
    pub async fn set_voice_state(&self, action: VoiceAction) -> Result<Value, ClientError> {
        self.call_rpc("voice.set_state", json!({ "state": action.as_wire_str() }))
            .await
    }

    /// 13. `voice.set_mode`
    pub async fn set_listening_mode(&self, mode: ListeningMode) -> Result<Value, ClientError> {
        self.call_rpc("voice.set_mode", json!({ "mode": mode.as_wire_str() }))
            .await
    }

    /// 14. `voice.enroll.start` (optional `profile`; host defaults to `"default"`)
    pub async fn start_enrollment(&self, profile: Option<&str>) -> Result<Value, ClientError> {
        let params = match profile.map(str::trim).filter(|s| !s.is_empty()) {
            Some(name) => {
                if name.chars().any(char::is_control) {
                    return Err(ClientError::InvalidInput(
                        "profile must not contain control characters".to_string(),
                    ));
                }
                json!({ "profile": name })
            }
            None => json!({}),
        };
        self.call_rpc("voice.enroll.start", params).await
    }

    /// 15. `voice.enroll.cancel`
    pub async fn cancel_enrollment(&self) -> Result<Value, ClientError> {
        self.call_rpc("voice.enroll.cancel", json!({})).await
    }

    /// 16. `voice.enroll.reset` (optional `profile`; host clears all profiles when omitted)
    pub async fn reset_enrollment(&self, profile: Option<&str>) -> Result<Value, ClientError> {
        let params = match profile.map(str::trim).filter(|s| !s.is_empty()) {
            Some(name) => json!({ "profile": name }),
            None => json!({}),
        };
        self.call_rpc("voice.enroll.reset", params).await
    }

    /// 17. `approval.respond` (requires `thread_id`, `request_id`, and `Accept` or `Decline` only)
    pub async fn respond_approval(
        &self,
        thread_id: &str,
        request_id: &str,
        action: ApprovalAction,
    ) -> Result<Value, ClientError> {
        let trimmed_thread = thread_id.trim();
        if trimmed_thread.is_empty() {
            return Err(ClientError::InvalidInput(
                "thread_id must not be empty".to_string(),
            ));
        }
        let trimmed_req = request_id.trim();
        if trimmed_req.is_empty() {
            return Err(ClientError::InvalidInput(
                "request_id must not be empty".to_string(),
            ));
        }
        self.call_rpc(
            "approval.respond",
            json!({
                "thread_id": trimmed_thread,
                "request_id": trimmed_req,
                "decision": action.as_wire_str(),
            }),
        )
        .await
    }

    // ── Audio Hot-Path Methods ──

    /// Processes one or more 20 ms mono capture frames through WebRTC APM + Opus uplink
    /// and transmits each encoded frame as an unreliable QUIC datagram.
    pub fn push_capture_pcm16(
        &self,
        sample_rate_hz: u32,
        pcm16: &[i16],
    ) -> Result<(), ClientError> {
        if !matches!(sample_rate_hz, 16_000 | 32_000 | 48_000) {
            return Err(ClientError::InvalidInput(format!(
                "Unsupported capture sample_rate_hz={sample_rate_hz}: expected 16000, 32000, or 48000"
            )));
        }
        let frame_samples = (sample_rate_hz as usize) / FRAME_RATE_DIVISOR;
        if !pcm16.len().is_multiple_of(frame_samples) {
            return Err(ClientError::InvalidInput(format!(
                "Capture PCM length {} is not a multiple of 20 ms frame size ({frame_samples} samples @ {sample_rate_hz} Hz)",
                pcm16.len()
            )));
        }
        if pcm16.is_empty() {
            return Ok(());
        }

        let ns_active = self.shared.client_ns_active.load(Ordering::SeqCst);

        let (wire_rate_khz, effective_ns_active, encoded_frames) = {
            let mut audio = self.audio.lock().expect("audio lock poisoned");
            audio.ensure_capture_rate(sample_rate_hz, ns_active)?;

            let frame_count = pcm16.len() / frame_samples;
            let mut payloads = Vec::with_capacity(frame_count);
            let mut offset = 0usize;
            while offset < pcm16.len() {
                let chunk = &pcm16[offset..offset + frame_samples];
                offset += frame_samples;

                let processed = audio
                    .processor
                    .process_capture_20ms(chunk)
                    .map_err(|e| ClientError::Audio(e.to_string()))?;
                let opus = audio
                    .uplink
                    .encode_20ms(&processed)
                    .map_err(|e| ClientError::Audio(e.to_string()))?;
                payloads.push(opus);
            }
            (
                audio.uplink.wire_sample_rate_khz(),
                audio.processor.effective_client_ns_active(),
                payloads,
            )
        };

        let Some(session) = self.shared.active_session() else {
            return Err(if self.state() == ConnectionState::Revoked {
                ClientError::Revoked
            } else {
                ClientError::NotConnected
            });
        };

        let flags = if effective_ns_active {
            AUDIO_FLAG_CLIENT_NS_ACTIVE
        } else {
            0
        };

        for payload in encoded_frames {
            let seq = session.uplink_seq.fetch_add(1, Ordering::Relaxed);
            let timestamp_ms = session
                .uplink_timestamp_ms
                .fetch_add(FRAME_MS, Ordering::Relaxed);
            let header = AudioDatagramHeader {
                flags,
                sample_rate_khz: wire_rate_khz,
                seq,
                timestamp_ms,
            }
            .encode()
            .map_err(|e| ClientError::Audio(e.to_string()))?;

            let mut buf = Vec::with_capacity(AUDIO_HEADER_LEN + payload.len());
            buf.extend_from_slice(&header);
            buf.extend_from_slice(&payload);

            session.conn.send_datagram(Bytes::from(buf)).map_err(|e| {
                ClientError::Transport(format!("Failed to send uplink datagram: {e}"))
            })?;
            self.shared
                .uplink_frames_sent
                .fetch_add(1, Ordering::Relaxed);
        }

        Ok(())
    }

    /// Pops the next 20 ms (`480`-sample @ 24 kHz) playback frame from the adaptive jitter buffer,
    /// decodes Opus (normal / FEC / PLC / silence), feeds the far-end render reference into AEC3,
    /// and returns the 480 mono PCM16 samples for Android playback.
    pub fn poll_playback_pcm16(&self) -> Result<Vec<i16>, ClientError> {
        let popped = {
            let mut jb = self
                .shared
                .jitter_buffer
                .lock()
                .expect("jitter_buffer lock poisoned");
            jb.pop()
        };

        let mut audio = self.audio.lock().expect("audio lock poisoned");
        let frame = match popped {
            JitterPop::Decode(payload) => {
                if payload.is_empty() {
                    vec![0i16; ClientOpusDownlink::FRAME_SAMPLES]
                } else {
                    match audio.downlink.decode(&payload) {
                        Ok(pcm) => normalize_downlink_frame(pcm),
                        Err(_) => vec![0i16; ClientOpusDownlink::FRAME_SAMPLES],
                    }
                }
            }
            JitterPop::DecodeFec(next_payload) => match audio.downlink.decode_fec(&next_payload) {
                Ok(pcm) => normalize_downlink_frame(pcm),
                Err(_) => audio
                    .downlink
                    .decode_plc()
                    .map(normalize_downlink_frame)
                    .unwrap_or_else(|_| vec![0i16; ClientOpusDownlink::FRAME_SAMPLES]),
            },
            JitterPop::Plc => audio
                .downlink
                .decode_plc()
                .map(normalize_downlink_frame)
                .unwrap_or_else(|_| vec![0i16; ClientOpusDownlink::FRAME_SAMPLES]),
            JitterPop::Silence | JitterPop::EndOfTurn => {
                vec![0i16; ClientOpusDownlink::FRAME_SAMPLES]
            }
        };

        audio
            .processor
            .process_render_20ms(&frame)
            .map_err(|e| ClientError::Audio(e.to_string()))?;
        Ok(frame)
    }

    /// Updates the AEC3 render-to-capture stream delay estimate in milliseconds (`0..=500` clamped).
    pub fn set_stream_delay_ms(&self, delay_ms: i32) -> Result<(), ClientError> {
        let mut audio = self.audio.lock().expect("audio lock poisoned");
        audio
            .processor
            .set_stream_delay_ms(delay_ms)
            .map_err(|e| ClientError::Audio(e.to_string()))?;
        audio.stream_delay_ms = audio.processor.stream_delay_ms();
        Ok(())
    }

    /// Toggles client-side WebRTC high noise suppression and the uplink `AUDIO_FLAG_CLIENT_NS_ACTIVE` bit.
    pub fn set_client_ns_active(&self, active: bool) {
        self.shared.client_ns_active.store(active, Ordering::SeqCst);
        let mut audio = self.audio.lock().expect("audio lock poisoned");
        audio.processor.set_client_ns_active(active);
    }

    /// Reports which Android hardware `AudioEffect` stages are currently active so `sonora`
    /// disables overlapping software AEC3, AGC2, or NS submodules.
    pub fn set_hardware_dsp_active(&self, aec_active: bool, agc_active: bool, ns_active: bool) {
        let mut audio = self.audio.lock().expect("audio lock poisoned");
        audio.processor.set_hardware_dsp_active(HardwareDspState {
            aec_active,
            agc_active,
            ns_active,
        });
    }

    /// Returns a combined snapshot of adaptive jitter buffer metrics and client audio engine stats.
    pub fn audio_stats(&self) -> AudioStatsSnapshot {
        let jb_stats = {
            let jb = self
                .shared
                .jitter_buffer
                .lock()
                .expect("jitter_buffer lock poisoned");
            jb.stats()
        };
        let (
            stream_delay_ms,
            capture_sample_rate_hz,
            software_aec_active,
            software_agc_active,
            software_ns_active,
        ) = {
            let audio = self.audio.lock().expect("audio lock poisoned");
            (
                audio.stream_delay_ms,
                audio.capture_sample_rate_hz,
                audio.processor.software_aec_active(),
                audio.processor.software_agc_active(),
                audio.processor.software_ns_active(),
            )
        };

        AudioStatsSnapshot {
            jitter_ms: jb_stats.jitter_ms,
            target_delay_ms: jb_stats.target_delay_ms,
            buffered_frames: jb_stats.buffered_frames,
            packets_received: jb_stats.packets_received,
            packets_lost: jb_stats.packets_lost,
            packets_dropped_late: jb_stats.packets_dropped_late,
            packets_dropped_overflow: jb_stats.packets_dropped_overflow,
            plc_frames: jb_stats.plc_frames,
            fec_recovered: jb_stats.fec_recovered,
            uplink_frames_sent: self.shared.uplink_frames_sent.load(Ordering::Relaxed),
            downlink_frames_received: self.shared.downlink_frames_received.load(Ordering::Relaxed),
            client_ns_active: self.shared.client_ns_active.load(Ordering::SeqCst),
            software_aec_active,
            software_agc_active,
            software_ns_active,
            stream_delay_ms,
            capture_sample_rate_hz,
        }
    }

    // ── Internal helpers ──

    fn rpc_timeout(&self) -> Duration {
        Duration::from_millis(self.config.rpc_timeout_ms)
    }

    async fn bind_endpoint(&self) -> Result<Endpoint, ClientError> {
        let config_relay = match self
            .config
            .relay_url
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            Some(raw) => Some(parse_relay_url(raw)?),
            None => None,
        };

        let secret_key = self.identity.secret_key().clone();

        if !self.config.use_n0_discovery {
            let mut builder = Endpoint::builder(presets::Minimal).secret_key(secret_key);
            if let Some(relay_url) = config_relay {
                builder = builder.relay_mode(RelayMode::Custom(RelayMap::from(relay_url)));
            } else {
                builder = builder.relay_mode(RelayMode::Disabled);
            }
            return builder.bind().await.map_err(|e| {
                ClientError::Transport(format!("Failed to bind local iroh endpoint: {e}"))
            });
        }

        let mut builder = Endpoint::builder(presets::N0).secret_key(secret_key);
        if let Some(relay_url) = config_relay {
            builder = builder.relay_mode(RelayMode::Custom(RelayMap::from(relay_url)));
        }
        builder
            .bind()
            .await
            .map_err(|e| ClientError::Transport(format!("Failed to bind iroh endpoint: {e}")))
    }

    async fn classify_handshake_failure(
        &self,
        conn: &Connection,
        op_gen: u64,
        is_pairing: bool,
        explicit_protocol_error: bool,
        detail: String,
    ) -> ClientError {
        let close_err = inspect_close_reason(conn).await;
        if let Some(code) = close_err.as_ref().and_then(application_close_code) {
            if code == u64::from(CLOSE_REVOKED) {
                self.shared
                    .set_state_if_generation(op_gen, ConnectionState::Revoked);
                return ClientError::Revoked;
            }
            if code == u64::from(CLOSE_UNAUTHORIZED) || code == u64::from(CLOSE_PAIR_OR_AUTH_FAILED)
            {
                self.shared
                    .set_state_if_generation(op_gen, ConnectionState::Disconnected);
                return if is_pairing {
                    ClientError::PairingFailed(detail)
                } else {
                    ClientError::AuthFailed(detail)
                };
            }
        }

        self.shared
            .set_state_if_generation(op_gen, ConnectionState::Disconnected);
        if explicit_protocol_error {
            if is_pairing {
                ClientError::PairingFailed(detail)
            } else {
                ClientError::AuthFailed(detail)
            }
        } else {
            ClientError::Transport(detail)
        }
    }
}

async fn await_session_revoked(session: &ActiveSession, fallback_state: ConnectionState) -> bool {
    let mut closed_rx = session.closed_rx.clone();
    match tokio::time::timeout(
        Duration::from_millis(CLOSE_REASON_GRACE_MS + 100),
        closed_rx.wait_for(|v| v.is_some()),
    )
    .await
    {
        Ok(Ok(val)) => val.unwrap_or(false),
        _ => fallback_state == ConnectionState::Revoked,
    }
}

async fn teardown_session(
    shared: &Arc<ClientShared>,
    session: &Arc<ActiveSession>,
    error_detail: Option<String>,
) {
    if session.teardown_started.swap(true, Ordering::SeqCst) {
        return;
    }
    session.cancel.cancel();

    if session.explicit_disconnect.load(Ordering::SeqCst) {
        return;
    }

    let close_err = inspect_close_reason(&session.conn).await;
    let revoked = close_err
        .as_ref()
        .and_then(application_close_code)
        .is_some_and(|code| code == u64::from(CLOSE_REVOKED));

    session.drain_pending_rpcs(revoked);

    let was_current = {
        let mut slot = shared.session.lock().expect("session lock poisoned");
        if slot
            .as_ref()
            .is_some_and(|active| active.generation == session.generation)
        {
            *slot = None;
            true
        } else {
            false
        }
    };

    if was_current {
        let ep = session.endpoint.clone();
        tokio::spawn(async move {
            ep.close().await;
        });

        let next_state = if revoked {
            ConnectionState::Revoked
        } else {
            ConnectionState::Disconnected
        };
        if shared.set_state_if_generation(session.generation, next_state)
            && !revoked
            && let Some(msg) = error_detail
        {
            shared.emit_error(msg);
        }
    }
}

async fn inspect_close_reason(conn: &Connection) -> Option<ConnectionError> {
    if let Some(reason) = conn.close_reason() {
        return Some(reason);
    }
    tokio::time::timeout(Duration::from_millis(CLOSE_REASON_GRACE_MS), conn.closed())
        .await
        .ok()
}

fn application_close_code(err: &ConnectionError) -> Option<u64> {
    match err {
        ConnectionError::ApplicationClosed(close) => Some(close.error_code.into_inner()),
        _ => None,
    }
}

fn normalize_downlink_frame(mut pcm: Vec<i16>) -> Vec<i16> {
    if pcm.len() != ClientOpusDownlink::FRAME_SAMPLES {
        pcm.resize(ClientOpusDownlink::FRAME_SAMPLES, 0);
    }
    pcm
}

fn parse_relay_url(raw: &str) -> Result<RelayUrl, ClientError> {
    let relay = RelayUrl::from_str(raw)
        .map_err(|e| ClientError::InvalidInput(format!("Invalid relay URL '{raw}': {e}")))?;
    if !relay.has_host() || !matches!(relay.scheme(), "http" | "https") {
        return Err(ClientError::InvalidInput(format!(
            "Unsupported relay URL '{raw}': expected http(s) URL with host"
        )));
    }
    Ok(relay)
}

fn now_epoch_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as i64
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::AUDIO_FLAG_END_OF_TURN;
    use iroh::EndpointAddr;
    use std::fmt::Write as _;

    struct RecordingCallbacks {
        states: Mutex<Vec<ConnectionState>>,
        events: Mutex<Vec<RpcEvent>>,
        errors: Mutex<Vec<String>>,
    }

    impl RecordingCallbacks {
        fn new() -> Arc<Self> {
            Arc::new(Self {
                states: Mutex::new(Vec::new()),
                events: Mutex::new(Vec::new()),
                errors: Mutex::new(Vec::new()),
            })
        }

        fn states(&self) -> Vec<ConnectionState> {
            self.states.lock().unwrap().clone()
        }

        fn events(&self) -> Vec<RpcEvent> {
            self.events.lock().unwrap().clone()
        }
    }

    impl PaceClientCallbacks for RecordingCallbacks {
        fn on_connection_state_changed(&self, state: ConnectionState) {
            self.states.lock().unwrap().push(state);
        }

        fn on_event(&self, event: RpcEvent) {
            self.events.lock().unwrap().push(event);
        }

        fn on_error(&self, message: String) {
            self.errors.lock().unwrap().push(message);
        }
    }

    fn pct_encode(input: &str) -> String {
        let mut out = String::with_capacity(input.len());
        for b in input.bytes() {
            if matches!(
                b,
                b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~'
            ) {
                out.push(b as char);
            } else {
                let _ = write!(out, "%{b:02X}");
            }
        }
        out
    }

    fn build_loopback_pairing_uri(addr: &EndpointAddr, token: &str) -> String {
        let mut uri = format!("pace://p1?e={}&t={}", addr.id, pct_encode(token));
        for sock in addr.ip_addrs() {
            if !sock.ip().is_unspecified() {
                let _ = write!(uri, "&a={}", pct_encode(&sock.to_string()));
            }
        }
        uri
    }

    fn sine_pcm16(sample_rate_hz: u32, freq_hz: f32, frame_idx: usize) -> Vec<i16> {
        let len = (sample_rate_hz as usize) / FRAME_RATE_DIVISOR;
        let start = frame_idx * len;
        (0..len)
            .map(|i| {
                let t = (start + i) as f32 / sample_rate_hz as f32;
                let s = (std::f32::consts::TAU * freq_hz * t).sin() * 0.45;
                (s.clamp(-1.0, 1.0) * 32_767.0).round() as i16
            })
            .collect()
    }

    #[test]
    fn rustls_provider_init_is_idempotent() {
        ensure_rustls_crypto_provider();
        ensure_rustls_crypto_provider();
        let id = ClientIdentity::generate().unwrap();
        let client = PaceClientCore::new(id, ClientConfig::local_only(), None).unwrap();
        assert_eq!(client.state(), ConnectionState::Disconnected);
        assert!(!client.endpoint_id().is_empty());
    }

    #[test]
    fn wire_enum_strings_match_host_control_plane_contract() {
        // ApprovalAction strictly permits only accept | decline.
        assert_eq!(ApprovalAction::Accept.as_wire_str(), "accept");
        assert_eq!(ApprovalAction::Decline.as_wire_str(), "decline");
        assert_eq!(
            serde_json::to_string(&ApprovalAction::Accept).unwrap(),
            "\"accept\""
        );
        assert_eq!(
            serde_json::to_string(&ApprovalAction::Decline).unwrap(),
            "\"decline\""
        );
        assert!(serde_json::from_str::<ApprovalAction>("\"acceptAlways\"").is_err());
        assert!(serde_json::from_str::<ApprovalAction>("\"acceptForSession\"").is_err());

        // VoiceAction matches handle_voice_set_state.
        assert_eq!(VoiceAction::Listen.as_wire_str(), "listen");
        assert_eq!(VoiceAction::Standby.as_wire_str(), "standby");
        assert_eq!(VoiceAction::Mute.as_wire_str(), "mute");
        assert_eq!(VoiceAction::Unmute.as_wire_str(), "unmute");
        assert_eq!(VoiceAction::BargeInStop.as_wire_str(), "barge_in_stop");

        // ListeningMode matches config::ListeningMode::from_str.
        assert_eq!(
            ListeningMode::VoiceprintSmart.as_wire_str(),
            "voiceprint-smart"
        );
        assert_eq!(ListeningMode::WakeWindow.as_wire_str(), "wake-window");
        assert_eq!(ListeningMode::OpenFiltered.as_wire_str(), "open-filtered");
    }

    #[test]
    fn audio_hot_path_without_connection_and_ns_toggle() {
        let id = ClientIdentity::generate().unwrap();
        let client = PaceClientCore::new(id, ClientConfig::local_only(), None).unwrap();

        // Poll when disconnected yields 480 silence samples and feeds AEC3 render reference.
        let playback = client.poll_playback_pcm16().unwrap();
        assert_eq!(playback.len(), ClientOpusDownlink::FRAME_SAMPLES);
        assert!(playback.iter().all(|&s| s == 0));

        // Toggle NS and stream delay.
        client.set_client_ns_active(true);
        client.set_stream_delay_ms(60).unwrap();
        let stats = client.audio_stats();
        assert!(stats.client_ns_active);
        assert_eq!(stats.stream_delay_ms, 60);
        assert_eq!(stats.capture_sample_rate_hz, 48_000);
        assert_eq!(stats.uplink_frames_sent, 0);

        // Invalid sample rate and non-multiple frame length are rejected.
        assert!(matches!(
            client.push_capture_pcm16(44_100, &[0i16; 882]),
            Err(ClientError::InvalidInput(_))
        ));
        assert!(matches!(
            client.push_capture_pcm16(16_000, &[0i16; 319]),
            Err(ClientError::InvalidInput(_))
        ));

        // Valid 16 kHz capture frame recreates APM/uplink rate, then reports NotConnected.
        let pcm16k = sine_pcm16(16_000, 440.0, 0);
        assert!(matches!(
            client.push_capture_pcm16(16_000, &pcm16k),
            Err(ClientError::NotConnected)
        ));
        let updated = client.audio_stats();
        assert_eq!(updated.capture_sample_rate_hz, 16_000);
        assert_eq!(updated.stream_delay_ms, 60);
        assert_eq!(updated.uplink_frames_sent, 0);

        client.set_client_ns_active(false);
        assert!(!client.audio_stats().client_ns_active);
    }

    #[tokio::test]
    async fn loopback_pair_connect_rpc_audio_timeout_and_revocation() {
        ensure_rustls_crypto_provider();

        let server_ep = Endpoint::builder(presets::Minimal)
            .alpns(vec![PACE_APP_ALPN.to_vec()])
            .relay_mode(RelayMode::Disabled)
            .bind()
            .await
            .unwrap();
        let server_addr = server_ep.addr();
        let expected_token = "tok_loopback_12345";
        let pairing_uri = build_loopback_pairing_uri(&server_addr, expected_token);

        let recorded_rpcs: Arc<Mutex<Vec<(String, Value)>>> = Arc::new(Mutex::new(Vec::new()));
        let recorded_uplink_flags: Arc<Mutex<Vec<u8>>> = Arc::new(Mutex::new(Vec::new()));
        let server_rpcs = Arc::clone(&recorded_rpcs);
        let server_flags = Arc::clone(&recorded_uplink_flags);
        let server_cancel = CancellationToken::new();
        let task_cancel = server_cancel.clone();

        let server_task = tokio::spawn(async move {
            loop {
                let incoming = tokio::select! {
                    biased;
                    _ = task_cancel.cancelled() => break,
                    inc = server_ep.accept() => match inc {
                        Some(i) => i,
                        None => break,
                    }
                };
                let conn = match incoming.await {
                    Ok(c) => c,
                    Err(_) => continue,
                };
                let conn_rpcs = Arc::clone(&server_rpcs);
                let conn_flags = Arc::clone(&server_flags);
                tokio::spawn(async move {
                    let (mut send, mut recv) = match conn.accept_bi().await {
                        Ok(s) => s,
                        Err(_) => return,
                    };
                    let Ok(first) = read_control_frame(&mut recv).await else {
                        return;
                    };
                    match first {
                        ControlFrame::PairComplete {
                            pair_token,
                            device_name,
                            platform,
                        } => {
                            if pair_token == expected_token
                                && !device_name.is_empty()
                                && platform == DevicePlatform::Android
                            {
                                let _ = write_control_frame(
                                    &mut send,
                                    &ControlFrame::PairOk {
                                        device_id: "dev_test_001".to_string(),
                                        host_name: "loopback-host".to_string(),
                                    },
                                )
                                .await;
                                // Keep stream and connection open until client closes cleanly,
                                // matching host `iroh_app.rs` behavior.
                                let _ = tokio::time::timeout(Duration::from_secs(2), conn.closed())
                                    .await;
                            } else {
                                let _ = write_control_frame(
                                    &mut send,
                                    &ControlFrame::Error {
                                        code: "PAIR_FAILED".to_string(),
                                        message: "bad token".to_string(),
                                    },
                                )
                                .await;
                                let _ = send.finish();
                                let _ =
                                    tokio::time::timeout(Duration::from_millis(25), send.stopped())
                                        .await;
                                conn.close(
                                    VarInt::from_u32(CLOSE_PAIR_OR_AUTH_FAILED),
                                    b"pair_failed",
                                );
                            }
                        }
                        ControlFrame::AuthHello {
                            protocol_version,
                            client_ns_active: _,
                        } if protocol_version == PROTOCOL_VERSION => {
                            let _ = write_control_frame(
                                &mut send,
                                &ControlFrame::AuthOk {
                                    device_id: "dev_test_001".to_string(),
                                    host_name: "loopback-host".to_string(),
                                },
                            )
                            .await;

                            // Emit a server-pushed event immediately after AuthOk.
                            let _ = write_control_frame(
                                &mut send,
                                &ControlFrame::Event(RpcEvent::new(
                                    "voice.state",
                                    json!({ "state": "listening" }),
                                )),
                            )
                            .await;

                            // Spawn uplink datagram observer + send 3 downlink Opus frames back.
                            let dg_conn = conn.clone();
                            let dg_flags = Arc::clone(&conn_flags);
                            let dg_task = tokio::spawn(async move {
                                let mut enc = ClientOpusUplink::new(16_000).unwrap();
                                for seq in 0u32..3 {
                                    let pcm = sine_pcm16(16_000, 440.0, seq as usize);
                                    let payload = enc.encode_20ms(&pcm).unwrap();
                                    let flags = if seq == 2 {
                                        AUDIO_FLAG_DOWNLINK | AUDIO_FLAG_END_OF_TURN
                                    } else {
                                        AUDIO_FLAG_DOWNLINK
                                    };
                                    let hdr = AudioDatagramHeader {
                                        flags,
                                        sample_rate_khz: 24,
                                        seq,
                                        timestamp_ms: seq * 20,
                                    }
                                    .encode()
                                    .unwrap();
                                    let mut pkt =
                                        Vec::with_capacity(AUDIO_HEADER_LEN + payload.len());
                                    pkt.extend_from_slice(&hdr);
                                    pkt.extend_from_slice(&payload);
                                    let _ = dg_conn.send_datagram(Bytes::from(pkt));
                                }

                                while let Ok(bytes) = dg_conn.read_datagram().await {
                                    if let Ok((hdr, _)) = AudioDatagramHeader::decode(&bytes) {
                                        dg_flags.lock().unwrap().push(hdr.flags);
                                    }
                                }
                            });

                            while let Ok(ControlFrame::Request(req)) =
                                read_control_frame(&mut recv).await
                            {
                                conn_rpcs
                                    .lock()
                                    .unwrap()
                                    .push((req.method.clone(), req.params.clone()));

                                match req.method.as_str() {
                                    "test.hang" => {
                                        // Intentionally never respond to exercise client RPC timeout cleanup.
                                    }
                                    "devices.revoke" => {
                                        // Simulate immediate server-side revocation close code 3.
                                        conn.close(VarInt::from_u32(CLOSE_REVOKED), b"revoked");
                                        break;
                                    }
                                    _ => {
                                        let _ = write_control_frame(
                                            &mut send,
                                            &ControlFrame::Response(RpcResponse::ok(
                                                req.id,
                                                json!({
                                                    "echo_method": req.method,
                                                    "echo_params": req.params,
                                                }),
                                            )),
                                        )
                                        .await;
                                    }
                                }
                            }

                            dg_task.abort();
                        }
                        _ => {
                            conn.close(VarInt::from_u32(CLOSE_UNAUTHORIZED), b"unauthorized");
                        }
                    }
                });
            }
            server_ep.close().await;
        });

        let callbacks = RecordingCallbacks::new();
        let mut cfg = ClientConfig::local_only();
        cfg.rpc_timeout_ms = 250;
        let id = ClientIdentity::generate().unwrap();
        let client = PaceClientCore::new(id, cfg, Some(callbacks.clone())).unwrap();

        // 0. Bad pairing token fails cleanly with PairingFailed and returns to Disconnected.
        let bad_uri = build_loopback_pairing_uri(&server_addr, "wrong_token");
        let bad_pair = client
            .pair_with_qr(&bad_uri, "Pixel 9 Pro")
            .await
            .unwrap_err();
        assert!(
            matches!(bad_pair, ClientError::PairingFailed(_)),
            "expected PairingFailed, got {bad_pair:?}"
        );
        assert_eq!(client.state(), ConnectionState::Disconnected);

        // 1. Pair with QR URI.
        let paired = client
            .pair_with_qr(&pairing_uri, "Pixel 9 Pro")
            .await
            .expect("pairing should succeed");
        assert_eq!(paired.device_id, "dev_test_001");
        assert_eq!(paired.host_name, "loopback-host");
        assert_eq!(paired.host_endpoint_id, server_addr.id.to_string());
        assert!(!paired.direct_addrs.is_empty());
        assert!(paired.paired_at_ms > 0);
        assert_eq!(client.state(), ConnectionState::Disconnected);

        // 2. Connect with AuthHello.
        client
            .connect(&paired, true)
            .await
            .expect("connect should succeed");
        assert_eq!(client.state(), ConnectionState::Connected);

        // 3. Exercise all 17 typed RPC wrappers and verify exact host wire shapes.
        assert_eq!(
            client.get_snapshot().await.unwrap()["echo_method"],
            "host.get_snapshot"
        );
        assert_eq!(
            client.list_devices().await.unwrap()["echo_method"],
            "devices.list"
        );
        assert_eq!(
            client.list_keys().await.unwrap()["echo_method"],
            "keys.list"
        );
        let set_key = client
            .set_api_key("openrouter", "sk-or-v1-test", false)
            .await
            .unwrap();
        assert_eq!(set_key["echo_method"], "keys.set");
        assert_eq!(
            set_key["echo_params"],
            json!({
                "provider": "openrouter",
                "api_key": "sk-or-v1-test",
                "validate": false,
            })
        );
        let del_key = client.delete_api_key("openrouter").await.unwrap();
        assert_eq!(del_key["echo_method"], "keys.delete");
        assert_eq!(del_key["echo_params"], json!({ "provider": "openrouter" }));

        let catalog = client.get_models_catalog().await.unwrap();
        assert_eq!(catalog["echo_method"], "models.catalog");
        assert_eq!(catalog["echo_params"], json!({ "refresh_live": false }));

        let browse = client
            .browse_workspaces(Some("/home/user/work"))
            .await
            .unwrap();
        assert_eq!(browse["echo_method"], "workspaces.browse");
        assert_eq!(browse["echo_params"], json!({ "path": "/home/user/work" }));

        let apply = client
            .apply_config(json!({ "listening_mode": "wake-window" }))
            .await
            .unwrap();
        assert_eq!(apply["echo_method"], "config.apply");
        assert_eq!(
            apply["echo_params"],
            json!({ "listening_mode": "wake-window" })
        );

        let ensure = client
            .ensure_assets(Some(&["pocket-tts".to_string()]))
            .await
            .unwrap();
        assert_eq!(ensure["echo_method"], "assets.ensure");
        assert_eq!(
            ensure["echo_params"],
            json!({ "asset_ids": ["pocket-tts"] })
        );

        let cancel_dl = client.cancel_assets(Some("dl_123")).await.unwrap();
        assert_eq!(cancel_dl["echo_method"], "assets.cancel");
        assert_eq!(cancel_dl["echo_params"], json!({ "job_id": "dl_123" }));

        let voice = client
            .set_voice_state(VoiceAction::BargeInStop)
            .await
            .unwrap();
        assert_eq!(voice["echo_method"], "voice.set_state");
        assert_eq!(voice["echo_params"], json!({ "state": "barge_in_stop" }));

        let mode = client
            .set_listening_mode(ListeningMode::VoiceprintSmart)
            .await
            .unwrap();
        assert_eq!(mode["echo_method"], "voice.set_mode");
        assert_eq!(mode["echo_params"], json!({ "mode": "voiceprint-smart" }));

        let enroll_start = client.start_enrollment(Some("owner")).await.unwrap();
        assert_eq!(enroll_start["echo_method"], "voice.enroll.start");
        assert_eq!(enroll_start["echo_params"], json!({ "profile": "owner" }));

        let enroll_cancel = client.cancel_enrollment().await.unwrap();
        assert_eq!(enroll_cancel["echo_method"], "voice.enroll.cancel");

        let enroll_reset = client.reset_enrollment(None).await.unwrap();
        assert_eq!(enroll_reset["echo_method"], "voice.enroll.reset");
        assert_eq!(enroll_reset["echo_params"], json!({}));

        let approval = client
            .respond_approval("th_42", "req_99", ApprovalAction::Accept)
            .await
            .unwrap();
        assert_eq!(approval["echo_method"], "approval.respond");
        assert_eq!(
            approval["echo_params"],
            json!({
                "thread_id": "th_42",
                "request_id": "req_99",
                "decision": "accept",
            })
        );

        // 4. Verify RPC timeout cleans up pending_rpcs map without leaking.
        let timeout_err = client.call_rpc("test.hang", json!({})).await.unwrap_err();
        assert!(matches!(
            timeout_err,
            ClientError::Timeout { ref method, timeout_ms: 250 } if method == "test.hang"
        ));
        {
            let active = client.shared.active_session().unwrap();
            assert!(
                active.pending_rpcs.lock().unwrap().waiters.is_empty(),
                "pending_rpcs must be empty after timeout"
            );
        }

        // 5. Verify uplink audio datagrams carry client_ns_active toggle & downlink decodes.
        let pcm48 = sine_pcm16(48_000, 440.0, 0);
        client.set_client_ns_active(true);
        client.push_capture_pcm16(48_000, &pcm48).unwrap();
        client.set_client_ns_active(false);
        client.push_capture_pcm16(48_000, &pcm48).unwrap();
        assert_eq!(client.audio_stats().uplink_frames_sent, 2);

        // Wait briefly for datagrams and server event to arrive over loopback.
        tokio::time::sleep(Duration::from_millis(80)).await;
        assert!(
            callbacks
                .events()
                .iter()
                .any(|ev| ev.event == "voice.state"),
            "expected server-pushed voice.state event"
        );
        {
            let flags = recorded_uplink_flags.lock().unwrap();
            assert!(
                flags.contains(&AUDIO_FLAG_CLIENT_NS_ACTIVE),
                "expected uplink datagram with AUDIO_FLAG_CLIENT_NS_ACTIVE set"
            );
            assert!(
                flags.contains(&0),
                "expected uplink datagram with AUDIO_FLAG_CLIENT_NS_ACTIVE cleared"
            );
        }

        assert!(client.audio_stats().downlink_frames_received >= 2);
        let played = client.poll_playback_pcm16().unwrap();
        assert_eq!(played.len(), ClientOpusDownlink::FRAME_SAMPLES);
        assert!(
            played.iter().any(|&s| s != 0),
            "expected non-silent decoded downlink playback audio"
        );

        // 6. Trigger close code CLOSE_REVOKED (3) -> pending RPC fails with Revoked + state == Revoked.
        let rev_err = client.revoke_device("dev_test_001").await.unwrap_err();
        assert!(
            matches!(rev_err, ClientError::Revoked),
            "expected ClientError::Revoked, got {rev_err:?}"
        );
        assert_eq!(client.state(), ConnectionState::Revoked);
        assert!(callbacks.states().contains(&ConnectionState::Revoked));

        client.disconnect().await;
        assert_eq!(client.state(), ConnectionState::Disconnected);

        server_cancel.cancel();
        let _ = tokio::time::timeout(Duration::from_secs(2), server_task).await;
    }

    #[tokio::test]
    async fn stale_session_teardown_never_clobbers_newer_session_or_state() {
        ensure_rustls_crypto_provider();

        let server_ep = Endpoint::builder(presets::Minimal)
            .alpns(vec![PACE_APP_ALPN.to_vec()])
            .relay_mode(RelayMode::Disabled)
            .bind()
            .await
            .unwrap();
        let server_addr = server_ep.addr();
        let server_cancel = CancellationToken::new();
        let task_cancel = server_cancel.clone();

        let server_task = tokio::spawn(async move {
            loop {
                let incoming = tokio::select! {
                    biased;
                    _ = task_cancel.cancelled() => break,
                    inc = server_ep.accept() => match inc {
                        Some(i) => i,
                        None => break,
                    }
                };
                if let Ok(conn) = incoming.await {
                    tokio::spawn(async move {
                        if let Ok((mut send, mut recv)) = conn.accept_bi().await
                            && let Ok(ControlFrame::AuthHello { .. }) =
                                read_control_frame(&mut recv).await
                        {
                            let _ = write_control_frame(
                                &mut send,
                                &ControlFrame::AuthOk {
                                    device_id: "dev_gen".to_string(),
                                    host_name: "gen-host".to_string(),
                                },
                            )
                            .await;
                            // Hold connection open until peer disconnects.
                            while let Ok(ControlFrame::Request(req)) =
                                read_control_frame(&mut recv).await
                            {
                                let _ = write_control_frame(
                                    &mut send,
                                    &ControlFrame::Response(RpcResponse::ok(
                                        req.id,
                                        json!({ "ok": true }),
                                    )),
                                )
                                .await;
                            }
                        }
                    });
                }
            }
            server_ep.close().await;
        });

        let id = ClientIdentity::generate().unwrap();
        let callbacks = RecordingCallbacks::new();
        let client =
            PaceClientCore::new(id, ClientConfig::local_only(), Some(callbacks.clone())).unwrap();

        let host = PairedHostRecord {
            host_endpoint_id: server_addr.id.to_string(),
            device_id: "dev_gen".to_string(),
            host_name: "gen-host".to_string(),
            relay_url: None,
            direct_addrs: server_addr
                .ip_addrs()
                .filter(|a| !a.ip().is_unspecified())
                .map(ToString::to_string)
                .collect(),
            paired_at_ms: now_epoch_ms(),
        };

        // Connect generation 1, capture Arc<ActiveSession>, then reconnect to generation 2.
        client.connect(&host, false).await.unwrap();
        let stale_session = client.shared.active_session().unwrap();
        let stale_gen = stale_session.generation;

        client.connect(&host, false).await.unwrap();
        let live_session = client.shared.active_session().unwrap();
        assert!(live_session.generation > stale_gen);
        assert_eq!(client.state(), ConnectionState::Connected);

        // Simulate a late teardown firing for the stale generation 1 session.
        stale_session
            .explicit_disconnect
            .store(false, Ordering::SeqCst);
        stale_session
            .teardown_started
            .store(false, Ordering::SeqCst);
        teardown_session(
            &client.shared,
            &stale_session,
            Some("stale disconnect".to_string()),
        )
        .await;

        // Live generation 2 session and Connected state MUST remain intact and usable.
        assert_eq!(client.state(), ConnectionState::Connected);
        assert_eq!(
            client.shared.active_session().unwrap().generation,
            live_session.generation
        );
        let resp = client.get_snapshot().await.unwrap();
        assert_eq!(resp["ok"], true);

        // Disconnect drains any pending RPC cleanly.
        let (tx, rx) = oneshot::channel::<RpcOutcome>();
        live_session
            .pending_rpcs
            .lock()
            .unwrap()
            .waiters
            .insert("manual_pending".to_string(), tx);
        client.disconnect().await;
        assert!(matches!(
            rx.await,
            Ok(RpcOutcome::Disconnected { revoked: false })
        ));
        {
            let pending = live_session.pending_rpcs.lock().unwrap();
            assert!(pending.waiters.is_empty());
            assert_eq!(pending.closed, Some(false));
        }

        server_cancel.cancel();
        let _ = tokio::time::timeout(Duration::from_secs(2), server_task).await;
    }

    #[test]
    fn poll_playback_handles_empty_non_eot_and_corrupt_opus_payloads() {
        let id = ClientIdentity::generate().unwrap();
        let client = PaceClientCore::new(id, ClientConfig::local_only(), None).unwrap();

        let mut enc = ClientOpusUplink::new(16_000).unwrap();
        let valid_payload = enc.encode_20ms(&sine_pcm16(16_000, 440.0, 0)).unwrap();

        {
            let mut jb = client.shared.jitter_buffer.lock().unwrap();
            // seq 0: empty non-EOT payload
            jb.push_at(0, 0, AUDIO_FLAG_DOWNLINK, Vec::new(), 1_000);
            // seq 1: corrupt/unparseable Opus bytes
            jb.push_at(1, 20, AUDIO_FLAG_DOWNLINK, vec![0xFF, 0x00, 0xFE], 1_020);
            // seq 2: valid Opus frame immediately after corrupt packets
            jb.push_at(
                2,
                40,
                AUDIO_FLAG_DOWNLINK | AUDIO_FLAG_END_OF_TURN,
                valid_payload,
                1_040,
            );
        }

        // Empty non-EOT payload yields 480 silence samples without aborting.
        let frame0 = client.poll_playback_pcm16().unwrap();
        assert_eq!(frame0.len(), ClientOpusDownlink::FRAME_SAMPLES);
        assert!(frame0.iter().all(|&s| s == 0));

        // Corrupt Opus bytes yield 480 silence samples without aborting.
        let frame1 = client.poll_playback_pcm16().unwrap();
        assert_eq!(frame1.len(), ClientOpusDownlink::FRAME_SAMPLES);
        assert!(frame1.iter().all(|&s| s == 0));

        // Subsequent valid frame still decodes into non-zero PCM16 audio.
        let frame2 = client.poll_playback_pcm16().unwrap();
        assert_eq!(frame2.len(), ClientOpusDownlink::FRAME_SAMPLES);
        assert!(
            frame2.iter().any(|&s| s != 0),
            "expected valid frame after corrupt packet to decode cleanly"
        );
    }

    #[tokio::test]
    async fn call_rpc_during_or_after_session_close_fails_immediately_not_timeout() {
        ensure_rustls_crypto_provider();

        let server_ep = Endpoint::builder(presets::Minimal)
            .alpns(vec![PACE_APP_ALPN.to_vec()])
            .relay_mode(RelayMode::Disabled)
            .bind()
            .await
            .unwrap();
        let server_addr = server_ep.addr();
        let server_cancel = CancellationToken::new();
        let task_cancel = server_cancel.clone();

        let server_task = tokio::spawn(async move {
            loop {
                let incoming = tokio::select! {
                    biased;
                    _ = task_cancel.cancelled() => break,
                    inc = server_ep.accept() => match inc {
                        Some(i) => i,
                        None => break,
                    }
                };
                if let Ok(conn) = incoming.await {
                    tokio::spawn(async move {
                        if let Ok((mut send, mut recv)) = conn.accept_bi().await
                            && let Ok(ControlFrame::AuthHello { .. }) =
                                read_control_frame(&mut recv).await
                        {
                            let _ = write_control_frame(
                                &mut send,
                                &ControlFrame::AuthOk {
                                    device_id: "dev_close".to_string(),
                                    host_name: "close-host".to_string(),
                                },
                            )
                            .await;
                            let _ =
                                tokio::time::timeout(Duration::from_secs(5), conn.closed()).await;
                        }
                    });
                }
            }
            server_ep.close().await;
        });

        let id = ClientIdentity::generate().unwrap();
        let callbacks = RecordingCallbacks::new();
        // Long RPC timeout (5 s) so a bug that hangs until timeout is immediately caught.
        let mut cfg = ClientConfig::local_only();
        cfg.rpc_timeout_ms = 5_000;
        let client = PaceClientCore::new(id, cfg, Some(callbacks.clone())).unwrap();

        let host = PairedHostRecord {
            host_endpoint_id: server_addr.id.to_string(),
            device_id: "dev_close".to_string(),
            host_name: "close-host".to_string(),
            relay_url: None,
            direct_addrs: server_addr
                .ip_addrs()
                .filter(|a| !a.ip().is_unspecified())
                .map(ToString::to_string)
                .collect(),
            paired_at_ms: now_epoch_ms(),
        };

        client.connect(&host, false).await.unwrap();
        let session = client.shared.active_session().unwrap();

        // 1. Simulate closed session while still referenced in `shared.session` (race window):
        //    `call_rpc` must see `pending_rpcs.closed == Some(true)` and return `Revoked` immediately.
        session.drain_pending_rpcs(true);
        let started = std::time::Instant::now();
        let err = client
            .call_rpc("host.get_snapshot", json!({}))
            .await
            .unwrap_err();
        assert!(
            matches!(err, ClientError::Revoked),
            "expected immediate Revoked on closed session, got {err:?}"
        );
        assert!(
            started.elapsed() < Duration::from_millis(500),
            "call_rpc should not wait for timeout: {:?}",
            started.elapsed()
        );
        assert!(session.pending_rpcs.lock().unwrap().waiters.is_empty());

        // 2. Reconnect while in Revoked state: must not emit spurious Disconnected before Connecting.
        client.shared.advance_state(ConnectionState::Revoked);
        callbacks.states.lock().unwrap().clear();
        client.connect(&host, false).await.unwrap();
        let transitions = callbacks.states();
        assert_eq!(
            transitions,
            vec![ConnectionState::Connecting, ConnectionState::Connected],
            "reconnect from Revoked must not emit spurious Disconnected"
        );

        // 3. Explicit disconnect while an RPC is in-flight fails immediately with NotConnected.
        let rpc_fut = client.call_rpc("host.get_snapshot", json!({}));
        let disconnect_fut = async {
            tokio::time::sleep(Duration::from_millis(20)).await;
            client.disconnect().await;
        };
        let started_disc = std::time::Instant::now();
        let (rpc_res, ()) = tokio::join!(rpc_fut, disconnect_fut);
        assert!(
            matches!(rpc_res, Err(ClientError::NotConnected)),
            "expected immediate NotConnected on disconnect, got {rpc_res:?}"
        );
        assert!(
            started_disc.elapsed() < Duration::from_secs(1),
            "in-flight call_rpc should resolve immediately on disconnect: {:?}",
            started_disc.elapsed()
        );

        server_cancel.cancel();
        let _ = tokio::time::timeout(Duration::from_secs(2), server_task).await;
    }

    #[tokio::test]
    async fn notify_network_change_is_safe_disconnected_and_keeps_session_alive() {
        ensure_rustls_crypto_provider();

        let id = ClientIdentity::generate().unwrap();
        let callbacks = RecordingCallbacks::new();
        let client =
            PaceClientCore::new(id, ClientConfig::local_only(), Some(callbacks.clone())).unwrap();

        // 1. Disconnected call is an idempotent no-op leaving state Disconnected.
        assert_eq!(client.state(), ConnectionState::Disconnected);
        client.notify_network_change().await;
        assert_eq!(client.state(), ConnectionState::Disconnected);

        // 2. Spin up a loopback mock host matching existing tests in this module.
        let server_ep = Endpoint::builder(presets::Minimal)
            .alpns(vec![PACE_APP_ALPN.to_vec()])
            .relay_mode(RelayMode::Disabled)
            .bind()
            .await
            .unwrap();
        let server_addr = server_ep.addr();
        let server_cancel = CancellationToken::new();
        let task_cancel = server_cancel.clone();

        let server_task = tokio::spawn(async move {
            loop {
                let incoming = tokio::select! {
                    biased;
                    _ = task_cancel.cancelled() => break,
                    inc = server_ep.accept() => match inc {
                        Some(i) => i,
                        None => break,
                    }
                };
                if let Ok(conn) = incoming.await {
                    tokio::spawn(async move {
                        if let Ok((mut send, mut recv)) = conn.accept_bi().await
                            && let Ok(ControlFrame::AuthHello { .. }) =
                                read_control_frame(&mut recv).await
                        {
                            let _ = write_control_frame(
                                &mut send,
                                &ControlFrame::AuthOk {
                                    device_id: "dev_netchg".to_string(),
                                    host_name: "netchg-host".to_string(),
                                },
                            )
                            .await;
                            while let Ok(ControlFrame::Request(req)) =
                                read_control_frame(&mut recv).await
                            {
                                let _ = write_control_frame(
                                    &mut send,
                                    &ControlFrame::Response(RpcResponse::ok(
                                        req.id,
                                        json!({ "echo_method": req.method }),
                                    )),
                                )
                                .await;
                            }
                        }
                    });
                }
            }
            server_ep.close().await;
        });

        let host = PairedHostRecord {
            host_endpoint_id: server_addr.id.to_string(),
            device_id: "dev_netchg".to_string(),
            host_name: "netchg-host".to_string(),
            relay_url: None,
            direct_addrs: server_addr
                .ip_addrs()
                .filter(|a| !a.ip().is_unspecified())
                .map(ToString::to_string)
                .collect(),
            paired_at_ms: now_epoch_ms(),
        };

        client.connect(&host, false).await.unwrap();
        assert_eq!(client.state(), ConnectionState::Connected);

        // 3. Network change while connected keeps session alive for RPCs and audio datagrams.
        client.notify_network_change().await;
        assert_eq!(client.state(), ConnectionState::Connected);

        let snap = client
            .get_snapshot()
            .await
            .expect("get_snapshot should succeed after notify_network_change");
        assert_eq!(snap["echo_method"], "host.get_snapshot");

        let pcm48 = sine_pcm16(48_000, 440.0, 0);
        client
            .push_capture_pcm16(48_000, &pcm48)
            .expect("push_capture_pcm16 should succeed after notify_network_change");
        assert_eq!(client.audio_stats().uplink_frames_sent, 1);

        client.disconnect().await;
        assert_eq!(client.state(), ConnectionState::Disconnected);

        server_cancel.cancel();
        let _ = tokio::time::timeout(Duration::from_secs(2), server_task).await;
    }

    #[tokio::test]
    async fn hardware_dsp_persists_across_rate_change_and_signals_hw_ns_on_wire() {
        ensure_rustls_crypto_provider();

        let id = ClientIdentity::generate().unwrap();
        let client = PaceClientCore::new(id, ClientConfig::local_only(), None).unwrap();
        client.set_hardware_dsp_active(true, false, true);

        let server_ep = Endpoint::builder(presets::Minimal)
            .alpns(vec![PACE_APP_ALPN.to_vec()])
            .relay_mode(RelayMode::Disabled)
            .bind()
            .await
            .unwrap();
        let server_addr = server_ep.addr();
        let (hello_tx, hello_rx) = oneshot::channel::<bool>();
        let (flags_tx, flags_rx) = oneshot::channel::<u8>();

        let server_task = tokio::spawn(async move {
            if let Some(inc) = server_ep.accept().await
                && let Ok(conn) = inc.await
                && let Ok((mut send, mut recv)) = conn.accept_bi().await
                && let Ok(ControlFrame::AuthHello {
                    client_ns_active, ..
                }) = read_control_frame(&mut recv).await
            {
                let _ = hello_tx.send(client_ns_active);
                let _ = write_control_frame(
                    &mut send,
                    &ControlFrame::AuthOk {
                        device_id: "dev_hwdsp".to_string(),
                        host_name: "hwdsp-host".to_string(),
                    },
                )
                .await;
                if let Ok(dgram) = conn.read_datagram().await
                    && let Ok((hdr, _)) = AudioDatagramHeader::decode(&dgram)
                {
                    let _ = flags_tx.send(hdr.flags);
                }
            }
            server_ep.close().await;
        });

        let host = PairedHostRecord {
            host_endpoint_id: server_addr.id.to_string(),
            device_id: "dev_hwdsp".to_string(),
            host_name: "hwdsp-host".to_string(),
            relay_url: None,
            direct_addrs: server_addr
                .ip_addrs()
                .filter(|a| !a.ip().is_unspecified())
                .map(ToString::to_string)
                .collect(),
            paired_at_ms: now_epoch_ms(),
        };

        // Connect with client_ns_active = false while hardware NS is stuck active.
        client.connect(&host, false).await.unwrap();
        let seen_hello_ns = tokio::time::timeout(Duration::from_secs(2), hello_rx)
            .await
            .unwrap()
            .unwrap();
        assert!(
            seen_hello_ns,
            "AuthHello must report client_ns_active=true when hardware NS is active"
        );

        // Switch capture rate 48 kHz -> 16 kHz and verify hardware DSP state is preserved
        // and uplink datagram carries AUDIO_FLAG_CLIENT_NS_ACTIVE.
        let pcm16 = sine_pcm16(16_000, 440.0, 0);
        client.push_capture_pcm16(16_000, &pcm16).unwrap();

        let stats = client.audio_stats();
        assert_eq!(stats.capture_sample_rate_hz, 16_000);
        assert!(!stats.software_aec_active);
        assert!(stats.software_agc_active);
        assert!(!stats.software_ns_active);

        let wire_flags = tokio::time::timeout(Duration::from_secs(2), flags_rx)
            .await
            .unwrap()
            .unwrap();
        assert_ne!(
            wire_flags & AUDIO_FLAG_CLIENT_NS_ACTIVE,
            0,
            "uplink datagram must carry AUDIO_FLAG_CLIENT_NS_ACTIVE when hardware NS is active"
        );

        client.disconnect().await;
        let _ = tokio::time::timeout(Duration::from_secs(2), server_task).await;
    }
}
