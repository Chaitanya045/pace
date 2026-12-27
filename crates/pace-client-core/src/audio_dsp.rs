//! Client-side audio DSP and Opus codec wrappers for Android (`pace-client-core`).
//!
//! Provides:
//! - [`AndroidAudioProcessor`]: WebRTC Audio Processing Module (`sonora`) with AEC3,
//!   high-pass filtering, adaptive digital AGC2, and runtime-toggleable high-level noise
//!   suppression (`client_ns_active`).
//! - [`ClientOpusUplink`]: VoIP mono 20 ms Opus encoder with VBR, in-band FEC, and
//!   transparent `32 kHz -> 48 kHz` resampling via `rubato`.
//! - [`ClientOpusDownlink`]: `24 kHz` mono Opus decoder with normal decode, in-band FEC,
//!   and packet loss concealment (PLC).

use std::fmt;

use anyhow::{Result, anyhow, bail};
use opus2::{Application, Bitrate, Channels, Decoder, Encoder};
use rubato::{FftFixedInOut, Resampler};
use sonora::config::{
    AdaptiveDigital, EchoCanceller, GainController2, HighPassFilter, MaxProcessingRate,
    NoiseSuppression, NoiseSuppressionLevel, Pipeline,
};
use sonora::{AudioProcessing, Config, StreamConfig};

const FRAME_MS_PER_SECOND: usize = 50; // 20 ms frames = sample_rate / 50
const SUBFRAMES_PER_20MS: usize = 2; // two 10 ms subframes per 20 ms frame
const MAX_STREAM_DELAY_MS: i32 = 500;

const UPLINK_OPUS_BITRATE_BPS: i32 = 28_000;
const UPLINK_OPUS_PACKET_LOSS_PERC: i32 = 10;
const MAX_OPUS_PACKET_BYTES: usize = 4_000;

const RESAMPLE_32K_IN_SAMPLES: usize = 640; // 20 ms @ 32 kHz
const RESAMPLE_48K_OUT_SAMPLES: usize = 960; // 20 ms @ 48 kHz
const MAX_DOWNLINK_DECODE_SAMPLES: usize =
    (ClientOpusDownlink::OUTPUT_SAMPLE_RATE_HZ as usize * 120) / 1_000;

/// Active Android platform hardware `AudioEffect` stages attached to the capture session.
///
/// Each enabled hardware stage disables the corresponding software `sonora` WebRTC APM submodule
/// so AEC, AGC, and NS never double-stack on the same capture stream.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct HardwareDspState {
    pub aec_active: bool,
    pub agc_active: bool,
    pub ns_active: bool,
}

/// Client-side WebRTC APM wrapper (`sonora`) for Android capture and far-end render reference.
///
/// Configured with full-band high-pass filter, plus non-overlapping software AEC3, adaptive
/// digital AGC2, and `NoiseSuppressionLevel::High` that automatically yield whenever the
/// corresponding Android hardware effect is active.
///
/// Supports capture sample rates `{16_000, 32_000, 48_000}` Hz mono and render reference
/// sample rates `{16_000, 24_000, 48_000}` Hz mono (`sonora` resamples `24 kHz` render frames
/// internally via its low-latency `PushSincResampler` to match the capture processing rate).
#[derive(Debug)]
pub struct AndroidAudioProcessor {
    apm: AudioProcessing,
    capture_sample_rate_hz: u32,
    render_sample_rate_hz: u32,
    client_ns_active: bool,
    hardware_dsp: HardwareDspState,
    render_scratch: Vec<i16>,
}

impl AndroidAudioProcessor {
    /// Creates a new processor for mono capture and mono render reference streams.
    pub fn new(
        capture_sample_rate_hz: u32,
        render_sample_rate_hz: u32,
        client_ns_active: bool,
    ) -> Result<Self> {
        Self::with_hardware_dsp(
            capture_sample_rate_hz,
            render_sample_rate_hz,
            client_ns_active,
            HardwareDspState::default(),
        )
    }

