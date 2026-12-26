//! Streaming 16 kHz neural speech denoiser backed by GTCRN (`gtcrn_simple.onnx`)
//! with an exact COLA 512-point STFT / 256-sample hop sqrt-Hann overlap-add processor.

use crate::speech::load_session;
use anyhow::{Context, Result, anyhow, bail};
use ort::session::Session;
use ort::value::Tensor;
use rustfft::{Fft, FftPlanner, num_complex::Complex};
use std::f32::consts::PI;
use std::path::Path;
use std::sync::Arc;

#[allow(dead_code)]
pub const GTCRN_SAMPLE_RATE: u32 = 16_000;
pub const GTCRN_N_FFT: usize = 512;
pub const GTCRN_HOP: usize = 256;
pub const GTCRN_N_BINS: usize = 257;

const CONV_CACHE_SHAPE: [usize; 5] = [2, 1, 16, 16, 33];
const CONV_CACHE_LEN: usize = 2 * 16 * 16 * 33;
const TRA_CACHE_SHAPE: [usize; 5] = [2, 3, 1, 1, 16];
const TRA_CACHE_LEN: usize = 2 * 3 * 16;
const INTER_CACHE_SHAPE: [usize; 4] = [2, 1, 33, 16];
const INTER_CACHE_LEN: usize = 2 * 33 * 16;

const EXPECTED_INPUTS: [&str; 4] = ["mix", "conv_cache", "tra_cache", "inter_cache"];
const EXPECTED_OUTPUTS: [&str; 4] = ["enh", "conv_cache_out", "tra_cache_out", "inter_cache_out"];

/// Pure-Rust 512-point / 256-hop periodic sqrt-Hann STFT/ISTFT processor.
///
/// Exact Constant-Overlap-Add (COLA) invariant:
/// `w[n]^2 + w[n + 256]^2 == 1.0` for all `n in 0..256`.
///
/// Exact streaming group delay: `GTCRN_HOP = 256` samples (16 ms at 16 kHz),
/// meaning identity output sample `y[t]` equals input sample `x[t - 256]` for all `t >= 256`.
pub struct StftColaProcessor {
    fft_fwd: Arc<dyn Fft<f32>>,
    fft_inv: Arc<dyn Fft<f32>>,
    window: [f32; GTCRN_N_FFT],
    analysis_buf: [f32; GTCRN_N_FFT],
    overlap_tail: [f32; GTCRN_HOP],
    fft_buf: Vec<Complex<f32>>,
    fwd_scratch: Vec<Complex<f32>>,
    inv_scratch: Vec<Complex<f32>>,
}

impl StftColaProcessor {
    pub fn new() -> Self {
        let mut planner = FftPlanner::<f32>::new();
        let fft_fwd = planner.plan_fft_forward(GTCRN_N_FFT);
        let fft_inv = planner.plan_fft_inverse(GTCRN_N_FFT);
        let fwd_scratch = vec![Complex::new(0.0, 0.0); fft_fwd.get_inplace_scratch_len()];
        let inv_scratch = vec![Complex::new(0.0, 0.0); fft_inv.get_inplace_scratch_len()];

        let mut window = [0.0f32; GTCRN_N_FFT];
        for (n, slot) in window.iter_mut().enumerate() {
            let hann = 0.5 * (1.0 - (2.0 * PI * n as f32 / GTCRN_N_FFT as f32).cos());
            *slot = hann.max(0.0).sqrt();
        }

        Self {
            fft_fwd,
            fft_inv,
            window,
            analysis_buf: [0.0f32; GTCRN_N_FFT],
            overlap_tail: [0.0f32; GTCRN_HOP],
            fft_buf: vec![Complex::new(0.0, 0.0); GTCRN_N_FFT],
            fwd_scratch,
            inv_scratch,
        }
    }

    pub fn reset(&mut self) {
        self.analysis_buf.fill(0.0);
        self.overlap_tail.fill(0.0);
        self.fft_buf.fill(Complex::new(0.0, 0.0));
    }

