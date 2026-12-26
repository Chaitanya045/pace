use crate::pairing::{
    DevicePlatform, DeviceRegistry, HostIdentity, PairedDevice, PairingManager, build_pairing_uri,
    parse_pairing_uri, render_terminal_qr,
};
use crate::speech::{pcm_pipe::PipeMediaSource, vad::IngressAudio};
use crate::transport::protocol::{
    AUDIO_FLAG_CLIENT_NS_ACTIVE, AUDIO_FLAG_DOWNLINK, AUDIO_FLAG_END_OF_TURN, AUDIO_HEADER_LEN,
    AudioDatagramHeader, ControlDispatcher, ControlFrame, MAX_CONTROL_FRAME_BYTES, PACE_APP_ALPN,
    PROTOCOL_VERSION, RpcRequest,
};
use crate::voice_loop::{OutboundTurn, PipelineControl};
use anyhow::{Context, Result, bail};
use bytes::Bytes;
use iroh::endpoint::{Connection, VarInt, presets};
use iroh::{Endpoint, EndpointAddr, RelayMap, RelayMode, RelayUrl};
use opus2::{Application, Bitrate, Channels, Decoder, Encoder};
use rubato::{FftFixedInOut, Resampler};
use serde::Serialize;
use serde_json::json;
use std::collections::{HashMap, HashSet};
use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::sync::{Mutex, broadcast, mpsc, oneshot, watch};
use tokio::task::JoinHandle;
use tokio::time::MissedTickBehavior;
use tokio_util::sync::CancellationToken;

pub const UPLINK_TARGET_SAMPLE_RATE: u32 = 16_000;
pub const UPLINK_FRAME_SAMPLES_16K: usize = 320; // 20 ms @ 16 kHz
pub const DOWNLINK_SAMPLE_RATE: u32 = 24_000;
pub const DOWNLINK_FRAME_SAMPLES_24K: usize = 480; // 20 ms @ 24 kHz
pub const DOWNLINK_OPUS_BITRATE_BPS: i32 = 28_000;
pub const DOWNLINK_OPUS_PACKET_LOSS_PERC: i32 = 10;

const MAX_OPUS_PACKET_BYTES: usize = 4000;
const MAX_PLC_FRAMES: usize = 5; // 100 ms burst cap on network stalls
const SILENCE_FEEDER_GRACE: Duration = Duration::from_millis(40);
const SILENCE_FEEDER_INTERVAL: Duration = Duration::from_millis(20);
const SILENCE_FEEDER_MAX_DURATION: Duration = Duration::from_millis(3_500);
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(5);
const ERROR_FLUSH_DELAY: Duration = Duration::from_millis(25);

const CLOSE_CODE_UNAUTHORIZED: u32 = 1;
const CLOSE_CODE_PAIR_OR_AUTH_FAILED: u32 = 2;
const CLOSE_CODE_REVOKED: u32 = 3;
const CLOSE_CODE_REPLACED: u32 = 4;

/// Writes a 4-byte big-endian length-prefixed JSON `ControlFrame`.
pub async fn write_control_frame<W: AsyncWrite + Unpin>(
    send: &mut W,
    frame: &ControlFrame,
) -> Result<()> {
    let payload = serde_json::to_vec(frame).context("Failed to serialize ControlFrame")?;
    if payload.is_empty() {
        bail!("Cannot write empty ControlFrame payload");
    }
    if payload.len() > MAX_CONTROL_FRAME_BYTES {
        bail!(
            "Serialized ControlFrame length {} exceeds MAX_CONTROL_FRAME_BYTES ({MAX_CONTROL_FRAME_BYTES})",
            payload.len()
        );
    }

    let mut framed = Vec::with_capacity(4 + payload.len());
    framed.extend_from_slice(&(payload.len() as u32).to_be_bytes());
    framed.extend_from_slice(&payload);
    send.write_all(&framed)
        .await
        .context("Failed to write ControlFrame")?;
    send.flush().await.context("Failed to flush ControlFrame")?;
    Ok(())
}

/// Reads a 4-byte big-endian length-prefixed JSON `ControlFrame`.
/// Returns `Ok(None)` on clean EOF before any length header bytes arrive.
/// Rejects lengths `0` or `> MAX_CONTROL_FRAME_BYTES` before allocating.
pub async fn read_control_frame<R: AsyncRead + Unpin>(
    recv: &mut R,
) -> Result<Option<ControlFrame>> {
    let mut len_buf = [0u8; 4];
    let mut filled = 0usize;
    while filled < len_buf.len() {
        let n = recv
            .read(&mut len_buf[filled..])
            .await
            .context("Failed to read ControlFrame length header")?;
        if n == 0 {
            if filled == 0 {
                return Ok(None);
            }
            bail!("Unexpected EOF while reading ControlFrame length header ({filled}/4 bytes)");
        }
        filled += n;
    }

    let frame_len = u32::from_be_bytes(len_buf) as usize;
    if frame_len == 0 {
        bail!("Invalid ControlFrame length: 0");
    }
    if frame_len > MAX_CONTROL_FRAME_BYTES {
        bail!(
            "ControlFrame length {frame_len} exceeds MAX_CONTROL_FRAME_BYTES ({MAX_CONTROL_FRAME_BYTES})"
        );
    }

    let mut body = vec![0u8; frame_len];
    recv.read_exact(&mut body)
        .await
        .with_context(|| format!("Unexpected EOF while reading {frame_len}-byte ControlFrame"))?;
    let frame: ControlFrame =
        serde_json::from_slice(&body).context("Invalid JSON in ControlFrame")?;
    Ok(Some(frame))
}

/// Decodes mono uplink Opus packets (16/24/48 kHz) into 16 kHz mono PCM16, handling sample-rate
/// changes, 1-packet in-band FEC, and burst-capped PLC on sequence gaps.
pub struct UplinkOpusDecoder {
    sample_rate_khz: u8,
    decoder: Option<Decoder>,
    resampler: Option<FftFixedInOut<f32>>,
    resample_in_buf: Vec<f32>,
    resample_out_buf: Vec<Vec<f32>>,
    last_seq: Option<u32>,
    last_frame_samples: usize,
}

impl Default for UplinkOpusDecoder {
    fn default() -> Self {
        Self::new()
    }
}

impl UplinkOpusDecoder {
    pub fn new() -> Self {
        Self {
            sample_rate_khz: 0,
            decoder: None,
            resampler: None,
            resample_in_buf: Vec::new(),
            resample_out_buf: Vec::new(),
            last_seq: None,
            last_frame_samples: UPLINK_FRAME_SAMPLES_16K,
        }
    }

    fn ensure_rate(&mut self, sample_rate_khz: u8) -> Result<()> {
        if !matches!(sample_rate_khz, 16 | 24 | 48) {
            bail!(
                "Unsupported uplink Opus sample_rate_khz={sample_rate_khz}: expected 16, 24, or 48"
            );
        }
        if self.sample_rate_khz == sample_rate_khz && self.decoder.is_some() {
            return Ok(());
        }

        let rate_hz = sample_rate_khz as u32 * 1000;
        let decoder = Decoder::new(rate_hz, Channels::Mono)
            .map_err(|e| anyhow::anyhow!("Failed to initialize {rate_hz} Hz Opus decoder: {e}"))?;

        let (resampler, resample_out_buf) = if rate_hz == UPLINK_TARGET_SAMPLE_RATE {
            (None, Vec::new())
        } else {
            let chunk_in = (rate_hz as usize) / 50; // 20 ms: 480 @ 24k, 960 @ 48k
            let r = FftFixedInOut::<f32>::new(
                rate_hz as usize,
                UPLINK_TARGET_SAMPLE_RATE as usize,
                chunk_in,
                1,
            )
            .map_err(|e| {
                anyhow::anyhow!("Failed to create {rate_hz}->16000 Hz uplink resampler: {e}")
            })?;
            let out_buf = r.output_buffer_allocate(true);
            (Some(r), out_buf)
        };

        self.sample_rate_khz = sample_rate_khz;
        self.decoder = Some(decoder);
        self.resampler = resampler;
        self.resample_in_buf.clear();
        self.resample_out_buf = resample_out_buf;
        self.last_frame_samples = (rate_hz as usize) / 50;
        Ok(())
    }

    /// Decodes an uplink Opus packet and returns 16 kHz mono PCM16 samples.
    pub fn decode_packet(
        &mut self,
        sample_rate_khz: u8,
        seq: u32,
        payload: &[u8],
    ) -> Result<Vec<i16>> {
        if payload.is_empty() {
            return Ok(Vec::new());
        }
        self.ensure_rate(sample_rate_khz)?;

        let rate_hz = sample_rate_khz as usize * 1000;
        let default_frame = rate_hz / 50; // 20 ms
        let max_decode_samples = (rate_hz * 120) / 1000; // Opus max 120 ms packet

        let mut raw_pcm: Vec<i16> = Vec::with_capacity(default_frame * 2);
        let conceal_len = self.last_frame_samples.max(default_frame);

        if let Some(prev_seq) = self.last_seq {
            let gap = seq.wrapping_sub(prev_seq);
            if gap == 0 {
                return Ok(Vec::new());
            }
            // Drop mildly reordered stale packets without perturbing decoder state.
            if gap > 0x8000_0000 {
                let behind = prev_seq.wrapping_sub(seq);
                if behind <= 1000 {
                    return Ok(Vec::new());
                }
            } else if gap == 2 {
                // Single missing packet: attempt Opus in-band FEC (libopus falls back to PLC if no LBRR).
                let mut fec_buf = vec![0i16; conceal_len];
                let decoder = self.decoder.as_mut().expect("decoder initialized");
                let decoded_n = match decoder.decode(payload, &mut fec_buf, true) {
                    Ok(n) => n,
                    Err(_) => decoder.decode(&[], &mut fec_buf, false).unwrap_or(0),
                };
                raw_pcm.extend_from_slice(&fec_buf[..decoded_n]);
            } else if gap > 2 {
                let missing = ((gap - 1) as usize).min(MAX_PLC_FRAMES);
                let mut plc_buf = vec![0i16; conceal_len];
                let decoder = self.decoder.as_mut().expect("decoder initialized");
                for _ in 0..missing {
                    if let Ok(n) = decoder.decode(&[], &mut plc_buf, false) {
                        raw_pcm.extend_from_slice(&plc_buf[..n]);
                    }
                }
            }
        }
        self.last_seq = Some(seq);

        let mut decode_buf = vec![0i16; max_decode_samples];
        let decoded_n = self
            .decoder
            .as_mut()
            .expect("decoder initialized")
            .decode(payload, &mut decode_buf, false)
            .map_err(|e| anyhow::anyhow!("Opus uplink decode failed: {e}"))?;
        if decoded_n > 0 {
            self.last_frame_samples = decoded_n;
            raw_pcm.extend_from_slice(&decode_buf[..decoded_n]);
        }

        self.convert_to_16k(raw_pcm)
    }

    fn convert_to_16k(&mut self, pcm: Vec<i16>) -> Result<Vec<i16>> {
        let Some(resampler) = self.resampler.as_mut() else {
            return Ok(pcm);
        };

        self.resample_in_buf
            .extend(pcm.into_iter().map(|s| s as f32 / 32_768.0));

        let chunk_in = resampler.input_frames_next();
        let mut out_16k = Vec::with_capacity(
            (self.resample_in_buf.len() / chunk_in.max(1)) * UPLINK_FRAME_SAMPLES_16K,
        );

        let mut offset = 0usize;
        while offset + chunk_in <= self.resample_in_buf.len() {
            let input_slice = [&self.resample_in_buf[offset..offset + chunk_in]];
            let (_, out_len) = resampler
                .process_into_buffer(&input_slice, &mut self.resample_out_buf, None)
                .map_err(|e| anyhow::anyhow!("Uplink resampling failed: {e}"))?;
            for &sample in &self.resample_out_buf[0][..out_len] {
                out_16k.push(f32_to_i16_clamped(sample));
            }
            offset += chunk_in;
        }
        if offset > 0 {
            self.resample_in_buf.drain(..offset);
        }
        Ok(out_16k)
    }
}

