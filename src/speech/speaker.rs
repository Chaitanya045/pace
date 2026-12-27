//! Local ONNX Speaker Verification (`3D-Speaker CAM++`) and `0600` voiceprint store.

use crate::assets::{sha256_file_hex, write_bytes_0600};
use crate::speech::{SpeakerVerdict, load_session};
use anyhow::{Context, Result, bail};
use ort::session::Session;
use ort::value::Tensor;
use rustfft::{Fft, FftPlanner, num_complex::Complex};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::f32::consts::PI;
use std::fs;
use std::path::Path;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

pub const FBANK_SAMPLE_RATE: f32 = 16_000.0;
pub const FBANK_FRAME_LEN: usize = 400; // 25 ms
pub const FBANK_FRAME_SHIFT: usize = 160; // 10 ms
pub const FBANK_N_FFT: usize = 512;
pub const FBANK_NUM_BINS: usize = 80;
pub const FBANK_LOW_FREQ: f32 = 20.0;
pub const FBANK_HIGH_FREQ: f32 = 7600.0; // Nyquist (8000) - 400 Hz
pub const FBANK_PREEMPH: f32 = 0.97;
pub const CAMPPLUS_EMBEDDING_DIM: usize = 512;
pub const ENROLLMENT_MIN_VOICED_MS: usize = 1_500;
pub const ENROLLMENT_OUTLIER_LOO_MIN: f32 = 0.45;
pub const ENROLLMENT_MIN_COHERENCE_MEAN: f32 = 0.40;
pub const SV_UNCERTAIN_MAX_VOICED_MS: usize = 1_500;

#[inline]
fn hz_to_mel_htk(hz: f32) -> f32 {
    1127.0 * (1.0 + hz / 700.0).ln()
}

/// Pure-Rust 80-dim Kaldi Fbank extractor matching `3dspeaker_speech_campplus_sv_en_voxceleb_16k.onnx`:
/// - `f32` waveform in `[-1.0, 1.0]`
/// - Povey window: `(0.5 - 0.5 * cos(2*pi*i/(N-1)))^0.85`
/// - Per-frame DC removal, pre-emphasis `0.97`, 512-pt FFT power spectrum
/// - 80 HTK mel bins (`20..7600 Hz`), natural log
/// - Utterance-level global-mean CMN
pub struct KaldiFbankExtractor {
    fft: Arc<dyn Fft<f32>>,
    povey_window: [f32; FBANK_FRAME_LEN],
    mel_filters: Vec<Vec<(usize, f32)>>,
}

impl KaldiFbankExtractor {
    pub fn new() -> Self {
        let mut planner = FftPlanner::<f32>::new();
        let fft = planner.plan_fft_forward(FBANK_N_FFT);

        let mut povey_window = [0.0f32; FBANK_FRAME_LEN];
        let denom = (FBANK_FRAME_LEN - 1) as f32;
        for (i, slot) in povey_window.iter_mut().enumerate() {
            let hann = 0.5 - 0.5 * (2.0 * PI * (i as f32) / denom).cos();
            *slot = hann.max(0.0).powf(0.85);
        }

        let mel_low = hz_to_mel_htk(FBANK_LOW_FREQ);
        let mel_high = hz_to_mel_htk(FBANK_HIGH_FREQ);
        let mel_delta = (mel_high - mel_low) / ((FBANK_NUM_BINS + 1) as f32);
        let fft_bin_width = FBANK_SAMPLE_RATE / (FBANK_N_FFT as f32);
        let num_fft_bins = FBANK_N_FFT / 2 + 1;

        let mut mel_filters = Vec::with_capacity(FBANK_NUM_BINS);
        for b in 0..FBANK_NUM_BINS {
            let left_mel = mel_low + (b as f32) * mel_delta;
            let center_mel = mel_low + ((b + 1) as f32) * mel_delta;
            let right_mel = mel_low + ((b + 2) as f32) * mel_delta;

            let mut sparse = Vec::new();
            for k in 0..num_fft_bins {
                let freq = (k as f32) * fft_bin_width;
                let m = hz_to_mel_htk(freq);
                let up = (m - left_mel) / (center_mel - left_mel);
                let down = (right_mel - m) / (right_mel - center_mel);
                let w = up.min(down);
                if w > 0.0 {
                    sparse.push((k, w));
                }
            }
            mel_filters.push(sparse);
        }

        Self {
            fft,
            povey_window,
            mel_filters,
        }
    }