    /// Shifts the 512-sample analysis window by 256 samples, applies periodic sqrt-Hann,
    /// runs a forward 512-pt FFT, and packs bins `0..257` as interleaved `[re, im]`.
    pub fn analysis_hop(&mut self, in_256: &[f32; GTCRN_HOP]) -> [f32; GTCRN_N_BINS * 2] {
        self.analysis_buf.copy_within(GTCRN_HOP..GTCRN_N_FFT, 0);
        self.analysis_buf[GTCRN_HOP..GTCRN_N_FFT].copy_from_slice(in_256);

        for ((dst, &x), &w) in self
            .fft_buf
            .iter_mut()
            .zip(self.analysis_buf.iter())
            .zip(self.window.iter())
        {
            *dst = Complex::new(x * w, 0.0);
        }

        self.fft_fwd
            .process_with_scratch(&mut self.fft_buf, &mut self.fwd_scratch);

        let mut spec = [0.0f32; GTCRN_N_BINS * 2];
        for k in 0..GTCRN_N_BINS {
            spec[2 * k] = self.fft_buf[k].re;
            spec[2 * k + 1] = self.fft_buf[k].im;
        }
        spec
    }

    /// Reconstructs Hermitian-symmetric 512-bin spectrum (forcing DC and Nyquist imaginary parts
    /// to zero), runs inverse 512-pt FFT scaled by `1 / 512`, applies periodic sqrt-Hann, and
    /// performs 50% overlap-add emitting 256 samples.
    pub fn synthesis_hop(&mut self, spec_257: &[f32; GTCRN_N_BINS * 2]) -> [f32; GTCRN_HOP] {
        self.fft_buf[0] = Complex::new(spec_257[0], 0.0);
        for k in 1..GTCRN_HOP {
            let re = spec_257[2 * k];
            let im = spec_257[2 * k + 1];
            self.fft_buf[k] = Complex::new(re, im);
            self.fft_buf[GTCRN_N_FFT - k] = Complex::new(re, -im);
        }
        self.fft_buf[GTCRN_HOP] = Complex::new(spec_257[2 * GTCRN_HOP], 0.0);

        self.fft_inv
            .process_with_scratch(&mut self.fft_buf, &mut self.inv_scratch);

        let inv_scale = 1.0 / GTCRN_N_FFT as f32;
        let mut out = [0.0f32; GTCRN_HOP];
        for (i, slot) in out.iter_mut().enumerate() {
            let synth_lo = self.fft_buf[i].re * inv_scale * self.window[i];
            *slot = self.overlap_tail[i] + synth_lo;
            self.overlap_tail[i] =
                self.fft_buf[i + GTCRN_HOP].re * inv_scale * self.window[i + GTCRN_HOP];
        }
        out
    }
}

impl Default for StftColaProcessor {
    fn default() -> Self {
        Self::new()
    }
}

/// Stateful streaming GTCRN (`gtcrn_simple.onnx`) 16 kHz speech denoiser.
///
/// Processes 256-sample (16 ms) hops with an exact `GTCRN_HOP` (256-sample) STFT/ISTFT delay.
pub struct GtcrnDenoiser {
    session: Session,
    stft: StftColaProcessor,
    conv_cache: Vec<f32>,
    tra_cache: Vec<f32>,
    inter_cache: Vec<f32>,
}

impl GtcrnDenoiser {
    pub fn load(model_path: &Path) -> Result<Self> {
        let session = load_session(model_path, 1)?;
        validate_gtcrn_io(&session, model_path)?;
        Ok(Self {
            session,
            stft: StftColaProcessor::new(),
            conv_cache: vec![0.0f32; CONV_CACHE_LEN],
            tra_cache: vec![0.0f32; TRA_CACHE_LEN],
            inter_cache: vec![0.0f32; INTER_CACHE_LEN],
        })
    }

    pub fn reset(&mut self) {
        self.stft.reset();
        self.conv_cache.fill(0.0);
        self.tra_cache.fill(0.0);
        self.inter_cache.fill(0.0);
    }