/// Encodes 24 kHz mono 20 ms (`480`-sample) downlink frames to VoIP Opus with VBR & in-band FEC.
pub struct DownlinkOpusEncoder {
    encoder: Encoder,
    scratch_pcm: [i16; DOWNLINK_FRAME_SAMPLES_24K],
    scratch_out: Vec<u8>,
}

impl DownlinkOpusEncoder {
    pub fn new() -> Result<Self> {
        let mut encoder = Encoder::new(DOWNLINK_SAMPLE_RATE, Channels::Mono, Application::Voip)
            .map_err(|e| anyhow::anyhow!("Failed to initialize 24 kHz Opus encoder: {e}"))?;
        encoder
            .set_bitrate(Bitrate::Bits(DOWNLINK_OPUS_BITRATE_BPS))
            .map_err(|e| anyhow::anyhow!("Failed to set Opus bitrate: {e}"))?;
        encoder
            .set_vbr(true)
            .map_err(|e| anyhow::anyhow!("Failed to enable Opus VBR: {e}"))?;
        encoder
            .set_inband_fec(true)
            .map_err(|e| anyhow::anyhow!("Failed to enable Opus in-band FEC: {e}"))?;
        encoder
            .set_packet_loss_perc(DOWNLINK_OPUS_PACKET_LOSS_PERC)
            .map_err(|e| anyhow::anyhow!("Failed to set Opus packet loss percentage: {e}"))?;
        Ok(Self {
            encoder,
            scratch_pcm: [0i16; DOWNLINK_FRAME_SAMPLES_24K],
            scratch_out: vec![0u8; MAX_OPUS_PACKET_BYTES],
        })
    }

    /// Encodes a 20 ms (`480`-sample) 24 kHz mono PCM16 frame.
    #[allow(dead_code)]
    pub fn encode_pcm16(&mut self, pcm16: &[i16]) -> Result<Vec<u8>> {
        if pcm16.len() != DOWNLINK_FRAME_SAMPLES_24K {
            bail!(
                "Downlink Opus encoder expects {DOWNLINK_FRAME_SAMPLES_24K} samples (20 ms @ 24 kHz), got {}",
                pcm16.len()
            );
        }
        let n = self
            .encoder
            .encode(pcm16, &mut self.scratch_out)
            .map_err(|e| anyhow::anyhow!("Opus downlink encode failed: {e}"))?;
        Ok(self.scratch_out[..n].to_vec())
    }

    /// Converts little-endian `f32` mono samples (up to 480 samples, zero-padded on short final
    /// frames), scales by `gain`, clamps to `i16`, and encodes a 20 ms Opus packet.
    pub fn encode_f32_le_with_gain(&mut self, f32_le: &[u8], gain: f32) -> Result<Vec<u8>> {
        let safe_gain = if gain.is_finite() {
            gain.clamp(0.0, 2.0)
        } else {
            0.0
        };
        let (chunks, _) = f32_le.as_chunks::<4>();
        let copy_len = chunks.len().min(DOWNLINK_FRAME_SAMPLES_24K);
        for (dst, &raw) in self.scratch_pcm[..copy_len].iter_mut().zip(chunks.iter()) {
            let s = f32::from_le_bytes(raw);
            let scaled = if s.is_finite() { s * safe_gain } else { 0.0 };
            *dst = f32_to_i16_clamped(scaled);
        }
        if copy_len < DOWNLINK_FRAME_SAMPLES_24K {
            self.scratch_pcm[copy_len..].fill(0);
        }
        let n = self
            .encoder
            .encode(&self.scratch_pcm, &mut self.scratch_out)
            .map_err(|e| anyhow::anyhow!("Opus downlink encode failed: {e}"))?;
        Ok(self.scratch_out[..n].to_vec())
    }

    /// Encodes a 20 ms slice of `f32` samples with ducking gain applied.
    pub fn encode_f32_samples_with_gain(&mut self, samples: &[f32], gain: f32) -> Result<Vec<u8>> {
        let safe_gain = if gain.is_finite() {
            gain.clamp(0.0, 2.0)
        } else {
            0.0
        };
        let copy_len = samples.len().min(DOWNLINK_FRAME_SAMPLES_24K);
        for (dst, &s) in self.scratch_pcm[..copy_len].iter_mut().zip(samples.iter()) {
            let scaled = if s.is_finite() { s * safe_gain } else { 0.0 };
            *dst = f32_to_i16_clamped(scaled);
        }
        if copy_len < DOWNLINK_FRAME_SAMPLES_24K {
            self.scratch_pcm[copy_len..].fill(0);
        }
        let n = self
            .encoder
            .encode(&self.scratch_pcm, &mut self.scratch_out)
            .map_err(|e| anyhow::anyhow!("Opus downlink encode failed: {e}"))?;
        Ok(self.scratch_out[..n].to_vec())
    }

    pub fn encode_silence(&mut self) -> Result<Vec<u8>> {
        self.scratch_pcm.fill(0);
        let n = self
            .encoder
            .encode(&self.scratch_pcm, &mut self.scratch_out)
            .map_err(|e| anyhow::anyhow!("Opus silence encode failed: {e}"))?;
        Ok(self.scratch_out[..n].to_vec())
    }
}

#[inline]
fn f32_to_i16_clamped(sample: f32) -> i16 {
    (sample.clamp(-1.0, 1.0) * 32_767.0).round() as i16
}

/// Pure state helper emitting 20 ms (`320`-sample) `IngressAudio::synthetic_silence` frames for up
/// to 3.5 s after the last live uplink packet (and never before live audio was observed), ensuring
/// VAD / Smart Turn silence timers fire when the client pauses sending datagrams.
#[derive(Debug, Clone)]
pub struct SilenceFeeder {
    grace: Duration,
    interval: Duration,
    max_duration: Duration,
    last_live_at: Option<Instant>,
    last_emitted_at: Option<Instant>,
    exhausted: bool,
}

impl Default for SilenceFeeder {
    fn default() -> Self {
        Self::new()
    }
}

impl SilenceFeeder {
    pub fn new() -> Self {
        Self {
            grace: SILENCE_FEEDER_GRACE,
            interval: SILENCE_FEEDER_INTERVAL,
            max_duration: SILENCE_FEEDER_MAX_DURATION,
            last_live_at: None,
            last_emitted_at: None,
            exhausted: false,
        }
    }

    pub fn on_live_audio(&mut self, now: Instant) {
        self.last_live_at = Some(now);
        self.last_emitted_at = None;
        self.exhausted = false;
    }

    #[allow(dead_code)]
    pub fn reset(&mut self) {
        self.last_live_at = None;
        self.last_emitted_at = None;
        self.exhausted = false;
    }

    pub fn poll(&mut self, now: Instant) -> Option<IngressAudio> {
        if self.exhausted {
            return None;
        }
        let last_live = self.last_live_at?;
        let idle = now.saturating_duration_since(last_live);
        if idle > self.max_duration {
            self.exhausted = true;
            return None;
        }
        if idle < self.grace {
            return None;
        }
        if let Some(last_emit) = self.last_emitted_at
            && now.saturating_duration_since(last_emit) < self.interval
        {
            return None;
        }
        self.last_emitted_at = Some(now);
        Some(IngressAudio::synthetic_silence(vec![
            0i16;
            UPLINK_FRAME_SAMPLES_16K
        ]))
    }
}

#[derive(Debug, Clone)]
pub struct IrohAppServerConfig {
    pub identity: HostIdentity,
    pub devices_path: PathBuf,
    pub devices_lock: Arc<Mutex<()>>,
    pub relay_url: Option<String>,
    pub force_pair_mode: bool,
    pub loopback_only: bool,
    pub print_qr: bool,
}

pub struct IrohAppSessionChannels {
    pub in_tx: mpsc::UnboundedSender<IngressAudio>,
    pub turn_rx: mpsc::UnboundedReceiver<OutboundTurn>,
    pub call_started_tx: mpsc::UnboundedSender<()>,
    pub control_tx: mpsc::UnboundedSender<PipelineControl>,
}

pub struct StartedIrohAppDaemon {
    pub endpoint_addr: EndpointAddr,
    pub pairing_uri: Option<String>,
    pub join_handle: JoinHandle<Result<()>>,
}

struct ActiveDownlinkSlot {
    session_id: u64,
    tx: mpsc::UnboundedSender<OutboundTurn>,
}

/// Shared helper for atomic load -> `touch_last_seen` -> `save_0600` under the shared `devices_lock`.
pub(crate) async fn touch_device_last_seen_locked(
    devices_path: &Path,
    devices_lock: &Mutex<()>,
    remote_id: &iroh::EndpointId,
) -> Option<String> {
    let _guard = devices_lock.lock().await;
    let mut reg = DeviceRegistry::load(devices_path).ok()?;
    let id = reg.is_endpoint_active(remote_id)?.device_id.clone();
    reg.touch_last_seen(remote_id);
    let _ = reg.save_0600(devices_path);
    Some(id)
}

struct DaemonSharedState {
    // Shared with ControlPlane to serialize all devices.json load/mutate/save operations.
    // Leaf lock: NEVER hold while awaiting network I/O or acquiring any other lock.
    devices_lock: Arc<Mutex<()>>,
    pairing_mgr: Mutex<PairingManager>,
    devices_path: PathBuf,
    host_name: String,
    dispatcher: Arc<dyn ControlDispatcher>,
    in_tx: mpsc::UnboundedSender<IngressAudio>,
    call_started_tx: mpsc::UnboundedSender<()>,
    control_tx: mpsc::UnboundedSender<PipelineControl>,
    active_downlink: std::sync::Mutex<Option<ActiveDownlinkSlot>>,
    active_sessions: Mutex<HashMap<String, (u64, Connection, CancellationToken)>>,
    next_session_id: AtomicU64,
    verbose: bool,
}

impl DaemonSharedState {
    async fn is_endpoint_active(&self, remote_id: &iroh::EndpointId) -> bool {
        let _guard = self.devices_lock.lock().await;
        DeviceRegistry::load(&self.devices_path)
            .map(|reg| reg.is_endpoint_active(remote_id).is_some())
            .unwrap_or(false)
    }

    async fn upsert_and_persist(
        &self,
        remote_id: &iroh::EndpointId,
        device_name: String,
        platform: DevicePlatform,
    ) -> Result<PairedDevice> {
        let _guard = self.devices_lock.lock().await;
        let mut reg = DeviceRegistry::load(&self.devices_path)?;
        let dev = reg.upsert_device(remote_id, device_name, platform);
        reg.save_0600(&self.devices_path)?;
        Ok(dev)
    }

    async fn touch_active_and_persist(&self, remote_id: &iroh::EndpointId) -> Option<String> {
        touch_device_last_seen_locked(&self.devices_path, &self.devices_lock, remote_id).await
    }

    async fn mark_revoked_and_persist(&self, device_id: &str) {
        let _guard = self.devices_lock.lock().await;
        if let Ok(mut reg) = DeviceRegistry::load(&self.devices_path)
            && reg.revoke(device_id)
        {
            let _ = reg.save_0600(&self.devices_path);
        }
    }

