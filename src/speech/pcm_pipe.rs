use std::collections::VecDeque;
use std::io::{self, Read, Seek, SeekFrom};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;

#[cfg(feature = "discord-dave")]
use symphonia::core::io::MediaSource;

fn now_epoch_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// Shared real-time telemetry between the streaming PCM pipe, Songbird egress, and VAD barge-in loop.
#[derive(Debug, Default)]
pub struct PlaybackTelemetry {
    pub playing: AtomicBool,
    pub speech_playing: AtomicBool,
    pub ducked: AtomicBool,
    pub volume_bits: AtomicU32,
    pub pushed_samples: AtomicU64,
    pub played_samples: AtomicU64,
    pub sample_rate: AtomicU32,
    pub underrun_frames: AtomicU64,
    pub max_read_wait_us: AtomicU64,
    pub real_audio_bytes_read: AtomicU64,
    pub last_stopped_epoch_ms: AtomicU64,
    pub last_speech_epoch_ms: AtomicU64,
}

impl PlaybackTelemetry {
    pub fn new(sample_rate: u32) -> Arc<Self> {
        Arc::new(Self {
            playing: AtomicBool::new(false),
            speech_playing: AtomicBool::new(false),
            ducked: AtomicBool::new(false),
            volume_bits: AtomicU32::new(1.0f32.to_bits()),
            pushed_samples: AtomicU64::new(0),
            played_samples: AtomicU64::new(0),
            sample_rate: AtomicU32::new(sample_rate.max(1)),
            underrun_frames: AtomicU64::new(0),
            max_read_wait_us: AtomicU64::new(0),
            real_audio_bytes_read: AtomicU64::new(0),
            last_stopped_epoch_ms: AtomicU64::new(0),
            last_speech_epoch_ms: AtomicU64::new(0),
        })
    }

    pub fn set_volume(&self, v: f32) {
        self.volume_bits.store(v.to_bits(), Ordering::Relaxed);
        self.ducked.store(v < 0.5, Ordering::Relaxed);
    }

    #[allow(dead_code)]
    pub fn volume(&self) -> f32 {
        f32::from_bits(self.volume_bits.load(Ordering::Relaxed))
    }

    pub fn mark_speech_playing(&self) {
        self.speech_playing.store(true, Ordering::Relaxed);
        self.last_speech_epoch_ms
            .store(now_epoch_ms(), Ordering::Relaxed);
    }

    pub fn mark_speech_paused(&self) {
        if self.speech_playing.swap(false, Ordering::Relaxed) {
            self.last_speech_epoch_ms
                .store(now_epoch_ms(), Ordering::Relaxed);
        }
    }

    pub fn mark_stopped(&self) {
        let now = now_epoch_ms();
        if self.playing.swap(false, Ordering::Relaxed) {
            self.last_stopped_epoch_ms.store(now, Ordering::Relaxed);
        }
        if self.speech_playing.swap(false, Ordering::Relaxed) {
            self.last_speech_epoch_ms.store(now, Ordering::Relaxed);
        }
    }

    pub fn in_playback_or_echo_tail(&self, tail_ms: u64) -> bool {
        if self.playing.load(Ordering::Relaxed) {
            return true;
        }
        let stopped = self.last_stopped_epoch_ms.load(Ordering::Relaxed);
        stopped > 0 && now_epoch_ms().saturating_sub(stopped) <= tail_ms
    }

    /// True strictly while real synthesized TTS speech (not earcons or silent tool-call waits)
    /// is actively playing or within its trailing `tail_ms` acoustic echo guard.
    pub fn in_speech_playback_or_echo_tail(&self, tail_ms: u64) -> bool {
        if self.speech_playing.load(Ordering::Relaxed) {
            return true;
        }
        let last = self.last_speech_epoch_ms.load(Ordering::Relaxed);
        last > 0 && now_epoch_ms().saturating_sub(last) <= tail_ms
    }

    #[allow(dead_code)]
    pub fn played_ms(&self) -> u64 {
        let sr = self.sample_rate.load(Ordering::Relaxed).max(1) as u64;
        let samples = self.played_samples.load(Ordering::Relaxed);
        (samples * 1000) / sr
    }

    #[allow(dead_code)]
    pub fn pushed_ms(&self) -> u64 {
        let sr = self.sample_rate.load(Ordering::Relaxed).max(1) as u64;
        let samples = self.pushed_samples.load(Ordering::Relaxed);
        (samples * 1000) / sr
    }