    pub fn process_hop_256(&mut self, in_256: &[f32; GTCRN_HOP]) -> Result<[f32; GTCRN_HOP]> {
        let spec_in = self.stft.analysis_hop(in_256);

        let mix_tensor =
            Tensor::<f32>::from_array(([1usize, GTCRN_N_BINS, 1, 2], spec_in.to_vec()))?;
        let conv_tensor = Tensor::<f32>::from_array((CONV_CACHE_SHAPE, self.conv_cache.clone()))?;
        let tra_tensor = Tensor::<f32>::from_array((TRA_CACHE_SHAPE, self.tra_cache.clone()))?;
        let inter_tensor =
            Tensor::<f32>::from_array((INTER_CACHE_SHAPE, self.inter_cache.clone()))?;

        let outputs = self.session.run(ort::inputs![
            "mix" => mix_tensor,
            "conv_cache" => conv_tensor,
            "tra_cache" => tra_tensor,
            "inter_cache" => inter_tensor,
        ])?;

        let (_, enh_slice) = outputs["enh"]
            .try_extract_tensor::<f32>()
            .context("Failed to extract GTCRN 'enh' output")?;
        if enh_slice.len() != GTCRN_N_BINS * 2 {
            bail!(
                "Unexpected GTCRN 'enh' length: expected {}, got {}",
                GTCRN_N_BINS * 2,
                enh_slice.len()
            );
        }

        let (_, conv_out) = outputs["conv_cache_out"]
            .try_extract_tensor::<f32>()
            .context("Failed to extract GTCRN 'conv_cache_out'")?;
        if conv_out.len() != self.conv_cache.len() {
            bail!(
                "Unexpected GTCRN 'conv_cache_out' length: expected {}, got {}",
                self.conv_cache.len(),
                conv_out.len()
            );
        }

        let (_, tra_out) = outputs["tra_cache_out"]
            .try_extract_tensor::<f32>()
            .context("Failed to extract GTCRN 'tra_cache_out'")?;
        if tra_out.len() != self.tra_cache.len() {
            bail!(
                "Unexpected GTCRN 'tra_cache_out' length: expected {}, got {}",
                self.tra_cache.len(),
                tra_out.len()
            );
        }

        let (_, inter_out) = outputs["inter_cache_out"]
            .try_extract_tensor::<f32>()
            .context("Failed to extract GTCRN 'inter_cache_out'")?;
        if inter_out.len() != self.inter_cache.len() {
            bail!(
                "Unexpected GTCRN 'inter_cache_out' length: expected {}, got {}",
                self.inter_cache.len(),
                inter_out.len()
            );
        }

        let mut spec_out = [0.0f32; GTCRN_N_BINS * 2];
        copy_sanitized_f32(&mut spec_out, enh_slice);
        copy_sanitized_f32(&mut self.conv_cache, conv_out);
        copy_sanitized_f32(&mut self.tra_cache, tra_out);
        copy_sanitized_f32(&mut self.inter_cache, inter_out);

        let mut out = self.stft.synthesis_hop(&spec_out);
        for s in &mut out {
            *s = if s.is_finite() {
                s.clamp(-1.0, 1.0)
            } else {
                0.0
            };
        }
        Ok(out)
    }
}

fn copy_sanitized_f32(dst: &mut [f32], src: &[f32]) {
    debug_assert_eq!(dst.len(), src.len());
    for (d, &s) in dst.iter_mut().zip(src.iter()) {
        *d = if s.is_finite() { s } else { 0.0 };
    }
}