    async fn activate_session(
        &self,
        device_id: &str,
        conn: Connection,
        session_cancel: CancellationToken,
    ) -> (u64, mpsc::UnboundedReceiver<OutboundTurn>) {
        let session_id = self.next_session_id.fetch_add(1, Ordering::Relaxed) + 1;
        let (turn_tx, turn_rx) = mpsc::unbounded_channel();

        {
            let mut sessions = self.active_sessions.lock().await;
            if let Some((_, _, prev_cancel)) =
                sessions.insert(device_id.to_string(), (session_id, conn, session_cancel))
            {
                prev_cancel.cancel();
            }
        }

        {
            let mut slot = self.active_downlink.lock().unwrap();
            *slot = Some(ActiveDownlinkSlot {
                session_id,
                tx: turn_tx,
            });
        }

        (session_id, turn_rx)
    }

    async fn deactivate_session(&self, device_id: &str, session_id: u64) {
        {
            let mut slot = self.active_downlink.lock().unwrap();
            if slot.as_ref().is_some_and(|s| s.session_id == session_id) {
                *slot = None;
            }
        }
        let mut sessions = self.active_sessions.lock().await;
        if sessions
            .get(device_id)
            .is_some_and(|(id, _, _)| *id == session_id)
        {
            sessions.remove(device_id);
        }
    }

    async fn cancel_all_sessions(&self) {
        {
            let mut slot = self.active_downlink.lock().unwrap();
            *slot = None;
        }
        let mut sessions = self.active_sessions.lock().await;
        for (_, (_, _, cancel)) in sessions.drain() {
            cancel.cancel();
        }
    }
}

async fn bind_server_endpoint(cfg: &IrohAppServerConfig) -> Result<Endpoint> {
    if cfg.loopback_only {
        Endpoint::builder(presets::Minimal)
            .secret_key(cfg.identity.secret_key.clone())
            .alpns(vec![PACE_APP_ALPN.to_vec()])
            .relay_mode(RelayMode::Disabled)
            .bind()
            .await
            .map_err(|e| anyhow::anyhow!("Failed to bind loopback iroh endpoint: {e}"))
    } else {
        let mut builder = Endpoint::builder(presets::N0)
            .secret_key(cfg.identity.secret_key.clone())
            .alpns(vec![PACE_APP_ALPN.to_vec()]);
        if let Some(raw_relay) = cfg
            .relay_url
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            let relay_url: RelayUrl = raw_relay
                .parse()
                .with_context(|| format!("Invalid custom relay URL '{raw_relay}'"))?;
            builder = builder.relay_mode(RelayMode::Custom(RelayMap::from(relay_url)));
        }
        builder
            .bind()
            .await
            .map_err(|e| anyhow::anyhow!("Failed to bind iroh endpoint: {e}"))
    }
}

fn select_addr_hint(addr: &EndpointAddr, loopback_only: bool) -> Option<String> {
    let mut first_valid: Option<String> = None;
    for sock in addr.ip_addrs() {
        if sock.ip().is_unspecified() {
            continue;
        }
        if loopback_only && sock.is_ipv4() && sock.ip().is_loopback() {
            return Some(sock.to_string());
        }
        if first_valid.is_none() {
            first_valid = Some(sock.to_string());
        }
    }
    first_valid
}

struct PreparedDaemon {
    endpoint: Endpoint,
    endpoint_addr: EndpointAddr,
    pairing_uri: Option<String>,
    state: Arc<DaemonSharedState>,
    turn_rx: mpsc::UnboundedReceiver<OutboundTurn>,
}

async fn prepare_iroh_app_daemon(
    cfg: IrohAppServerConfig,
    dispatcher: Arc<dyn ControlDispatcher>,
    channels: IrohAppSessionChannels,
    verbose: bool,
) -> Result<PreparedDaemon> {
    let endpoint = bind_server_endpoint(&cfg).await?;
    let endpoint_addr = endpoint.addr();

    let registry = {
        let _guard = cfg.devices_lock.lock().await;
        DeviceRegistry::load(&cfg.devices_path)?
    };
    let mut pairing_mgr = PairingManager::new();

    let pairing_uri = if cfg.force_pair_mode || registry.active_devices().is_empty() {
        let token_info = pairing_mgr.issue_token(Instant::now())?;
        let relay_hint = cfg
            .relay_url
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned)
            .or_else(|| endpoint_addr.relay_urls().next().map(|u| u.to_string()));
        let addr_hint = select_addr_hint(&endpoint_addr, cfg.loopback_only);
        let uri = build_pairing_uri(
            &endpoint.id(),
            &token_info.token,
            relay_hint.as_deref(),
            addr_hint.as_deref(),
        );
        if cfg.print_qr {
            let qr = render_terminal_qr(&uri)?;
            println!("\n{qr}\n");
            println!("Manual pairing code: {}", token_info.manual_code);
            println!("Pairing expires in:  {}s", token_info.expires_in_secs);
            println!("Pairing URI:         {uri}");
        }
        Some(uri)
    } else {
        None
    };

    let state = Arc::new(DaemonSharedState {
        devices_lock: cfg.devices_lock,
        pairing_mgr: Mutex::new(pairing_mgr),
        devices_path: cfg.devices_path,
        host_name: cfg.identity.host_name,
        dispatcher,
        in_tx: channels.in_tx,
        call_started_tx: channels.call_started_tx,
        control_tx: channels.control_tx,
        active_downlink: std::sync::Mutex::new(None),
        active_sessions: Mutex::new(HashMap::new()),
        next_session_id: AtomicU64::new(0),
        verbose,
    });

    Ok(PreparedDaemon {
        endpoint,
        endpoint_addr,
        pairing_uri,
        state,
        turn_rx: channels.turn_rx,
    })
}

async fn run_prepared_daemon(prepared: PreparedDaemon, shutdown: CancellationToken) -> Result<()> {
    let PreparedDaemon {
        endpoint,
        state,
        mut turn_rx,
        ..
    } = prepared;

    // Route pipeline outbound turns to whichever authenticated device session is currently active.
    let router_state = state.clone();
    let router_shutdown = shutdown.clone();
    let downlink_router = tokio::spawn(async move {
        loop {
            tokio::select! {
                biased;
                _ = router_shutdown.cancelled() => break,
                maybe_turn = turn_rx.recv() => {
                    let Some(turn) = maybe_turn else { break };
                    let target = {
                        let slot = router_state.active_downlink.lock().unwrap();
                        slot.as_ref().map(|s| s.tx.clone())
                    };
                    if let Some(tx) = target {
                        if let Err(mpsc::error::SendError(unsent)) = tx.send(turn) {
                            unsent.cancel.cancel();
                            unsent.telemetry.mark_stopped();
                        }
                    } else {
                        turn.cancel.cancel();
                        turn.telemetry.mark_stopped();
                    }
                }
            }
        }
    });

    // Mirror revocations into the daemon's registry and immediately cancel any active session.
    let rev_state = state.clone();
    let rev_shutdown = shutdown.clone();
    let mut global_revocations = state.dispatcher.subscribe_revocations();
    let revocation_sync = tokio::spawn(async move {
        loop {
            tokio::select! {
                biased;
                _ = rev_shutdown.cancelled() => break,
                res = global_revocations.recv() => {
                    match res {
                        Ok(revoked_id) => {
                            rev_state.mark_revoked_and_persist(&revoked_id).await;
                            let target = {
                                let sessions = rev_state.active_sessions.lock().await;
                                sessions
                                    .get(&revoked_id)
                                    .map(|(_, conn, c)| (conn.clone(), c.clone()))
                            };
                            if let Some((conn, c)) = target {
                                conn.close(VarInt::from_u32(CLOSE_CODE_REVOKED), b"revoked");
                                c.cancel();
                            }
                        }
                        Err(broadcast::error::RecvError::Lagged(_)) => {
                            let active_ids: HashSet<String> = {
                                let _guard = rev_state.devices_lock.lock().await;
                                DeviceRegistry::load(&rev_state.devices_path)
                                    .map(|reg| {
                                        reg.active_devices()
                                            .into_iter()
                                            .map(|d| d.device_id.clone())
                                            .collect()
                                    })
                                    .unwrap_or_default()
                            };
                            let to_revoke: Vec<(Connection, CancellationToken)> = {
                                let sessions = rev_state.active_sessions.lock().await;
                                sessions
                                    .iter()
                                    .filter(|(id, _)| !active_ids.contains(*id))
                                    .map(|(_, (_, conn, c))| (conn.clone(), c.clone()))
                                    .collect()
                            };
                            for (conn, c) in to_revoke {
                                conn.close(VarInt::from_u32(CLOSE_CODE_REVOKED), b"revoked");
                                c.cancel();
                            }
                        }
                        Err(broadcast::error::RecvError::Closed) => break,
                    }
                }
            }
        }
    });

    loop {
        tokio::select! {
            biased;
            _ = shutdown.cancelled() => break,
            incoming = endpoint.accept() => {
                let Some(incoming) = incoming else { break };
                let conn_state = state.clone();
                let conn_shutdown = shutdown.child_token();
                tokio::spawn(async move {
                    handle_incoming_connection(incoming, conn_state, conn_shutdown).await;
                });
            }
        }
    }

    state.cancel_all_sessions().await;
    downlink_router.abort();
    revocation_sync.abort();
    let _ = downlink_router.await;
    let _ = revocation_sync.await;
    endpoint.close().await;
    Ok(())
}

/// Spawns the Iroh app daemon and returns its live `EndpointAddr`, optional pairing URI, and task handle.
pub async fn spawn_iroh_app_daemon(
    cfg: IrohAppServerConfig,
    dispatcher: Arc<dyn ControlDispatcher>,
    channels: IrohAppSessionChannels,
    shutdown: CancellationToken,
    verbose: bool,
) -> Result<StartedIrohAppDaemon> {
    let prepared = prepare_iroh_app_daemon(cfg, dispatcher, channels, verbose).await?;
    let endpoint_addr = prepared.endpoint_addr.clone();
    let pairing_uri = prepared.pairing_uri.clone();
    let join_handle = tokio::spawn(run_prepared_daemon(prepared, shutdown));
    Ok(StartedIrohAppDaemon {
        endpoint_addr,
        pairing_uri,
        join_handle,
    })
}

async fn send_error_and_close(
    conn: &Connection,
    send_stream: &mut iroh::endpoint::SendStream,
    close_code: u32,
    close_reason: &[u8],
    error_code: &str,
    message: impl Into<String>,
) {
    let err_frame = ControlFrame::Error {
        code: error_code.to_string(),
        message: message.into(),
    };
    let _ = write_control_frame(send_stream, &err_frame).await;
    let _ = send_stream.finish();
    // Give the QUIC stream frame a brief window to flush before CONNECTION_CLOSE aborts delivery.
    let _ = tokio::time::timeout(ERROR_FLUSH_DELAY, send_stream.stopped()).await;
    conn.close(VarInt::from_u32(close_code), close_reason);
}

