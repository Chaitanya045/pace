use crate::audio::{ButterworthHpf80, ButterworthLpf3400};
use crate::speech::denoise::{GTCRN_HOP, GtcrnDenoiser};
use crate::speech::load_session;
use anyhow::Result;
use ort::session::Session;
use ort::value::Tensor;
use rustfft::{Fft, FftPlanner, num_complex::Complex};
use std::collections::VecDeque;
use std::f32::consts::PI;
use std::path::Path;
use std::sync::Arc;

pub const SILERO_CHUNK: usize = 512; // 32 ms @ 16 kHz
const SILERO_CTX: usize = 64;
const SAMPLE_RATE_HZ: f32 = 16_000.0;
const FRAME_DT_SEC: f32 = SILERO_CHUNK as f32 / SAMPLE_RATE_HZ; // 0.032 s
const STEP_MS: usize = 32;

/// Pure-tone narrowband concentration threshold above which a frame is rejected as a siren/alarm.
pub const SIREN_PEAK_BIN_CONC_MAX: f32 = 0.82;

/// Tagged audio ingress chunk carrying transport-level synthetic silence metadata so
/// `SilenceFeeder` / Opus DTX digital zeros never collapse the adaptive noise floor.
#[derive(Debug, Clone)]
pub struct IngressAudio {
    pub samples: Vec<i16>,
    pub is_synthetic_silence: bool,
}

impl IngressAudio {
    pub fn live(samples: Vec<i16>) -> Self {
        Self {
            samples,
            is_synthetic_silence: false,
        }
    }

    pub fn synthetic_silence(samples: Vec<i16>) -> Self {
        Self {
            samples,
            is_synthetic_silence: true,
        }
    }
}

/// Output emitted strictly when a full 512-sample (32 ms) Silero VAD + acoustic DSP window ran.
#[derive(Debug, Clone)]
pub struct VadStep512 {
    pub prob: f32,
    pub rms: f32,
    pub snr_db: f32,
    pub sfm: f32,
    pub pitch_rmax: f32,
    pub peak_bin_conc: f32,
    pub is_dtx_zero: bool,
    pub voiced_like: bool,
    pub hpf_pcm16: Vec<i16>,
    #[allow(dead_code)]
    pub denoised_pcm16: Vec<i16>,
}

/// Spectral and pitch-harmonicity features computed in the Bluetooth-HFP-safe `80–3400 Hz` band.
#[derive(Debug, Clone, Copy)]
pub struct SpectralFeatures {
    pub sfm: f32,
    pub pitch_rmax: f32,
    pub peak_bin_conc: f32,
}

/// DTX-aware asymmetric exponential adaptive noise-floor tracker in dBFS.
/// Never updates on synthetic silence or Opus DTX exact-zero frames.
#[derive(Debug, Clone)]
pub struct AdaptiveNoiseFloor {
    floor_dbfs: f32,
    initialized: bool,
    dtx_ignored_frames: usize,
}

impl AdaptiveNoiseFloor {
    pub const MIN_DBFS: f32 = -60.0;
    pub const MAX_DBFS: f32 = -24.0;
    pub const DEFAULT_DBFS: f32 = -50.0;

    pub fn new() -> Self {
        Self {
            floor_dbfs: Self::DEFAULT_DBFS,
            initialized: false,
            dtx_ignored_frames: 0,
        }
    }

    pub fn reset(&mut self) {
        self.floor_dbfs = Self::DEFAULT_DBFS;
        self.initialized = false;
        self.dtx_ignored_frames = 0;
    }

    pub fn floor_dbfs(&self) -> f32 {
        self.floor_dbfs
    }

    pub fn floor_rms(&self) -> f32 {
        10.0f32.powf(self.floor_dbfs / 20.0)
    }

    #[allow(dead_code)]
    pub fn dtx_ignored_frames(&self) -> usize {
        self.dtx_ignored_frames
    }

    /// Observe one 32 ms frame. Strictly ignores DTX / synthetic-silence frames and active speech.
    pub fn observe(&mut self, frame_dbfs: f32, vad_prob: f32, sfm: f32, is_dtx_zero: bool) {
        if is_dtx_zero {
            self.dtx_ignored_frames += 1;
            return;
        }
        if !frame_dbfs.is_finite() {
            return;
        }
        if vad_prob < 0.25 || (vad_prob < 0.40 && sfm > 0.55) {
            let clamped = frame_dbfs.clamp(Self::MIN_DBFS, Self::MAX_DBFS);
            if !self.initialized {
                self.floor_dbfs = clamped;
                self.initialized = true;
                return;
            }
            // Fast downward attack (tau_down = 0.35 s), slow upward release (tau_up = 3.5 s).
            let tau = if clamped < self.floor_dbfs { 0.35 } else { 3.5 };
            let alpha = 1.0 - (-FRAME_DT_SEC / tau).exp();
            self.floor_dbfs = (self.floor_dbfs + alpha * (clamped - self.floor_dbfs))
                .clamp(Self::MIN_DBFS, Self::MAX_DBFS);
        }
    }
}

impl Default for AdaptiveNoiseFloor {
    fn default() -> Self {
        Self::new()
    }
}

/// Pure-Rust 512-pt FFT spectral flatness (`219–3375 Hz`, bins `7..=108`), narrowband siren
/// concentration, and continuous 3.4 kHz LPF normalized pitch autocorrelation (`80–400 Hz`).
pub struct SpectralAnalyzer {
    fft: Arc<dyn Fft<f32>>,
    hann: [f32; SILERO_CHUNK],
    buf: Vec<Complex<f32>>,
    scratch: Vec<Complex<f32>>,
    lpf_3400: ButterworthLpf3400,
}