    #[allow(dead_code)]
    pub fn max_read_wait_ms(&self) -> f64 {
        self.max_read_wait_us.load(Ordering::Relaxed) as f64 / 1000.0
    }
}

struct PipeState {
    buf: VecDeque<u8>, // f32le bytes, always pushed in 4-byte multiples
    odd_byte: Option<u8>,
    eof: bool,
    primed: bool,
    speech_started: bool,
    in_underrun: bool,
    last_sample: f32,
}

/// Async writer end of `CancelAwarePcmPipe`.
/// Uses cancel-aware high/low-water `Notify` backpressure instead of dropping unplayed audio.
#[derive(Clone)]
pub struct PcmPipeWriter {
    inner: Arc<(Mutex<PipeState>, Condvar)>,
    space_notify: Arc<Notify>,
    cancel: CancellationToken,
    sample_rate: u32,
    prime_bytes: usize,
    high_water_bytes: usize,
    telemetry: Arc<PlaybackTelemetry>,
}

/// Non-blocking real-time reader end feeding Songbird `RawAdapter` (48 kHz or 24 kHz mono `f32le`).
pub struct PipeMediaSource {
    inner: Arc<(Mutex<PipeState>, Condvar)>,
    space_notify: Arc<Notify>,
    cancel: CancellationToken,
    frame_bytes_20ms: usize,
    ramp_samples_2ms: usize,
    low_water_bytes: usize,
    max_wait: Duration,
    last_underrun_wait: Option<Instant>,
    telemetry: Arc<PlaybackTelemetry>,
}

impl PipeMediaSource {
    pub fn pair(
        sample_rate: u32,
        cancel: CancellationToken,
    ) -> (PcmPipeWriter, Self, Arc<PlaybackTelemetry>) {
        let sr = sample_rate.max(8_000);
        let frame_bytes_20ms = (sr as usize / 50) * 4;
        let ramp_samples_2ms = (sr as usize / 500).max(1);
        let prime_bytes = frame_bytes_20ms * 2; // 40 ms jitter pre-buffer
        let high_water_bytes = frame_bytes_20ms * 200; // 4.0 s backpressure pause
        let low_water_bytes = frame_bytes_20ms * 100; // 2.0 s resume threshold
        let telemetry = PlaybackTelemetry::new(sr);
        let space_notify = Arc::new(Notify::new());
        let inner = Arc::new((
            Mutex::new(PipeState {
                buf: VecDeque::with_capacity(frame_bytes_20ms * 24),
                odd_byte: None,
                eof: false,
                primed: false,
                speech_started: false,
                in_underrun: false,
                last_sample: 0.0,
            }),
            Condvar::new(),
        ));
        let writer = PcmPipeWriter {
            inner: inner.clone(),
            space_notify: space_notify.clone(),
            cancel: cancel.clone(),
            sample_rate: sr,
            prime_bytes,
            high_water_bytes,
            telemetry: telemetry.clone(),
        };
        let reader = Self {
            inner,
            space_notify,
            cancel,
            frame_bytes_20ms,
            ramp_samples_2ms,
            low_water_bytes,
            max_wait: Duration::from_millis(6),
            last_underrun_wait: None,
            telemetry: telemetry.clone(),
        };
        (writer, reader, telemetry)
    }

    #[allow(dead_code)]
    pub fn sample_rate(&self) -> u32 {
        self.telemetry.sample_rate.load(Ordering::Relaxed)
    }
}

impl PcmPipeWriter {
    #[allow(dead_code)]
    pub fn sample_rate(&self) -> u32 {
        self.telemetry.sample_rate.load(Ordering::Relaxed)
    }

    #[allow(dead_code)]
    pub fn cancel(&self) -> &CancellationToken {
        &self.cancel
    }

    #[allow(dead_code)]
    pub fn telemetry(&self) -> &Arc<PlaybackTelemetry> {
        &self.telemetry
    }

    /// Synchronous non-dropping push for earcons and unit tests.
    pub fn push_pcm16_le(&self, pcm16_le: &[u8]) -> bool {
        if self.cancel.is_cancelled() {
            return false;
        }
        let (lock, cv) = &*self.inner;
        let mut st = lock.lock().unwrap();
        if st.eof {
            return false;
        }
        let pushed = Self::push_pcm16_locked(&mut st, pcm16_le, self.prime_bytes);
        if pushed > 0 {
            self.telemetry
                .pushed_samples
                .fetch_add(pushed as u64, Ordering::Relaxed);
        }
        cv.notify_one();
        true
    }