async fn handle_incoming_connection(
    incoming: iroh::endpoint::Incoming,
    state: Arc<DaemonSharedState>,
    shutdown: CancellationToken,
) {
    let conn = match tokio::time::timeout(HANDSHAKE_TIMEOUT, incoming).await {
        Ok(Ok(conn)) => conn,
        Ok(Err(e)) => {
            if state.verbose {
                eprintln!("[pace][iroh] incoming handshake failed: {e}");
            }
            return;
        }
        Err(_) => return,
    };

    let remote_id = conn.remote_id();

    // Fail-closed check before accepting any streams or datagrams.
    let is_paired = state.is_endpoint_active(&remote_id).await;
    let has_active_token = {
        let mgr = state.pairing_mgr.lock().await;
        mgr.has_active_token(Instant::now())
    };

    if !is_paired && !has_active_token {
        if state.verbose {
            eprintln!("[pace][iroh] rejected unauthorized endpoint {remote_id}");
        }
        conn.close(VarInt::from_u32(CLOSE_CODE_UNAUTHORIZED), b"unauthorized");
        return;
    }

    let deadline = Instant::now() + HANDSHAKE_TIMEOUT;
    let (mut send_stream, mut recv_stream) =
        match tokio::time::timeout(HANDSHAKE_TIMEOUT, conn.accept_bi()).await {
            Ok(Ok(pair)) => pair,
            _ => {
                conn.close(
                    VarInt::from_u32(CLOSE_CODE_PAIR_OR_AUTH_FAILED),
                    b"handshake_timeout",
                );
                return;
            }
        };

    let remaining = deadline.saturating_duration_since(Instant::now());
    let first_frame =
        match tokio::time::timeout(remaining, read_control_frame(&mut recv_stream)).await {
            Ok(Ok(Some(frame))) => frame,
            _ => {
                conn.close(
                    VarInt::from_u32(CLOSE_CODE_PAIR_OR_AUTH_FAILED),
                    b"invalid_handshake",
                );
                return;
            }
        };

    // Subscribe to events and revocations before sending PairOk/AuthOk so nothing is missed.
    let mut events_rx = state.dispatcher.subscribe_events();
    let mut revocations_rx = state.dispatcher.subscribe_revocations();

    let should_pair = !is_paired
        || (has_active_token && matches!(first_frame, ControlFrame::PairComplete { .. }));

    let (device_id, initial_client_ns_active, ack_frame) = if should_pair {
        let ControlFrame::PairComplete {
            pair_token,
            device_name,
            platform,
        } = first_frame
        else {
            send_error_and_close(
                &conn,
                &mut send_stream,
                CLOSE_CODE_PAIR_OR_AUTH_FAILED,
                b"pair_required",
                "PAIR_REQUIRED",
                "Unpaired device must send pair_complete",
            )
            .await;
            return;
        };

        let verify_res = {
            let mut mgr = state.pairing_mgr.lock().await;
            mgr.verify_and_consume(&pair_token, Instant::now())
        };
        if let Err(err) = verify_res {
            if state.verbose {
                eprintln!("[pace][iroh] pairing verification failed for {remote_id}: {err}");
            }
            send_error_and_close(
                &conn,
                &mut send_stream,
                CLOSE_CODE_PAIR_OR_AUTH_FAILED,
                b"pair_failed",
                "PAIR_FAILED",
                "Pairing failed",
            )
            .await;
            return;
        }

        let persist_res = state
            .upsert_and_persist(&remote_id, device_name, platform)
            .await;
        let device = match persist_res {
            Ok(dev) => dev,
            Err(err) => {
                if state.verbose {
                    eprintln!("[pace][iroh] failed to persist paired device {remote_id}: {err}");
                }
                send_error_and_close(
                    &conn,
                    &mut send_stream,
                    CLOSE_CODE_PAIR_OR_AUTH_FAILED,
                    b"persist_failed",
                    "INTERNAL_ERROR",
                    "Failed to persist paired device",
                )
                .await;
                return;
            }
        };

        (
            device.device_id.clone(),
            None,
            ControlFrame::PairOk {
                device_id: device.device_id,
                host_name: state.host_name.clone(),
            },
        )
    } else {
        let ControlFrame::AuthHello {
            protocol_version,
            client_ns_active,
        } = first_frame
        else {
            send_error_and_close(
                &conn,
                &mut send_stream,
                CLOSE_CODE_PAIR_OR_AUTH_FAILED,
                b"expected_auth_hello",
                "EXPECTED_AUTH_HELLO",
                "Paired device must send auth_hello",
            )
            .await;
            return;
        };

        if protocol_version != PROTOCOL_VERSION {
            send_error_and_close(
                &conn,
                &mut send_stream,
                CLOSE_CODE_PAIR_OR_AUTH_FAILED,
                b"unsupported_protocol",
                "UNSUPPORTED_PROTOCOL",
                format!(
                    "Unsupported protocol_version {protocol_version}; expected {PROTOCOL_VERSION}"
                ),
            )
            .await;
            return;
        }

        let active_device_id = state.touch_active_and_persist(&remote_id).await;
        let Some(device_id) = active_device_id else {
            send_error_and_close(
                &conn,
                &mut send_stream,
                CLOSE_CODE_UNAUTHORIZED,
                b"revoked",
                "UNAUTHORIZED",
                "Device is revoked or no longer paired",
            )
            .await;
            return;
        };

        let _ = state
            .control_tx
            .send(PipelineControl::SetClientNsActive(client_ns_active));
        let _ = state.call_started_tx.send(());

        (
            device_id.clone(),
            Some(client_ns_active),
            ControlFrame::AuthOk {
                device_id,
                host_name: state.host_name.clone(),
            },
        )
    };

    let session_cancel = shutdown.child_token();
    let (session_id, mut session_turn_rx) = state
        .activate_session(&device_id, conn.clone(), session_cancel.clone())
        .await;

    if write_control_frame(&mut send_stream, &ack_frame)
        .await
        .is_err()
    {
        state.deactivate_session(&device_id, session_id).await;
        session_turn_rx.close();
        while let Ok(turn) = session_turn_rx.try_recv() {
            turn.cancel.cancel();
            turn.telemetry.mark_stopped();
        }
        return;
    }

    let (out_frame_tx, mut out_frame_rx) = mpsc::channel::<ControlFrame>(256);

    // Single serialized writer so Responses and Events never interleave on the QUIC stream.
    let writer_cancel = session_cancel.clone();
    let writer_task = tokio::spawn(async move {
        loop {
            tokio::select! {
                biased;
                _ = writer_cancel.cancelled() => break,
                maybe_frame = out_frame_rx.recv() => {
                    let Some(frame) = maybe_frame else { break };
                    tokio::select! {
                        biased;
                        _ = writer_cancel.cancelled() => break,
                        res = write_control_frame(&mut send_stream, &frame) => {
                            if res.is_err() {
                                writer_cancel.cancel();
                                break;
                            }
                        }
                    }
                }
            }
        }
    });

    // 1. Control read loop: Request -> ControlDispatcher -> Response.
    let req_cancel = session_cancel.clone();
    let req_dispatcher = state.dispatcher.clone();
    let req_device_id = device_id.clone();
    let req_out_tx = out_frame_tx.clone();
    let control_read_task = tokio::spawn(async move {
        loop {
            let next_frame = tokio::select! {
                biased;
                _ = req_cancel.cancelled() => break,
                res = read_control_frame(&mut recv_stream) => res,
            };
            match next_frame {
                Ok(Some(ControlFrame::Request(req))) => {
                    let resp = tokio::select! {
                        biased;
                        _ = req_cancel.cancelled() => break,
                        resp = req_dispatcher.handle_request(&req_device_id, req) => resp,
                    };
                    if req_out_tx.send(ControlFrame::Response(resp)).await.is_err() {
                        req_cancel.cancel();
                        break;
                    }
                }
                Ok(Some(_)) => {
                    let err_frame = ControlFrame::Error {
                        code: "UNEXPECTED_FRAME".to_string(),
                        message: "Expected request frame on authenticated control stream"
                            .to_string(),
                    };
                    let _ = req_out_tx.send(err_frame).await;
                }
                Ok(None) | Err(_) => {
                    req_cancel.cancel();
                    break;
                }
            }
        }
    });

    // 2. Control event loop: broadcast RpcEvent -> ControlFrame::Event.
    let ev_cancel = session_cancel.clone();
    let ev_out_tx = out_frame_tx.clone();
    let ev_verbose = state.verbose;
    let control_event_task = tokio::spawn(async move {
        loop {
            tokio::select! {
                biased;
                _ = ev_cancel.cancelled() => break,
                res = events_rx.recv() => {
                    match res {
                        Ok(ev) => {
                            if ev_out_tx.send(ControlFrame::Event(ev)).await.is_err() {
                                ev_cancel.cancel();
                                break;
                            }
                        }
                        Err(broadcast::error::RecvError::Lagged(dropped)) => {
                            if ev_verbose {
                                eprintln!("[pace][iroh] dropped {dropped} lagged control events");
                            }
                        }
                        Err(broadcast::error::RecvError::Closed) => break,
                    }
                }
            }
        }
    });

    // 3. Revocation watcher: closes active connection immediately if this device is revoked.
    let rev_cancel = session_cancel.clone();
    let rev_conn = conn.clone();
    let rev_state = state.clone();
    let rev_device_id = device_id.clone();
    let revocation_task = tokio::spawn(async move {
        loop {
            tokio::select! {
                biased;
                _ = rev_cancel.cancelled() => break,
                res = revocations_rx.recv() => {
                    match res {
                        Ok(revoked_id) if revoked_id == rev_device_id => {
                            rev_state.mark_revoked_and_persist(&rev_device_id).await;
                            rev_conn.close(VarInt::from_u32(CLOSE_CODE_REVOKED), b"revoked");
                            rev_cancel.cancel();
                            break;
                        }
                        Ok(_) => {}
                        Err(broadcast::error::RecvError::Lagged(_)) => {
                            let still_active = rev_state.is_endpoint_active(&remote_id).await;
                            if !still_active {
                                rev_conn.close(VarInt::from_u32(CLOSE_CODE_REVOKED), b"revoked");
                                rev_cancel.cancel();
                                break;
                            }
                        }
                        Err(broadcast::error::RecvError::Closed) => break,
                    }
                }
            }
        }
    });

    // 4. Uplink datagram loop: Opus decode + 16 kHz resample + client NS flag + SilenceFeeder.
    let up_cancel = session_cancel.clone();
    let up_conn = conn.clone();
    let up_in_tx = state.in_tx.clone();
    let up_control_tx = state.control_tx.clone();
    let up_verbose = state.verbose;
    let uplink_task = tokio::spawn(async move {
        let mut decoder = UplinkOpusDecoder::new();
        let mut silence_feeder = SilenceFeeder::new();
        let mut last_ns_active = initial_client_ns_active;
        let mut silence_tick = tokio::time::interval(SILENCE_FEEDER_INTERVAL);
        silence_tick.set_missed_tick_behavior(MissedTickBehavior::Skip);

        loop {
            tokio::select! {
                biased;
                _ = up_cancel.cancelled() => break,
                datagram = up_conn.read_datagram() => {
                    let bytes = match datagram {
                        Ok(b) => b,
                        Err(_) => {
                            up_cancel.cancel();
                            break;
                        }
                    };
                    let (header, payload) = match AudioDatagramHeader::decode(&bytes) {
                        Ok(parsed) => parsed,
                        Err(e) => {
                            if up_verbose {
                                eprintln!("[pace][iroh] ignored invalid uplink datagram: {e}");
                            }
                            continue;
                        }
                    };
                    if (header.flags & AUDIO_FLAG_DOWNLINK) != 0 {
                        continue;
                    }
                    let ns_active = (header.flags & AUDIO_FLAG_CLIENT_NS_ACTIVE) != 0;
                    if last_ns_active != Some(ns_active) {
                        last_ns_active = Some(ns_active);
                        let _ = up_control_tx.send(PipelineControl::SetClientNsActive(ns_active));
                    }
                    match decoder.decode_packet(header.sample_rate_khz, header.seq, payload) {
                        Ok(pcm16) if !pcm16.is_empty() => {
                            silence_feeder.on_live_audio(Instant::now());
                            let _ = up_in_tx.send(IngressAudio::live(pcm16));
                        }
                        Ok(_) => {}
                        Err(e) => {
                            if up_verbose {
                                eprintln!("[pace][iroh] uplink Opus decode error: {e}");
                            }
                        }
                    }
                }
                _ = silence_tick.tick() => {
                    if let Some(sil) = silence_feeder.poll(Instant::now()) {
                        let _ = up_in_tx.send(sil);
                    }
                }
            }
        }
    });

    // 5. Downlink audio loop: PipeMediaSource -> ducking -> 24 kHz Opus -> QUIC datagrams.
    let down_cancel = session_cancel.clone();
    let down_conn = conn.clone();
    let down_verbose = state.verbose;
    let downlink_task = tokio::spawn(async move {
        let drain_turns = |rx: &mut mpsc::UnboundedReceiver<OutboundTurn>| {
            rx.close();
            while let Ok(turn) = rx.try_recv() {
                turn.cancel.cancel();
                turn.telemetry.mark_stopped();
            }
        };

        let mut encoder = match DownlinkOpusEncoder::new() {
            Ok(enc) => enc,
            Err(e) => {
                if down_verbose {
                    eprintln!("[pace][iroh] failed to init downlink Opus encoder: {e}");
                }
                down_cancel.cancel();
                drain_turns(&mut session_turn_rx);
                return;
            }
        };
        let mut seq: u32 = 0;
        let mut timestamp_ms: u32 = 0;

        loop {
            tokio::select! {
                biased;
                _ = down_cancel.cancelled() => break,
                maybe_turn = session_turn_rx.recv() => {
                    let Some(turn) = maybe_turn else { break };
                    stream_outbound_turn(
                        &down_conn,
                        &mut encoder,
                        turn,
                        &mut seq,
                        &mut timestamp_ms,
                        &down_cancel,
                    )
                    .await;
                }
            }
        }

        drain_turns(&mut session_turn_rx);
    });

    // Wait for session cancellation (disconnect, revocation, replacement, or daemon shutdown).
    session_cancel.cancelled().await;
    if conn.close_reason().is_none() {
        conn.close(VarInt::from_u32(CLOSE_CODE_REPLACED), b"session_closed");
    }
    drop(out_frame_tx);

    let _ = tokio::join!(
        writer_task,
        control_read_task,
        control_event_task,
        revocation_task,
        uplink_task,
        downlink_task
    );

    state.deactivate_session(&device_id, session_id).await;
}

