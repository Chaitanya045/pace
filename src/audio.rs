use anyhow::{Context, Result, bail};
use rustfft::{FftPlanner, num_complex::Complex};
use std::f32::consts::PI;
use std::path::Path;

pub const SAMPLE_RATE: u32 = 16_000;
pub const FRAME_MS: usize = 30;
pub const FRAME_SAMPLES: usize = 480;

pub struct WavAudio {
    pub samples_i16: Vec<i16>,
    pub sample_rate: u32,
}

impl WavAudio {
    pub fn load_pcm16(path: &Path) -> Result<Self> {
        let data = std::fs::read(path)
            .with_context(|| format!("Failed to read WAV file {}", path.display()))?;
        Self::from_wav_bytes(&data)
    }

    pub fn from_wav_bytes(data: &[u8]) -> Result<Self> {
        if data.len() < 44 || &data[0..4] != b"RIFF" || &data[8..12] != b"WAVE" {
            bail!("Invalid WAV header");
        }
        let mut pos = 12usize;
        let mut sample_rate = 16_000u32;
        let mut channels = 1u16;
        let mut bits_per_sample = 16u16;
        let mut pcm_bytes: Option<&[u8]> = None;

        while pos + 8 <= data.len() {
            let chunk_id = &data[pos..pos + 4];
            let chunk_size =
                u32::from_le_bytes([data[pos + 4], data[pos + 5], data[pos + 6], data[pos + 7]])
                    as usize;
            let body_start = pos + 8;
            let is_streaming_len = chunk_size == 0 || chunk_size == u32::MAX as usize;
            let body_end = if chunk_id == b"data" && is_streaming_len {
                data.len()
            } else {
                (body_start + chunk_size).min(data.len())
            };
            if chunk_id == b"fmt " && body_end - body_start >= 16 {
                channels = u16::from_le_bytes([data[body_start + 2], data[body_start + 3]]);
                sample_rate = u32::from_le_bytes([
                    data[body_start + 4],
                    data[body_start + 5],
                    data[body_start + 6],
                    data[body_start + 7],
                ]);
                bits_per_sample =
                    u16::from_le_bytes([data[body_start + 14], data[body_start + 15]]);
            } else if chunk_id == b"data" {
                pcm_bytes = Some(&data[body_start..body_end]);
                break;
            }
            if is_streaming_len {
                break;
            }
            pos = body_start + chunk_size + (chunk_size % 2);
        }

        let raw = pcm_bytes.context("No data chunk in WAV")?;
        if bits_per_sample != 16 {
            bail!("Expected 16-bit PCM WAV, got {} bits", bits_per_sample);
        }
        let ch_count = (channels as usize).max(1);
        let mut samples = Vec::with_capacity(raw.len() / 2 / ch_count);
        if channels <= 1 {
            for ch in raw.as_chunks::<2>().0 {
                samples.push(i16::from_le_bytes(*ch));
            }
        } else {
            let step = ch_count * 2;
            for frame in raw.chunks_exact(step) {
                let mut sum: i32 = 0;
                for c in 0..ch_count {
                    sum += i16::from_le_bytes([frame[c * 2], frame[c * 2 + 1]]) as i32;
                }
                samples.push((sum / ch_count as i32) as i16);
            }
        }

        Ok(Self {
            sample_rate,
            samples_i16: samples,
        })
    }

    pub fn frames_30ms(&self) -> Vec<Vec<i16>> {
        let mut out = Vec::new();
        for chunk in self.samples_i16.chunks(FRAME_SAMPLES) {
            if chunk.len() == FRAME_SAMPLES {
                out.push(chunk.to_vec());
            } else if !chunk.is_empty() {
                let mut padded = vec![0i16; FRAME_SAMPLES];
                padded[..chunk.len()].copy_from_slice(chunk);
                out.push(padded);
            }
        }
        out
    }
}

pub fn pcm16_to_f32(samples: &[i16]) -> Vec<f32> {
    samples.iter().map(|&s| s as f32 / 32768.0).collect()
}