    /// Creates a new processor with explicit active Android hardware DSP stages.
    pub fn with_hardware_dsp(
        capture_sample_rate_hz: u32,
        render_sample_rate_hz: u32,
        client_ns_active: bool,
        hardware_dsp: HardwareDspState,
    ) -> Result<Self> {
        if !matches!(capture_sample_rate_hz, 16_000 | 32_000 | 48_000) {
            bail!(
                "Unsupported capture sample rate {capture_sample_rate_hz} Hz: expected 16000, 32000, or 48000"
            );
        }
        if !matches!(render_sample_rate_hz, 16_000 | 24_000 | 48_000) {
            bail!(
                "Unsupported render sample rate {render_sample_rate_hz} Hz: expected 16000, 24000, or 48000"
            );
        }

        let cfg = build_apm_config(capture_sample_rate_hz, client_ns_active, hardware_dsp);
        let apm = AudioProcessing::builder()
            .config(cfg)
            .capture_config(StreamConfig::new(capture_sample_rate_hz, 1))
            .render_config(StreamConfig::new(render_sample_rate_hz, 1))
            .build();

        let render_subframe_samples = (render_sample_rate_hz as usize) / 100;
        Ok(Self {
            apm,
            capture_sample_rate_hz,
            render_sample_rate_hz,
            client_ns_active,
            hardware_dsp,
            render_scratch: vec![0i16; render_subframe_samples],
        })
    }

    /// Returns the configured capture sample rate in Hz.
    pub fn capture_sample_rate_hz(&self) -> u32 {
        self.capture_sample_rate_hz
    }

    /// Returns the configured render reference sample rate in Hz.
    pub fn render_sample_rate_hz(&self) -> u32 {
        self.render_sample_rate_hz
    }

    /// Returns whether client-side noise suppression mode is requested.
    pub fn client_ns_active(&self) -> bool {
        self.client_ns_active
    }

    /// Returns the currently reported active Android hardware DSP stages.
    pub fn hardware_dsp(&self) -> HardwareDspState {
        self.hardware_dsp
    }

    /// Returns whether software `sonora` AEC3 is active (disabled when hardware AEC is active).
    pub fn software_aec_active(&self) -> bool {
        !self.hardware_dsp.aec_active
    }

    /// Returns whether software `sonora` AGC2 is active (disabled when hardware AGC is active).
    pub fn software_agc_active(&self) -> bool {
        !self.hardware_dsp.agc_active
    }

    /// Returns whether software `sonora` High NS is active (disabled when hardware NS is active).
    pub fn software_ns_active(&self) -> bool {
        self.client_ns_active && !self.hardware_dsp.ns_active
    }

    /// Returns whether any client-side noise suppression (software or hardware) is active,
    /// used to set `AUDIO_FLAG_CLIENT_NS_ACTIVE` so the host never double-denoises with GTCRN.
    pub fn effective_client_ns_active(&self) -> bool {
        self.client_ns_active || self.hardware_dsp.ns_active
    }

    /// Returns the last stream delay applied to `sonora`, in milliseconds (`0..=500`).
    pub fn stream_delay_ms(&self) -> i32 {
        self.apm.stream_delay_ms()
    }

    /// Enables or disables client-side high noise suppression.
    ///
    /// This is a no-op when `active` matches the current state so `sonora` submodules are
    /// never unnecessarily reinitialized.
    pub fn set_client_ns_active(&mut self, active: bool) {
        if self.client_ns_active == active {
            return;
        }
        self.client_ns_active = active;
        let cfg = build_apm_config(self.capture_sample_rate_hz, active, self.hardware_dsp);
        self.apm.apply_config(cfg);
    }

    /// Updates which Android hardware `AudioEffect` stages are active and atomically
    /// reconfigures `sonora` so no stage double-stacks.
    pub fn set_hardware_dsp_active(&mut self, hardware_dsp: HardwareDspState) {
        if self.hardware_dsp == hardware_dsp {
            return;
        }
        self.hardware_dsp = hardware_dsp;
        let cfg = build_apm_config(
            self.capture_sample_rate_hz,
            self.client_ns_active,
            hardware_dsp,
        );
        self.apm.apply_config(cfg);
    }

    /// Updates the AEC3 render-to-capture stream delay estimate in milliseconds.
    ///
    /// Values outside `sonora`'s supported `[0, 500]` ms range are clamped before forwarding.
    pub fn set_stream_delay_ms(&mut self, delay_ms: i32) -> Result<()> {
        let clamped = delay_ms.clamp(0, MAX_STREAM_DELAY_MS);
        self.apm
            .set_stream_delay_ms(clamped)
            .map_err(|e| anyhow!("Failed to set sonora stream delay ({clamped} ms): {e}"))
    }