    /// Cancel-aware async push with high/low-water backpressure (never drops unplayed speech).
    pub async fn push_pcm16_le_backpressured(&self, pcm16_le: &[u8]) -> bool {
        if pcm16_le.is_empty() {
            return !self.cancel.is_cancelled();
        }
        // Push in 40 ms chunks so fast TTS pauses cleanly at high_water_bytes instead of exploding.
        let chunk_bytes = ((self.sample_rate as usize / 25) * 2).max(64);
        let mut offset = 0usize;
        while offset < pcm16_le.len() {
            if !self.wait_for_capacity().await {
                return false;
            }
            let end = (offset + chunk_bytes).min(pcm16_le.len());
            let (lock, cv) = &*self.inner;
            let mut st = lock.lock().unwrap();
            if st.eof || self.cancel.is_cancelled() {
                return false;
            }
            let pushed = Self::push_pcm16_locked(&mut st, &pcm16_le[offset..end], self.prime_bytes);
            if pushed > 0 {
                st.speech_started = true;
                self.telemetry
                    .pushed_samples
                    .fetch_add(pushed as u64, Ordering::Relaxed);
            }
            cv.notify_one();
            offset = end;
        }
        true
    }

    /// Cancel-aware async push of `f32` mono samples with high/low-water backpressure.
    #[allow(dead_code)]
    pub async fn push_f32_backpressured(&self, samples: &[f32]) -> bool {
        if samples.is_empty() {
            return !self.cancel.is_cancelled();
        }
        let chunk_samples = (self.sample_rate as usize / 25).max(32);
        let mut offset = 0usize;
        while offset < samples.len() {
            if !self.wait_for_capacity().await {
                return false;
            }
            let end = (offset + chunk_samples).min(samples.len());
            let (lock, cv) = &*self.inner;
            let mut st = lock.lock().unwrap();
            if st.eof || self.cancel.is_cancelled() {
                return false;
            }
            let batch = &samples[offset..end];
            for &s in batch {
                st.buf.extend(s.to_le_bytes());
            }
            if !batch.is_empty() {
                st.speech_started = true;
                self.telemetry
                    .pushed_samples
                    .fetch_add(batch.len() as u64, Ordering::Relaxed);
            }
            if !st.primed && st.buf.len() >= self.prime_bytes {
                st.primed = true;
            }
            cv.notify_one();
            offset = end;
        }
        true
    }

    async fn wait_for_capacity(&self) -> bool {
        loop {
            if self.cancel.is_cancelled() {
                return false;
            }
            let notified = self.space_notify.notified();
            {
                let (lock, _) = &*self.inner;
                let st = lock.lock().unwrap();
                if st.eof {
                    return false;
                }
                if st.buf.len() < self.high_water_bytes {
                    return true;
                }
            }
            tokio::select! {
                biased;
                _ = self.cancel.cancelled() => return false,
                _ = notified => {}
            }
        }
    }

    fn push_pcm16_locked(st: &mut PipeState, pcm16_le: &[u8], prime_bytes: usize) -> usize {
        let mut slice = pcm16_le;
        let mut samples_pushed = 0usize;
        if let Some(prev) = st.odd_byte.take() {
            if let Some((&first, rest)) = slice.split_first() {
                let s = i16::from_le_bytes([prev, first]) as f32 / 32_768.0;
                st.buf.extend(s.to_le_bytes());
                samples_pushed += 1;
                slice = rest;
            } else {
                st.odd_byte = Some(prev);
                return 0;
            }
        }
        let (chunks, rem) = slice.as_chunks::<2>();
        for &pair in chunks {
            let s = i16::from_le_bytes(pair) as f32 / 32_768.0;
            st.buf.extend(s.to_le_bytes());
            samples_pushed += 1;
        }
        if let Some(&b) = rem.first() {
            st.odd_byte = Some(b);
        }
        if !st.primed && st.buf.len() >= prime_bytes {
            st.primed = true;
        }
        samples_pushed
    }

    pub fn is_finished(&self) -> bool {
        self.cancel.is_cancelled() || self.inner.0.lock().unwrap().eof
    }

