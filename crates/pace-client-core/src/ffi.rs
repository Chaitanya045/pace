//! Android-only UniFFI 0.33 Kotlin bindings for `pace-client-core`.

use crate::client::{
    ApprovalAction, AudioStatsSnapshot, ClientConfig, ClientError, ConnectionState, ListeningMode,
    PaceClientCallbacks, PaceClientCore, VoiceAction,
};
use crate::identity::{ClientIdentity, PairedHostRecord, ParsedPairingUri};
use crate::protocol::RpcEvent;
use serde_json::Value;
use std::sync::Arc;

#[derive(Debug, thiserror::Error, uniffi::Error)]
pub enum PaceClientError {
    #[error("invalid input: {detail}")]
    InvalidInput { detail: String },
    #[error("client is not connected")]
    NotConnected,
    #[error("device has been revoked by host")]
    Revoked,
    #[error("pairing failed: {detail}")]
    PairingFailed { detail: String },
    #[error("authentication failed: {detail}")]
    AuthFailed { detail: String },
    #[error("RPC request timed out after {timeout_ms} ms: {method}")]
    Timeout { method: String, timeout_ms: u64 },
    #[error("RPC error ({code}): {detail}")]
    Rpc { code: String, detail: String },
    #[error("transport error: {detail}")]
    Transport { detail: String },
    #[error("audio error: {detail}")]
    Audio { detail: String },
    #[error("internal error: {detail}")]
    Internal { detail: String },
}