    /// Extract raw 80-dim log-Mel filterbank features `[T * 80]` before global-mean CMN.
    pub fn extract_raw(&self, samples: &[f32]) -> (Vec<f32>, usize) {
        let mut padded_storage = Vec::new();
        let wav: &[f32] = if samples.len() < FBANK_FRAME_LEN {
            padded_storage.resize(FBANK_FRAME_LEN, 0.0f32);
            padded_storage[..samples.len()].copy_from_slice(samples);
            &padded_storage
        } else {
            samples
        };

        let num_frames = 1 + (wav.len() - FBANK_FRAME_LEN) / FBANK_FRAME_SHIFT;
        let mut feats = vec![0.0f32; num_frames * FBANK_NUM_BINS];
        let mut frame = [0.0f32; FBANK_FRAME_LEN];
        let mut fft_buf = [Complex::new(0.0f32, 0.0f32); FBANK_N_FFT];
        let mut power = [0.0f32; FBANK_N_FFT / 2 + 1];

        for t in 0..num_frames {
            let start = t * FBANK_FRAME_SHIFT;
            frame.copy_from_slice(&wav[start..start + FBANK_FRAME_LEN]);

            // 1. Per-frame DC offset removal.
            let mean = frame.iter().sum::<f32>() / (FBANK_FRAME_LEN as f32);
            for x in &mut frame {
                *x -= mean;
            }

            // 2. Kaldi pre-emphasis (backward pass).
            for i in (1..FBANK_FRAME_LEN).rev() {
                frame[i] -= FBANK_PREEMPH * frame[i - 1];
            }
            frame[0] *= 1.0 - FBANK_PREEMPH;

            // 3. Apply Povey window and zero-pad to 512.
            for i in 0..FBANK_FRAME_LEN {
                fft_buf[i] = Complex::new(frame[i] * self.povey_window[i], 0.0);
            }
            for slot in &mut fft_buf[FBANK_FRAME_LEN..FBANK_N_FFT] {
                *slot = Complex::new(0.0, 0.0);
            }

            // 4. 512-pt FFT -> power spectrum.
            self.fft.process(&mut fft_buf);
            for (p, c) in power.iter_mut().zip(fft_buf.iter()) {
                *p = c.norm_sqr();
            }

            // 5. 80-bin triangular mel filterbank + natural log.
            let row_offset = t * FBANK_NUM_BINS;
            for (b, filter) in self.mel_filters.iter().enumerate() {
                let mut energy = 0.0f32;
                for &(k, w) in filter {
                    energy += w * power[k];
                }
                feats[row_offset + b] = energy.max(f32::EPSILON).ln();
            }
        }

        (feats, num_frames)
    }

    /// Extract 80-dim Kaldi Fbank with utterance-level global-mean CMN (`[T * 80]`).
    pub fn extract_cmn(&self, samples: &[f32]) -> (Vec<f32>, usize) {
        let (mut feats, num_frames) = self.extract_raw(samples);
        if num_frames == 0 {
            return (feats, 0);
        }

        let mut means = [0.0f64; FBANK_NUM_BINS];
        for t in 0..num_frames {
            let row = &feats[t * FBANK_NUM_BINS..(t + 1) * FBANK_NUM_BINS];
            for (m, &v) in means.iter_mut().zip(row.iter()) {
                *m += v as f64;
            }
        }
        let inv_t = 1.0 / (num_frames as f64);
        for m in &mut means {
            *m *= inv_t;
        }

        for t in 0..num_frames {
            let row = &mut feats[t * FBANK_NUM_BINS..(t + 1) * FBANK_NUM_BINS];
            for (v, &m) in row.iter_mut().zip(means.iter()) {
                *v -= m as f32;
            }
        }

        (feats, num_frames)
    }
}

impl Default for KaldiFbankExtractor {
    fn default() -> Self {
        Self::new()
    }
}

pub fn l2_normalize(v: &[f32]) -> Vec<f32> {
    let norm_sq: f64 = v.iter().map(|&x| (x as f64) * (x as f64)).sum();
    let norm = norm_sq.sqrt();
    if norm <= 1e-12 || !norm.is_finite() {
        return vec![0.0f32; v.len()];
    }
    let inv = (1.0 / norm) as f32;
    v.iter().map(|&x| x * inv).collect()
}