    pub fn finish(&self) {
        let (lock, cv) = &*self.inner;
        let mut st = lock.lock().unwrap();
        st.eof = true;
        st.primed = true;
        cv.notify_all();
        self.space_notify.notify_waiters();
    }

    pub fn cancel_and_wake(&self) {
        self.cancel.cancel();
        let (lock, cv) = &*self.inner;
        let mut st = lock.lock().unwrap();
        st.buf.clear();
        st.odd_byte = None;
        st.eof = true;
        st.primed = true;
        self.telemetry.mark_stopped();
        cv.notify_all();
        self.space_notify.notify_waiters();
    }
}

fn apply_fade_in_f32le(buf: &mut [u8], ramp_samples: usize) {
    let total_samples = buf.len() / 4;
    let n = ramp_samples.min(total_samples);
    if n == 0 {
        return;
    }
    for i in 0..n {
        let off = i * 4;
        let s = f32::from_le_bytes([buf[off], buf[off + 1], buf[off + 2], buf[off + 3]]);
        let gain = (i as f32 + 1.0) / (n as f32);
        buf[off..off + 4].copy_from_slice(&(s * gain).to_le_bytes());
    }
}

fn apply_ramp_to_zero_f32le(buf: &mut [u8], start_sample: f32, ramp_samples: usize) {
    let total_samples = buf.len() / 4;
    let n = ramp_samples.min(total_samples);
    if n == 0 {
        return;
    }
    for i in 0..n {
        let off = i * 4;
        let gain = 1.0 - ((i as f32 + 1.0) / (n as f32));
        buf[off..off + 4].copy_from_slice(&(start_sample * gain).to_le_bytes());
    }
}

impl Read for PipeMediaSource {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.cancel.is_cancelled() {
            self.telemetry.mark_stopped();
            return Ok(0);
        }
        let max_aligned = (buf.len() / 4) * 4;
        if max_aligned == 0 {
            return Ok(0);
        }

        let t0 = Instant::now();
        let (lock, cv) = &*self.inner;
        let mut st = lock.lock().unwrap();

        // Wait up to 6 ms on Condvar at most once per 12 ms tick so Symphonia's initial
        // 1KB -> 2KB -> 4KB MediaSourceStream fetch ramp never stacks >20 ms on Songbird's mixer thread.
        let should_wait = self
            .last_underrun_wait
            .map(|t| t.elapsed() >= Duration::from_millis(12))
            .unwrap_or(true);
        if (!st.primed || st.buf.len() < 4) && !st.eof && !self.cancel.is_cancelled() && should_wait
        {
            let (guard, _) = cv.wait_timeout(st, self.max_wait).unwrap();
            st = guard;
        }
        let waited_us = t0.elapsed().as_micros() as u64;
        self.telemetry
            .max_read_wait_us
            .fetch_max(waited_us, Ordering::Relaxed);

        if self.cancel.is_cancelled() {
            self.telemetry.mark_stopped();
            return Ok(0);
        }

        let avail = (st.buf.len() / 4) * 4;
        if avail >= 4 && st.primed {
            self.last_underrun_wait = None;
            let to_copy = avail.min(max_aligned);
            let (s1, s2) = st.buf.as_slices();
            let n1 = to_copy.min(s1.len());
            buf[..n1].copy_from_slice(&s1[..n1]);
            if n1 < to_copy {
                let n2 = to_copy - n1;
                buf[n1..to_copy].copy_from_slice(&s2[..n2]);
            }
            st.buf.drain(..to_copy);
            let remaining = st.buf.len();
            if remaining <= self.low_water_bytes {
                self.space_notify.notify_waiters();
            }
            if st.in_underrun {
                apply_fade_in_f32le(&mut buf[..to_copy], self.ramp_samples_2ms);
                st.in_underrun = false;
            }
            if to_copy >= 4 {
                st.last_sample = f32::from_le_bytes([
                    buf[to_copy - 4],
                    buf[to_copy - 3],
                    buf[to_copy - 2],
                    buf[to_copy - 1],
                ]);
            }
            self.telemetry.playing.store(true, Ordering::Relaxed);
            if st.speech_started {
                self.telemetry.mark_speech_playing();
            }
            self.telemetry
                .real_audio_bytes_read
                .fetch_add(to_copy as u64, Ordering::Relaxed);
            self.telemetry
                .played_samples
                .fetch_add((to_copy / 4) as u64, Ordering::Relaxed);
            return Ok(to_copy);
        }