async fn stream_outbound_turn(
    conn: &Connection,
    encoder: &mut DownlinkOpusEncoder,
    turn: OutboundTurn,
    seq: &mut u32,
    timestamp_ms: &mut u32,
    session_cancel: &CancellationToken,
) {
    let OutboundTurn {
        sample_rate,
        mut pipe_reader,
        cancel: turn_cancel,
        volume_rx,
        telemetry,
        ..
    } = turn;

    if turn_cancel.is_cancelled() || session_cancel.is_cancelled() {
        turn_cancel.cancel();
        telemetry.mark_stopped();
        return;
    }

    let src_sr = sample_rate.max(8_000) as usize;
    let src_frame_samples = (src_sr / 50).max(1);
    let src_frame_bytes = src_frame_samples * 4;

    // Bounded capacity-1 channel keeps PipeMediaSource paced to the 20 ms sender without lookahead lag.
    let (chunk_tx, mut chunk_rx) = mpsc::channel::<Vec<u8>>(1);
    let reader_cancel = turn_cancel.clone();
    let reader_session_cancel = session_cancel.clone();
    let reader_handle = tokio::task::spawn_blocking(move || {
        let mut frame = Vec::with_capacity(src_frame_bytes);
        let mut tmp = vec![0u8; src_frame_bytes];
        loop {
            if reader_cancel.is_cancelled() || reader_session_cancel.is_cancelled() {
                break;
            }
            let need = src_frame_bytes - frame.len();
            match pipe_reader.read(&mut tmp[..need]) {
                Ok(0) => {
                    if !frame.is_empty() {
                        let _ = chunk_tx.blocking_send(std::mem::take(&mut frame));
                    }
                    break;
                }
                Ok(n) => {
                    frame.extend_from_slice(&tmp[..n]);
                    if frame.len() >= src_frame_bytes {
                        let out =
                            std::mem::replace(&mut frame, Vec::with_capacity(src_frame_bytes));
                        if chunk_tx.blocking_send(out).is_err() {
                            break;
                        }
                    }
                }
                Err(_) => break,
            }
        }
    });

    let mut resampler = if src_sr != DOWNLINK_SAMPLE_RATE as usize {
        FftFixedInOut::<f32>::new(src_sr, DOWNLINK_SAMPLE_RATE as usize, src_frame_samples, 1).ok()
    } else {
        None
    };
    let mut resample_out = resampler
        .as_ref()
        .map(|r| r.output_buffer_allocate(true))
        .unwrap_or_default();
    let mut resample_in_f32 = Vec::with_capacity(src_frame_samples);

    let mut ticker = tokio::time::interval(Duration::from_millis(20));
    ticker.set_missed_tick_behavior(MissedTickBehavior::Skip);

    let mut reached_natural_eof = false;
    let mut sent_any_frame = false;

    loop {
        let chunk = tokio::select! {
            biased;
            _ = turn_cancel.cancelled() => break,
            _ = session_cancel.cancelled() => break,
            maybe_chunk = chunk_rx.recv() => {
                match maybe_chunk {
                    Some(c) => c,
                    None => {
                        reached_natural_eof = true;
                        break;
                    }
                }
            }
        };

        tokio::select! {
            biased;
            _ = turn_cancel.cancelled() => break,
            _ = session_cancel.cancelled() => break,
            _ = ticker.tick() => {}
        }

        if turn_cancel.is_cancelled() || session_cancel.is_cancelled() {
            break;
        }

        let gain = *volume_rx.borrow();
        telemetry.set_volume(gain);

        let opus_bytes = if let Some(r) = resampler.as_mut() {
            resample_in_f32.clear();
            let (chunks, _) = chunk.as_chunks::<4>();
            for &raw in chunks {
                resample_in_f32.push(f32::from_le_bytes(raw));
            }
            let expected = r.input_frames_next();
            if resample_in_f32.len() < expected {
                resample_in_f32.resize(expected, 0.0);
            }
            let input_slice = [&resample_in_f32[..expected]];
            match r.process_into_buffer(&input_slice, &mut resample_out, None) {
                Ok((_, out_len)) => {
                    encoder.encode_f32_samples_with_gain(&resample_out[0][..out_len], gain)
                }
                Err(_) => continue,
            }
        } else {
            encoder.encode_f32_le_with_gain(&chunk, gain)
        };

        let Ok(opus_payload) = opus_bytes else {
            continue;
        };

        if send_downlink_datagram(
            conn,
            AUDIO_FLAG_DOWNLINK,
            *seq,
            *timestamp_ms,
            &opus_payload,
        )
        .is_err()
        {
            break;
        }
        sent_any_frame = true;
        *seq = seq.wrapping_add(1);
        *timestamp_ms = timestamp_ms.wrapping_add(20);
    }

    if reached_natural_eof
        && sent_any_frame
        && !turn_cancel.is_cancelled()
        && !session_cancel.is_cancelled()
        && let Ok(eot_opus) = encoder.encode_silence()
    {
        let _ = send_downlink_datagram(
            conn,
            AUDIO_FLAG_DOWNLINK | AUDIO_FLAG_END_OF_TURN,
            *seq,
            *timestamp_ms,
            &eot_opus,
        );
        *seq = seq.wrapping_add(1);
        *timestamp_ms = timestamp_ms.wrapping_add(20);
    }

    if !reached_natural_eof || session_cancel.is_cancelled() {
        turn_cancel.cancel();
    }

    drop(chunk_rx);
    telemetry.mark_stopped();
    let _ = tokio::time::timeout(Duration::from_millis(50), reader_handle).await;
}

fn send_downlink_datagram(
    conn: &Connection,
    flags: u8,
    seq: u32,
    timestamp_ms: u32,
    opus_payload: &[u8],
) -> Result<()> {
    let header = AudioDatagramHeader {
        flags,
        sample_rate_khz: (DOWNLINK_SAMPLE_RATE / 1000) as u8,
        seq,
        timestamp_ms,
    }
    .encode()?;
    let mut packet = Vec::with_capacity(AUDIO_HEADER_LEN + opus_payload.len());
    packet.extend_from_slice(&header);
    packet.extend_from_slice(opus_payload);
    conn.send_datagram(Bytes::from(packet))
        .map_err(|e| anyhow::anyhow!("Failed to send downlink audio datagram: {e}"))?;
    Ok(())
}

#[derive(Debug, Clone, Serialize)]
pub struct AppSelftestReport {
    pub unauthorized_rejected: bool,
    pub qr_pairing_ok: bool,
    pub token_replay_rejected: bool,
    pub paired_reconnect_and_rpc_ok: bool,
    pub opus_datagram_roundtrip_ok: bool,
    pub revoked_device_rejected: bool,
    pub roundtrip_ms: f64,
}

async fn read_response_for_id(
    recv: &mut iroh::endpoint::RecvStream,
    expected_id: &str,
) -> Result<crate::transport::protocol::RpcResponse> {
    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            bail!("Timed out waiting for RPC response id={expected_id}");
        }
        let frame = tokio::time::timeout(remaining, read_control_frame(recv))
            .await
            .context("Timed out reading control frame")??;
        match frame {
            Some(ControlFrame::Response(resp)) if resp.id == expected_id => return Ok(resp),
            Some(ControlFrame::Event(_)) => continue,
            Some(other) => {
                bail!("Unexpected control frame while awaiting {expected_id}: {other:?}")
            }
            None => bail!("Control stream closed while awaiting {expected_id}"),
        }
    }
}

fn check_unix_0600(path: &Path) -> Result<bool> {
    if !path.is_file() {
        return Ok(false);
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(path)?.permissions().mode();
        Ok((mode & 0o077) == 0)
    }
    #[cfg(not(unix))]
    {
        Ok(true)
    }
}

fn synth_sine_i16(sample_rate: u32, freq_hz: f32, count: usize, start_idx: usize) -> Vec<i16> {
    (0..count)
        .map(|i| {
            let t = (start_idx + i) as f32 / sample_rate as f32;
            let v = 0.5 * (2.0 * std::f32::consts::PI * freq_hz * t).sin();
            f32_to_i16_clamped(v)
        })
        .collect()
}

/// Runs the deterministic 6-check loopback selftest against real Iroh endpoints and Opus codecs.
pub async fn run_app_selftest_with_dispatcher(
    dispatcher: Arc<dyn ControlDispatcher>,
    devices_path: PathBuf,
) -> Result<AppSelftestReport> {
    run_app_selftest_with_dispatcher_and_lock(dispatcher, devices_path, Arc::new(Mutex::new(())))
        .await
}