    /// Feeds one 20 ms mono far-end playback reference frame (two 10 ms subframes) into AEC3.
    /// No-ops after frame validation when hardware AEC owns echo cancellation.
    pub fn process_render_20ms(&mut self, pcm16: &[i16]) -> Result<()> {
        let expected = (self.render_sample_rate_hz as usize) / FRAME_MS_PER_SECOND;
        if pcm16.len() != expected {
            bail!(
                "Render frame length mismatch: expected {expected} samples (20 ms @ {} Hz), got {}",
                self.render_sample_rate_hz,
                pcm16.len()
            );
        }
        if !self.software_aec_active() {
            return Ok(());
        }

        let subframe_len = expected / SUBFRAMES_PER_20MS;
        let (first, second) = pcm16.split_at(subframe_len);
        self.apm
            .process_render_i16(first, &mut self.render_scratch)
            .map_err(|e| anyhow!("sonora render processing failed on first 10 ms subframe: {e}"))?;
        self.apm
            .process_render_i16(second, &mut self.render_scratch)
            .map_err(|e| {
                anyhow!("sonora render processing failed on second 10 ms subframe: {e}")
            })?;
        Ok(())
    }

    /// Processes one 20 ms mono microphone capture frame (two 10 ms subframes) through APM.
    pub fn process_capture_20ms(&mut self, pcm16: &[i16]) -> Result<Vec<i16>> {
        let expected = (self.capture_sample_rate_hz as usize) / FRAME_MS_PER_SECOND;
        if pcm16.len() != expected {
            bail!(
                "Capture frame length mismatch: expected {expected} samples (20 ms @ {} Hz), got {}",
                self.capture_sample_rate_hz,
                pcm16.len()
            );
        }

        let subframe_len = expected / SUBFRAMES_PER_20MS;
        let (in_first, in_second) = pcm16.split_at(subframe_len);
        let mut out = vec![0i16; expected];
        let (out_first, out_second) = out.split_at_mut(subframe_len);

        self.apm
            .process_capture_i16(in_first, out_first)
            .map_err(|e| {
                anyhow!("sonora capture processing failed on first 10 ms subframe: {e}")
            })?;
        self.apm
            .process_capture_i16(in_second, out_second)
            .map_err(|e| {
                anyhow!("sonora capture processing failed on second 10 ms subframe: {e}")
            })?;
        Ok(out)
    }
}

fn build_apm_config(
    capture_sample_rate_hz: u32,
    client_ns_active: bool,
    hardware_dsp: HardwareDspState,
) -> Config {
    let maximum_internal_processing_rate = if capture_sample_rate_hz >= 48_000 {
        MaxProcessingRate::Rate48kHz
    } else {
        MaxProcessingRate::Rate32kHz
    };

    let software_aec = !hardware_dsp.aec_active;
    let software_agc = !hardware_dsp.agc_active;
    let software_ns = client_ns_active && !hardware_dsp.ns_active;

    Config {
        pipeline: Pipeline {
            maximum_internal_processing_rate,
            multi_channel_render: false,
            multi_channel_capture: false,
            ..Default::default()
        },
        high_pass_filter: Some(HighPassFilter::default()),
        echo_canceller: software_aec.then(EchoCanceller::default),
        noise_suppression: software_ns.then(|| NoiseSuppression {
            level: NoiseSuppressionLevel::High,
            ..Default::default()
        }),
        gain_controller2: software_agc.then(|| GainController2 {
            adaptive_digital: Some(AdaptiveDigital::default()),
            ..Default::default()
        }),
        ..Default::default()
    }
}

struct UplinkResampler32To48 {
    inner: FftFixedInOut<f32>,
    in_f32: Vec<f32>,
    out_f32: Vec<Vec<f32>>,
    out_pcm16: Vec<i16>,
}

/// Client-side VoIP mono 20 ms Opus uplink encoder.
///
/// Accepts `16_000`, `32_000`, or `48_000` Hz mono input. Encodes `16 kHz` and `48 kHz`
/// directly and resamples `32 kHz -> 48 kHz` synchronously via `rubato::FftFixedInOut`
/// (exact `640 -> 960` samples per 20 ms frame).
pub struct ClientOpusUplink {
    input_sample_rate_hz: u32,
    wire_sample_rate_khz: u8,
    encoder: Encoder,
    resampler: Option<UplinkResampler32To48>,
    scratch_out: Vec<u8>,
}

impl fmt::Debug for ClientOpusUplink {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ClientOpusUplink")
            .field("input_sample_rate_hz", &self.input_sample_rate_hz)
            .field("wire_sample_rate_khz", &self.wire_sample_rate_khz)
            .field("has_resampler", &self.resampler.is_some())
            .finish()
    }
}