        if st.eof {
            self.telemetry.mark_stopped();
            return Ok(0);
        }

        self.telemetry.mark_speech_paused();
        let sil = self.frame_bytes_20ms.min(max_aligned);
        buf[..sil].fill(0);
        if !st.in_underrun && st.last_sample.abs() > 1e-4 {
            apply_ramp_to_zero_f32le(&mut buf[..sil], st.last_sample, self.ramp_samples_2ms);
            st.last_sample = 0.0;
        }
        st.in_underrun = true;
        self.last_underrun_wait = Some(Instant::now());
        self.telemetry
            .underrun_frames
            .fetch_add(1, Ordering::Relaxed);
        Ok(sil)
    }
}

impl Seek for PipeMediaSource {
    fn seek(&mut self, _: SeekFrom) -> io::Result<u64> {
        Err(io::ErrorKind::Unsupported.into())
    }
}

#[cfg(feature = "discord-dave")]
impl MediaSource for PipeMediaSource {
    fn is_seekable(&self) -> bool {
        false
    }

    fn byte_len(&self) -> Option<u64> {
        None
    }
}

/// Incremental RIFF/WAV header unpacker for chunked HTTP WAV streams (e.g., `pocket-tts serve`).
/// Preserves 1-byte odd alignment across arbitrary TCP chunk boundaries.
pub struct StreamingWavUnpacker {
    header_buf: Vec<u8>,
    data_started: bool,
    pub sample_rate: u32,
    pub channels: u16,
    carry_byte: Option<u8>,
    pcm_bytes_emitted: usize,
}

impl StreamingWavUnpacker {
    pub fn new(default_sample_rate: u32) -> Self {
        Self {
            header_buf: Vec::with_capacity(128),
            data_started: false,
            sample_rate: default_sample_rate,
            channels: 1,
            carry_byte: None,
            pcm_bytes_emitted: 0,
        }
    }

    #[allow(dead_code)]
    pub fn pcm_bytes_emitted(&self) -> usize {
        self.pcm_bytes_emitted
    }

    pub fn feed<F: FnMut(&[u8])>(&mut self, chunk: &[u8], mut on_pcm: F) {
        if !self.data_started {
            self.header_buf.extend_from_slice(chunk);
            if let Some(data_offset) = self.try_parse_header() {
                self.data_started = true;
                let trailing = self.header_buf.split_off(data_offset);
                self.header_buf.clear();
                self.emit_aligned(&trailing, &mut on_pcm);
            }
        } else {
            self.emit_aligned(chunk, &mut on_pcm);
        }
    }

    fn try_parse_header(&mut self) -> Option<usize> {
        let d = &self.header_buf;
        if d.len() < 12 {
            return None;
        }
        if &d[0..4] != b"RIFF" || &d[8..12] != b"WAVE" {
            return Some(0);
        }
        let mut pos = 12usize;
        while pos + 8 <= d.len() {
            let chunk_id = &d[pos..pos + 4];
            let chunk_size =
                u32::from_le_bytes([d[pos + 4], d[pos + 5], d[pos + 6], d[pos + 7]]) as usize;
            let body_start = pos + 8;
            if chunk_id == b"fmt " {
                if body_start + chunk_size > d.len() {
                    return None;
                }
                if chunk_size >= 16 {
                    self.channels = u16::from_le_bytes([d[body_start + 2], d[body_start + 3]]);
                    self.sample_rate = u32::from_le_bytes([
                        d[body_start + 4],
                        d[body_start + 5],
                        d[body_start + 6],
                        d[body_start + 7],
                    ]);
                }
                pos = body_start + chunk_size + (chunk_size % 2);
            } else if chunk_id == b"data" {
                return Some(body_start);
            } else {
                if body_start + chunk_size > d.len() {
                    return None;
                }
                pos = body_start + chunk_size + (chunk_size % 2);
            }
        }
        None
    }

    fn emit_aligned<F: FnMut(&[u8])>(&mut self, data: &[u8], on_pcm: &mut F) {
        if data.is_empty() {
            return;
        }
        let mut start = 0usize;
        if let Some(prev) = self.carry_byte.take() {
            let pair = [prev, data[0]];
            self.pcm_bytes_emitted += 2;
            on_pcm(&pair);
            start = 1;
        }
        let rem = &data[start..];
        let even_len = rem.len() & !1;
        if even_len > 0 {
            self.pcm_bytes_emitted += even_len;
            on_pcm(&rem[..even_len]);
        }
        if rem.len() > even_len {
            self.carry_byte = Some(rem[even_len]);
        }
    }
}