pub fn pcm16_rms(samples: &[i16]) -> f32 {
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

pub fn pcm16_to_le_bytes(samples: &[i16]) -> Vec<u8> {
    let mut out = Vec::with_capacity(samples.len() * 2);
    for &s in samples {
        out.extend_from_slice(&s.to_le_bytes());
    }
    out
}

pub fn encode_wav_pcm16(samples: &[i16], sample_rate: u32) -> Vec<u8> {
    let data_bytes = (samples.len() * 2) as u32;
    let mut out = Vec::with_capacity(44 + data_bytes as usize);
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&(36 + data_bytes).to_le_bytes());
    out.extend_from_slice(b"WAVE");
    out.extend_from_slice(b"fmt ");
    out.extend_from_slice(&16u32.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&sample_rate.to_le_bytes());
    out.extend_from_slice(&(sample_rate * 2).to_le_bytes());
    out.extend_from_slice(&2u16.to_le_bytes());
    out.extend_from_slice(&16u16.to_le_bytes());
    out.extend_from_slice(b"data");
    out.extend_from_slice(&data_bytes.to_le_bytes());
    for &s in samples {
        out.extend_from_slice(&s.to_le_bytes());
    }
    out
}

#[cfg(test)]
pub fn resample_8k_to_16k(samples: &[i16]) -> Vec<i16> {
    if samples.is_empty() {
        return Vec::new();
    }
    let mut out = Vec::with_capacity(samples.len() * 2);
    for w in samples.windows(2) {
        out.push(w[0]);
        out.push(((w[0] as i32 + w[1] as i32) / 2) as i16);
    }
    let last = *samples.last().unwrap_or(&0);
    out.push(last);
    out.push(last);
    out
}

/// Stateful 8 kHz -> 16 kHz linear upsampler across consecutive 20 ms RTP packets
/// so packet boundaries never introduce 50 Hz discontinuities.
pub fn resample_8k_to_16k_streaming(samples: &[i16], prev_sample: &mut Option<i16>) -> Vec<i16> {
    if samples.is_empty() {
        return Vec::new();
    }
    let mut out = Vec::with_capacity(samples.len() * 2);
    for &s in samples {
        let prev = prev_sample.unwrap_or(s);
        let mid = ((prev as i32 + s as i32) / 2) as i16;
        out.push(mid);
        out.push(s);
        *prev_sample = Some(s);
    }
    out
}

/// 2nd-order `f64` Direct Form II transposed Butterworth high-pass filter at 80 Hz (16 kHz).
#[allow(dead_code)] // Consumed in Wave 2/3 Stage-1 acoustic front-end
#[derive(Debug, Clone)]
pub struct ButterworthHpf80 {
    b0: f64,
    b1: f64,
    b2: f64,
    a1: f64,
    a2: f64,
    z1: f64,
    z2: f64,
}

#[allow(dead_code)] // Consumed in Wave 2/3 Stage-1 acoustic front-end
impl ButterworthHpf80 {
    pub fn new() -> Self {
        let w0 = 2.0 * std::f64::consts::PI * 80.0 / 16_000.0;
        let cos_w0 = w0.cos();
        let sin_w0 = w0.sin();
        let q = std::f64::consts::FRAC_1_SQRT_2;
        let alpha = sin_w0 / (2.0 * q);
        let a0 = 1.0 + alpha;
        Self {
            b0: ((1.0 + cos_w0) * 0.5) / a0,
            b1: -(1.0 + cos_w0) / a0,
            b2: ((1.0 + cos_w0) * 0.5) / a0,
            a1: (-2.0 * cos_w0) / a0,
            a2: (1.0 - alpha) / a0,
            z1: 0.0,
            z2: 0.0,
        }
    }

    pub fn reset(&mut self) {
        self.z1 = 0.0;
        self.z2 = 0.0;
    }

    #[inline]
    pub fn process_sample(&mut self, x: f32) -> f32 {
        let x64 = x as f64;
        let y = self.b0 * x64 + self.z1;
        self.z1 = self.b1 * x64 - self.a1 * y + self.z2;
        self.z2 = self.b2 * x64 - self.a2 * y;
        y as f32
    }

    #[inline]
    pub fn process_i16(&mut self, sample: i16) -> f32 {
        self.process_sample(sample as f32 / 32_768.0)
    }
}

impl Default for ButterworthHpf80 {
    fn default() -> Self {
        Self::new()
    }
}

/// 2nd-order `f64` Direct Form II transposed Butterworth low-pass filter at 3400 Hz (16 kHz).
#[allow(dead_code)] // Consumed in Wave 2/3 Stage-1 spectral/pitch analysis
#[derive(Debug, Clone)]
pub struct ButterworthLpf3400 {
    b0: f64,
    b1: f64,
    b2: f64,
    a1: f64,
    a2: f64,
    z1: f64,
    z2: f64,
}