impl SpectralAnalyzer {
    pub fn new() -> Self {
        let mut planner = FftPlanner::<f32>::new();
        let fft = planner.plan_fft_forward(SILERO_CHUNK);
        let scratch = vec![Complex::new(0.0, 0.0); fft.get_inplace_scratch_len()];
        let mut hann = [0.0f32; SILERO_CHUNK];
        for (i, slot) in hann.iter_mut().enumerate() {
            *slot = 0.5 - 0.5 * (2.0 * PI * i as f32 / (SILERO_CHUNK - 1) as f32).cos();
        }
        Self {
            fft,
            hann,
            buf: vec![Complex::new(0.0, 0.0); SILERO_CHUNK],
            scratch,
            lpf_3400: ButterworthLpf3400::new(),
        }
    }

    pub fn reset(&mut self) {
        self.lpf_3400.reset();
    }

    /// Analyze an 80 Hz HPF-filtered 512-sample window.
    pub fn analyze(&mut self, hpf_window: &[f32; SILERO_CHUNK]) -> SpectralFeatures {
        // 1. 512-pt Hann FFT across 218.75..=3375.0 Hz (bins 7..=108, spacing 31.25 Hz).
        for ((dst, &s), &hw) in self
            .buf
            .iter_mut()
            .zip(hpf_window.iter())
            .zip(self.hann.iter())
        {
            *dst = Complex::new(s * hw, 0.0);
        }
        self.fft
            .process_with_scratch(&mut self.buf, &mut self.scratch);

        const BIN_LO: usize = 7; // 218.75 Hz
        const BIN_HI: usize = 108; // 3375.0 Hz
        const EPS: f64 = 1e-12;
        let count = (BIN_HI - BIN_LO + 1) as f64;

        let mut powers = [0.0f64; BIN_HI + 1];
        let mut log_sum = 0.0f64;
        let mut lin_sum = 0.0f64;
        let mut max_bin_p = 0.0f64;
        let mut max_bin_idx = BIN_LO;

        for (k, power_slot) in powers.iter_mut().enumerate().take(BIN_HI + 1).skip(BIN_LO) {
            let p = self.buf[k].norm_sqr() as f64;
            *power_slot = p;
            log_sum += (p + EPS).ln();
            lin_sum += p;
            if p > max_bin_p {
                max_bin_p = p;
                max_bin_idx = k;
            }
        }

        let arith_mean = lin_sum / count;
        let (sfm, peak_bin_conc) = if arith_mean > 1e-11 {
            let geom_mean = (log_sum / count).exp();
            let sfm = (geom_mean / arith_mean).clamp(0.0, 1.0) as f32;

            // 3-bin peak concentration (max_bin +- 1) vs total 219-3375 Hz energy:
            // pure tones / sirens exceed 0.82; human speech distributes across harmonics/formants.
            let lo = max_bin_idx.saturating_sub(1).max(BIN_LO);
            let hi = (max_bin_idx + 1).min(BIN_HI);
            let peak3_sum: f64 = (lo..=hi).map(|k| powers[k]).sum();
            let conc = (peak3_sum / (lin_sum + EPS)).clamp(0.0, 1.0) as f32;
            (sfm, conc)
        } else {
            (1.0, 0.0)
        };

        // 2. Continuous 3400 Hz LPF before normalized autocorrelation across lags 40..=200 (80-400 Hz).
        let mut bp = [0.0f32; SILERO_CHUNK];
        let mut mean = 0.0f32;
        for i in 0..SILERO_CHUNK {
            let v = self.lpf_3400.process_sample(hpf_window[i]);
            bp[i] = v;
            mean += v;
        }
        mean /= SILERO_CHUNK as f32;
        for v in &mut bp {
            *v -= mean;
        }

        let mut prefix_sq = [0.0f64; SILERO_CHUNK + 1];
        for i in 0..SILERO_CHUNK {
            prefix_sq[i + 1] = prefix_sq[i] + (bp[i] as f64) * (bp[i] as f64);
        }
        if prefix_sq[SILERO_CHUNK] < 1e-9 {
            return SpectralFeatures {
                sfm,
                pitch_rmax: 0.0,
                peak_bin_conc,
            };
        }

        let mut r_max = 0.0f32;
        for lag in 40..=200 {
            let n = SILERO_CHUNK - lag;
            let e1 = prefix_sq[n];
            let e2 = prefix_sq[SILERO_CHUNK] - prefix_sq[lag];
            let denom = (e1 * e2).sqrt();
            if denom < 1e-9 {
                continue;
            }
            let mut dot = 0.0f64;
            for i in 0..n {
                dot += (bp[i] as f64) * (bp[i + lag] as f64);
            }
            let r = (dot / denom) as f32;
            if r > r_max {
                r_max = r;
            }
        }

        SpectralFeatures {
            sfm,
            pitch_rmax: r_max.clamp(0.0, 1.0),
            peak_bin_conc,
        }
    }
}

impl Default for SpectralAnalyzer {
    fn default() -> Self {
        Self::new()
    }
}

/// 5-of-7 voiced speech onset hysteresis ring buffer operating strictly on genuine 512-sample steps.
#[derive(Debug, Clone)]
pub struct OnsetHysteresis {
    ring: VecDeque<bool>,
    triggered: bool,
}

impl OnsetHysteresis {
    pub const WINDOW_LEN: usize = 7;
    pub const REQUIRED_HITS: usize = 5;

    pub fn new() -> Self {
        Self {
            ring: VecDeque::with_capacity(Self::WINDOW_LEN),
            triggered: false,
        }
    }

    pub fn reset(&mut self) {
        self.ring.clear();
        self.triggered = false;
    }

    pub fn step_qualifies(step: &VadStep512) -> bool {
        !step.is_dtx_zero
            && step.prob >= 0.50
            && step.snr_db >= 5.5
            && step.rms >= 0.008
            && step.sfm < 0.45
            && step.peak_bin_conc <= SIREN_PEAK_BIN_CONC_MAX
    }