pub fn cosine_similarity(a: &[f32], b: &[f32]) -> f32 {
    if a.len() != b.len() || a.is_empty() {
        return 0.0;
    }
    let mut dot = 0.0f64;
    let mut na = 0.0f64;
    let mut nb = 0.0f64;
    for (&x, &y) in a.iter().zip(b.iter()) {
        let xd = x as f64;
        let yd = y as f64;
        dot += xd * yd;
        na += xd * xd;
        nb += yd * yd;
    }
    let denom = (na * nb).sqrt();
    if denom <= 1e-12 || !denom.is_finite() {
        0.0
    } else {
        (dot / denom) as f32
    }
}

/// Enrolled speaker voiceprint with Leave-One-Out (LOO) self-calibrated thresholds.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VoiceprintProfile {
    pub name: String,
    pub model_sha256: String,
    pub centroid: Vec<f32>,
    pub loo_min: f32,
    pub loo_mean: f32,
    pub loo_max: f32,
    pub t_base: f32,
    pub t_strict: f32,
    pub clip_count: usize,
    pub enrolled_at_unix: u64,
}

/// Persistent `0600` voiceprint store (`~/.config/pace/voiceprint.json`).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct VoiceprintStore {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_profile: Option<String>,
    pub profiles: BTreeMap<String, VoiceprintProfile>,
}

impl VoiceprintStore {
    pub fn load(path: &Path) -> Result<Self> {
        if !path.exists() {
            return Ok(Self::default());
        }
        let raw = fs::read(path)
            .with_context(|| format!("Failed to read voiceprint store {}", path.display()))?;
        let store: Self = serde_json::from_slice(&raw)
            .with_context(|| format!("Failed to parse voiceprint store {}", path.display()))?;
        Ok(store)
    }

    pub fn save_0600(&self, path: &Path) -> Result<()> {
        let body = serde_json::to_vec_pretty(self)?;
        write_bytes_0600(path, &body)
    }

    pub fn save_or_remove_0600(&self, path: &Path) -> Result<()> {
        if self.profiles.is_empty() {
            if path.exists() {
                fs::remove_file(path)
                    .with_context(|| format!("Failed to remove {}", path.display()))?;
            }
            return Ok(());
        }
        self.save_0600(path)
    }

    pub fn active_voiceprint(&self) -> Option<&VoiceprintProfile> {
        self.active_profile
            .as_deref()
            .and_then(|name| self.profiles.get(name))
            .or_else(|| self.profiles.get("default"))
            .or_else(|| self.profiles.values().next())
    }

    pub fn upsert_active(&mut self, profile: VoiceprintProfile) {
        self.active_profile = Some(profile.name.clone());
        self.profiles.insert(profile.name.clone(), profile);
    }

    pub fn remove_profile(&mut self, name: Option<&str>) -> usize {
        let removed = if let Some(target) = name {
            usize::from(self.profiles.remove(target).is_some())
        } else {
            let n = self.profiles.len();
            self.profiles.clear();
            n
        };
        if self
            .active_profile
            .as_deref()
            .is_some_and(|active| !self.profiles.contains_key(active))
        {
            self.active_profile = None;
            self.active_profile = self.active_voiceprint().map(|vp| vp.name.clone());
        }
        removed
    }
}

fn compute_loo_scores(embeddings: &[Vec<f32>]) -> Vec<f32> {
    let dim = embeddings[0].len();
    let mut loo_scores = Vec::with_capacity(embeddings.len());
    for i in 0..embeddings.len() {
        let mut loo_sum = vec![0.0f32; dim];
        for (j, emb) in embeddings.iter().enumerate() {
            if i == j {
                continue;
            }
            for (acc, &v) in loo_sum.iter_mut().zip(emb.iter()) {
                *acc += v;
            }
        }
        let loo_centroid = l2_normalize(&loo_sum);
        loo_scores.push(cosine_similarity(&embeddings[i], &loo_centroid));
    }
    loo_scores
}