impl ClientOpusUplink {
    /// Creates a new uplink Opus encoder configured for VoIP (28 kbps, VBR, in-band FEC, 10% loss).
    pub fn new(input_sample_rate_hz: u32) -> Result<Self> {
        let (wire_sample_rate_hz, wire_sample_rate_khz, needs_resample) = match input_sample_rate_hz
        {
            16_000 => (16_000u32, 16u8, false),
            32_000 => (48_000u32, 48u8, true),
            48_000 => (48_000u32, 48u8, false),
            _ => {
                bail!(
                    "Unsupported uplink input sample rate {input_sample_rate_hz} Hz: expected 16000, 32000, or 48000"
                );
            }
        };

        let mut encoder = Encoder::new(wire_sample_rate_hz, Channels::Mono, Application::Voip)
            .map_err(|e| {
                anyhow!("Failed to initialize {wire_sample_rate_hz} Hz Opus uplink encoder: {e}")
            })?;
        encoder
            .set_bitrate(Bitrate::Bits(UPLINK_OPUS_BITRATE_BPS))
            .map_err(|e| anyhow!("Failed to set uplink Opus bitrate: {e}"))?;
        encoder
            .set_vbr(true)
            .map_err(|e| anyhow!("Failed to enable uplink Opus VBR: {e}"))?;
        encoder
            .set_inband_fec(true)
            .map_err(|e| anyhow!("Failed to enable uplink Opus in-band FEC: {e}"))?;
        encoder
            .set_packet_loss_perc(UPLINK_OPUS_PACKET_LOSS_PERC)
            .map_err(|e| anyhow!("Failed to set uplink Opus packet loss percentage: {e}"))?;

        let resampler = if needs_resample {
            let inner = FftFixedInOut::<f32>::new(32_000, 48_000, RESAMPLE_32K_IN_SAMPLES, 1)
                .map_err(|e| anyhow!("Failed to create 32 kHz -> 48 kHz uplink resampler: {e}"))?;
            if inner.input_frames_next() != RESAMPLE_32K_IN_SAMPLES
                || inner.output_frames_next() != RESAMPLE_48K_OUT_SAMPLES
            {
                bail!(
                    "Unexpected 32 kHz -> 48 kHz resampler geometry: in={}, out={}",
                    inner.input_frames_next(),
                    inner.output_frames_next()
                );
            }
            let out_f32 = inner.output_buffer_allocate(true);
            Some(UplinkResampler32To48 {
                inner,
                in_f32: vec![0.0f32; RESAMPLE_32K_IN_SAMPLES],
                out_f32,
                out_pcm16: vec![0i16; RESAMPLE_48K_OUT_SAMPLES],
            })
        } else {
            None
        };

        Ok(Self {
            input_sample_rate_hz,
            wire_sample_rate_khz,
            encoder,
            resampler,
            scratch_out: vec![0u8; MAX_OPUS_PACKET_BYTES],
        })
    }

    /// Returns the input PCM sample rate in Hz (`16_000`, `32_000`, or `48_000`).
    pub fn input_sample_rate_hz(&self) -> u32 {
        self.input_sample_rate_hz
    }

    /// Returns the wire Opus sample rate in kHz (`16` for 16 kHz input, `48` for 32/48 kHz input).
    pub fn wire_sample_rate_khz(&self) -> u8 {
        self.wire_sample_rate_khz
    }

    /// Encodes one 20 ms mono PCM16 frame into an Opus payload.
    pub fn encode_20ms(&mut self, pcm16: &[i16]) -> Result<Vec<u8>> {
        let expected = (self.input_sample_rate_hz as usize) / FRAME_MS_PER_SECOND;
        if pcm16.len() != expected {
            bail!(
                "Uplink frame length mismatch: expected {expected} samples (20 ms @ {} Hz), got {}",
                self.input_sample_rate_hz,
                pcm16.len()
            );
        }

        let encoded_len = if let Some(resampler) = self.resampler.as_mut() {
            for (dst, &sample) in resampler.in_f32.iter_mut().zip(pcm16.iter()) {
                *dst = f32::from(sample) / 32_768.0;
            }
            let input = [resampler.in_f32.as_slice()];
            let (_, out_len) = resampler
                .inner
                .process_into_buffer(&input, &mut resampler.out_f32, None)
                .map_err(|e| anyhow!("Uplink 32 kHz -> 48 kHz resampling failed: {e}"))?;
            if out_len != resampler.out_pcm16.len() {
                bail!(
                    "Unexpected uplink resampler output length: expected {}, got {out_len}",
                    resampler.out_pcm16.len()
                );
            }
            for (dst, &sample) in resampler
                .out_pcm16
                .iter_mut()
                .zip(resampler.out_f32[0][..out_len].iter())
            {
                *dst = f32_to_i16_clamped(sample);
            }
            self.encoder
                .encode(&resampler.out_pcm16, &mut self.scratch_out)
                .map_err(|e| anyhow!("Opus uplink encode failed: {e}"))?
        } else {
            self.encoder
                .encode(pcm16, &mut self.scratch_out)
                .map_err(|e| anyhow!("Opus uplink encode failed: {e}"))?
        };

        Ok(self.scratch_out[..encoded_len].to_vec())
    }
}