/// Pre-baked 90 ms warm marimba-like acknowledgment earcon at -18 dBFS (cached per sample rate).
pub fn warm_earcon_pcm16_le(sample_rate: u32) -> &'static [u8] {
    static EARCON_24K: OnceLock<Vec<u8>> = OnceLock::new();
    static EARCON_48K: OnceLock<Vec<u8>> = OnceLock::new();
    if sample_rate == 48_000 {
        EARCON_48K.get_or_init(|| synth_earcon(48_000)).as_slice()
    } else {
        EARCON_24K.get_or_init(|| synth_earcon(24_000)).as_slice()
    }
}

fn synth_earcon(sample_rate: u32) -> Vec<u8> {
    let total = (sample_rate as usize * 90) / 1000;
    let mut out = Vec::with_capacity(total * 2);
    let amp = 0.125_f32; // ~ -18 dBFS
    for i in 0..total {
        let t = i as f32 / sample_rate as f32;
        let attack = (t / 0.008).min(1.0);
        let decay = (-t * 28.0).exp();
        let env = attack * decay;
        let f1 = (2.0 * std::f32::consts::PI * 523.25 * t).sin();
        let f2 = (2.0 * std::f32::consts::PI * 783.99 * t).sin() * 0.45;
        let sample = ((f1 + f2) * env * amp * 32_767.0).clamp(-32_767.0, 32_767.0) as i16;
        out.extend_from_slice(&sample.to_le_bytes());
    }
    out
}

/// Rising C5 (523.25 Hz) -> G5 (783.99 Hz) 85 ms wake-window earcon at -18 dBFS.
pub fn wake_earcon_pcm16_le(sample_rate: u32) -> Vec<u8> {
    synth_two_tone_earcon(sample_rate, 85, 523.25, 783.99, 0.125)
}

/// Falling G5 (783.99 Hz) -> C5 (523.25 Hz) 90 ms standby earcon at -22 dBFS.
pub fn standby_earcon_pcm16_le(sample_rate: u32) -> Vec<u8> {
    synth_two_tone_earcon(sample_rate, 90, 783.99, 523.25, 0.0794)
}