/// Pure LOO calibration builder from L2-normalized enrollment embeddings.
pub fn calibrate_profile_from_embeddings(
    name: &str,
    model_sha256: &str,
    raw_embeddings: &[Vec<f32>],
) -> Result<VoiceprintProfile> {
    if raw_embeddings.len() < 2 {
        bail!("Speaker enrollment requires at least 2 voiced clips for LOO self-calibration");
    }
    let dim = raw_embeddings[0].len();
    if dim == 0 {
        bail!("Cannot calibrate voiceprint from zero-dimensional embeddings");
    }

    let mut embeddings: Vec<Vec<f32>> = raw_embeddings
        .iter()
        .map(|e| {
            if e.len() != dim {
                bail!(
                    "Mismatched embedding dimension during enrollment: expected {dim}, got {}",
                    e.len()
                );
            }
            Ok(l2_normalize(e))
        })
        .collect::<Result<Vec<_>>>()?;

    while embeddings.len() >= 4 {
        let scores = compute_loo_scores(&embeddings);
        let (worst_idx, &worst_score) = scores
            .iter()
            .enumerate()
            .min_by(|(_, a), (_, b)| a.total_cmp(b))
            .unwrap();
        if worst_score < ENROLLMENT_OUTLIER_LOO_MIN {
            embeddings.remove(worst_idx);
        } else {
            break;
        }
    }

    let mut sum = vec![0.0f32; dim];
    for emb in &embeddings {
        for (acc, &v) in sum.iter_mut().zip(emb.iter()) {
            *acc += v;
        }
    }
    let centroid = l2_normalize(&sum);
    let loo_scores = compute_loo_scores(&embeddings);

    let loo_min = loo_scores.iter().copied().fold(f32::INFINITY, f32::min);
    let loo_max = loo_scores.iter().copied().fold(f32::NEG_INFINITY, f32::max);
    let loo_mean = loo_scores.iter().sum::<f32>() / (loo_scores.len() as f32);

    if raw_embeddings.len() >= 3 && loo_mean < ENROLLMENT_MIN_COHERENCE_MEAN {
        bail!(
            "Enrollment clips were too inconsistent (loo_mean={loo_mean:.3} < {ENROLLMENT_MIN_COHERENCE_MEAN:.2}); re-enroll with 5 clear sentences"
        );
    }

    let t_base = (loo_min - 0.14).clamp(0.45, 0.58);
    let t_strict = (t_base + 0.05).clamp(0.50, 0.64);

    let enrolled_at_unix = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();

    Ok(VoiceprintProfile {
        name: name.to_string(),
        model_sha256: model_sha256.to_string(),
        centroid,
        loo_min,
        loo_mean,
        loo_max,
        t_base,
        t_strict,
        clip_count: embeddings.len(),
        enrolled_at_unix,
    })
}

/// Local `3D-Speaker CAM++` ONNX speaker verifier (`[1, T, 80]` -> `[1, 512]`, L2-normalized).
pub struct SpeakerVerifier {
    session: Session,
    fbank: KaldiFbankExtractor,
    model_sha256: String,
}

impl SpeakerVerifier {
    pub fn load(model_path: &Path) -> Result<Self> {
        let (model_sha256, _) = sha256_file_hex(model_path)
            .with_context(|| format!("Failed to hash speaker model {}", model_path.display()))?;
        let session = load_session(model_path, 4)?;
        Ok(Self {
            session,
            fbank: KaldiFbankExtractor::new(),
            model_sha256,
        })
    }

    pub fn model_sha256(&self) -> &str {
        &self.model_sha256
    }

    /// Extract an L2-normalized 512-dim CAM++ speaker embedding from raw 80 Hz HPF voiced PCM16.
    /// IMPORTANT: Never applies STT peak normalization (`normalize_pcm16_for_stt`) to SV audio.
    pub fn embed(&mut self, raw_hpf_pcm16: &[i16]) -> Result<Vec<f32>> {
        if raw_hpf_pcm16.is_empty() {
            bail!("Cannot compute speaker embedding from empty audio");
        }
        // Pad ultra-short fragments to 4000 samples (250 ms) so CAM++ temporal pooling never underflows.
        const MIN_SAMPLES: usize = 4000;
        let mut wav = Vec::with_capacity(raw_hpf_pcm16.len().max(MIN_SAMPLES));
        for &s in raw_hpf_pcm16 {
            wav.push(s as f32 / 32_768.0);
        }
        if wav.len() < MIN_SAMPLES {
            wav.resize(MIN_SAMPLES, 0.0);
        }

        let (feats, n_frames) = self.fbank.extract_cmn(&wav);
        let inp = Tensor::<f32>::from_array(([1usize, n_frames, FBANK_NUM_BINS], feats))?;
        let outputs = self.session.run(ort::inputs!["x" => inp])?;
        let (_, raw) = outputs["embedding"].try_extract_tensor::<f32>()?;
        if raw.len() != CAMPPLUS_EMBEDDING_DIM {
            bail!(
                "Unexpected CAM++ embedding dimension: {} (expected {})",
                raw.len(),
                CAMPPLUS_EMBEDDING_DIM
            );
        }
        Ok(l2_normalize(raw))
    }