#[allow(dead_code)] // Consumed in Wave 2/3 Stage-1 spectral/pitch analysis
impl ButterworthLpf3400 {
    pub fn new() -> Self {
        let w0 = 2.0 * std::f64::consts::PI * 3_400.0 / 16_000.0;
        let cos_w0 = w0.cos();
        let sin_w0 = w0.sin();
        let q = std::f64::consts::FRAC_1_SQRT_2;
        let alpha = sin_w0 / (2.0 * q);
        let a0 = 1.0 + alpha;
        Self {
            b0: ((1.0 - cos_w0) * 0.5) / a0,
            b1: (1.0 - cos_w0) / a0,
            b2: ((1.0 - cos_w0) * 0.5) / a0,
            a1: (-2.0 * cos_w0) / a0,
            a2: (1.0 - alpha) / a0,
            z1: 0.0,
            z2: 0.0,
        }
    }

    pub fn reset(&mut self) {
        self.z1 = 0.0;
        self.z2 = 0.0;
    }

    #[inline]
    pub fn process_sample(&mut self, x: f32) -> f32 {
        let x64 = x as f64;
        let y = self.b0 * x64 + self.z1;
        self.z1 = self.b1 * x64 - self.a1 * y + self.z2;
        self.z2 = self.b2 * x64 - self.a2 * y;
        y as f32
    }

    #[inline]
    pub fn process_i16(&mut self, sample: i16) -> f32 {
        self.process_sample(sample as f32 / 32_768.0)
    }
}

impl Default for ButterworthLpf3400 {
    fn default() -> Self {
        Self::new()
    }
}

/// Removes DC offset and applies gentle peak gain (target 22_000, max 4.0x / +12 dB when peak >= 120
/// and `voiced_snr_db >= 8.0`). Forces unity gain (`1.0`) for low-SNR clips so distant noise is not boosted.
/// Returns `(normalized_samples, rms_norm_0_to_1, raw_peak)`.
pub fn normalize_pcm16_for_stt_capped(samples: &[i16], voiced_snr_db: f32) -> (Vec<i16>, f32, i16) {
    if samples.is_empty() {
        return (Vec::new(), 0.0, 0);
    }
    let mean = samples.iter().map(|&s| s as f64).sum::<f64>() / samples.len() as f64;
    let mut peak = 0i32;
    let mut sum_sq = 0.0f64;
    let mut centered = Vec::with_capacity(samples.len());
    for &s in samples {
        let c = (s as f64 - mean).clamp(-32767.0, 32767.0);
        let ai = c.abs() as i32;
        if ai > peak {
            peak = ai;
        }
        sum_sq += c * c;
        centered.push(c);
    }
    let rms_norm = ((sum_sq / samples.len() as f64).sqrt() / 32768.0) as f32;
    let gain = if peak >= 120 && voiced_snr_db >= 8.0 {
        (22_000.0 / peak as f64).clamp(1.0, 4.0)
    } else {
        1.0
    };
    let out = centered
        .into_iter()
        .map(|c| (c * gain).round().clamp(-32767.0, 32767.0) as i16)
        .collect();
    (out, rms_norm, peak.min(32767) as i16)
}

/// Removes DC offset and applies gentle peak gain (target 22_000, max 4.0x / +12 dB when peak >= 120).
/// Returns `(normalized_samples, rms_norm_0_to_1, raw_peak)`.
pub fn normalize_pcm16_for_stt(samples: &[i16]) -> (Vec<i16>, f32, i16) {
    normalize_pcm16_for_stt_capped(samples, f32::INFINITY)
}

pub fn resample_24k_to_8k(samples: &[i16]) -> Vec<i16> {
    let mut out = Vec::with_capacity(samples.len() / 3);
    for chunk in samples.as_chunks::<3>().0 {
        let sum = chunk[0] as i32 + chunk[1] as i32 + chunk[2] as i32;
        out.push((sum / 3) as i16);
    }
    out
}

pub fn resample_16k_to_8k(samples: &[i16]) -> Vec<i16> {
    let mut out = Vec::with_capacity(samples.len() / 2);
    for chunk in samples.as_chunks::<2>().0 {
        out.push(((chunk[0] as i32 + chunk[1] as i32) / 2) as i16);
    }
    out
}

/// Whisper-compatible 80-mel Slaney log-spectrogram extractor for Smart Turn v3.2 (`[1, 80, 800]`).
pub struct WhisperMelExtractor {
    mel_filters: Vec<Vec<f32>>,
    hann: Vec<f32>,
    fft: std::sync::Arc<dyn rustfft::Fft<f32>>,
}