    pub fn push(&mut self, qualified: bool) -> bool {
        if self.ring.len() == Self::WINDOW_LEN {
            self.ring.pop_front();
        }
        self.ring.push_back(qualified);
        let hits = self.ring.iter().filter(|&&b| b).count();
        if hits >= Self::REQUIRED_HITS {
            self.triggered = true;
        }
        self.triggered
    }

    pub fn push_step(&mut self, step: &VadStep512) -> bool {
        self.push(Self::step_qualifies(step))
    }

    pub fn is_triggered(&self) -> bool {
        self.triggered
    }
}

impl Default for OnsetHysteresis {
    fn default() -> Self {
        Self::new()
    }
}

/// Summary statistics for voiced-only utterance commit gating.
#[derive(Debug, Clone)]
pub struct VoicedCommitStats {
    pub voiced_ms: usize,
    pub voiced_snr_p90_db: f32,
    pub harmonic_ratio: f32,
    pub max_peak_bin_conc: f32,
    pub passed: bool,
}

/// Evaluates whether collected 512-sample VAD steps contain enough real harmonic speech to commit.
/// Rejects pure-tone siren frames (`peak_bin_conc > 0.82`) and requires:
/// - `voiced_ms >= 224`
/// - `voiced_snr_p90_db >= 6.0`
/// - `harmonic_ratio >= 0.25`
pub fn evaluate_voiced_commit(steps: &[VadStep512]) -> VoicedCommitStats {
    let mut voiced_snrs: Vec<f32> = Vec::new();
    let mut harmonic_hits = 0usize;
    let mut max_peak_bin_conc = 0.0f32;

    for step in steps {
        if !step.is_dtx_zero
            && (step.voiced_like || step.prob >= 0.35)
            && step.peak_bin_conc > max_peak_bin_conc
        {
            max_peak_bin_conc = step.peak_bin_conc;
        }
        // Reject DTX zero frames and pure-tone siren frames (> 0.82 narrowband concentration).
        if step.is_dtx_zero || !step.voiced_like || step.peak_bin_conc > SIREN_PEAK_BIN_CONC_MAX {
            continue;
        }
        voiced_snrs.push(step.snr_db);
        if step.pitch_rmax >= 0.40 && step.sfm < 0.32 {
            harmonic_hits += 1;
        }
    }

    let voiced_count = voiced_snrs.len();
    let voiced_ms = voiced_count * STEP_MS;
    let voiced_snr_p90_db = if voiced_snrs.is_empty() {
        -60.0
    } else {
        percentile_f32(&mut voiced_snrs, 0.90)
    };
    let harmonic_ratio = if voiced_count > 0 {
        harmonic_hits as f32 / voiced_count as f32
    } else {
        0.0
    };

    let passed = voiced_ms >= 224 && voiced_snr_p90_db >= 6.0 && harmonic_ratio >= 0.25;

    VoicedCommitStats {
        voiced_ms,
        voiced_snr_p90_db,
        harmonic_ratio,
        max_peak_bin_conc,
        passed,
    }
}

/// Hardened in-process Silero VAD v6 over 16 kHz PCM16 frames using a continuous 80 Hz HPF,
/// continuous 3.4 kHz LPF pitch autocorrelation (`80–400 Hz`), 512-pt SFM + siren peak
/// concentration, DTX-aware adaptive noise floor, and strict 512-sample FIFO stepping.
pub struct SileroVad {
    session: Session,
    state: Vec<f32>,
    context: [f32; SILERO_CTX],
    hpf_80: ButterworthHpf80,
    spectral: SpectralAnalyzer,
    noise_floor: AdaptiveNoiseFloor,
    denoiser: Option<GtcrnDenoiser>,
    denoiser_bypass: bool,
    denoise_in_buf: VecDeque<f32>,
    /// Delay line keeping Tap A (`(raw_hpf_f32, raw_is_zero, is_synthetic_silence)`) aligned
    /// to Tap B's exact `GTCRN_HOP` (256-sample) STFT/ISTFT group delay.
    raw_delay_buf: VecDeque<(f32, bool, bool)>,
    /// Dual-tap FIFO storing `(raw_hpf_f32, denoised_f32, raw_is_zero, is_synthetic_silence)`.
    fifo: VecDeque<(f32, f32, bool, bool)>,
    last_prob: f32,
}

impl SileroVad {
    pub fn load(model_path: &Path) -> Result<Self> {
        Self::with_denoiser(model_path, None)
    }

    pub fn with_denoiser(model_path: &Path, denoiser: Option<GtcrnDenoiser>) -> Result<Self> {
        let session = load_session(model_path, 1)?;
        let mut vad = Self {
            session,
            state: vec![0.0f32; 2 * 128],
            context: [0.0f32; SILERO_CTX],
            hpf_80: ButterworthHpf80::new(),
            spectral: SpectralAnalyzer::new(),
            noise_floor: AdaptiveNoiseFloor::new(),
            denoiser,
            denoiser_bypass: false,
            denoise_in_buf: VecDeque::with_capacity(GTCRN_HOP * 2),
            raw_delay_buf: VecDeque::with_capacity(GTCRN_HOP * 3),
            fifo: VecDeque::with_capacity(SILERO_CHUNK * 2),
            last_prob: 0.0,
        };
        vad.reset_denoiser_pipeline();
        Ok(vad)
    }

    fn denoiser_active(&self) -> bool {
        self.denoiser.is_some() && !self.denoiser_bypass
    }

    /// Resets the denoiser and delay-alignment buffers, pre-seeding `GTCRN_HOP` (256)
    /// synthetic-silence samples into `raw_delay_buf` whenever the denoiser is active so
    /// Tap A (`raw_hpf`) and Tap B (`denoised`) align to the exact sample without corrupting
    /// `AdaptiveNoiseFloor` on startup pre-roll.
    fn reset_denoiser_pipeline(&mut self) {
        self.denoise_in_buf.clear();
        self.raw_delay_buf.clear();
        if let Some(denoiser) = self.denoiser.as_mut() {
            denoiser.reset();
        }
        if self.denoiser_active() {
            for _ in 0..GTCRN_HOP {
                self.raw_delay_buf.push_back((0.0, true, true));
            }
        }
    }