    /// Enroll a speaker voiceprint from multiple raw 80 Hz HPF voiced clips using LOO self-calibration.
    pub fn enroll_from_voiced_clips(
        &mut self,
        name: &str,
        clips: &[Vec<i16>],
    ) -> Result<VoiceprintProfile> {
        if clips.len() < 2 {
            bail!("Speaker enrollment requires at least 2 voiced clips");
        }
        let mut embeddings = Vec::with_capacity(clips.len());
        for (idx, clip) in clips.iter().enumerate() {
            let emb = self
                .embed(clip)
                .with_context(|| format!("Failed to embed enrollment clip #{idx}"))?;
            embeddings.push(emb);
        }
        calibrate_profile_from_embeddings(name, &self.model_sha256, &embeddings)
    }
}

/// Evaluates cosine similarity against an enrolled `VoiceprintProfile`.
///
/// **Security invariant:** When `strict_security == true` (pending approval / destructive action),
/// ZERO duration relaxation and ZERO active-window relaxation are applied:
/// requires `cos >= profile.t_strict.max(strict_floor).max(0.48)`, with no `Uncertain` gray band.
pub fn evaluate_sv_score(
    cos: f32,
    voiced_ms: usize,
    active_window: bool,
    strict_security: bool,
    min_floor: f32,
    strict_floor: f32,
    profile: &VoiceprintProfile,
) -> SpeakerVerdict {
    if !cos.is_finite() {
        return SpeakerVerdict::RejectedBystander;
    }

    if strict_security {
        let strict_thresh = profile.t_strict.max(strict_floor).max(0.48);
        return if cos >= strict_thresh {
            SpeakerVerdict::VerifiedOwner
        } else {
            SpeakerVerdict::RejectedBystander
        };
    }

    let d_sec = voiced_ms as f32 / 1000.0;
    let mut t_accept = if d_sec >= 2.0 {
        profile.t_base
    } else if d_sec >= 1.0 {
        profile.t_base - 0.05
    } else if d_sec >= 0.75 {
        profile.t_base - 0.10
    } else {
        profile.t_base - 0.15
    };

    if active_window {
        t_accept -= 0.05;
    }

    let accept_floor = if active_window {
        min_floor.max(0.30)
    } else {
        min_floor.max(0.32)
    };
    t_accept = t_accept.max(accept_floor);

    let t_reject = (t_accept - 0.12).max(0.20);

    if cos >= t_accept {
        SpeakerVerdict::VerifiedOwner
    } else if cos >= t_reject {
        SpeakerVerdict::Uncertain
    } else {
        SpeakerVerdict::RejectedBystander
    }
}