/// Runs the deterministic 6-check loopback selftest sharing `devices_lock` with the caller's dispatcher.
pub async fn run_app_selftest_with_dispatcher_and_lock(
    dispatcher: Arc<dyn ControlDispatcher>,
    devices_path: PathBuf,
    devices_lock: Arc<Mutex<()>>,
) -> Result<AppSelftestReport> {
    if devices_path.exists() {
        let _ = std::fs::remove_file(&devices_path);
    }

    let host_identity = HostIdentity::generate(Some("pace-selftest".to_string()))?;
    let (in_tx, mut in_rx) = mpsc::unbounded_channel::<IngressAudio>();
    let (turn_tx, turn_rx) = mpsc::unbounded_channel::<OutboundTurn>();
    let (call_started_tx, mut call_started_rx) = mpsc::unbounded_channel::<()>();
    let (control_tx, mut control_rx) = mpsc::unbounded_channel::<PipelineControl>();
    let shutdown = CancellationToken::new();

    let started = spawn_iroh_app_daemon(
        IrohAppServerConfig {
            identity: host_identity,
            devices_path: devices_path.clone(),
            devices_lock,
            relay_url: None,
            force_pair_mode: true,
            loopback_only: true,
            print_qr: false,
        },
        dispatcher,
        IrohAppSessionChannels {
            in_tx,
            turn_rx,
            call_started_tx,
            control_tx,
        },
        shutdown.clone(),
        false,
    )
    .await?;

    let server_addr = started.endpoint_addr;
    let pairing_uri = started
        .pairing_uri
        .context("Expected pairing URI when force_pair_mode is enabled")?;

    // Check 1: Unpaired client with wrong token is rejected and closed.
    let unauthorized_rejected = {
        let ep = Endpoint::builder(presets::Minimal)
            .relay_mode(RelayMode::Disabled)
            .bind()
            .await
            .map_err(|e| anyhow::anyhow!("Selftest check 1 endpoint bind failed: {e}"))?;
        let rejected = match ep.connect(server_addr.clone(), PACE_APP_ALPN).await {
            Err(_) => true,
            Ok(conn) => async {
                let (mut send, mut recv) = conn.open_bi().await?;
                write_control_frame(
                    &mut send,
                    &ControlFrame::PairComplete {
                        pair_token: "invalid-token-0000".to_string(),
                        device_name: "Rogue Android".to_string(),
                        platform: DevicePlatform::Android,
                    },
                )
                .await?;
                let resp =
                    tokio::time::timeout(Duration::from_secs(2), read_control_frame(&mut recv))
                        .await;
                let saw_rejection = matches!(
                    resp,
                    Ok(Ok(Some(ControlFrame::Error { .. }))) | Ok(Ok(None)) | Ok(Err(_))
                );
                let closed = tokio::time::timeout(Duration::from_secs(2), conn.closed())
                    .await
                    .is_ok();
                Ok::<bool, anyhow::Error>(saw_rejection && closed)
            }
            .await
            .unwrap_or(true),
        };
        ep.close().await;
        rejected
    };

    // Check 2: Parse QR pairing URI, complete pairing with valid token, verify 0600 registry.
    let parsed_uri = parse_pairing_uri(&pairing_uri)?;
    let client_secret_key = HostIdentity::generate(None)?.secret_key;
    let mut paired_device_id = String::new();
    let qr_pairing_ok = {
        let ep = Endpoint::builder(presets::Minimal)
            .secret_key(client_secret_key.clone())
            .relay_mode(RelayMode::Disabled)
            .bind()
            .await
            .map_err(|e| anyhow::anyhow!("Selftest check 2 endpoint bind failed: {e}"))?;
        let ok = if parsed_uri.endpoint_id != server_addr.id {
            false
        } else {
            let conn = ep
                .connect(server_addr.clone(), PACE_APP_ALPN)
                .await
                .map_err(|e| anyhow::anyhow!("Selftest check 2 connect failed: {e}"))?;
            let (mut send, mut recv) = conn
                .open_bi()
                .await
                .map_err(|e| anyhow::anyhow!("Selftest check 2 open_bi failed: {e}"))?;
            write_control_frame(
                &mut send,
                &ControlFrame::PairComplete {
                    pair_token: parsed_uri.token.clone(),
                    device_name: "Selftest Pixel".to_string(),
                    platform: DevicePlatform::Android,
                },
            )
            .await?;
            let reply = tokio::time::timeout(Duration::from_secs(2), read_control_frame(&mut recv))
                .await
                .context("Selftest check 2 timeout")??;
            let paired = match reply {
                Some(ControlFrame::PairOk {
                    device_id,
                    host_name,
                }) if !device_id.is_empty() && !host_name.is_empty() => {
                    paired_device_id = device_id;
                    true
                }
                _ => false,
            };
            conn.close(VarInt::from_u32(0), b"pair_done");
            paired && check_unix_0600(&devices_path)?
        };
        ep.close().await;
        ok
    };

    // Check 3: Second client replaying the exact same pairing token is rejected.
    let token_replay_rejected = {
        let ep = Endpoint::builder(presets::Minimal)
            .relay_mode(RelayMode::Disabled)
            .bind()
            .await
            .map_err(|e| anyhow::anyhow!("Selftest check 3 endpoint bind failed: {e}"))?;
        let rejected = match ep.connect(server_addr.clone(), PACE_APP_ALPN).await {
            Err(_) => true,
            Ok(conn) => {
                let not_paired = match conn.open_bi().await {
                    Err(_) => true,
                    Ok((mut send, mut recv)) => {
                        let _ = write_control_frame(
                            &mut send,
                            &ControlFrame::PairComplete {
                                pair_token: parsed_uri.token.clone(),
                                device_name: "Replay Android".to_string(),
                                platform: DevicePlatform::Android,
                            },
                        )
                        .await;
                        !matches!(
                            tokio::time::timeout(
                                Duration::from_secs(2),
                                read_control_frame(&mut recv),
                            )
                            .await,
                            Ok(Ok(Some(ControlFrame::PairOk { .. })))
                                | Ok(Ok(Some(ControlFrame::AuthOk { .. })))
                        )
                    }
                };
                let closed = tokio::time::timeout(Duration::from_secs(2), conn.closed())
                    .await
                    .is_ok();
                not_paired && closed
            }
        };
        ep.close().await;
        rejected
    };

    // Check 4: Paired device reconnects with AuthHello (no token) and runs RPCs.
    let reconn_ep = Endpoint::builder(presets::Minimal)
        .secret_key(client_secret_key.clone())
        .relay_mode(RelayMode::Disabled)
        .bind()
        .await
        .map_err(|e| anyhow::anyhow!("Selftest check 4 endpoint bind failed: {e}"))?;

    let conn = reconn_ep
        .connect(server_addr.clone(), PACE_APP_ALPN)
        .await
        .map_err(|e| anyhow::anyhow!("Selftest check 4 connect failed: {e}"))?;
    let (mut send, mut recv) = conn
        .open_bi()
        .await
        .map_err(|e| anyhow::anyhow!("Selftest check 4 open_bi failed: {e}"))?;

    write_control_frame(
        &mut send,
        &ControlFrame::AuthHello {
            protocol_version: PROTOCOL_VERSION,
            client_ns_active: true,
        },
    )
    .await?;

    let auth_ok = match tokio::time::timeout(Duration::from_secs(2), read_control_frame(&mut recv))
        .await
        .context("Selftest check 4 AuthOk timeout")??
    {
        Some(ControlFrame::AuthOk { device_id, .. }) => device_id == paired_device_id,
        _ => false,
    };

    let call_started_ok = tokio::time::timeout(Duration::from_secs(1), call_started_rx.recv())
        .await
        .is_ok();
    let ns_ctrl_ok = matches!(
        tokio::time::timeout(Duration::from_secs(1), control_rx.recv()).await,
        Ok(Some(PipelineControl::SetClientNsActive(true)))
    );

    write_control_frame(
        &mut send,
        &ControlFrame::Request(RpcRequest {
            v: PROTOCOL_VERSION,
            id: "selftest_snap".to_string(),
            method: "host.get_snapshot".to_string(),
            params: json!({}),
        }),
    )
    .await?;
    let snap_resp = read_response_for_id(&mut recv, "selftest_snap").await?;

    write_control_frame(
        &mut send,
        &ControlFrame::Request(RpcRequest {
            v: PROTOCOL_VERSION,
            id: "selftest_models".to_string(),
            method: "models.catalog".to_string(),
            params: json!({}),
        }),
    )
    .await?;
    let models_resp = read_response_for_id(&mut recv, "selftest_models").await?;

    let paired_reconnect_and_rpc_ok =
        auth_ok && call_started_ok && ns_ctrl_ok && snap_resp.ok && models_resp.ok;

    // Check 5: Bidirectional Opus datagram roundtrip (5x 20 ms uplink + 5x 20 ms downlink).
    let rt_start = Instant::now();
    let mut client_up_enc =
        Encoder::new(UPLINK_TARGET_SAMPLE_RATE, Channels::Mono, Application::Voip)
            .map_err(|e| anyhow::anyhow!("Selftest uplink Opus encoder init failed: {e}"))?;
    let mut enc_buf = vec![0u8; MAX_OPUS_PACKET_BYTES];
    for frame_idx in 0u32..5 {
        let pcm = synth_sine_i16(
            UPLINK_TARGET_SAMPLE_RATE,
            440.0,
            UPLINK_FRAME_SAMPLES_16K,
            frame_idx as usize * UPLINK_FRAME_SAMPLES_16K,
        );
        let n = client_up_enc
            .encode(&pcm, &mut enc_buf)
            .map_err(|e| anyhow::anyhow!("Selftest uplink Opus encode failed: {e}"))?;
        let hdr = AudioDatagramHeader {
            flags: AUDIO_FLAG_CLIENT_NS_ACTIVE,
            sample_rate_khz: 16,
            seq: frame_idx,
            timestamp_ms: frame_idx * 20,
        }
        .encode()?;
        let mut pkt = Vec::with_capacity(AUDIO_HEADER_LEN + n);
        pkt.extend_from_slice(&hdr);
        pkt.extend_from_slice(&enc_buf[..n]);
        conn.send_datagram(Bytes::from(pkt))
            .map_err(|e| anyhow::anyhow!("Selftest uplink send_datagram failed: {e}"))?;
    }

    let mut uplink_live_samples = 0usize;
    let mut uplink_peak: i16 = 0;
    let up_deadline = Instant::now() + Duration::from_secs(2);
    while uplink_live_samples < UPLINK_FRAME_SAMPLES_16K * 5 {
        let rem = up_deadline.saturating_duration_since(Instant::now());
        if rem.is_zero() {
            break;
        }
        match tokio::time::timeout(rem, in_rx.recv()).await {
            Ok(Some(chunk)) if !chunk.is_synthetic_silence => {
                uplink_live_samples += chunk.samples.len();
                for &s in &chunk.samples {
                    uplink_peak = uplink_peak.max(s.saturating_abs());
                }
            }
            Ok(Some(_)) => continue,
            _ => break,
        }
    }
    let uplink_ok = uplink_live_samples >= UPLINK_FRAME_SAMPLES_16K * 3 && uplink_peak > 500;

    // Push 5x 20 ms 24 kHz sine wave into an OutboundTurn and decode downlink datagrams on client.
    let turn_cancel = CancellationToken::new();
    let (pipe_writer, pipe_reader, telemetry) =
        PipeMediaSource::pair(DOWNLINK_SAMPLE_RATE, turn_cancel.clone());
    let down_pcm = synth_sine_i16(
        DOWNLINK_SAMPLE_RATE,
        440.0,
        DOWNLINK_FRAME_SAMPLES_24K * 5,
        0,
    );
    let mut down_pcm_le = Vec::with_capacity(down_pcm.len() * 2);
    for s in down_pcm {
        down_pcm_le.extend_from_slice(&s.to_le_bytes());
    }
    pipe_writer.push_pcm16_le(&down_pcm_le);
    pipe_writer.finish();

    let (_vol_tx, volume_rx) = watch::channel(1.0f32);
    let (_note_tx, companion_note_rx) = oneshot::channel();
    turn_tx.send(OutboundTurn {
        sample_rate: DOWNLINK_SAMPLE_RATE,
        pipe_reader,
        spoken_text: "selftest tone".to_string(),
        cancel: turn_cancel,
        volume_rx,
        telemetry,
        companion_note_rx,
    })?;

    let mut client_down_dec = Decoder::new(DOWNLINK_SAMPLE_RATE, Channels::Mono)
        .map_err(|e| anyhow::anyhow!("Selftest downlink Opus decoder init failed: {e}"))?;
    let mut dec_buf = vec![0i16; DOWNLINK_FRAME_SAMPLES_24K * 2];
    let mut downlink_frames = 0usize;
    let mut downlink_peak: i16 = 0;
    let down_deadline = Instant::now() + Duration::from_secs(2);
    while downlink_frames < 5 {
        let rem = down_deadline.saturating_duration_since(Instant::now());
        if rem.is_zero() {
            break;
        }
        match tokio::time::timeout(rem, conn.read_datagram()).await {
            Ok(Ok(pkt)) => {
                let Ok((hdr, payload)) = AudioDatagramHeader::decode(&pkt) else {
                    continue;
                };
                if (hdr.flags & AUDIO_FLAG_DOWNLINK) == 0 || hdr.sample_rate_khz != 24 {
                    continue;
                }
                if let Ok(n) = client_down_dec.decode(payload, &mut dec_buf, false) {
                    for &s in &dec_buf[..n] {
                        downlink_peak = downlink_peak.max(s.saturating_abs());
                    }
                    if (hdr.flags & AUDIO_FLAG_END_OF_TURN) != 0 {
                        break;
                    }
                    downlink_frames += 1;
                }
            }
            _ => break,
        }
    }
    let downlink_ok = downlink_frames >= 3 && downlink_peak > 500;
    let opus_datagram_roundtrip_ok = uplink_ok && downlink_ok;
    let roundtrip_ms = rt_start.elapsed().as_secs_f64() * 1000.0;

    // Check 6: Revoke device via RPC -> active connection closes AND reconnect is rejected.
    write_control_frame(
        &mut send,
        &ControlFrame::Request(RpcRequest {
            v: PROTOCOL_VERSION,
            id: "selftest_revoke".to_string(),
            method: "devices.revoke".to_string(),
            params: json!({ "device_id": paired_device_id }),
        }),
    )
    .await?;

    let active_closed = tokio::time::timeout(Duration::from_secs(2), conn.closed())
        .await
        .is_ok();
    reconn_ep.close().await;

    let reconnect_rejected = {
        let ep = Endpoint::builder(presets::Minimal)
            .secret_key(client_secret_key)
            .relay_mode(RelayMode::Disabled)
            .bind()
            .await
            .map_err(|e| anyhow::anyhow!("Selftest check 6 endpoint bind failed: {e}"))?;
        let rejected = match ep.connect(server_addr.clone(), PACE_APP_ALPN).await {
            Err(_) => true,
            Ok(reconn) => {
                let not_authed = match reconn.open_bi().await {
                    Err(_) => true,
                    Ok((mut s, mut r)) => {
                        let _ = write_control_frame(
                            &mut s,
                            &ControlFrame::AuthHello {
                                protocol_version: PROTOCOL_VERSION,
                                client_ns_active: false,
                            },
                        )
                        .await;
                        !matches!(
                            tokio::time::timeout(
                                Duration::from_secs(2),
                                read_control_frame(&mut r),
                            )
                            .await,
                            Ok(Ok(Some(ControlFrame::AuthOk { .. })))
                        )
                    }
                };
                let closed = tokio::time::timeout(Duration::from_secs(2), reconn.closed())
                    .await
                    .is_ok();
                not_authed && closed
            }
        };
        ep.close().await;
        rejected
    };
    let revoked_device_rejected = active_closed && reconnect_rejected;

    shutdown.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(3), started.join_handle).await;

    Ok(AppSelftestReport {
        unauthorized_rejected,
        qr_pairing_ok,
        token_replay_rejected,
        paired_reconnect_and_rpc_ok,
        opus_datagram_roundtrip_ok,
        revoked_device_rejected,
        roundtrip_ms,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::transport::protocol::{RpcEvent, RpcResponse};
    use async_trait::async_trait;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn unique_temp_path(name: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let dir =
            std::env::temp_dir().join(format!("pace-iroh-app-test-{}-{nanos}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        dir.join(name)
    }

    fn rms_i16(samples: &[i16]) -> f32 {
        if samples.is_empty() {
            return 0.0;
        }
        let sum_sq: f64 = samples
            .iter()
            .map(|&s| {
                let f = s as f64 / 32_768.0;
                f * f
            })
            .sum();
        (sum_sq / samples.len() as f64).sqrt() as f32
    }

    #[tokio::test]
    async fn control_frame_length_prefix_and_bounds_check() {
        let (mut writer, mut reader) = tokio::io::duplex(64 * 1024);

        let req_frame = ControlFrame::Request(RpcRequest {
            v: PROTOCOL_VERSION,
            id: "req_42".to_string(),
            method: "host.get_snapshot".to_string(),
            params: json!({ "verbose": true }),
        });
        write_control_frame(&mut writer, &req_frame).await.unwrap();
        let read_back = read_control_frame(&mut reader).await.unwrap();
        assert_eq!(read_back, Some(req_frame));

        // Reject zero-length frame before allocation.
        writer.write_all(&0u32.to_be_bytes()).await.unwrap();
        let zero_err = read_control_frame(&mut reader).await.unwrap_err();
        assert!(
            zero_err.to_string().contains("length: 0"),
            "unexpected error: {zero_err}"
        );

        // Reject oversized frame (> MAX_CONTROL_FRAME_BYTES) before allocation.
        let too_large = (MAX_CONTROL_FRAME_BYTES as u32) + 1;
        writer.write_all(&too_large.to_be_bytes()).await.unwrap();
        let big_err = read_control_frame(&mut reader).await.unwrap_err();
        assert!(
            big_err.to_string().contains("MAX_CONTROL_FRAME_BYTES"),
            "unexpected error: {big_err}"
        );

        // Clean EOF before header bytes returns Ok(None).
        drop(writer);
        assert_eq!(read_control_frame(&mut reader).await.unwrap(), None);
    }

    #[test]
    fn opus_codec_roundtrip_and_silence_feeder() {
        let mut decoder = UplinkOpusDecoder::new();
        let mut out_buf = vec![0u8; MAX_OPUS_PACKET_BYTES];

        // 1. 16 kHz decode + 1-packet FEC gap + >5-packet burst-capped PLC.
        let mut enc16 = Encoder::new(16_000, Channels::Mono, Application::Voip).unwrap();
        enc16.set_bitrate(Bitrate::Bits(28_000)).unwrap();
        enc16.set_inband_fec(true).unwrap();
        enc16.set_packet_loss_perc(15).unwrap();

        let mut packets16 = Vec::new();
        for i in 0..12 {
            let pcm = synth_sine_i16(16_000, 440.0, 320, i * 320);
            let n = enc16.encode(&pcm, &mut out_buf).unwrap();
            packets16.push(out_buf[..n].to_vec());
        }

        let p0 = decoder.decode_packet(16, 0, &packets16[0]).unwrap();
        assert_eq!(p0.len(), 320);

        // Skip seq 1 -> 1-packet gap triggers FEC + current frame = 640 samples.
        let p2 = decoder.decode_packet(16, 2, &packets16[2]).unwrap();
        assert_eq!(p2.len(), 640);
        assert!(rms_i16(&p2) > 0.05, "expected non-zero energy after FEC");

        // Skip seq 3..=10 (8 missing packets) -> capped at 5 PLC frames + current frame = 6 * 320.
        let p11 = decoder.decode_packet(16, 11, &packets16[11]).unwrap();
        assert_eq!(p11.len(), (MAX_PLC_FRAMES + 1) * 320);

        // 2. 24 kHz -> 16 kHz resampling on the same decoder instance.
        let mut enc24 = Encoder::new(24_000, Channels::Mono, Application::Voip).unwrap();
        let mut pcm24_out = Vec::new();
        for i in 0..4 {
            let pcm = synth_sine_i16(24_000, 440.0, 480, i * 480);
            let n = enc24.encode(&pcm, &mut out_buf).unwrap();
            let decoded = decoder
                .decode_packet(24, 12 + i as u32, &out_buf[..n])
                .unwrap();
            assert_eq!(decoded.len(), 320);
            pcm24_out.extend_from_slice(&decoded);
        }
        assert!(rms_i16(&pcm24_out) > 0.05, "24k->16k output lacked energy");

        // 3. 48 kHz -> 16 kHz resampling on the same decoder instance.
        let mut enc48 = Encoder::new(48_000, Channels::Mono, Application::Voip).unwrap();
        let mut pcm48_out = Vec::new();
        for i in 0..4 {
            let pcm = synth_sine_i16(48_000, 440.0, 960, i * 960);
            let n = enc48.encode(&pcm, &mut out_buf).unwrap();
            let decoded = decoder
                .decode_packet(48, 16 + i as u32, &out_buf[..n])
                .unwrap();
            assert_eq!(decoded.len(), 320);
            pcm48_out.extend_from_slice(&decoded);
        }
        assert!(rms_i16(&pcm48_out) > 0.05, "48k->16k output lacked energy");

        // 4. DownlinkOpusEncoder 24 kHz mono + ducking gain.
        let mut down_enc = DownlinkOpusEncoder::new().unwrap();
        let mut down_dec = Decoder::new(24_000, Channels::Mono).unwrap();
        let mut dec_scratch = vec![0i16; 960];

        let mut full_pcm = Vec::new();
        let mut ducked_pcm = Vec::new();
        for i in 0..4 {
            let raw_f32_le: Vec<u8> = (0..DOWNLINK_FRAME_SAMPLES_24K)
                .flat_map(|j| {
                    let t = (i * DOWNLINK_FRAME_SAMPLES_24K + j) as f32 / 24_000.0;
                    let s = 0.6 * (2.0 * std::f32::consts::PI * 440.0 * t).sin();
                    s.to_le_bytes()
                })
                .collect();
            let full_pkt = down_enc.encode_f32_le_with_gain(&raw_f32_le, 1.0).unwrap();
            let n = down_dec.decode(&full_pkt, &mut dec_scratch, false).unwrap();
            assert_eq!(n, DOWNLINK_FRAME_SAMPLES_24K);
            full_pcm.extend_from_slice(&dec_scratch[..n]);
        }

        let mut down_enc_duck = DownlinkOpusEncoder::new().unwrap();
        let mut down_dec_duck = Decoder::new(24_000, Channels::Mono).unwrap();
        for i in 0..4 {
            let raw_f32_le: Vec<u8> = (0..DOWNLINK_FRAME_SAMPLES_24K)
                .flat_map(|j| {
                    let t = (i * DOWNLINK_FRAME_SAMPLES_24K + j) as f32 / 24_000.0;
                    let s = 0.6 * (2.0 * std::f32::consts::PI * 440.0 * t).sin();
                    s.to_le_bytes()
                })
                .collect();
            let duck_pkt = down_enc_duck
                .encode_f32_le_with_gain(&raw_f32_le, 0.2)
                .unwrap();
            let n = down_dec_duck
                .decode(&duck_pkt, &mut dec_scratch, false)
                .unwrap();
            assert_eq!(n, DOWNLINK_FRAME_SAMPLES_24K);
            ducked_pcm.extend_from_slice(&dec_scratch[..n]);
        }
        let full_rms = rms_i16(&full_pcm);
        let ducked_rms = rms_i16(&ducked_pcm);
        assert!(full_rms > 0.15, "full_rms={full_rms}");
        assert!(
            ducked_rms > 0.01 && ducked_rms < full_rms * 0.45,
            "ducked_rms={ducked_rms}, full_rms={full_rms}"
        );

        // 5. SilenceFeeder never emits before live audio and caps strictly at 3.5 s.
        let mut feeder = SilenceFeeder::new();
        let t0 = Instant::now();
        assert!(feeder.poll(t0).is_none());
        assert!(feeder.poll(t0 + Duration::from_secs(1)).is_none());

        feeder.on_live_audio(t0);
        let mut emitted = 0usize;
        for step in 0..250u64 {
            let now = t0 + Duration::from_millis(step * 20);
            if let Some(chunk) = feeder.poll(now) {
                assert!(chunk.is_synthetic_silence);
                assert_eq!(chunk.samples.len(), UPLINK_FRAME_SAMPLES_16K);
                assert!(chunk.samples.iter().all(|&s| s == 0));
                emitted += 1;
            }
        }
        assert!((150..=175).contains(&emitted), "emitted={emitted}");
        assert!(feeder.poll(t0 + Duration::from_secs(4)).is_none());

        // Re-arms cleanly when new live audio arrives.
        let t1 = t0 + Duration::from_secs(5);
        feeder.on_live_audio(t1);
        assert!(feeder.poll(t1 + Duration::from_millis(40)).is_some());
    }

    struct MockControlDispatcher {
        events_tx: broadcast::Sender<RpcEvent>,
        revocations_tx: broadcast::Sender<String>,
        devices_path: PathBuf,
    }

    impl MockControlDispatcher {
        fn new(devices_path: PathBuf) -> Self {
            let (events_tx, _) = broadcast::channel(32);
            let (revocations_tx, _) = broadcast::channel(32);
            Self {
                events_tx,
                revocations_tx,
                devices_path,
            }
        }
    }

    #[async_trait]
    impl ControlDispatcher for MockControlDispatcher {
        async fn handle_request(&self, _device_id: &str, req: RpcRequest) -> RpcResponse {
            match req.method.as_str() {
                "host.get_snapshot" => RpcResponse::ok(req.id, json!({ "status": "ok" })),
                "models.catalog" => RpcResponse::ok(req.id, json!({ "models": [] })),
                "devices.revoke" => {
                    let Some(target) = req.params.get("device_id").and_then(|v| v.as_str()) else {
                        return RpcResponse::err(req.id, "INVALID_PARAMS", "missing device_id");
                    };
                    if let Ok(mut reg) = DeviceRegistry::load(&self.devices_path)
                        && reg.revoke(target)
                    {
                        let _ = reg.save_0600(&self.devices_path);
                    }
                    let _ = self.revocations_tx.send(target.to_string());
                    RpcResponse::ok(req.id, json!({ "revoked": target }))
                }
                other => RpcResponse::err(req.id, "UNKNOWN_METHOD", format!("unknown {other}")),
            }
        }

        fn subscribe_events(&self) -> broadcast::Receiver<RpcEvent> {
            self.events_tx.subscribe()
        }

        fn subscribe_revocations(&self) -> broadcast::Receiver<String> {
            self.revocations_tx.subscribe()
        }
    }

    #[tokio::test]
    async fn app_loopback_selftest_passes_end_to_end() {
        let devices_path = unique_temp_path("devices.json");
        let dispatcher = Arc::new(MockControlDispatcher::new(devices_path.clone()));
        let report = run_app_selftest_with_dispatcher(dispatcher, devices_path.clone())
            .await
            .unwrap();

        assert!(report.unauthorized_rejected, "report={report:?}");
        assert!(report.qr_pairing_ok, "report={report:?}");
        assert!(report.token_replay_rejected, "report={report:?}");
        assert!(report.paired_reconnect_and_rpc_ok, "report={report:?}");
        assert!(report.opus_datagram_roundtrip_ok, "report={report:?}");
        assert!(report.revoked_device_rejected, "report={report:?}");
        assert!(report.roundtrip_ms > 0.0, "report={report:?}");

        if let Some(parent) = devices_path.parent() {
            let _ = std::fs::remove_dir_all(parent);
        }
    }

    #[tokio::test]
    async fn already_paired_endpoint_can_repair_while_token_active() {
        let devices_path = unique_temp_path("devices-repair.json");
        let client_identity = HostIdentity::generate(Some("pixel-client".to_string())).unwrap();
        let mut initial_reg = DeviceRegistry::default();
        let initial_dev = initial_reg.upsert_device(
            &client_identity.endpoint_id(),
            "Old Pixel".to_string(),
            DevicePlatform::Android,
        );
        initial_reg.save_0600(&devices_path).unwrap();

        let host_identity = HostIdentity::generate(Some("pace-repair-host".to_string())).unwrap();
        let devices_lock = Arc::new(Mutex::new(()));
        let dispatcher = Arc::new(MockControlDispatcher::new(devices_path.clone()));
        let (in_tx, _in_rx) = mpsc::unbounded_channel::<IngressAudio>();
        let (_turn_tx, turn_rx) = mpsc::unbounded_channel::<OutboundTurn>();
        let (call_started_tx, _call_started_rx) = mpsc::unbounded_channel::<()>();
        let (control_tx, _control_rx) = mpsc::unbounded_channel::<PipelineControl>();
        let shutdown = CancellationToken::new();

        let started = spawn_iroh_app_daemon(
            IrohAppServerConfig {
                identity: host_identity,
                devices_path: devices_path.clone(),
                devices_lock,
                relay_url: None,
                force_pair_mode: true,
                loopback_only: true,
                print_qr: false,
            },
            dispatcher,
            IrohAppSessionChannels {
                in_tx,
                turn_rx,
                call_started_tx,
                control_tx,
            },
            shutdown.clone(),
            false,
        )
        .await
        .unwrap();

        let server_addr = started.endpoint_addr;
        let parsed_uri = parse_pairing_uri(
            started
                .pairing_uri
                .as_deref()
                .expect("force_pair_mode must issue pairing URI"),
        )
        .unwrap();

        // 1. Already-paired endpoint sending a WRONG token must still be rejected with PAIR_FAILED.
        {
            let ep = Endpoint::builder(presets::Minimal)
                .secret_key(client_identity.secret_key.clone())
                .relay_mode(RelayMode::Disabled)
                .bind()
                .await
                .unwrap();
            let conn = ep
                .connect(server_addr.clone(), PACE_APP_ALPN)
                .await
                .unwrap();
            let (mut send, mut recv) = conn.open_bi().await.unwrap();
            write_control_frame(
                &mut send,
                &ControlFrame::PairComplete {
                    pair_token: "wrong-token-9999".to_string(),
                    device_name: "Bad Rename".to_string(),
                    platform: DevicePlatform::Android,
                },
            )
            .await
            .unwrap();
            let reply = tokio::time::timeout(Duration::from_secs(2), read_control_frame(&mut recv))
                .await
                .unwrap()
                .unwrap();
            assert!(
                matches!(reply, Some(ControlFrame::Error { ref code, .. }) if code == "PAIR_FAILED"),
                "expected PAIR_FAILED, got {reply:?}"
            );
            let _ = tokio::time::timeout(Duration::from_secs(2), conn.closed()).await;
            ep.close().await;
        }

        // 2. Already-paired endpoint sending the VALID token succeeds with PairOk and updates name.
        {
            let ep = Endpoint::builder(presets::Minimal)
                .secret_key(client_identity.secret_key.clone())
                .relay_mode(RelayMode::Disabled)
                .bind()
                .await
                .unwrap();
            let conn = ep
                .connect(server_addr.clone(), PACE_APP_ALPN)
                .await
                .unwrap();
            let (mut send, mut recv) = conn.open_bi().await.unwrap();
            write_control_frame(
                &mut send,
                &ControlFrame::PairComplete {
                    pair_token: parsed_uri.token.clone(),
                    device_name: "Renamed Pixel".to_string(),
                    platform: DevicePlatform::Android,
                },
            )
            .await
            .unwrap();
            let reply = tokio::time::timeout(Duration::from_secs(2), read_control_frame(&mut recv))
                .await
                .unwrap()
                .unwrap();
            assert!(
                matches!(
                    reply,
                    Some(ControlFrame::PairOk { ref device_id, .. }) if *device_id == initial_dev.device_id
                ),
                "expected PairOk for re-pairing, got {reply:?}"
            );
            conn.close(VarInt::from_u32(0), b"done");
            ep.close().await;
        }

        let updated_reg = DeviceRegistry::load(&devices_path).unwrap();
        let active = updated_reg.active_devices();
        assert_eq!(active.len(), 1);
        assert_eq!(active[0].device_id, initial_dev.device_id);
        assert_eq!(active[0].name, "Renamed Pixel");

        // 3. After token consumption, sending PairComplete again must fail with EXPECTED_AUTH_HELLO.
        {
            let ep = Endpoint::builder(presets::Minimal)
                .secret_key(client_identity.secret_key.clone())
                .relay_mode(RelayMode::Disabled)
                .bind()
                .await
                .unwrap();
            let conn = ep
                .connect(server_addr.clone(), PACE_APP_ALPN)
                .await
                .unwrap();
            let (mut send, mut recv) = conn.open_bi().await.unwrap();
            write_control_frame(
                &mut send,
                &ControlFrame::PairComplete {
                    pair_token: parsed_uri.token.clone(),
                    device_name: "Replay Rename".to_string(),
                    platform: DevicePlatform::Android,
                },
            )
            .await
            .unwrap();
            let reply = tokio::time::timeout(Duration::from_secs(2), read_control_frame(&mut recv))
                .await
                .unwrap()
                .unwrap();
            assert!(
                matches!(
                    reply,
                    Some(ControlFrame::Error { ref code, .. }) if code == "EXPECTED_AUTH_HELLO"
                ),
                "expected EXPECTED_AUTH_HELLO after token consumed, got {reply:?}"
            );
            ep.close().await;
        }

        // 4. Normal AuthHello reconnect continues to work cleanly.
        {
            let ep = Endpoint::builder(presets::Minimal)
                .secret_key(client_identity.secret_key.clone())
                .relay_mode(RelayMode::Disabled)
                .bind()
                .await
                .unwrap();
            let conn = ep
                .connect(server_addr.clone(), PACE_APP_ALPN)
                .await
                .unwrap();
            let (mut send, mut recv) = conn.open_bi().await.unwrap();
            write_control_frame(
                &mut send,
                &ControlFrame::AuthHello {
                    protocol_version: PROTOCOL_VERSION,
                    client_ns_active: false,
                },
            )
            .await
            .unwrap();
            let reply = tokio::time::timeout(Duration::from_secs(2), read_control_frame(&mut recv))
                .await
                .unwrap()
                .unwrap();
            assert!(
                matches!(
                    reply,
                    Some(ControlFrame::AuthOk { ref device_id, .. }) if *device_id == initial_dev.device_id
                ),
                "expected AuthOk after re-pairing, got {reply:?}"
            );
            conn.close(VarInt::from_u32(0), b"done");
            ep.close().await;
        }

        shutdown.cancel();
        let _ = tokio::time::timeout(Duration::from_secs(3), started.join_handle).await;
        if let Some(parent) = devices_path.parent() {
            let _ = std::fs::remove_dir_all(parent);
        }
    }
}