    /// Resets per-turn filter, FIFO, denoiser delay line, and RNN state while preserving
    /// the learned ambient noise floor.
    pub fn reset(&mut self) {
        self.state.fill(0.0);
        self.context.fill(0.0);
        self.hpf_80.reset();
        self.spectral.reset();
        self.fifo.clear();
        self.reset_denoiser_pipeline();
        self.last_prob = 0.0;
    }

    /// Resets all streaming state including the learned adaptive noise floor.
    pub fn reset_all(&mut self) {
        self.reset();
        self.noise_floor.reset();
    }

    pub fn noise_floor_rms(&self) -> f32 {
        self.noise_floor.floor_rms()
    }

    #[allow(dead_code)]
    pub fn noise_floor_dbfs(&self) -> f32 {
        self.noise_floor.floor_dbfs()
    }

    /// Toggles denoiser bypass cleanly, flushing delay/FIFO buffers and resetting denoiser
    /// caches on transition so Tap A and Tap B never misalign.
    pub fn set_denoiser_bypass(&mut self, bypass: bool) {
        if self.denoiser.is_none() {
            self.denoiser_bypass = bypass;
            return;
        }
        if self.denoiser_bypass != bypass {
            self.denoiser_bypass = bypass;
            self.fifo.clear();
            self.reset_denoiser_pipeline();
        }
    }

    /// Processes an `IngressAudio` chunk and emits `VadStep512` strictly for each genuine
    /// 512-sample (32 ms) window that executed — never emitting stale probabilities when the
    /// FIFO has fewer than 512 samples.
    pub fn process_ingress(&mut self, ingress: &IngressAudio) -> Result<Vec<VadStep512>> {
        self.process_slice(&ingress.samples, ingress.is_synthetic_silence)
    }

    /// Legacy 30 ms frame interface preserved for `SmartTurnDetector::process_stream` and `sim`.
    pub fn process_frame_30ms(&mut self, frame_i16: &[i16]) -> Result<f32> {
        let steps = self.process_slice(frame_i16, false)?;
        if let Some(max_p) = steps.iter().map(|s| s.prob).reduce(f32::max) {
            self.last_prob = max_p;
        }
        Ok(self.last_prob)
    }

    fn process_slice(
        &mut self,
        samples: &[i16],
        is_synthetic_silence: bool,
    ) -> Result<Vec<VadStep512>> {
        if self.denoiser_active() {
            for &s in samples {
                let is_zero = s == 0;
                let hpf = self.hpf_80.process_i16(s);
                self.denoise_in_buf.push_back(hpf);
                self.raw_delay_buf
                    .push_back((hpf, is_zero, is_synthetic_silence));
            }
            let denoiser = self.denoiser.as_mut().expect("denoiser_active checked");
            pump_denoiser_hops(
                &mut self.denoise_in_buf,
                &mut self.raw_delay_buf,
                &mut self.fifo,
                |in_256| denoiser.process_hop_256(in_256),
            )?;
        } else {
            for &s in samples {
                let is_zero = s == 0;
                let hpf = self.hpf_80.process_i16(s);
                self.fifo
                    .push_back((hpf, hpf, is_zero, is_synthetic_silence));
            }
        }

        let mut steps = Vec::new();
        while self.fifo.len() >= SILERO_CHUNK {
            let mut raw_window = [0.0f32; SILERO_CHUNK];
            let mut denoised_window = [0.0f32; SILERO_CHUNK];
            let mut hpf_pcm16 = Vec::with_capacity(SILERO_CHUNK);
            let mut denoised_pcm16 = Vec::with_capacity(SILERO_CHUNK);
            let mut zero_count = 0usize;
            let mut max_zero_run = 0usize;
            let mut cur_zero_run = 0usize;
            let mut synth_count = 0usize;

            for i in 0..SILERO_CHUNK {
                let (raw_hpf, denoised, is_zero, is_synth) =
                    self.fifo.pop_front().unwrap_or((0.0, 0.0, true, true));
                raw_window[i] = raw_hpf;
                denoised_window[i] = denoised;
                hpf_pcm16.push((raw_hpf.clamp(-1.0, 1.0) * 32_767.0).round() as i16);
                denoised_pcm16.push((denoised.clamp(-1.0, 1.0) * 32_767.0).round() as i16);
                if is_synth {
                    synth_count += 1;
                }
                if is_zero {
                    zero_count += 1;
                    cur_zero_run += 1;
                    if cur_zero_run > max_zero_run {
                        max_zero_run = cur_zero_run;
                    }
                } else {
                    cur_zero_run = 0;
                }
            }

            // Boundary-safe DTX / synthetic silence detection strictly from Tap A metadata
            // (never from denoiser suppression zeros).
            let is_dtx_zero = synth_count >= 160 || max_zero_run >= 160 || zero_count >= 384;

            // Tap B (`denoised_window`) feeds Silero VAD v6 (`576 = 64 context + 512 window`)
            // and spectral harmonicity analysis.
            let mut input_576 = Vec::with_capacity(SILERO_CTX + SILERO_CHUNK);
            input_576.extend_from_slice(&self.context);
            input_576.extend_from_slice(&denoised_window);
            self.context
                .copy_from_slice(&denoised_window[SILERO_CHUNK - SILERO_CTX..]);

            let inp_tensor =
                Tensor::<f32>::from_array(([1usize, SILERO_CTX + SILERO_CHUNK], input_576))?;
            let state_tensor = Tensor::<f32>::from_array(([2usize, 1, 128], self.state.clone()))?;
            let sr_tensor = Tensor::<i64>::from_array(([] as [usize; 0], vec![16_000i64]))?;

            let outputs = self.session.run(ort::inputs![
                "input" => inp_tensor,
                "state" => state_tensor,
                "sr" => sr_tensor,
            ])?;

            let (_, out_slice) = outputs["output"].try_extract_tensor::<f32>()?;
            let raw_prob = out_slice.first().copied().unwrap_or(0.0);
            let prob = if is_dtx_zero { 0.0 } else { raw_prob };

            let (_, new_state) = outputs["stateN"].try_extract_tensor::<f32>()?;
            if new_state.len() == self.state.len() {
                self.state.copy_from_slice(new_state);
            }

            // Tap A (`raw_window`) tracks ambient noise floor & SNR so GTCRN suppression
            // cannot collapse AdaptiveNoiseFloor.
            let rms = window_rms(&raw_window);
            let dbfs = rms_to_dbfs(rms);
            let spec = self.spectral.analyze(&denoised_window);

            // Update DTX-aware noise floor strictly on non-DTX non-speech frames.
            self.noise_floor.observe(dbfs, prob, spec.sfm, is_dtx_zero);
            let snr_db = dbfs - self.noise_floor.floor_dbfs();

            let is_pure_tone = spec.peak_bin_conc > SIREN_PEAK_BIN_CONC_MAX;
            let voiced_like = !is_dtx_zero && prob >= 0.35 && dbfs >= -44.0 && !is_pure_tone;

            self.last_prob = prob;

            steps.push(VadStep512 {
                prob,
                rms,
                snr_db,
                sfm: spec.sfm,
                pitch_rmax: spec.pitch_rmax,
                peak_bin_conc: spec.peak_bin_conc,
                is_dtx_zero,
                voiced_like,
                hpf_pcm16,
                denoised_pcm16,
            });
        }

        Ok(steps)
    }
}