/// Drops bystander utterances and standby or long `Uncertain` utterances before STT.
/// Short `Uncertain` utterances (< 1.5 s) inside an open active window or barge-in stay eligible
/// because short owner follow-ups have higher CAM++ embedding variance.
pub fn should_drop_sv_before_stt(
    verdict: SpeakerVerdict,
    voiced_ms: usize,
    active_window_open: bool,
    was_barge_in: bool,
) -> bool {
    match verdict {
        SpeakerVerdict::RejectedBystander => true,
        SpeakerVerdict::Uncertain => {
            (!active_window_open && !was_barge_in) || voiced_ms >= SV_UNCERTAIN_MAX_VOICED_MS
        }
        SpeakerVerdict::VerifiedOwner | SpeakerVerdict::Unenrolled => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn kaldi_fbank_shape_and_finite_values() {
        let extractor = KaldiFbankExtractor::new();
        // 1.0 s 16 kHz synthetic harmonic waveform -> 1 + (16000 - 400) / 160 = 98 frames.
        let wav: Vec<f32> = (0..16_000)
            .map(|i| {
                let t = i as f32 / FBANK_SAMPLE_RATE;
                0.25 * (2.0 * PI * 220.0 * t).sin() + 0.15 * (2.0 * PI * 660.0 * t).sin()
            })
            .collect();

        let (feats, n_frames) = extractor.extract_cmn(&wav);
        assert_eq!(n_frames, 98);
        assert_eq!(feats.len(), 98 * FBANK_NUM_BINS);
        assert!(feats.iter().all(|v| v.is_finite()));

        // Verify global-mean CMN centered each mel bin near zero.
        for b in 0..FBANK_NUM_BINS {
            let mean: f32 = (0..n_frames)
                .map(|t| feats[t * FBANK_NUM_BINS + b])
                .sum::<f32>()
                / (n_frames as f32);
            assert!(
                mean.abs() < 1e-4,
                "expected CMN bin {b} mean near 0, got {mean}"
            );
        }
    }

    #[test]
    fn l2_cosine_and_loo_calibration_math() {
        let a = l2_normalize(&[3.0, 4.0, 0.0]);
        assert!((a[0] - 0.6).abs() < 1e-6);
        assert!((a[1] - 0.8).abs() < 1e-6);
        assert!((cosine_similarity(&a, &a) - 1.0).abs() < 1e-6);
        assert!(cosine_similarity(&a, &[0.0, 0.0, 1.0]).abs() < 1e-6);

        // 4 tightly clustered speaker embeddings -> high LOO self-similarity -> clamped thresholds.
        let embs = vec![
            vec![1.0, 0.10, 0.00, 0.00],
            vec![1.0, 0.00, 0.10, 0.00],
            vec![1.0, -0.08, 0.05, 0.00],
            vec![1.0, 0.02, -0.06, 0.04],
        ];
        let profile = calibrate_profile_from_embeddings("owner", "deadbeef", &embs).unwrap();
        assert_eq!(profile.clip_count, 4);
        assert_eq!(profile.model_sha256, "deadbeef");
        assert!(profile.loo_min <= profile.loo_mean && profile.loo_mean <= profile.loo_max);
        assert!(profile.loo_min > 0.95);
        assert!((profile.t_base - 0.58).abs() < 1e-6);
        assert!((profile.t_strict - 0.63).abs() < 1e-6);
    }

    #[test]
    fn calibration_prunes_outlier_rejects_incoherent_clips_and_blocks_0395_impostor() {
        // 4 consistent owner clips + 1 weak outlier clip (~0.24 LOO, matching live enrollment log).
        let with_outlier = vec![
            vec![1.0, 0.08, 0.00, 0.00],
            vec![1.0, -0.06, 0.05, 0.00],
            vec![1.0, 0.03, -0.07, 0.04],
            vec![1.0, -0.02, 0.04, -0.05],
            vec![0.24, 0.00, 0.00, 0.97],
        ];
        let profile =
            calibrate_profile_from_embeddings("owner", "deadbeef", &with_outlier).unwrap();
        assert_eq!(profile.clip_count, 4);
        assert!(profile.loo_min > 0.90);
        assert!(profile.t_base >= 0.45);
        assert_ne!(
            evaluate_sv_score(0.395, 2144, false, false, 0.32, 0.48, &profile),
            SpeakerVerdict::VerifiedOwner
        );

        // 5 mutually inconsistent clips must fail calibration instead of saving a broken voiceprint.
        let incoherent = vec![
            vec![1.0, 0.0, 0.0, 0.0, 0.0],
            vec![0.0, 1.0, 0.0, 0.0, 0.0],
            vec![0.0, 0.0, 1.0, 0.0, 0.0],
            vec![0.0, 0.0, 0.0, 1.0, 0.0],
            vec![0.0, 0.0, 0.0, 0.0, 1.0],
        ];
        assert!(calibrate_profile_from_embeddings("owner", "deadbeef", &incoherent).is_err());
    }

    #[test]
    fn should_drop_sv_before_stt_blocks_standby_and_long_uncertain_while_keeping_short_followups() {
        assert!(should_drop_sv_before_stt(
            SpeakerVerdict::RejectedBystander,
            700,
            true,
            true
        ));
        assert!(should_drop_sv_before_stt(
            SpeakerVerdict::Uncertain,
            2144,
            false,
            false
        ));
        assert!(should_drop_sv_before_stt(
            SpeakerVerdict::Uncertain,
            2144,
            true,
            false
        ));
        assert!(!should_drop_sv_before_stt(
            SpeakerVerdict::Uncertain,
            736,
            true,
            false
        ));
        assert!(!should_drop_sv_before_stt(
            SpeakerVerdict::Uncertain,
            700,
            false,
            true
        ));
        assert!(!should_drop_sv_before_stt(
            SpeakerVerdict::VerifiedOwner,
            2144,
            false,
            false
        ));
        assert!(!should_drop_sv_before_stt(
            SpeakerVerdict::Unenrolled,
            2144,
            false,
            false
        ));
    }

    #[test]
    fn strict_security_enforces_zero_relaxation_invariant() {
        let profile = VoiceprintProfile {
            name: "owner".to_string(),
            model_sha256: "abc".to_string(),
            centroid: vec![1.0, 0.0],
            loo_min: 0.66,
            loo_mean: 0.72,
            loo_max: 0.78,
            t_base: 0.44,
            t_strict: 0.49,
            clip_count: 5,
            enrolled_at_unix: 1_700_000_000,
        };

        // Short 600 ms utterance inside active window with cosine 0.40:
        // - Normal mode relaxes down to min_floor (0.30) -> VerifiedOwner.
        // - Strict security mode MUST ignore duration, active_window, and min_floor, requiring >= 0.49!
        assert_eq!(
            evaluate_sv_score(0.40, 600, true, false, 0.25, 0.48, &profile),
            SpeakerVerdict::VerifiedOwner
        );
        assert_eq!(
            evaluate_sv_score(0.40, 600, true, true, 0.25, 0.48, &profile),
            SpeakerVerdict::RejectedBystander
        );
        assert_eq!(
            evaluate_sv_score(0.489, 500, true, true, 0.20, 0.48, &profile),
            SpeakerVerdict::RejectedBystander
        );
        assert_eq!(
            evaluate_sv_score(0.49, 500, true, true, 0.20, 0.48, &profile),
            SpeakerVerdict::VerifiedOwner
        );

        // Configured strict_floor above profile.t_strict raises the approval threshold.
        assert_eq!(
            evaluate_sv_score(0.55, 2500, true, true, 0.20, 0.60, &profile),
            SpeakerVerdict::RejectedBystander
        );
        assert_eq!(
            evaluate_sv_score(0.60, 2500, true, true, 0.20, 0.60, &profile),
            SpeakerVerdict::VerifiedOwner
        );

        // Even if a profile had t_strict < 0.48, strict_security enforces floor 0.48.
        let low_strict = VoiceprintProfile {
            t_strict: 0.42,
            ..profile.clone()
        };
        assert_eq!(
            evaluate_sv_score(0.47, 2500, true, true, 0.20, 0.48, &low_strict),
            SpeakerVerdict::RejectedBystander
        );
        assert_eq!(
            evaluate_sv_score(0.48, 2500, false, true, 0.20, 0.48, &low_strict),
            SpeakerVerdict::VerifiedOwner
        );

        // Outside active window, min_floor is clamped >= 0.32 even if caller passes 0.25.
        assert_eq!(
            evaluate_sv_score(0.31, 600, false, false, 0.25, 0.48, &profile),
            SpeakerVerdict::Uncertain
        );
        assert_eq!(
            evaluate_sv_score(0.32, 600, false, false, 0.25, 0.48, &profile),
            SpeakerVerdict::VerifiedOwner
        );
    }

    #[test]
    fn voiceprint_store_roundtrip_enforces_0600_permissions() {
        let dir =
            std::env::temp_dir().join(format!("pace-voiceprint-test-{}", uuid::Uuid::new_v4()));
        let path = dir.join("voiceprint.json");

        // Missing file loads cleanly as empty store.
        let empty = VoiceprintStore::load(&path).unwrap();
        assert!(empty.profiles.is_empty());

        let mut store = VoiceprintStore::default();
        store.profiles.insert(
            "default".to_string(),
            VoiceprintProfile {
                name: "default".to_string(),
                model_sha256: "98daf9".to_string(),
                centroid: vec![0.6, 0.8],
                loo_min: 0.70,
                loo_mean: 0.74,
                loo_max: 0.79,
                t_base: 0.48,
                t_strict: 0.53,
                clip_count: 5,
                enrolled_at_unix: 1_700_000_000,
            },
        );
        store.save_0600(&path).unwrap();

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600, "voiceprint.json must have 0600 permissions");
        }

        let loaded = VoiceprintStore::load(&path).unwrap();
        assert_eq!(loaded.profiles.len(), 1);
        let p = &loaded.profiles["default"];
        assert_eq!(p.model_sha256, "98daf9");
        assert_eq!(p.centroid, vec![0.6, 0.8]);
        assert!((p.t_strict - 0.53).abs() < 1e-6);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn voiceprint_store_active_profile_persists_and_falls_back_on_remove() {
        let dir =
            std::env::temp_dir().join(format!("pace-vp-active-test-{}", uuid::Uuid::new_v4()));
        let path = dir.join("voiceprint.json");

        let make_profile = |name: &str| VoiceprintProfile {
            name: name.to_string(),
            model_sha256: "98daf9".to_string(),
            centroid: vec![0.6, 0.8],
            loo_min: 0.70,
            loo_mean: 0.75,
            loo_max: 0.80,
            t_base: 0.48,
            t_strict: 0.53,
            clip_count: 5,
            enrolled_at_unix: 1_700_000_000,
        };

        // Legacy JSON without `active_profile` loads cleanly and prefers "default".
        fs::create_dir_all(&dir).unwrap();
        let legacy_json = serde_json::json!({
            "profiles": {
                "alpha": make_profile("alpha"),
                "default": make_profile("default"),
            }
        });
        fs::write(&path, serde_json::to_vec(&legacy_json).unwrap()).unwrap();
        let mut store = VoiceprintStore::load(&path).unwrap();
        assert_eq!(store.active_profile, None);
        assert_eq!(store.active_voiceprint().unwrap().name, "default");

        // Enrolling a named profile makes it active across save/reload even when "default" exists.
        store.upsert_active(make_profile("owner"));
        store.save_0600(&path).unwrap();
        let mut reloaded = VoiceprintStore::load(&path).unwrap();
        assert_eq!(reloaded.active_profile.as_deref(), Some("owner"));
        assert_eq!(reloaded.active_voiceprint().unwrap().name, "owner");

        // Removing the active profile falls back to "default".
        assert_eq!(reloaded.remove_profile(Some("owner")), 1);
        assert_eq!(reloaded.active_profile.as_deref(), Some("default"));
        assert_eq!(reloaded.active_voiceprint().unwrap().name, "default");
        reloaded.save_or_remove_0600(&path).unwrap();
        assert!(path.exists());

        // Removing all remaining profiles deletes voiceprint.json cleanly.
        assert_eq!(reloaded.remove_profile(None), 2);
        assert!(reloaded.active_voiceprint().is_none());
        reloaded.save_or_remove_0600(&path).unwrap();
        assert!(!path.exists());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn real_campplus_separates_owner_from_bystander_when_models_env_set() {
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

        let model_path = models_dir.join("3dspeaker_speech_campplus_sv_en_voxceleb_16k.onnx");
        let mut sv = SpeakerVerifier::load(&model_path).unwrap();

        let load_hpf = |name: &str| -> Vec<i16> {
            let wav = crate::audio::WavAudio::load_pcm16(&corpus_dir.join(name)).unwrap();
            let mut hpf = crate::audio::ButterworthHpf80::new();
            wav.samples_i16
                .iter()
                .map(|&s| (hpf.process_i16(s).clamp(-1.0, 1.0) * 32_767.0).round() as i16)
                .collect()
        };

        let enroll_clips: Vec<Vec<i16>> = (1..=5)
            .map(|i| load_hpf(&format!("enroll_{i:02}.wav")))
            .collect();
        let profile = sv.enroll_from_voiced_clips("owner", &enroll_clips).unwrap();
        assert_eq!(profile.centroid.len(), CAMPPLUS_EMBEDDING_DIM);

        let owner_probe = sv.embed(&load_hpf("pos_02_clean_wake_only.wav")).unwrap();
        let bystander_probe = sv.embed(&load_hpf("bys_03_wake_impostor_eve.wav")).unwrap();
        let cos_owner = cosine_similarity(&owner_probe, &profile.centroid);
        let cos_bystander = cosine_similarity(&bystander_probe, &profile.centroid);

        assert!(
            cos_owner > cos_bystander + 0.15,
            "expected CAM++ owner ({cos_owner:.4}) >> bystander ({cos_bystander:.4})"
        );
        assert_eq!(
            evaluate_sv_score(cos_bystander, 1000, true, true, 0.30, 0.48, &profile),
            SpeakerVerdict::RejectedBystander
        );
    }
}