impl WhisperMelExtractor {
    pub fn new() -> Self {
        const N_FFT: usize = 400;
        const N_MELS: usize = 80;
        const N_FREQS: usize = N_FFT / 2 + 1;
        const SR: f64 = 16_000.0;

        let hz_to_mel = |freq: f64| -> f64 {
            let min_log_hz = 1000.0;
            let min_log_mel = 15.0;
            let logstep = 27.0 / (6.4_f64).ln();
            if freq >= min_log_hz {
                min_log_mel + (freq / min_log_hz).ln() * logstep
            } else {
                3.0 * freq / 200.0
            }
        };
        let mel_to_hz = |mel: f64| -> f64 {
            let min_log_hz = 1000.0;
            let min_log_mel = 15.0;
            let logstep = (6.4_f64).ln() / 27.0;
            if mel >= min_log_mel {
                min_log_hz * (logstep * (mel - min_log_mel)).exp()
            } else {
                200.0 * mel / 3.0
            }
        };

        let mel_min = hz_to_mel(0.0);
        let mel_max = hz_to_mel(SR / 2.0);
        let f_pts: Vec<f64> = (0..=N_MELS + 1)
            .map(|i| {
                let m = mel_min + (mel_max - mel_min) * (i as f64) / ((N_MELS + 1) as f64);
                mel_to_hz(m)
            })
            .collect();

        let fft_freqs: Vec<f64> = (0..N_FREQS)
            .map(|k| (SR / 2.0) * (k as f64) / ((N_FREQS - 1) as f64))
            .collect();

        let mut mel_filters = vec![vec![0.0f32; N_FREQS]; N_MELS];
        for m in 0..N_MELS {
            let (left, center, right) = (f_pts[m], f_pts[m + 1], f_pts[m + 2]);
            let enorm = 2.0 / (right - left);
            for (k, &f) in fft_freqs.iter().enumerate() {
                if f > left && f < center {
                    mel_filters[m][k] = (((f - left) / (center - left)) * enorm) as f32;
                } else if f >= center && f < right {
                    mel_filters[m][k] = (((right - f) / (right - center)) * enorm) as f32;
                }
            }
        }

        let hann: Vec<f32> = (0..N_FFT)
            .map(|i| 0.5 * (1.0 - (2.0 * PI * (i as f32) / (N_FFT as f32)).cos()))
            .collect();

        let mut planner = FftPlanner::<f32>::new();
        let fft = planner.plan_fft_forward(N_FFT);

        Self {
            mel_filters,
            hann,
            fft,
        }
    }