fn synth_two_tone_earcon(
    sample_rate: u32,
    duration_ms: usize,
    start_hz: f32,
    end_hz: f32,
    amp: f32,
) -> Vec<u8> {
    let sr = sample_rate.max(8_000) as f32;
    let total = (sr as usize * duration_ms) / 1000;
    let mut out = Vec::with_capacity(total * 2);
    let dur_s = total as f32 / sr;
    let mut phase = 0.0f32;
    for i in 0..total {
        let t = i as f32 / sr;
        let frac = if total > 1 {
            i as f32 / (total - 1) as f32
        } else {
            1.0
        };
        let freq = if frac < 0.45 { start_hz } else { end_hz };
        phase += 2.0 * std::f32::consts::PI * freq / sr;
        let attack = (t / 0.008).min(1.0);
        let release = ((dur_s - t) / 0.018).clamp(0.0, 1.0);
        let decay = (-t * 14.0).exp();
        let env = attack * release * decay;
        let sample = (phase.sin() * env * amp * 32_767.0).clamp(-32_767.0, 32_767.0) as i16;
        out.extend_from_slice(&sample.to_le_bytes());
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn streaming_wav_unpacker_handles_streaming_len_and_odd_chunks() {
        let mut wav = Vec::new();
        wav.extend_from_slice(b"RIFF");
        wav.extend_from_slice(&u32::MAX.to_le_bytes());
        wav.extend_from_slice(b"WAVEfmt ");
        wav.extend_from_slice(&16u32.to_le_bytes());
        wav.extend_from_slice(&1u16.to_le_bytes());
        wav.extend_from_slice(&1u16.to_le_bytes());
        wav.extend_from_slice(&24_000u32.to_le_bytes());
        wav.extend_from_slice(&48_000u32.to_le_bytes());
        wav.extend_from_slice(&2u16.to_le_bytes());
        wav.extend_from_slice(&16u16.to_le_bytes());
        wav.extend_from_slice(b"data");
        wav.extend_from_slice(&u32::MAX.to_le_bytes());
        let pcm_expected: Vec<u8> = (0..10i16).flat_map(|s| (s * 111).to_le_bytes()).collect();
        wav.extend_from_slice(&pcm_expected);

        let mut unpacker = StreamingWavUnpacker::new(16_000);
        let mut got = Vec::new();
        for piece in wav.chunks(7) {
            unpacker.feed(piece, |pcm| got.extend_from_slice(pcm));
        }
        assert_eq!(unpacker.sample_rate, 24_000);
        assert_eq!(got, pcm_expected);
    }

    #[test]
    fn wake_and_standby_earcons_match_durations_and_levels() {
        let wake = wake_earcon_pcm16_le(24_000);
        let standby = standby_earcon_pcm16_le(24_000);
        assert_eq!(wake.len(), (24_000 * 85 / 1000) * 2);
        assert_eq!(standby.len(), (24_000 * 90 / 1000) * 2);

        let peak = |bytes: &[u8]| -> i16 {
            bytes
                .as_chunks::<2>()
                .0
                .iter()
                .map(|c| i16::from_le_bytes(*c).saturating_abs())
                .max()
                .unwrap_or(0)
        };
        let wake_peak = peak(&wake);
        let standby_peak = peak(&standby);
        assert!(
            wake_peak > 1500 && wake_peak <= 4200,
            "wake_peak={wake_peak}"
        );
        assert!(
            standby_peak > 900 && standby_peak < wake_peak,
            "standby_peak={standby_peak}, wake_peak={wake_peak}"
        );
    }

    #[tokio::test]
    async fn backpressured_pipe_never_drops_oldest_unplayed_audio() {
        let cancel = CancellationToken::new();
        let (writer, mut reader, _tel) = PipeMediaSource::pair(24_000, cancel);
        // Push 6.0 s of ascending PCM16 samples (>4.0 s high-water mark).
        let total_samples = 24_000 * 6;
        let samples: Vec<f32> = (0..total_samples)
            .map(|i| (i % 10_000) as f32 / 10_000.0)
            .collect();
        let writer_task = tokio::spawn(async move {
            assert!(writer.push_f32_backpressured(&samples).await);
            writer.finish();
        });

        let got = tokio::task::spawn_blocking(move || {
            let mut out = Vec::with_capacity(total_samples);
            let mut buf = vec![0u8; 1920];
            loop {
                let n = reader.read(&mut buf).unwrap();
                if n == 0 {
                    break;
                }
                for &c in buf[..n].as_chunks::<4>().0 {
                    out.push(f32::from_le_bytes(c));
                }
            }
            out
        })
        .await
        .unwrap();
        writer_task.await.unwrap();

        // Filter out any initial comfort-silence ticks before sample 0.0001 starts.
        let first_nz = got.iter().position(|&v| v > 0.0).unwrap();
        // First non-zero sample MUST match sample 1 (never truncated from the front!).
        assert!(
            (got[first_nz] - 0.0001).abs() < 1e-4,
            "got {}",
            got[first_nz]
        );
        assert!(got.len() >= total_samples);
    }

    #[cfg(feature = "discord-dave")]
    #[test]
    fn songbird_raw_adapter_probe_short_read_underrun_and_cancel_eof() {
        use songbird::input::{RawAdapter, codecs};
        use symphonia::core::codecs::DecoderOptions;
        use symphonia::core::formats::FormatOptions;
        use symphonia::core::io::MediaSourceStream;
        use symphonia::core::meta::MetadataOptions;
        use symphonia::core::probe::Hint;

        for sr in [48_000u32, 24_000u32] {
            let cancel = CancellationToken::new();
            let (writer, reader, _tel) = PipeMediaSource::pair(sr, cancel.clone());
            let pkt_bytes = (sr as usize / 50) * 4;

            let adapter = RawAdapter::new(reader, sr, 1);
            let mss = MediaSourceStream::new(Box::new(adapter), Default::default());
            let mut hint = Hint::new();
            hint.with_extension("rawf32");
            let probed = codecs::get_probe()
                .format(
                    &hint,
                    mss,
                    &FormatOptions::default(),
                    &MetadataOptions::default(),
                )
                .unwrap();
            let mut format = probed.format;
            let params = format.default_track().unwrap().codec_params.clone();
            assert_eq!(params.sample_rate, Some(sr));
            let _decoder = codecs::get_codec_registry()
                .make(&params, &DecoderOptions::default())
                .unwrap();

            // Comfort-silence underrun packet (allow extra margin for macOS VM timer jitter).
            let t_un = Instant::now();
            let sil_pkt = format.next_packet().unwrap();
            let underrun_ms = t_un.elapsed().as_secs_f64() * 1000.0;
            let max_underrun_ms = if cfg!(target_os = "macos") {
                100.0
            } else {
                20.0
            };
            assert_eq!(sil_pkt.buf().len(), pkt_bytes);
            assert!(
                underrun_ms < max_underrun_ms,
                "underrun took {underrun_ms:.2} ms (limit {max_underrun_ms:.0} ms)"
            );

            // Push 40 ms audio and confirm reader returns promptly without waiting for 32 KB.
            let samples_40ms = sr as usize / 25;
            let pcm16: Vec<u8> = (0..samples_40ms)
                .flat_map(|i| (((i * 29) % 10_000) as i16).to_le_bytes())
                .collect();
            assert!(writer.push_pcm16_le(&pcm16));
            let audio_pkt = format.next_packet().unwrap();
            assert!(!audio_pkt.buf().is_empty());

            // Cancel EOF within latency bound without racing spawned thread startup.
            let w_cancel = writer.clone();
            let jh = std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(2));
                let t_cancel = Instant::now();
                w_cancel.cancel_and_wake();
                t_cancel
            });
            let deadline = Instant::now() + Duration::from_secs(2);
            let mut eof_at = None;
            while Instant::now() < deadline {
                if format.next_packet().is_err() {
                    eof_at = Some(Instant::now());
                    break;
                }
            }
            let t_cancel = jh.join().unwrap();
            let max_eof_ms = if cfg!(target_os = "macos") {
                100.0
            } else {
                25.0
            };
            let eof_at = eof_at.unwrap_or_else(|| panic!("expected EOF after cancel for {sr} Hz"));
            let eof_ms = eof_at.saturating_duration_since(t_cancel).as_secs_f64() * 1000.0;
            assert!(
                eof_ms < max_eof_ms,
                "cancel EOF took {eof_ms:.2} ms at {sr} Hz (limit {max_eof_ms:.0} ms)"
            );
        }
    }

    #[tokio::test]
    async fn speech_playout_telemetry_excludes_earcons_and_pauses_on_tool_wait_underrun() {
        let cancel = CancellationToken::new();
        let (writer, mut reader, tel) = PipeMediaSource::pair(24_000, cancel);
        let mut buf = vec![0u8; 4096];

        // 1. Earcon audio pushed via push_pcm16_le must NOT arm speech_playing / barge-in echo tail.
        assert!(writer.push_pcm16_le(warm_earcon_pcm16_le(24_000)));
        let n = reader.read(&mut buf).unwrap();
        assert!(n > 0);
        assert!(tel.playing.load(Ordering::Relaxed));
        assert!(!tel.speech_playing.load(Ordering::Relaxed));
        assert!(!tel.in_speech_playback_or_echo_tail(220));

        // 2. Real TTS speech pushed via push_pcm16_le_backpressured arms speech_playing.
        let speech_pcm: Vec<u8> = (0..1920i16)
            .flat_map(|i| ((i % 500) * 10).to_le_bytes())
            .collect();
        assert!(writer.push_pcm16_le_backpressured(&speech_pcm).await);
        // Drain remaining earcon + read speech bytes.
        let mut read_total = 0usize;
        while read_total < speech_pcm.len() * 2 {
            let k = reader.read(&mut buf).unwrap();
            assert!(k > 0);
            read_total += k;
            if tel.speech_playing.load(Ordering::Relaxed) {
                break;
            }
        }
        assert!(tel.speech_playing.load(Ordering::Relaxed));
        assert!(tel.in_speech_playback_or_echo_tail(220));

        // 3. Draining into underrun (e.g., silent wait between tool calls) clears speech_playing.
        for _ in 0..8 {
            let _ = reader.read(&mut buf).unwrap();
            if !tel.speech_playing.load(Ordering::Relaxed) {
                break;
            }
        }
        assert!(!tel.speech_playing.load(Ordering::Relaxed));
        assert!(tel.in_speech_playback_or_echo_tail(220));
    }
}