/// Client-side `24 kHz` mono Opus downlink decoder (`480` samples per 20 ms frame).
#[derive(Debug)]
pub struct ClientOpusDownlink {
    decoder: Decoder,
    decode_scratch: Vec<i16>,
    conceal_scratch: [i16; Self::FRAME_SAMPLES],
}

impl ClientOpusDownlink {
    /// Downlink output sample rate in Hz (`24 kHz`).
    pub const OUTPUT_SAMPLE_RATE_HZ: u32 = 24_000;
    /// Samples per 20 ms mono downlink frame (`480` samples @ 24 kHz).
    pub const FRAME_SAMPLES: usize = 480;

    /// Creates a new `24 kHz` mono Opus downlink decoder.
    pub fn new() -> Result<Self> {
        let decoder = Decoder::new(Self::OUTPUT_SAMPLE_RATE_HZ, Channels::Mono).map_err(|e| {
            anyhow!(
                "Failed to initialize {} Hz Opus downlink decoder: {e}",
                Self::OUTPUT_SAMPLE_RATE_HZ
            )
        })?;
        Ok(Self {
            decoder,
            decode_scratch: vec![0i16; MAX_DOWNLINK_DECODE_SAMPLES],
            conceal_scratch: [0i16; Self::FRAME_SAMPLES],
        })
    }

    /// Decodes a received downlink Opus packet into `24 kHz` mono PCM16 samples.
    pub fn decode(&mut self, packet: &[u8]) -> Result<Vec<i16>> {
        if packet.is_empty() {
            bail!("Cannot decode empty Opus downlink packet; use decode_plc() for packet loss");
        }
        let decoded_n = self
            .decoder
            .decode(packet, &mut self.decode_scratch, false)
            .map_err(|e| anyhow!("Opus downlink decode failed: {e}"))?;
        Ok(self.decode_scratch[..decoded_n].to_vec())
    }

    /// Recovers a single lost 20 ms downlink frame using in-band FEC carried in `next_packet`.
    ///
    /// If `next_packet` is valid Opus without LBRR data, `libopus` automatically falls back
    /// to PLC for the 20 ms (`480`-sample) lost frame.
    pub fn decode_fec(&mut self, next_packet: &[u8]) -> Result<Vec<i16>> {
        if next_packet.is_empty() {
            bail!(
                "Cannot decode Opus downlink FEC from empty packet; use decode_plc() for packet loss"
            );
        }
        let decoded_n = self
            .decoder
            .decode(next_packet, &mut self.conceal_scratch, true)
            .map_err(|e| anyhow!("Opus downlink FEC decode failed: {e}"))?;
        Ok(self.conceal_scratch[..decoded_n].to_vec())
    }

    /// Generates one 20 ms (`480`-sample) packet loss concealment (PLC) frame.
    pub fn decode_plc(&mut self) -> Result<Vec<i16>> {
        let decoded_n = self
            .decoder
            .decode(&[], &mut self.conceal_scratch, false)
            .map_err(|e| anyhow!("Opus downlink PLC decode failed: {e}"))?;
        Ok(self.conceal_scratch[..decoded_n].to_vec())
    }
}