    pub fn extract_8s(&self, audio: &[f32]) -> Vec<f32> {
        const TARGET_LEN: usize = 8 * 16_000;
        const N_FFT: usize = 400;
        const HOP: usize = 160;
        const N_FRAMES: usize = 800;
        const N_MELS: usize = 80;
        const N_FREQS: usize = N_FFT / 2 + 1;

        let mut buf = vec![0.0f32; TARGET_LEN];
        if audio.len() >= TARGET_LEN {
            buf.copy_from_slice(&audio[audio.len() - TARGET_LEN..]);
        } else {
            let offset = TARGET_LEN - audio.len();
            buf[offset..].copy_from_slice(audio);
        }

        let pad = N_FFT / 2;
        let mut padded = vec![0.0f32; TARGET_LEN + 2 * pad];
        for i in 0..pad {
            padded[pad - 1 - i] = buf[i + 1];
            padded[pad + TARGET_LEN + i] = buf[TARGET_LEN - 2 - i];
        }
        padded[pad..pad + TARGET_LEN].copy_from_slice(&buf);

        let mut mel_out = vec![0.0f32; N_MELS * N_FRAMES];
        let mut fft_buf = vec![Complex::new(0.0f32, 0.0f32); N_FFT];
        let mut mag = vec![0.0f32; N_FREQS];
        let mut max_log = f32::NEG_INFINITY;

        for t in 0..N_FRAMES {
            let start = t * HOP;
            for i in 0..N_FFT {
                fft_buf[i] = Complex::new(padded[start + i] * self.hann[i], 0.0);
            }
            self.fft.process(&mut fft_buf);
            for k in 0..N_FREQS {
                mag[k] = fft_buf[k].norm_sqr();
            }
            for m in 0..N_MELS {
                let mut sum = 0.0f32;
                let filt = &self.mel_filters[m];
                for k in 0..N_FREQS {
                    sum += filt[k] * mag[k];
                }
                let lv = sum.max(1e-10).log10();
                if lv > max_log {
                    max_log = lv;
                }
                mel_out[m * N_FRAMES + t] = lv;
            }
        }

        let floor = max_log - 8.0;
        for v in &mut mel_out {
            *v = (v.max(floor) + 4.0) / 4.0;
        }
        mel_out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resamplers_preserve_expected_lengths() {
        let s8 = vec![100i16, 200, 300, 400];
        let s16 = resample_8k_to_16k(&s8);
        assert_eq!(s16.len(), 8);
        assert_eq!(s16[0], 100);
        assert_eq!(s16[1], 150);

        let s24 = vec![300i16; 9];
        assert_eq!(resample_24k_to_8k(&s24), vec![300i16; 3]);
        assert_eq!(resample_16k_to_8k(&[100, 200, 300, 400]), vec![150, 350]);

        let mut prev = None;
        let a = resample_8k_to_16k_streaming(&[0, 100], &mut prev);
        let b = resample_8k_to_16k_streaming(&[200, 300], &mut prev);
        assert_eq!(a, vec![0, 0, 50, 100]);
        assert_eq!(b, vec![150, 200, 250, 300]);

        let (norm, rms, peak) = normalize_pcm16_for_stt(&[1000, -1000, 1000, -1000]);
        assert_eq!(peak, 1000);
        assert!(rms > 0.02);
        assert_eq!(norm.iter().map(|s| s.abs()).max().unwrap_or(0), 4000);

        let (sil, _sil_rms, sil_peak) = normalize_pcm16_for_stt(&[20, -20, 20, -20]);
        assert_eq!(sil_peak, 20);
        assert_eq!(sil, vec![20, -20, 20, -20]);
    }

    #[test]
    fn butterworth_filters_attenuate_stopband_and_preserve_1khz() {
        let sine_rms = |freq_hz: f32, process: &mut dyn FnMut(f32) -> f32| -> f32 {
            let n = 4096usize;
            let skip = 1024usize;
            let mut sum_sq = 0.0f64;
            for i in 0..n {
                let x = (2.0 * PI * freq_hz * i as f32 / SAMPLE_RATE as f32).sin();
                let y = process(x);
                if i >= skip {
                    sum_sq += (y as f64) * (y as f64);
                }
            }
            (sum_sq / (n - skip) as f64).sqrt() as f32
        };

        let mut hpf = ButterworthHpf80::new();
        let rms_40 = sine_rms(40.0, &mut |x| hpf.process_sample(x));
        hpf.reset();
        let rms_1k = sine_rms(1000.0, &mut |x| hpf.process_sample(x));
        // Input sine RMS is ~0.7071; 40 Hz is 1 octave below 80 Hz -> ~-12 dB attenuation (<0.20 RMS),
        // while 1 kHz passes near unity (>0.68 RMS).
        assert!(rms_40 < 0.20, "expected 40 Hz attenuated, got {rms_40}");
        assert!(rms_1k > 0.68, "expected 1 kHz preserved, got {rms_1k}");
        assert!(hpf.process_i16(0).is_finite());

        let mut lpf = ButterworthLpf3400::new();
        let lpf_1k = sine_rms(1000.0, &mut |x| lpf.process_sample(x));
        lpf.reset();
        let lpf_6k = sine_rms(6000.0, &mut |x| lpf.process_sample(x));
        assert!(lpf_1k > 0.68, "expected 1 kHz preserved, got {lpf_1k}");
        assert!(lpf_6k < 0.20, "expected 6 kHz attenuated, got {lpf_6k}");
        assert!(lpf.process_i16(0).is_finite());
    }

    #[test]
    fn normalize_pcm16_capped_skips_boost_when_low_snr() {
        let input = [1000i16, -1000, 1000, -1000];
        let (low_snr, _, peak) = normalize_pcm16_for_stt_capped(&input, 6.5);
        assert_eq!(peak, 1000);
        assert_eq!(low_snr, vec![1000, -1000, 1000, -1000]);

        let (high_snr, _, _) = normalize_pcm16_for_stt_capped(&input, 10.0);
        assert_eq!(high_snr.iter().map(|s| s.abs()).max().unwrap_or(0), 4000);
    }

    #[test]
    fn streaming_wav_with_unknown_data_size_decodes_remaining_pcm() {
        let mut wav = encode_wav_pcm16(&[100, -200, 300, -400], 24_000);
        wav[4..8].copy_from_slice(&0xFFFF_FFFFu32.to_le_bytes());
        wav[40..44].copy_from_slice(&0xFFFF_FFFFu32.to_le_bytes());
        let parsed = WavAudio::from_wav_bytes(&wav).unwrap();
        assert_eq!(parsed.sample_rate, 24_000);
        assert_eq!(parsed.samples_i16, vec![100, -200, 300, -400]);
    }
}