fn pump_denoiser_hops<F>(
    denoise_in_buf: &mut VecDeque<f32>,
    raw_delay_buf: &mut VecDeque<(f32, bool, bool)>,
    fifo: &mut VecDeque<(f32, f32, bool, bool)>,
    mut process_hop: F,
) -> Result<()>
where
    F: FnMut(&[f32; GTCRN_HOP]) -> Result<[f32; GTCRN_HOP]>,
{
    while denoise_in_buf.len() >= GTCRN_HOP {
        // Pop both buffers in lockstep before invoking `process_hop` so a denoiser
        // error cannot leave `raw_delay_buf` skewed ahead of `denoise_in_buf`.
        let mut in_256 = [0.0f32; GTCRN_HOP];
        let mut raw_256 = [(0.0f32, true, true); GTCRN_HOP];
        for i in 0..GTCRN_HOP {
            in_256[i] = denoise_in_buf.pop_front().unwrap_or(0.0);
            raw_256[i] = raw_delay_buf.pop_front().unwrap_or((0.0, true, true));
        }
        let out_256 = process_hop(&in_256)?;
        for ((raw_hpf, raw_is_zero, is_synth), denoised) in raw_256.into_iter().zip(out_256) {
            fifo.push_back((raw_hpf, denoised, raw_is_zero, is_synth));
        }
    }
    Ok(())
}

#[inline]
fn window_rms(samples: &[f32]) -> f32 {
    if samples.is_empty() {
        return 0.0;
    }
    let sum_sq: f64 = samples.iter().map(|&s| (s as f64) * (s as f64)).sum();
    (sum_sq / samples.len() as f64).sqrt() as f32
}

#[inline]
fn rms_to_dbfs(rms: f32) -> f32 {
    20.0 * rms.max(1e-7).log10()
}