#[inline]
fn f32_to_i16_clamped(sample: f32) -> i16 {
    if !sample.is_finite() {
        return 0;
    }
    let scaled = (sample.clamp(-1.0, 1.0) * 32_767.0).round();
    scaled.clamp(f32::from(i16::MIN), f32::from(i16::MAX)) as i16
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sine_pcm16(
        sample_rate_hz: u32,
        freq_hz: f32,
        amplitude: f32,
        frame_index: usize,
    ) -> Vec<i16> {
        let frame_len = (sample_rate_hz as usize) / FRAME_MS_PER_SECOND;
        let start = frame_index * frame_len;
        (0..frame_len)
            .map(|i| {
                let t = (start + i) as f32 / sample_rate_hz as f32;
                let s = (std::f32::consts::TAU * freq_hz * t).sin() * amplitude;
                f32_to_i16_clamped(s)
            })
            .collect()
    }

    #[test]
    fn android_audio_processor_supports_16k_32k_48k_capture_with_24k_render() {
        for capture_hz in [16_000u32, 32_000, 48_000] {
            let mut processor = AndroidAudioProcessor::new(capture_hz, 24_000, true)
                .expect("processor should initialize");
            assert_eq!(processor.capture_sample_rate_hz(), capture_hz);
            assert_eq!(processor.render_sample_rate_hz(), 24_000);
            assert!(processor.client_ns_active());

            processor
                .set_stream_delay_ms(45)
                .expect("in-range delay should succeed");
            assert_eq!(processor.stream_delay_ms(), 45);

            // Out-of-range delays clamp cleanly into [0, 500].
            processor
                .set_stream_delay_ms(-25)
                .expect("negative delay should clamp cleanly");
            assert_eq!(processor.stream_delay_ms(), 0);

            processor
                .set_stream_delay_ms(950)
                .expect("large delay should clamp cleanly");
            assert_eq!(processor.stream_delay_ms(), 500);

            processor
                .set_stream_delay_ms(40)
                .expect("restored delay should succeed");

            let expected_cap_len = (capture_hz as usize) / FRAME_MS_PER_SECOND;
            let mut non_zero_samples = 0usize;
            for frame_idx in 0..10 {
                let render = sine_pcm16(24_000, 440.0, 0.35, frame_idx);
                processor
                    .process_render_20ms(&render)
                    .expect("render 20 ms should succeed");

                let capture = sine_pcm16(capture_hz, 880.0, 0.45, frame_idx);
                let out = processor
                    .process_capture_20ms(&capture)
                    .expect("capture 20 ms should succeed");
                assert_eq!(out.len(), expected_cap_len);
                non_zero_samples += out.iter().filter(|&&s| s != 0).count();
            }
            assert!(
                non_zero_samples > 0,
                "expected non-silent APM output at capture_hz={capture_hz}"
            );

            // Silence and full-scale inputs must not panic.
            let silence_ren = vec![0i16; 480];
            let silence_cap = vec![0i16; expected_cap_len];
            processor.process_render_20ms(&silence_ren).unwrap();
            let out_silence = processor.process_capture_20ms(&silence_cap).unwrap();
            assert_eq!(out_silence.len(), expected_cap_len);

            let full_scale_ren: Vec<i16> = (0..480)
                .map(|i: usize| {
                    if i.is_multiple_of(2) {
                        i16::MAX
                    } else {
                        i16::MIN
                    }
                })
                .collect();
            let full_scale_cap: Vec<i16> = (0..expected_cap_len)
                .map(|i| {
                    if i.is_multiple_of(2) {
                        i16::MAX
                    } else {
                        i16::MIN
                    }
                })
                .collect();
            processor.process_render_20ms(&full_scale_ren).unwrap();
            let out_full = processor.process_capture_20ms(&full_scale_cap).unwrap();
            assert_eq!(out_full.len(), expected_cap_len);
        }
    }

    #[test]
    fn android_audio_processor_ns_toggle_and_noop() {
        let mut processor = AndroidAudioProcessor::new(48_000, 24_000, true).unwrap();
        let render = sine_pcm16(24_000, 300.0, 0.25, 0);
        let capture = sine_pcm16(48_000, 600.0, 0.35, 0);

        processor.process_render_20ms(&render).unwrap();
        assert_eq!(processor.process_capture_20ms(&capture).unwrap().len(), 960);

        // No-op when unchanged.
        processor.set_client_ns_active(true);
        assert!(processor.client_ns_active());
        assert_eq!(processor.process_capture_20ms(&capture).unwrap().len(), 960);

        // Toggle off.
        processor.set_client_ns_active(false);
        assert!(!processor.client_ns_active());
        processor.set_client_ns_active(false);
        assert!(!processor.client_ns_active());
        processor.process_render_20ms(&render).unwrap();
        assert_eq!(processor.process_capture_20ms(&capture).unwrap().len(), 960);

        // Toggle back on.
        processor.set_client_ns_active(true);
        assert!(processor.client_ns_active());
        assert_eq!(processor.process_capture_20ms(&capture).unwrap().len(), 960);
    }

    #[test]
    fn android_audio_processor_yields_software_dsp_when_hardware_effects_active() {
        let mut processor = AndroidAudioProcessor::new(16_000, 16_000, true).unwrap();
        assert!(processor.software_aec_active());
        assert!(processor.software_agc_active());
        assert!(processor.software_ns_active());
        assert!(processor.effective_client_ns_active());

        // Hardware AEC + AGC + NS active -> all matching software APM stages disabled.
        let all_hw = HardwareDspState {
            aec_active: true,
            agc_active: true,
            ns_active: true,
        };
        processor.set_hardware_dsp_active(all_hw);
        assert_eq!(processor.hardware_dsp(), all_hw);
        assert!(!processor.software_aec_active());
        assert!(!processor.software_agc_active());
        assert!(!processor.software_ns_active());
        assert!(processor.effective_client_ns_active());

        // Even with client_ns_active = false, active hardware NS keeps effective_client_ns_active
        // true so the host bypasses GTCRN instead of double-denoising.
        processor.set_client_ns_active(false);
        assert!(!processor.software_ns_active());
        assert!(processor.effective_client_ns_active());

        // Typical Android device: hardware AEC on, hardware AGC and NS explicitly disabled.
        let hw_aec_only = HardwareDspState {
            aec_active: true,
            agc_active: false,
            ns_active: false,
        };
        processor.set_hardware_dsp_active(hw_aec_only);
        assert!(!processor.software_aec_active());
        assert!(processor.software_agc_active());
        assert!(!processor.software_ns_active());
        assert!(!processor.effective_client_ns_active());

        // Render still validates length when software AEC is off, and passes without error.
        assert!(processor.process_render_20ms(&[0i16; 319]).is_err());
        processor.process_render_20ms(&[0i16; 320]).unwrap();
        let cap = sine_pcm16(16_000, 600.0, 0.35, 0);
        assert_eq!(processor.process_capture_20ms(&cap).unwrap().len(), 320);

        // Behavioral echo test: with identical render and capture (pure echo, 0 ms delay),
        // software AEC3 attenuates steady-state echo substantially when hardware AEC is off,
        // whereas disabling software AEC (hardware AEC active) passes the signal through.
        let run_echo_energy = |hw_aec_active: bool| -> f64 {
            let mut apm = AndroidAudioProcessor::with_hardware_dsp(
                16_000,
                16_000,
                false,
                HardwareDspState {
                    aec_active: hw_aec_active,
                    agc_active: true,
                    ns_active: false,
                },
            )
            .unwrap();
            apm.set_stream_delay_ms(0).unwrap();
            let mut rng: u32 = 0x9E37_79B9;
            let mut out_sq = 0.0f64;
            for frame_idx in 0..80 {
                let mut frame = vec![0i16; 320];
                for s in &mut frame {
                    rng ^= rng << 13;
                    rng ^= rng >> 17;
                    rng ^= rng << 5;
                    let u = (rng as f32) / (u32::MAX as f32);
                    *s = f32_to_i16_clamped((u * 2.0 - 1.0) * 0.35);
                }
                apm.process_render_20ms(&frame).unwrap();
                let out = apm.process_capture_20ms(&frame).unwrap();
                if frame_idx >= 40 {
                    out_sq += out
                        .iter()
                        .map(|&v| f64::from(v) * f64::from(v))
                        .sum::<f64>();
                }
            }
            out_sq
        };

        let sw_aec_echo_energy = run_echo_energy(false);
        let hw_aec_passthrough_energy = run_echo_energy(true);
        assert!(
            sw_aec_echo_energy < hw_aec_passthrough_energy * 0.25,
            "expected software AEC3 to attenuate echo when hardware AEC is off (sw={sw_aec_echo_energy:.1}, hw_bypass={hw_aec_passthrough_energy:.1})"
        );
    }

    #[test]
    fn android_audio_processor_rejects_invalid_rates_and_frame_lengths() {
        assert!(AndroidAudioProcessor::new(24_000, 24_000, true).is_err());
        assert!(AndroidAudioProcessor::new(44_100, 24_000, true).is_err());
        assert!(AndroidAudioProcessor::new(16_000, 32_000, true).is_err());
        assert!(AndroidAudioProcessor::new(48_000, 44_100, false).is_err());

        // 16 kHz and 48 kHz render reference rates are also accepted.
        assert!(AndroidAudioProcessor::new(16_000, 16_000, false).is_ok());
        assert!(AndroidAudioProcessor::new(48_000, 48_000, false).is_ok());

        let mut processor = AndroidAudioProcessor::new(16_000, 24_000, true).unwrap();
        assert!(processor.process_render_20ms(&[0i16; 479]).is_err());
        assert!(processor.process_render_20ms(&[0i16; 481]).is_err());
        assert!(processor.process_capture_20ms(&[0i16; 319]).is_err());
        assert!(processor.process_capture_20ms(&[0i16; 321]).is_err());
    }

    #[test]
    fn client_opus_uplink_encodes_16k_32k_and_48k() {
        for (rate_hz, expected_wire_khz) in [(16_000u32, 16u8), (32_000, 48), (48_000, 48)] {
            let mut uplink = ClientOpusUplink::new(rate_hz).expect("uplink should initialize");
            assert_eq!(uplink.input_sample_rate_hz(), rate_hz);
            assert_eq!(uplink.wire_sample_rate_khz(), expected_wire_khz);

            for frame_idx in 0..5 {
                let frame = sine_pcm16(rate_hz, 500.0, 0.5, frame_idx);
                let packet = uplink
                    .encode_20ms(&frame)
                    .expect("uplink encode should succeed");
                assert!(
                    !packet.is_empty(),
                    "expected non-empty Opus payload at rate_hz={rate_hz}"
                );
            }

            let expected_len = (rate_hz as usize) / FRAME_MS_PER_SECOND;
            assert!(uplink.encode_20ms(&vec![0i16; expected_len - 1]).is_err());
            assert!(uplink.encode_20ms(&vec![0i16; expected_len + 1]).is_err());
        }

        assert!(ClientOpusUplink::new(8_000).is_err());
        assert!(ClientOpusUplink::new(24_000).is_err());
        assert!(ClientOpusUplink::new(44_100).is_err());
    }

    #[test]
    fn client_opus_downlink_roundtrip_fec_plc_and_edge_inputs() {
        for rate_hz in [16_000u32, 32_000, 48_000] {
            let mut uplink = ClientOpusUplink::new(rate_hz).unwrap();
            let mut downlink = ClientOpusDownlink::new().unwrap();

            let mut packets = Vec::with_capacity(8);
            for frame_idx in 0..8 {
                let pcm = sine_pcm16(rate_hz, 440.0, 0.5, frame_idx);
                packets.push(uplink.encode_20ms(&pcm).unwrap());
            }

            // Normal decode of initial frames.
            let mut max_abs: i32 = 0;
            for pkt in &packets[..4] {
                let decoded = downlink
                    .decode(pkt)
                    .expect("downlink decode should succeed");
                assert_eq!(decoded.len(), ClientOpusDownlink::FRAME_SAMPLES);
                for &s in &decoded {
                    max_abs = max_abs.max(i32::from(s).abs());
                }
            }
            assert!(
                max_abs > 100,
                "expected non-silent decoded signal for rate_hz={rate_hz}, got max_abs={max_abs}"
            );

            // Simulate losing packet 4 and recovering via FEC from packet 5, then decoding packet 5.
            let fec_frame = downlink
                .decode_fec(&packets[5])
                .expect("downlink FEC decode should succeed");
            assert_eq!(fec_frame.len(), ClientOpusDownlink::FRAME_SAMPLES);

            let pkt5_frame = downlink
                .decode(&packets[5])
                .expect("packet after FEC should decode");
            assert_eq!(pkt5_frame.len(), ClientOpusDownlink::FRAME_SAMPLES);

            // Packet loss concealment burst.
            for _ in 0..3 {
                let plc_frame = downlink.decode_plc().expect("downlink PLC should succeed");
                assert_eq!(plc_frame.len(), ClientOpusDownlink::FRAME_SAMPLES);
            }
        }

        // Silence and full-scale roundtrip without panic, plus empty packet rejection.
        let mut uplink = ClientOpusUplink::new(48_000).unwrap();
        let mut downlink = ClientOpusDownlink::new().unwrap();

        let silence_pkt = uplink.encode_20ms(&[0i16; 960]).unwrap();
        let silence_out = downlink.decode(&silence_pkt).unwrap();
        assert_eq!(silence_out.len(), ClientOpusDownlink::FRAME_SAMPLES);

        let full_scale_in: Vec<i16> = (0..960)
            .map(|i: usize| {
                if i.is_multiple_of(2) {
                    i16::MAX
                } else {
                    i16::MIN
                }
            })
            .collect();
        let full_pkt = uplink.encode_20ms(&full_scale_in).unwrap();
        let full_out = downlink.decode(&full_pkt).unwrap();
        assert_eq!(full_out.len(), ClientOpusDownlink::FRAME_SAMPLES);

        assert!(downlink.decode(&[]).is_err());
        assert!(downlink.decode_fec(&[]).is_err());
    }

    #[test]
    fn f32_to_i16_clamped_handles_non_finite_and_extremes() {
        assert_eq!(f32_to_i16_clamped(f32::NAN), 0);
        assert_eq!(f32_to_i16_clamped(f32::INFINITY), 0);
        assert_eq!(f32_to_i16_clamped(f32::NEG_INFINITY), 0);
        assert_eq!(f32_to_i16_clamped(0.0), 0);
        assert_eq!(f32_to_i16_clamped(1.5), i16::MAX);
        assert_eq!(f32_to_i16_clamped(-1.5), -i16::MAX);
    }
}