fn validate_gtcrn_io(session: &Session, model_path: &Path) -> Result<()> {
    let input_names: Vec<&str> = session.inputs().iter().map(|i| i.name()).collect();
    for expected in EXPECTED_INPUTS {
        if !input_names.contains(&expected) {
            return Err(anyhow!(
                "GTCRN model {} missing required input '{}' (found {:?})",
                model_path.display(),
                expected,
                input_names
            ));
        }
    }
    let output_names: Vec<&str> = session.outputs().iter().map(|o| o.name()).collect();
    for expected in EXPECTED_OUTPUTS {
        if !output_names.contains(&expected) {
            return Err(anyhow!(
                "GTCRN model {} missing required output '{}' (found {:?})",
                model_path.display(),
                expected,
                output_names
            ));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    #[test]
    fn copy_sanitized_f32_replaces_non_finite_values_with_zero() {
        let mut cache = [f32::NAN; 6];
        let src = [0.25, f32::NAN, -0.5, f32::INFINITY, f32::NEG_INFINITY, 1.0];
        copy_sanitized_f32(&mut cache, &src);
        assert_eq!(cache, [0.25, 0.0, -0.5, 0.0, 0.0, 1.0]);
        assert!(cache.iter().all(|v| v.is_finite()));
    }

    #[test]
    fn stft_cola_identity_roundtrip_and_exact_delay() {
        let mut stft = StftColaProcessor::new();

        // 1. Multi-tone continuous signal roundtrip across 12 hops (3072 samples).
        let total = GTCRN_HOP * 12;
        let input: Vec<f32> = (0..total)
            .map(|n| {
                let t = n as f32 / GTCRN_SAMPLE_RATE as f32;
                0.4 * (2.0 * PI * 240.0 * t).sin()
                    + 0.3 * (2.0 * PI * 910.0 * t).cos()
                    + 0.15 * (2.0 * PI * 2750.0 * t).sin()
            })
            .collect();

        let mut output = Vec::with_capacity(total);
        for chunk in input.chunks_exact(GTCRN_HOP) {
            let hop_in: [f32; GTCRN_HOP] = chunk.try_into().unwrap();
            let spec = stft.analysis_hop(&hop_in);
            let hop_out = stft.synthesis_hop(&spec);
            output.extend_from_slice(&hop_out);
        }

        // First 256 samples are exact pre-roll zeros; from t = 256 onward, y[t] == x[t - 256].
        let mut max_preroll = 0.0f32;
        for &y in &output[..GTCRN_HOP] {
            max_preroll = max_preroll.max(y.abs());
        }
        assert!(
            max_preroll < 1e-6,
            "expected zero pre-roll on first hop, got max {max_preroll}"
        );

        let mut max_abs_err = 0.0f32;
        for t in GTCRN_HOP..total {
            let err = (output[t] - input[t - GTCRN_HOP]).abs();
            max_abs_err = max_abs_err.max(err);
        }
        assert!(
            max_abs_err < 1e-4,
            "STFT COLA identity roundtrip max_abs_err={max_abs_err} exceeded 1e-4"
        );

        // 2. Kronecker impulse delay verification after reset().
        stft.reset();
        let impulse_idx = 73usize;
        let mut impulse_in = vec![0.0f32; GTCRN_HOP * 4];
        impulse_in[impulse_idx] = 1.0;

        let mut impulse_out = Vec::with_capacity(impulse_in.len());
        for chunk in impulse_in.chunks_exact(GTCRN_HOP) {
            let hop_in: [f32; GTCRN_HOP] = chunk.try_into().unwrap();
            let spec = stft.analysis_hop(&hop_in);
            let hop_out = stft.synthesis_hop(&spec);
            impulse_out.extend_from_slice(&hop_out);
        }

        let (peak_idx, peak_val) = impulse_out
            .iter()
            .enumerate()
            .max_by(|(_, a), (_, b)| a.abs().total_cmp(&b.abs()))
            .unwrap();
        assert_eq!(
            peak_idx,
            impulse_idx + GTCRN_HOP,
            "expected exact 256-sample impulse delay"
        );
        assert!(
            (peak_val - 1.0).abs() < 1e-5,
            "expected unit impulse gain, got {peak_val}"
        );
        for (i, &v) in impulse_out.iter().enumerate() {
            if i != peak_idx {
                assert!(
                    v.abs() < 1e-5,
                    "unexpected off-impulse leakage at index {i}: {v}"
                );
            }
        }
    }

    fn find_gtcrn_and_ort() -> Option<(PathBuf, PathBuf)> {
        let mut candidates = Vec::new();
        if let Ok(dir) = std::env::var("PACE_MODELS_DIR") {
            candidates.push(PathBuf::from(dir));
        }
        if let Ok(dir) = std::env::var("PACE_REAL_MODELS_DIR") {
            candidates.push(PathBuf::from(dir));
        }
        candidates.push(crate::assets::default_data_dir().join("models"));

        for models_dir in candidates {
            let model_path = models_dir.join("gtcrn_simple.onnx");
            let ort_dylib = models_dir
                .parent()
                .unwrap_or(&models_dir)
                .join("lib")
                .join(crate::speech::ort_dylib_filename());
            if model_path.is_file() && ort_dylib.is_file() {
                return Some((model_path, ort_dylib));
            }
        }
        None
    }

    #[test]
    fn real_gtcrn_denoiser_runs_on_model_when_present() {
        let Some((model_path, ort_dylib)) = find_gtcrn_and_ort() else {
            return;
        };

        crate::speech::init_ort(&ort_dylib, "cpu").unwrap();
        let mut denoiser = GtcrnDenoiser::load(&model_path).unwrap();

        // Deterministic broadband white noise (xorshift32).
        let mut rng: u32 = 0x1234_5678;
        let mut next_noise = || -> f32 {
            rng ^= rng << 13;
            rng ^= rng >> 17;
            rng ^= rng << 5;
            let u = (rng as f32) / (u32::MAX as f32);
            (u * 2.0 - 1.0) * 0.12
        };

        let mut in_sq = 0.0f64;
        let mut out_sq = 0.0f64;
        let mut steady_count = 0usize;

        for hop_idx in 0..48 {
            let mut hop_in = [0.0f32; GTCRN_HOP];
            for s in &mut hop_in {
                *s = next_noise();
            }
            let hop_out = denoiser.process_hop_256(&hop_in).unwrap();
            for &y in &hop_out {
                assert!(y.is_finite(), "GTCRN emitted non-finite sample: {y}");
                assert!(
                    (-1.0..=1.0).contains(&y),
                    "GTCRN output out of [-1, 1]: {y}"
                );
            }
            // Measure steady-state attenuation after cache warmup (hops 16..48).
            if hop_idx >= 16 {
                in_sq += hop_in.iter().map(|&x| (x as f64) * (x as f64)).sum::<f64>();
                out_sq += hop_out
                    .iter()
                    .map(|&y| (y as f64) * (y as f64))
                    .sum::<f64>();
                steady_count += GTCRN_HOP;
            }
        }

        let in_rms = (in_sq / steady_count as f64).sqrt();
        let out_rms = (out_sq / steady_count as f64).sqrt();
        assert!(
            out_rms < in_rms * 0.65,
            "expected GTCRN to attenuate stationary noise: in_rms={in_rms:.5}, out_rms={out_rms:.5}"
        );

        // Reset and run a noisy harmonic signal -> verify finite output.
        denoiser.reset();
        for hop_idx in 0..16 {
            let mut hop_in = [0.0f32; GTCRN_HOP];
            for (i, s) in hop_in.iter_mut().enumerate() {
                let n = hop_idx * GTCRN_HOP + i;
                let t = n as f32 / GTCRN_SAMPLE_RATE as f32;
                let speech_like = 0.20 * (2.0 * PI * 180.0 * t).sin()
                    + 0.15 * (2.0 * PI * 360.0 * t).sin()
                    + 0.10 * (2.0 * PI * 540.0 * t).sin();
                *s = (speech_like + next_noise() * 0.25).clamp(-1.0, 1.0);
            }
            let hop_out = denoiser.process_hop_256(&hop_in).unwrap();
            assert!(hop_out.iter().all(|y| y.is_finite()));
        }
    }
}