fn percentile_f32(values: &mut [f32], q: f32) -> f32 {
    if values.is_empty() {
        return 0.0;
    }
    values.sort_by(|a, b| a.total_cmp(b));
    let idx = ((values.len() - 1) as f32 * q.clamp(0.0, 1.0)).round() as usize;
    values[idx.min(values.len() - 1)]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::audio::FRAME_SAMPLES;

    #[test]
    fn transient_32ms_spike_across_480_frames_does_not_trigger_onset_or_double_count() {
        // Simulate 480-sample (30 ms) ingress frames feeding a strict 512-sample FIFO.
        // At frame index 15 (16th frame), 480-sample cadence produces 0 windows (modulo skip),
        // which previously repeated stale prob; strict 512-sample stepping emits 30 windows
        // across 32 frames (32 * 480 = 15360 = 30 * 512), and a single 32 ms spike executes
        // at most once and NEVER triggers 5-of-7 onset hysteresis.
        let mut fifo: VecDeque<i16> = VecDeque::new();
        let mut onset = OnsetHysteresis::new();
        let mut steps_emitted = 0usize;
        let mut spike_hits = 0usize;
        let spike_step = 15usize;

        for _frame in 0..32 {
            for _ in 0..FRAME_SAMPLES {
                fifo.push_back(128);
            }
            while fifo.len() >= SILERO_CHUNK {
                for _ in 0..SILERO_CHUNK {
                    fifo.pop_front();
                }
                let qualified = steps_emitted == spike_step;
                if qualified {
                    spike_hits += 1;
                }
                onset.push(qualified);
                steps_emitted += 1;
            }
        }

        assert_eq!(steps_emitted, 30, "32 * 480 = 30 * 512 exact steps");
        assert_eq!(
            spike_hits, 1,
            "single 32 ms spike must never be double-counted"
        );
        assert!(
            !onset.is_triggered(),
            "single 32 ms transient spike must not trigger 5-of-7 onset"
        );

        // Verify 5-of-7 voiced steps DO trigger.
        let mut onset_ok = OnsetHysteresis::new();
        for &b in &[true, false, true, true, false, true, true] {
            onset_ok.push(b);
        }
        assert!(onset_ok.is_triggered());
    }

    #[test]
    fn dtx_zero_runs_do_not_collapse_adaptive_noise_floor() {
        let mut nf = AdaptiveNoiseFloor::new();
        nf.observe(-32.0, 0.05, 0.72, false);
        let floor_before = nf.floor_dbfs();
        let rms_before = nf.floor_rms();

        for _ in 0..120 {
            nf.observe(-140.0, 0.0, 1.0, true);
        }

        assert!(
            (nf.floor_dbfs() - floor_before).abs() < 1e-5,
            "DTX zero runs must never drag down adaptive noise floor"
        );
        assert!((nf.floor_rms() - rms_before).abs() < 1e-6);
        assert_eq!(nf.dtx_ignored_frames(), 120);

        // Verify IngressAudio helper tags synthetic silence accurately.
        let synth = IngressAudio::synthetic_silence(vec![0i16; FRAME_SAMPLES]);
        assert!(synth.is_synthetic_silence);
        let live = IngressAudio::live(vec![100i16; FRAME_SAMPLES]);
        assert!(!live.is_synthetic_silence);
    }

    #[test]
    fn pure_680hz_tone_is_rejected_as_siren() {
        let mut hpf = ButterworthHpf80::new();
        let mut analyzer = SpectralAnalyzer::new();
        let mut window = [0.0f32; SILERO_CHUNK];

        // Warm up filters for 2 windows so transient settles.
        for block in 0..3 {
            for (i, slot) in window.iter_mut().enumerate() {
                let n = block * SILERO_CHUNK + i;
                let x = 0.5 * (2.0 * PI * 680.0 * n as f32 / SAMPLE_RATE_HZ).sin();
                *slot = hpf.process_sample(x);
            }
            let _ = analyzer.analyze(&window);
        }

        let feat = analyzer.analyze(&window);
        assert!(
            feat.peak_bin_conc > SIREN_PEAK_BIN_CONC_MAX,
            "expected pure 680 Hz tone peak_bin_conc > 0.82, got {}",
            feat.peak_bin_conc
        );

        // Build 12 siren steps and verify evaluate_voiced_commit rejects them.
        let siren_steps: Vec<VadStep512> = (0..12)
            .map(|_| VadStep512 {
                prob: 0.95,
                rms: 0.35,
                snr_db: 25.0,
                sfm: feat.sfm,
                pitch_rmax: feat.pitch_rmax,
                peak_bin_conc: feat.peak_bin_conc,
                is_dtx_zero: false,
                voiced_like: true,
                hpf_pcm16: vec![0i16; SILERO_CHUNK],
                denoised_pcm16: vec![0i16; SILERO_CHUNK],
            })
            .collect();
        let stats = evaluate_voiced_commit(&siren_steps);
        assert!(!stats.passed, "pure 680 Hz siren must fail voiced commit");
        assert_eq!(stats.voiced_ms, 0);
        assert!(stats.max_peak_bin_conc > SIREN_PEAK_BIN_CONC_MAX);

        // Contrast with clean harmonic speech steps -> must pass.
        let speech_steps: Vec<VadStep512> = (0..10)
            .map(|_| VadStep512 {
                prob: 0.85,
                rms: 0.08,
                snr_db: 14.0,
                sfm: 0.14,
                pitch_rmax: 0.65,
                peak_bin_conc: 0.30,
                is_dtx_zero: false,
                voiced_like: true,
                hpf_pcm16: vec![0i16; SILERO_CHUNK],
                denoised_pcm16: vec![0i16; SILERO_CHUNK],
            })
            .collect();
        let ok_stats = evaluate_voiced_commit(&speech_steps);
        assert!(ok_stats.passed);
        assert_eq!(ok_stats.voiced_ms, 320);
        assert!(ok_stats.voiced_snr_p90_db >= 14.0);
        assert!((ok_stats.harmonic_ratio - 1.0).abs() < 1e-5);
    }

    #[test]
    fn real_silero_vad_process_ingress_and_dtx_when_env_set() {
        let Ok(models_dir) = std::env::var("PACE_REAL_MODELS_DIR") else {
            return;
        };
        let Ok(corpus_dir) = std::env::var("PACE_ARENA_CORPUS_DIR") else {
            return;
        };
        let models_dir = Path::new(&models_dir);
        let corpus_dir = Path::new(&corpus_dir);
        let ort_dylib = models_dir
            .parent()
            .unwrap_or(models_dir)
            .join("lib")
            .join(crate::speech::ort_dylib_filename());
        crate::speech::init_ort(&ort_dylib, "cpu").unwrap();

        let vad_path = crate::assets::resolve_silero_vad_path(models_dir);
        let mut vad = SileroVad::load(&vad_path).unwrap();

        // Feed real speech in 480-sample live frames; verify exact 512-sample step count.
        let wav = crate::audio::WavAudio::load_pcm16(&corpus_dir.join("enroll_01.wav")).unwrap();
        let mut steps = Vec::new();
        for chunk in wav.samples_i16.chunks(FRAME_SAMPLES) {
            steps.extend(
                vad.process_ingress(&IngressAudio::live(chunk.to_vec()))
                    .unwrap(),
            );
        }
        assert_eq!(steps.len(), wav.samples_i16.len() / SILERO_CHUNK);
        let commit = evaluate_voiced_commit(&steps);
        assert!(
            commit.passed,
            "expected enroll_01 to pass voiced commit: {commit:?}"
        );

        // Feed synthetic silence -> noise floor must remain unchanged.
        let floor_before = vad.noise_floor_rms();
        for _ in 0..20 {
            let s = vad
                .process_ingress(&IngressAudio::synthetic_silence(vec![0i16; FRAME_SAMPLES]))
                .unwrap();
            for st in s {
                assert!(st.is_dtx_zero);
                assert_eq!(st.prob, 0.0);
                assert!(!st.voiced_like);
            }
        }
        assert!((vad.noise_floor_rms() - floor_before).abs() < 1e-6);
    }

    #[test]
    fn vad_dual_tap_delay_alignment_and_bypass() {
        use crate::speech::denoise::StftColaProcessor;
        use std::path::PathBuf;

        // 1. Pure mathematical verification of the GTCRN_HOP (256-sample) delay line paired
        // with StftColaProcessor identity pass-through: Tap A and Tap B must align to 0 samples.
        let mut stft = StftColaProcessor::new();
        let mut denoise_in_buf: VecDeque<f32> = VecDeque::new();
        let mut raw_delay_buf: VecDeque<(f32, bool, bool)> = VecDeque::new();
        for _ in 0..GTCRN_HOP {
            raw_delay_buf.push_back((0.0, true, true));
        }
        let mut fifo: VecDeque<(f32, f32, bool, bool)> = VecDeque::new();

        // Feed an impulse + multi-tone wave in 480-sample chunks (non-multiple of 256).
        let total_samples = FRAME_SAMPLES * 8;
        let signal: Vec<f32> = (0..total_samples)
            .map(|n| {
                if n == 500 {
                    0.95
                } else {
                    0.25 * (2.0 * PI * 310.0 * n as f32 / SAMPLE_RATE_HZ).sin()
                }
            })
            .collect();

        for chunk in signal.chunks(FRAME_SAMPLES) {
            for &x in chunk {
                denoise_in_buf.push_back(x);
                raw_delay_buf.push_back((x, false, false));
            }
            while denoise_in_buf.len() >= GTCRN_HOP {
                let mut in_256 = [0.0f32; GTCRN_HOP];
                for slot in &mut in_256 {
                    *slot = denoise_in_buf.pop_front().unwrap();
                }
                let spec = stft.analysis_hop(&in_256);
                let out_256 = stft.synthesis_hop(&spec);
                for denoised in out_256 {
                    let (raw_hpf, raw_is_zero, is_synth) = raw_delay_buf.pop_front().unwrap();
                    fifo.push_back((raw_hpf, denoised, raw_is_zero, is_synth));
                }
            }
        }

        // First 256 samples are pre-roll (synthetic silence); every sample thereafter matches
        // Tap A == Tap B within floating-point precision (< 1e-4), proving 0-sample skew.
        assert!(fifo.len() >= GTCRN_HOP * 4);
        for i in 0..GTCRN_HOP {
            let (raw, den, is_zero, is_synth) = fifo.pop_front().unwrap();
            assert!(
                is_zero && is_synth,
                "pre-roll sample {i} must be marked synth"
            );
            assert!(raw.abs() < 1e-6 && den.abs() < 1e-6);
        }
        let mut max_diff = 0.0f32;
        while let Some((raw, den, _, is_synth)) = fifo.pop_front() {
            assert!(!is_synth);
            max_diff = max_diff.max((raw - den).abs());
        }
        assert!(
            max_diff < 1e-4,
            "Tap A and Tap B must align to 0 samples, got max_diff={max_diff}"
        );

        // 2. End-to-end SileroVad check when real Silero VAD + GTCRN + ORT exist on disk.
        let mut model_dirs = Vec::new();
        if let Ok(dir) = std::env::var("PACE_MODELS_DIR") {
            model_dirs.push(PathBuf::from(dir));
        }
        if let Ok(dir) = std::env::var("PACE_REAL_MODELS_DIR") {
            model_dirs.push(PathBuf::from(dir));
        }
        model_dirs.push(crate::assets::default_data_dir().join("models"));

        let Some((vad_path, gtcrn_path, ort_dylib)) = model_dirs.into_iter().find_map(|dir| {
            let vad_p = crate::assets::resolve_silero_vad_path(&dir);
            let gtcrn_p = dir.join("gtcrn_simple.onnx");
            let ort_p = dir
                .parent()
                .unwrap_or(&dir)
                .join("lib")
                .join(crate::speech::ort_dylib_filename());
            (vad_p.is_file() && gtcrn_p.is_file() && ort_p.is_file())
                .then_some((vad_p, gtcrn_p, ort_p))
        }) else {
            return;
        };

        crate::speech::init_ort(&ort_dylib, "cpu").unwrap();

        // Generate 24 frames (720 ms) of steady broadband noise.
        let mut rng: u32 = 0xCAFE_BABE;
        let noise_pcm: Vec<i16> = (0..FRAME_SAMPLES * 24)
            .map(|_| {
                rng ^= rng << 13;
                rng ^= rng >> 17;
                rng ^= rng << 5;
                let u = (rng as f32) / (u32::MAX as f32);
                ((u * 2.0 - 1.0) * 3_200.0) as i16
            })
            .collect();

        // Without denoiser: zero delay, hpf_pcm16 == denoised_pcm16 bit-for-bit.
        let mut vad_plain = SileroVad::load(&vad_path).unwrap();
        let mut plain_steps = Vec::new();
        for chunk in noise_pcm.chunks(FRAME_SAMPLES) {
            plain_steps.extend(
                vad_plain
                    .process_ingress(&IngressAudio::live(chunk.to_vec()))
                    .unwrap(),
            );
        }
        assert_eq!(plain_steps.len(), noise_pcm.len() / SILERO_CHUNK);
        for st in &plain_steps {
            assert_eq!(
                st.hpf_pcm16, st.denoised_pcm16,
                "denoiser=None must emit identical Tap A and Tap B PCM"
            );
        }

        // With GTCRN denoiser: first window has pre-roll DTX guard; steady-state Tap B is
        // attenuated relative to Tap A while noise_floor tracks Tap A (does not collapse).
        let denoiser = GtcrnDenoiser::load(&gtcrn_path).unwrap();
        let mut vad_den = SileroVad::with_denoiser(&vad_path, Some(denoiser)).unwrap();
        let mut den_steps = Vec::new();
        for chunk in noise_pcm.chunks(FRAME_SAMPLES) {
            den_steps.extend(
                vad_den
                    .process_ingress(&IngressAudio::live(chunk.to_vec()))
                    .unwrap(),
            );
        }
        assert!(!den_steps.is_empty());
        assert!(
            den_steps[0].is_dtx_zero,
            "first 512-sample window contains 256-sample pre-roll and must not corrupt floor"
        );
        let tail = &den_steps[den_steps.len() / 2..];
        let avg_raw_rms: f32 = tail
            .iter()
            .map(|s| {
                let f: Vec<f32> = s.hpf_pcm16.iter().map(|&v| v as f32 / 32_768.0).collect();
                window_rms(&f)
            })
            .sum::<f32>()
            / tail.len() as f32;
        let avg_den_rms: f32 = tail
            .iter()
            .map(|s| {
                let f: Vec<f32> = s
                    .denoised_pcm16
                    .iter()
                    .map(|&v| v as f32 / 32_768.0)
                    .collect();
                window_rms(&f)
            })
            .sum::<f32>()
            / tail.len() as f32;
        assert!(
            avg_den_rms < avg_raw_rms * 0.75,
            "expected Tap B denoised noise RMS ({avg_den_rms:.5}) < Tap A raw RMS ({avg_raw_rms:.5})"
        );
        // Noise floor tracks Tap A (~ -24..-32 dBFS), NOT Tap B's deeply suppressed level.
        assert!(
            (vad_den.noise_floor_dbfs() - vad_plain.noise_floor_dbfs()).abs() < 3.5,
            "noise floor must track Tap A (den={:.2} dBFS vs plain={:.2} dBFS)",
            vad_den.noise_floor_dbfs(),
            vad_plain.noise_floor_dbfs()
        );

        // Toggle bypass ON -> buffers flush cleanly, Tap A == Tap B bit-for-bit.
        vad_den.set_denoiser_bypass(true);
        let mut bypass_steps = Vec::new();
        for chunk in noise_pcm[..FRAME_SAMPLES * 4].chunks(FRAME_SAMPLES) {
            bypass_steps.extend(
                vad_den
                    .process_ingress(&IngressAudio::live(chunk.to_vec()))
                    .unwrap(),
            );
        }
        assert!(!bypass_steps.is_empty());
        for st in &bypass_steps {
            assert_eq!(
                st.hpf_pcm16, st.denoised_pcm16,
                "bypass=true must emit identical Tap A and Tap B PCM"
            );
        }

        // Toggle bypass OFF -> re-seeds 256-sample pre-roll and re-engages GTCRN cleanly.
        vad_den.set_denoiser_bypass(false);
        let mut resumed_steps = Vec::new();
        for chunk in noise_pcm[..FRAME_SAMPLES * 6].chunks(FRAME_SAMPLES) {
            resumed_steps.extend(
                vad_den
                    .process_ingress(&IngressAudio::live(chunk.to_vec()))
                    .unwrap(),
            );
        }
        assert!(!resumed_steps.is_empty());
        assert!(
            resumed_steps[0].is_dtx_zero,
            "re-enabling denoiser must re-seed 256-sample pre-roll guard"
        );
    }

    #[test]
    fn pump_denoiser_hops_keeps_delay_line_aligned_across_errors() {
        let mut stft = crate::speech::denoise::StftColaProcessor::new();
        let mut denoise_in_buf: VecDeque<f32> = VecDeque::new();
        let mut raw_delay_buf: VecDeque<(f32, bool, bool)> = VecDeque::new();
        let mut fifo: VecDeque<(f32, f32, bool, bool)> = VecDeque::new();

        for _ in 0..GTCRN_HOP {
            raw_delay_buf.push_back((0.0, true, true));
        }

        let total = GTCRN_HOP * 6;
        let signal: Vec<f32> = (0..total)
            .map(|n| 0.3 * (2.0 * PI * 370.0 * n as f32 / SAMPLE_RATE_HZ).sin())
            .collect();

        let mut hop_idx = 0usize;
        for chunk in signal.chunks(GTCRN_HOP) {
            for &x in chunk {
                denoise_in_buf.push_back(x);
                raw_delay_buf.push_back((x, false, false));
            }
            let res = pump_denoiser_hops(
                &mut denoise_in_buf,
                &mut raw_delay_buf,
                &mut fifo,
                |in_256| {
                    let current = hop_idx;
                    hop_idx += 1;
                    let spec = stft.analysis_hop(in_256);
                    if current == 1 {
                        anyhow::bail!("simulated transient ORT inference failure");
                    }
                    Ok(stft.synthesis_hop(&spec))
                },
            );
            if hop_idx == 2 {
                assert!(res.is_err());
            } else {
                assert!(res.is_ok());
            }
            // Delay invariant holds unconditionally on both Ok and Err.
            assert_eq!(raw_delay_buf.len(), denoise_in_buf.len() + GTCRN_HOP);
        }

        // After the transient hop-1 failure and hop-2 overlap transition, hops 3..5 must
        // match Tap A == Tap B to 0-sample skew (< 1e-4).
        let samples: Vec<_> = fifo.into_iter().collect();
        // Hop 0 (pre-roll), hop 2 (transition), hops 3, 4, 5 -> 5 hops emitted.
        assert_eq!(samples.len(), GTCRN_HOP * 5);
        let mut max_diff = 0.0f32;
        for &(raw, den, _, is_synth) in &samples[GTCRN_HOP * 2..] {
            assert!(!is_synth);
            max_diff = max_diff.max((raw - den).abs());
        }
        assert!(
            max_diff < 1e-4,
            "Tap A and Tap B must stay aligned after denoiser error, got max_diff={max_diff}"
        );
    }
}