impl From<ClientError> for PaceClientError {
    fn from(err: ClientError) -> Self {
        match err {
            ClientError::InvalidInput(detail) => Self::InvalidInput { detail },
            ClientError::NotConnected => Self::NotConnected,
            ClientError::Revoked => Self::Revoked,
            ClientError::PairingFailed(detail) => Self::PairingFailed { detail },
            ClientError::AuthFailed(detail) => Self::AuthFailed { detail },
            ClientError::Timeout { method, timeout_ms } => Self::Timeout { method, timeout_ms },
            ClientError::Rpc { code, message } => Self::Rpc {
                code,
                detail: message,
            },
            ClientError::Transport(detail) => Self::Transport { detail },
            ClientError::Audio(detail) => Self::Audio { detail },
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Enum)]
pub enum ConnectionStateFfi {
    Disconnected,
    Connecting,
    Pairing,
    Connected,
    Revoked,
}

impl From<ConnectionState> for ConnectionStateFfi {
    fn from(state: ConnectionState) -> Self {
        match state {
            ConnectionState::Disconnected => Self::Disconnected,
            ConnectionState::Connecting => Self::Connecting,
            ConnectionState::Pairing => Self::Pairing,
            ConnectionState::Connected => Self::Connected,
            ConnectionState::Revoked => Self::Revoked,
        }
    }
}

/// Permitted approval actions for `approval.respond`.
///
/// Strictly limited to single-request accept or decline (no always/session grants).
#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Enum)]
pub enum ApprovalActionFfi {
    Accept,
    Decline,
}

impl From<ApprovalActionFfi> for ApprovalAction {
    fn from(action: ApprovalActionFfi) -> Self {
        match action {
            ApprovalActionFfi::Accept => Self::Accept,
            ApprovalActionFfi::Decline => Self::Decline,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Enum)]
pub enum VoiceActionFfi {
    Listen,
    Standby,
    Mute,
    Unmute,
    BargeInStop,
}

impl From<VoiceActionFfi> for VoiceAction {
    fn from(action: VoiceActionFfi) -> Self {
        match action {
            VoiceActionFfi::Listen => Self::Listen,
            VoiceActionFfi::Standby => Self::Standby,
            VoiceActionFfi::Mute => Self::Mute,
            VoiceActionFfi::Unmute => Self::Unmute,
            VoiceActionFfi::BargeInStop => Self::BargeInStop,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Enum)]
pub enum ListeningModeFfi {
    VoiceprintSmart,
    WakeWindow,
    OpenFiltered,
}

impl From<ListeningModeFfi> for ListeningMode {
    fn from(mode: ListeningModeFfi) -> Self {
        match mode {
            ListeningModeFfi::VoiceprintSmart => Self::VoiceprintSmart,
            ListeningModeFfi::WakeWindow => Self::WakeWindow,
            ListeningModeFfi::OpenFiltered => Self::OpenFiltered,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct PairedHostInfo {
    pub host_endpoint_id: String,
    pub device_id: String,
    pub host_name: String,
    pub relay_url: Option<String>,
    pub direct_addrs: Vec<String>,
    pub paired_at_ms: i64,
}

impl From<PairedHostRecord> for PairedHostInfo {
    fn from(rec: PairedHostRecord) -> Self {
        Self {
            host_endpoint_id: rec.host_endpoint_id,
            device_id: rec.device_id,
            host_name: rec.host_name,
            relay_url: rec.relay_url,
            direct_addrs: rec.direct_addrs,
            paired_at_ms: rec.paired_at_ms,
        }
    }
}

impl From<PairedHostInfo> for PairedHostRecord {
    fn from(info: PairedHostInfo) -> Self {
        Self {
            host_endpoint_id: info.host_endpoint_id,
            device_id: info.device_id,
            host_name: info.host_name,
            relay_url: info.relay_url,
            direct_addrs: info.direct_addrs,
            paired_at_ms: info.paired_at_ms,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct PairingPreview {
    pub host_endpoint_id: String,
    pub relay_url: Option<String>,
    pub direct_addrs: Vec<String>,
    pub is_manual_code: bool,
}

#[derive(Debug, Clone, PartialEq, uniffi::Record)]
pub struct AudioStatsFfi {
    pub jitter_ms: f64,
    pub target_delay_ms: u32,
    pub buffered_frames: u32,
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

impl From<AudioStatsSnapshot> for AudioStatsFfi {
    fn from(s: AudioStatsSnapshot) -> Self {
        Self {
            jitter_ms: s.jitter_ms,
            target_delay_ms: s.target_delay_ms,
            buffered_frames: s.buffered_frames.min(u32::MAX as usize) as u32,
            packets_received: s.packets_received,
            packets_lost: s.packets_lost,
            packets_dropped_late: s.packets_dropped_late,
            packets_dropped_overflow: s.packets_dropped_overflow,
            plc_frames: s.plc_frames,
            fec_recovered: s.fec_recovered,
            uplink_frames_sent: s.uplink_frames_sent,
            downlink_frames_received: s.downlink_frames_received,
            client_ns_active: s.client_ns_active,
            software_aec_active: s.software_aec_active,
            software_agc_active: s.software_agc_active,
            software_ns_active: s.software_ns_active,
            stream_delay_ms: s.stream_delay_ms,
            capture_sample_rate_hz: s.capture_sample_rate_hz,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct PaceClientConfigFfi {
    pub capture_sample_rate_hz: u32,
    pub use_n0_discovery: bool,
    pub relay_url: Option<String>,
    pub rpc_timeout_ms: u64,
}

impl From<PaceClientConfigFfi> for ClientConfig {
    fn from(cfg: PaceClientConfigFfi) -> Self {
        Self {
            capture_sample_rate_hz: cfg.capture_sample_rate_hz,
            use_n0_discovery: cfg.use_n0_discovery,
            relay_url: cfg.relay_url,
            rpc_timeout_ms: cfg.rpc_timeout_ms,
        }
    }
}

#[uniffi::export(foreign)]
pub trait PaceEventListener: Send + Sync {
    fn on_connection_state_changed(&self, state: ConnectionStateFfi);
    fn on_event_json(&self, event_name: String, data_json: String);
    fn on_error(&self, message: String);
}

struct ListenerAdapter {
    listener: Arc<dyn PaceEventListener>,
}

impl PaceClientCallbacks for ListenerAdapter {
    fn on_connection_state_changed(&self, state: ConnectionState) {
        self.listener.on_connection_state_changed(state.into());
    }

    fn on_event(&self, event: RpcEvent) {
        let data_json = serde_json::to_string(&event.data).unwrap_or_else(|_| "null".to_string());
        self.listener.on_event_json(event.event, data_json);
    }

    fn on_error(&self, message: String) {
        self.listener.on_error(message);
    }
}

fn wrap_listener(
    listener: Option<Arc<dyn PaceEventListener>>,
) -> Option<Arc<dyn PaceClientCallbacks>> {
    listener.map(|l| Arc::new(ListenerAdapter { listener: l }) as Arc<dyn PaceClientCallbacks>)
}

fn serialize_rpc_result(res: Result<Value, ClientError>) -> Result<String, PaceClientError> {
    let value = res.map_err(PaceClientError::from)?;
    serde_json::to_string(&value).map_err(|e| PaceClientError::Internal {
        detail: format!("Failed to serialize RPC response JSON: {e}"),
    })
}

fn looks_like_manual_code(token: &str) -> bool {
    let cleaned: String = token.chars().filter(|c| !matches!(c, '-' | ' ')).collect();
    cleaned.len() == 6 && cleaned.chars().all(|c| c.is_ascii_alphanumeric())
}

/// Generates a new 32-byte Ed25519 client identity secret key encoded as 64 lowercase hex chars.
#[uniffi::export]
pub fn generate_client_secret_key() -> Result<String, PaceClientError> {
    let identity = ClientIdentity::generate().map_err(|e| PaceClientError::Internal {
        detail: e.to_string(),
    })?;
    Ok(identity.secret_key_hex())
}

/// Parses and validates a `pace://p1?...` pairing URI and returns a safe preview without the token.
#[uniffi::export]
pub fn parse_pairing_qr(uri: String) -> Result<PairingPreview, PaceClientError> {
    let parsed = ParsedPairingUri::parse(&uri).map_err(|e| PaceClientError::InvalidInput {
        detail: e.to_string(),
    })?;
    Ok(PairingPreview {
        host_endpoint_id: parsed.endpoint_id.to_string(),
        relay_url: parsed.relay_url.map(|u| u.to_string()),
        direct_addrs: parsed
            .direct_addrs
            .into_iter()
            .map(|a| a.to_string())
            .collect(),
        is_manual_code: looks_like_manual_code(&parsed.token),
    })
}

#[derive(uniffi::Object)]
pub struct PaceClient {
    inner: PaceClientCore,
}

#[uniffi::export]
impl PaceClient {
    #[uniffi::constructor]
    pub fn new(
        secret_key_hex: String,
        config: PaceClientConfigFfi,
        listener: Option<Arc<dyn PaceEventListener>>,
    ) -> Result<Arc<Self>, PaceClientError> {
        let identity = ClientIdentity::from_secret_key_hex(&secret_key_hex).map_err(|_| {
            PaceClientError::InvalidInput {
                detail: "Invalid client secret key hex: expected 64 hex characters".to_string(),
            }
        })?;
        let inner = PaceClientCore::new(identity, config.into(), wrap_listener(listener))
            .map_err(PaceClientError::from)?;
        Ok(Arc::new(Self { inner }))
    }

    pub fn set_listener(&self, listener: Option<Arc<dyn PaceEventListener>>) {
        self.inner.set_callbacks(wrap_listener(listener));
    }

    pub fn state(&self) -> ConnectionStateFfi {
        self.inner.state().into()
    }

    pub fn endpoint_id(&self) -> String {
        self.inner.endpoint_id()
    }

    pub fn push_capture_pcm16(
        &self,
        sample_rate_hz: u32,
        pcm16: Vec<i16>,
    ) -> Result<(), PaceClientError> {
        self.inner
            .push_capture_pcm16(sample_rate_hz, &pcm16)
            .map_err(PaceClientError::from)
    }

    pub fn poll_playback_pcm16(&self) -> Result<Vec<i16>, PaceClientError> {
        self.inner
            .poll_playback_pcm16()
            .map_err(PaceClientError::from)
    }

    pub fn set_stream_delay_ms(&self, delay_ms: i32) -> Result<(), PaceClientError> {
        self.inner
            .set_stream_delay_ms(delay_ms)
            .map_err(PaceClientError::from)
    }

    pub fn set_client_ns_active(&self, active: bool) {
        self.inner.set_client_ns_active(active);
    }

    pub fn set_hardware_dsp_active(&self, aec_active: bool, agc_active: bool, ns_active: bool) {
        self.inner
            .set_hardware_dsp_active(aec_active, agc_active, ns_active);
    }

    pub fn audio_stats(&self) -> AudioStatsFfi {
        self.inner.audio_stats().into()
    }
}

#[uniffi::export(async_runtime = "tokio")]
impl PaceClient {
    pub async fn pair_with_qr(
        &self,
        pairing_uri: String,
        device_name: String,
    ) -> Result<PairedHostInfo, PaceClientError> {
        self.inner
            .pair_with_qr(&pairing_uri, &device_name)
            .await
            .map(PairedHostInfo::from)
            .map_err(PaceClientError::from)
    }

    pub async fn connect(
        &self,
        host: PairedHostInfo,
        client_ns_active: bool,
    ) -> Result<(), PaceClientError> {
        let record: PairedHostRecord = host.into();
        self.inner
            .connect(&record, client_ns_active)
            .await
            .map_err(PaceClientError::from)
    }

    pub async fn disconnect(&self) {
        self.inner.disconnect().await;
    }

    pub async fn notify_network_change(&self) {
        self.inner.notify_network_change().await;
    }

    pub async fn get_snapshot_json(&self) -> Result<String, PaceClientError> {
        serialize_rpc_result(self.inner.get_snapshot().await)
    }

    pub async fn list_devices_json(&self) -> Result<String, PaceClientError> {
        serialize_rpc_result(self.inner.list_devices().await)
    }

    pub async fn revoke_device_json(&self, device_id: String) -> Result<String, PaceClientError> {
        serialize_rpc_result(self.inner.revoke_device(&device_id).await)
    }

    pub async fn list_keys_json(&self) -> Result<String, PaceClientError> {
        serialize_rpc_result(self.inner.list_keys().await)
    }

    pub async fn set_api_key_json(
        &self,
        provider: String,
        api_key: String,
        validate: bool,
    ) -> Result<String, PaceClientError> {
        serialize_rpc_result(self.inner.set_api_key(&provider, &api_key, validate).await)
    }

    pub async fn delete_api_key_json(&self, provider: String) -> Result<String, PaceClientError> {
        serialize_rpc_result(self.inner.delete_api_key(&provider).await)
    }

    pub async fn get_models_catalog_json(
        &self,
        refresh_live: bool,
    ) -> Result<String, PaceClientError> {
        serialize_rpc_result(
            self.inner
                .get_models_catalog_with_refresh(refresh_live)
                .await,
        )
    }

    pub async fn browse_workspaces_json(
        &self,
        path: Option<String>,
    ) -> Result<String, PaceClientError> {
        serialize_rpc_result(self.inner.browse_workspaces(path.as_deref()).await)
    }

    pub async fn apply_config_json(&self, patch_json: String) -> Result<String, PaceClientError> {
        let patch: Value =
            serde_json::from_str(&patch_json).map_err(|e| PaceClientError::InvalidInput {
                detail: format!("Invalid JSON in patch_json: {e}"),
            })?;
        serialize_rpc_result(self.inner.apply_config(patch).await)
    }

    pub async fn ensure_assets_json(
        &self,
        asset_ids: Option<Vec<String>>,
    ) -> Result<String, PaceClientError> {
        serialize_rpc_result(self.inner.ensure_assets(asset_ids.as_deref()).await)
    }

    pub async fn cancel_assets_json(
        &self,
        job_id: Option<String>,
    ) -> Result<String, PaceClientError> {
        serialize_rpc_result(self.inner.cancel_assets(job_id.as_deref()).await)
    }

    pub async fn set_voice_state_json(
        &self,
        action: VoiceActionFfi,
    ) -> Result<String, PaceClientError> {
        serialize_rpc_result(self.inner.set_voice_state(action.into()).await)
    }

    pub async fn set_listening_mode_json(
        &self,
        mode: ListeningModeFfi,
    ) -> Result<String, PaceClientError> {
        serialize_rpc_result(self.inner.set_listening_mode(mode.into()).await)
    }

    pub async fn start_enrollment_json(
        &self,
        profile: Option<String>,
    ) -> Result<String, PaceClientError> {
        serialize_rpc_result(self.inner.start_enrollment(profile.as_deref()).await)
    }

    pub async fn cancel_enrollment_json(&self) -> Result<String, PaceClientError> {
        serialize_rpc_result(self.inner.cancel_enrollment().await)
    }

    pub async fn reset_enrollment_json(
        &self,
        profile: Option<String>,
    ) -> Result<String, PaceClientError> {
        serialize_rpc_result(self.inner.reset_enrollment(profile.as_deref()).await)
    }

    pub async fn respond_approval_json(
        &self,
        thread_id: String,
        request_id: String,
        action: ApprovalActionFfi,
    ) -> Result<String, PaceClientError> {
        serialize_rpc_result(
            self.inner
                .respond_approval(&thread_id, &request_id, action.into())
                .await,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    struct RecordingListener {
        states: Mutex<Vec<ConnectionStateFfi>>,
        events: Mutex<Vec<(String, String)>>,
        errors: Mutex<Vec<String>>,
    }

    impl RecordingListener {
        fn new() -> Self {
            Self {
                states: Mutex::new(Vec::new()),
                events: Mutex::new(Vec::new()),
                errors: Mutex::new(Vec::new()),
            }
        }
    }

    impl PaceEventListener for RecordingListener {
        fn on_connection_state_changed(&self, state: ConnectionStateFfi) {
            self.states.lock().unwrap().push(state);
        }

        fn on_event_json(&self, event_name: String, data_json: String) {
            self.events.lock().unwrap().push((event_name, data_json));
        }

        fn on_error(&self, message: String) {
            self.errors.lock().unwrap().push(message);
        }
    }

    #[test]
    fn generate_secret_key_and_parse_pairing_qr_preview() {
        let k1 = generate_client_secret_key().unwrap();
        let k2 = generate_client_secret_key().unwrap();
        assert_eq!(k1.len(), 64);
        assert_eq!(k2.len(), 64);
        assert_ne!(k1, k2);

        let ep = ClientIdentity::from_secret_key_hex(&k1)
            .unwrap()
            .endpoint_id_string();
        let qr_uri = format!(
            "pace://p1?e={ep}&t=AbCdEfGhIjKlMnOpQrStUv&r=https%3A%2F%2Frelay.example.com%2F&a=127.0.0.1%3A5555"
        );
        let qr_preview = parse_pairing_qr(qr_uri).unwrap();
        assert_eq!(qr_preview.host_endpoint_id, ep);
        assert_eq!(
            qr_preview.relay_url.as_deref(),
            Some("https://relay.example.com/")
        );
        assert_eq!(qr_preview.direct_addrs, vec!["127.0.0.1:5555".to_string()]);
        assert!(!qr_preview.is_manual_code);

        let manual_uri = format!("pace://p1?e={ep}&t=ABCD-23");
        let manual_preview = parse_pairing_qr(manual_uri).unwrap();
        assert!(manual_preview.is_manual_code);

        assert!(matches!(
            parse_pairing_qr("https://example.com".to_string()),
            Err(PaceClientError::InvalidInput { .. })
        ));
    }

    #[test]
    fn client_rejects_bad_secret_without_leaking_input() {
        let bad_secret = "not-a-valid-secret-key-zz99";
        let cfg = PaceClientConfigFfi {
            capture_sample_rate_hz: 48_000,
            use_n0_discovery: false,
            relay_url: None,
            rpc_timeout_ms: 5_000,
        };
        let err = match PaceClient::new(bad_secret.to_string(), cfg, None) {
            Ok(_) => panic!("expected invalid secret key error"),
            Err(err) => err,
        };
        assert!(!err.to_string().contains(bad_secret));
        assert!(matches!(err, PaceClientError::InvalidInput { .. }));
    }

    #[tokio::test]
    async fn client_sync_audio_and_json_validation() {
        let secret = generate_client_secret_key().unwrap();
        let listener = Arc::new(RecordingListener::new());
        let cfg = PaceClientConfigFfi {
            capture_sample_rate_hz: 48_000,
            use_n0_discovery: false,
            relay_url: None,
            rpc_timeout_ms: 5_000,
        };
        let client = PaceClient::new(secret, cfg, Some(listener.clone())).unwrap();
        assert_eq!(client.state(), ConnectionStateFfi::Disconnected);
        assert!(!client.endpoint_id().is_empty());

        client.set_stream_delay_ms(40).unwrap();
        client.set_client_ns_active(true);
        let playback = client.poll_playback_pcm16().unwrap();
        assert_eq!(playback.len(), 480);

        let stats = client.audio_stats();
        assert!(stats.client_ns_active);
        assert!(stats.software_aec_active);
        assert!(stats.software_agc_active);
        assert!(stats.software_ns_active);
        assert_eq!(stats.stream_delay_ms, 40);
        assert_eq!(stats.capture_sample_rate_hz, 48_000);

        client.set_hardware_dsp_active(true, false, false);
        let hw_aec_stats = client.audio_stats();
        assert!(!hw_aec_stats.software_aec_active);
        assert!(hw_aec_stats.software_agc_active);
        assert!(hw_aec_stats.software_ns_active);

        client.set_hardware_dsp_active(true, true, true);
        let all_hw_stats = client.audio_stats();
        assert!(!all_hw_stats.software_aec_active);
        assert!(!all_hw_stats.software_agc_active);
        assert!(!all_hw_stats.software_ns_active);

        // Invalid JSON in apply_config_json returns InvalidInput before touching network.
        assert!(matches!(
            client.apply_config_json("{not json".to_string()).await,
            Err(PaceClientError::InvalidInput { .. })
        ));
        assert!(matches!(
            client.apply_config_json("[1,2,3]".to_string()).await,
            Err(PaceClientError::InvalidInput { .. })
        ));
        assert!(matches!(
            client.get_snapshot_json().await,
            Err(PaceClientError::NotConnected)
        ));

        client.set_listener(None);
        client.disconnect().await;
        assert!(listener.errors.lock().unwrap().is_empty());
    }
}
