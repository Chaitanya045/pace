//! Local streaming neural backchannel detector (`backchannel-fp32.onnx`, BSD-2-Clause).
//! Zero ONNX protobuf byte-patching; introspects cache tensor shapes directly from the session.

use crate::speech::load_session;
use anyhow::{Result, anyhow, bail};
use ort::session::{Session, SessionInputValue};
use ort::value::{Tensor, TensorElementType, ValueType};
use std::collections::VecDeque;
use std::path::Path;

pub const BACKCHANNEL_CHUNK_SAMPLES: usize = 640; // 40 ms @ 16 kHz (2 x 20 ms frames)

/// Streaming neural backchannel vs floor-take probability verdict for a 40 ms audio chunk.
#[allow(dead_code)] // Consumed in Wave 3 playout barge-in guard
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct BackchannelVerdict {
    pub p_backchannel: f32,
    pub p_floor_take: f32,
    pub p_non_speech: f32,
    pub vad_prob: f32,
}

#[derive(Debug, Clone)]
struct CacheBuffer {
    input_name: String,
    output_name: String,
    shape: Vec<usize>,
    data: Vec<f32>,
}

/// Pure chunk accumulator for 40 ms (`640`-sample) streaming windows.
#[derive(Debug, Clone, Default)]
struct ChunkAccumulator {
    buf: VecDeque<f32>,
}

impl ChunkAccumulator {
    fn new() -> Self {
        Self {
            buf: VecDeque::with_capacity(BACKCHANNEL_CHUNK_SAMPLES * 2),
        }
    }

    fn reset(&mut self) {
        self.buf.clear();
    }

    fn push_pcm16(&mut self, pcm16: &[i16]) {
        for &s in pcm16 {
            self.buf.push_back(s as f32 / 32_768.0);
        }
    }

    fn pop_chunk(&mut self) -> Option<Vec<f32>> {
        if self.buf.len() < BACKCHANNEL_CHUNK_SAMPLES {
            return None;
        }
        let mut chunk = Vec::with_capacity(BACKCHANNEL_CHUNK_SAMPLES);
        for _ in 0..BACKCHANNEL_CHUNK_SAMPLES {
            chunk.push(self.buf.pop_front().unwrap_or(0.0));
        }
        Some(chunk)
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.buf.len()
    }
}

/// Streaming Pipecat backchannel detector loading pure FP32 `backchannel-fp32.onnx` (`intra_threads = 1`).
#[allow(dead_code)] // Consumed in Wave 3 voice loop
pub struct BackchannelDetector {
    session: Session,
    caches: Vec<CacheBuffer>,
    accumulator: ChunkAccumulator,
}

#[allow(dead_code)]
impl BackchannelDetector {
    pub fn load(model_path: &Path) -> Result<Self> {
        let session = load_session(model_path, 1)?;
        let caches = introspect_cache_buffers(&session)?;
        Ok(Self {
            session,
            caches,
            accumulator: ChunkAccumulator::new(),
        })
    }

    pub fn reset(&mut self) {
        for cache in &mut self.caches {
            cache.data.fill(0.0);
        }
        self.accumulator.reset();
    }

    /// Push arbitrary-length 16 kHz PCM16 audio into the 40 ms (640-sample) streaming detector.
    /// Returns `Ok(None)` while fewer than 640 samples have accumulated since the last step.
    pub fn push_samples(
        &mut self,
        pcm16: &[i16],
        bot_speaking: bool,
        bot_onset_sec: f32,
        bot_since_pause_sec: f32,
        bot_since_stop_sec: f32,
    ) -> Result<Option<BackchannelVerdict>> {
        self.accumulator.push_pcm16(pcm16);

        let mut best_verdict: Option<BackchannelVerdict> = None;
        let mut chunk_idx = 0usize;

        while let Some(chunk) = self.accumulator.pop_chunk() {
            let chunk_offset_sec = chunk_idx as f32 * 0.040;
            chunk_idx += 1;

            let bot_state = build_bot_state_tensor(
                bot_speaking,
                bot_onset_sec + chunk_offset_sec,
                bot_since_pause_sec + chunk_offset_sec,
                bot_since_stop_sec + if bot_speaking { 0.0 } else { chunk_offset_sec },
            );

            let chunk_val =
                Tensor::<f32>::from_array(([1usize, BACKCHANNEL_CHUNK_SAMPLES], chunk))?.into_dyn();
            let bot_val = Tensor::<f32>::from_array(([1usize, 2, 8], bot_state))?.into_dyn();

            let mut inputs: Vec<(String, SessionInputValue<'_>)> =
                Vec::with_capacity(2 + self.caches.len());
            inputs.push(("chunk".to_string(), SessionInputValue::from(chunk_val)));
            inputs.push(("bot_state".to_string(), SessionInputValue::from(bot_val)));
            for cache in &self.caches {
                let val = Tensor::<f32>::from_array((cache.shape.clone(), cache.data.clone()))?
                    .into_dyn();
                inputs.push((cache.input_name.clone(), SessionInputValue::from(val)));
            }

            let outputs = self
                .session
                .run(inputs)
                .map_err(|e| anyhow!("Backchannel inference failed: {e}"))?;

            let (_, intent_raw) = outputs["intent"].try_extract_tensor::<f32>()?;
            let (_, vad_raw) = outputs["vad"].try_extract_tensor::<f32>()?;
            let verdict = verdict_from_intent_frames(intent_raw, vad_raw);

            // Advance all introspected streaming caches from `*_out`.
            for cache in &mut self.caches {
                let (out_shape, out_slice) = outputs[cache.output_name.as_str()]
                    .try_extract_tensor::<f32>()
                    .map_err(|e| {
                        anyhow!(
                            "Backchannel output '{}' extract failed: {e}",
                            cache.output_name
                        )
                    })?;
                cache.shape = out_shape.iter().map(|&d| d as usize).collect();
                if cache.data.len() == out_slice.len() {
                    cache.data.copy_from_slice(out_slice);
                } else {
                    cache.data = out_slice.to_vec();
                }
            }

            best_verdict = Some(match best_verdict {
                None => verdict,
                Some(prev) => select_more_active_verdict(prev, verdict),
            });
        }

        Ok(best_verdict)
    }
}

fn introspect_cache_buffers(session: &Session) -> Result<Vec<CacheBuffer>> {
    let mut has_chunk = false;
    let mut has_bot_state = false;
    let mut caches = Vec::new();

    for outlet in session.inputs() {
        let name = outlet.name().to_string();
        if name == "chunk" {
            has_chunk = true;
            continue;
        }
        if name == "bot_state" {
            has_bot_state = true;
            continue;
        }
        match outlet.dtype() {
            ValueType::Tensor {
                ty: TensorElementType::Float32,
                shape,
                ..
            } => {
                let dims: Vec<usize> = shape
                    .iter()
                    .map(|&d| if d <= 0 { 1usize } else { d as usize })
                    .collect();
                let numel: usize = dims.iter().product();
                caches.push(CacheBuffer {
                    output_name: format!("{name}_out"),
                    input_name: name,
                    shape: dims,
                    data: vec![0.0f32; numel],
                });
            }
            other => bail!("Unexpected backchannel cache input '{name}' type: {other:?}"),
        }
    }

    if !has_chunk || !has_bot_state || caches.is_empty() {
        bail!(
            "Invalid backchannel ONNX graph: chunk={has_chunk}, bot_state={has_bot_state}, caches={}",
            caches.len()
        );
    }

    Ok(caches)
}

#[inline]
fn norm_time_5s(sec: f32) -> f32 {
    sec.clamp(0.0, 5.0) / 5.0
}

fn build_bot_state_tensor(
    bot_speaking: bool,
    bot_onset_sec: f32,
    bot_since_pause_sec: f32,
    bot_since_stop_sec: f32,
) -> Vec<f32> {
    let bs = if bot_speaking { 1.0f32 } else { 0.0f32 };
    let (on0, on1) = if bot_speaking {
        (
            norm_time_5s(bot_onset_sec),
            norm_time_5s(bot_onset_sec + 0.020),
        )
    } else {
        (0.0, 0.0)
    };
    let (p0, p1) = if bot_speaking {
        (
            norm_time_5s(bot_since_pause_sec),
            norm_time_5s(bot_since_pause_sec + 0.020),
        )
    } else {
        (0.0, 0.0)
    };
    let (st0, st1) = if bot_speaking {
        (
            norm_time_5s(bot_since_stop_sec),
            norm_time_5s(bot_since_stop_sec),
        )
    } else {
        (
            norm_time_5s(bot_since_stop_sec),
            norm_time_5s(bot_since_stop_sec + 0.020),
        )
    };
    vec![
        bs, on0, p0, st0, 0.0, 0.0, 0.0, 0.0, bs, on1, p1, st1, 0.0, 0.0, 0.0, 0.0,
    ]
}

/// Aggregates `[1, 2, 5]` intent logits/probabilities (`continuer, assessment, negative, floor_take, non_speech`)
/// and `[1, 2]` VAD outputs into a single `BackchannelVerdict`.
pub fn verdict_from_intent_frames(intent_raw: &[f32], vad_raw: &[f32]) -> BackchannelVerdict {
    let n_frames = (intent_raw.len() / 5).max(1);
    let mut chosen: Option<BackchannelVerdict> = None;

    for frame_i in 0..n_frames {
        let start = frame_i * 5;
        let end = (start + 5).min(intent_raw.len());
        if end - start < 5 {
            break;
        }
        let probs = ensure_softmax_5(&intent_raw[start..end]);
        let p_backchannel = (probs[0] + probs[1]).clamp(0.0, 1.0);
        let p_floor_take = (probs[2] + probs[3]).clamp(0.0, 1.0);
        let p_non_speech = probs[4].clamp(0.0, 1.0);
        let raw_vad = vad_raw.get(frame_i).copied().unwrap_or(0.0);
        let vad_prob = if (0.0..=1.0).contains(&raw_vad) {
            raw_vad
        } else {
            1.0 / (1.0 + (-raw_vad).exp())
        };

        let v = BackchannelVerdict {
            p_backchannel,
            p_floor_take,
            p_non_speech,
            vad_prob,
        };
        chosen = Some(match chosen {
            None => v,
            Some(prev) => select_more_active_verdict(prev, v),
        });
    }

    chosen.unwrap_or(BackchannelVerdict {
        p_backchannel: 0.0,
        p_floor_take: 0.0,
        p_non_speech: 1.0,
        vad_prob: 0.0,
    })
}

fn select_more_active_verdict(a: BackchannelVerdict, b: BackchannelVerdict) -> BackchannelVerdict {
    let speech_a = a.p_backchannel + a.p_floor_take;
    let speech_b = b.p_backchannel + b.p_floor_take;
    if speech_b >= speech_a { b } else { a }
}

fn ensure_softmax_5(vals: &[f32]) -> [f32; 5] {
    let mut out = [0.0f32; 5];
    let all_nonneg = vals.iter().all(|&v| (-1e-4..=1.0001).contains(&v));
    let sum: f32 = vals.iter().sum();
    if all_nonneg && (sum - 1.0).abs() < 0.05 {
        for i in 0..5 {
            out[i] = vals[i].clamp(0.0, 1.0);
        }
        return out;
    }
    let max_v = vals.iter().copied().fold(f32::NEG_INFINITY, f32::max);
    let mut exp_sum = 0.0f32;
    for i in 0..5 {
        out[i] = (vals[i] - max_v).exp();
        exp_sum += out[i];
    }
    if exp_sum > 0.0 {
        for v in &mut out {
            *v /= exp_sum;
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chunk_accumulator_buffers_until_640_samples_and_resets() {
        let mut acc = ChunkAccumulator::new();
        acc.push_pcm16(&vec![100i16; 480]);
        assert!(acc.pop_chunk().is_none(), "< 640 samples must return None");
        assert_eq!(acc.len(), 480);

        acc.push_pcm16(&vec![200i16; 480]);
        let chunk = acc.pop_chunk().expect("960 samples should emit 1 chunk");
        assert_eq!(chunk.len(), BACKCHANNEL_CHUNK_SAMPLES);
        assert!(acc.pop_chunk().is_none());
        assert_eq!(acc.len(), 320);

        acc.reset();
        assert_eq!(acc.len(), 0);
        assert!(acc.pop_chunk().is_none());
    }

    #[test]
    fn verdict_aggregates_continuer_assessment_vs_negative_floortake() {
        // Frame 0: non-speech; Frame 1: strong backchannel (continuer 0.55 + assessment 0.30 = 0.85).
        let intent_bc = [0.02, 0.02, 0.01, 0.01, 0.94, 0.55, 0.30, 0.03, 0.02, 0.10];
        let v_bc = verdict_from_intent_frames(&intent_bc, &[0.05, 0.88]);
        assert!((v_bc.p_backchannel - 0.85).abs() < 1e-4);
        assert!((v_bc.p_floor_take - 0.05).abs() < 1e-4);
        assert!((v_bc.p_non_speech - 0.10).abs() < 1e-4);
        assert!((v_bc.vad_prob - 0.88).abs() < 1e-4);

        // Logit inputs (not pre-softmaxed): negative + floor_take dominate.
        let intent_ft = [-3.0, -3.0, 2.0, 4.0, -2.0, -4.0, -4.0, -3.0, -3.0, 3.0];
        let v_ft = verdict_from_intent_frames(&intent_ft, &[0.92, 0.10]);
        assert!(v_ft.p_floor_take > 0.95);
        assert!(v_ft.p_backchannel < 0.02);
        assert!((v_ft.p_backchannel + v_ft.p_floor_take + v_ft.p_non_speech - 1.0).abs() < 1e-4);
    }

    #[test]
    fn real_backchannel_fp32_distinguishes_backchannels_from_floortakes_when_env_set() {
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

        let model_path = models_dir.join("backchannel-fp32.onnx");
        let mut det = BackchannelDetector::load(&model_path).unwrap();

        let eval = |det: &mut BackchannelDetector, wav_name: &str| -> (f32, f32) {
            det.reset();
            let wav = crate::audio::WavAudio::load_pcm16(&corpus_dir.join(wav_name)).unwrap();
            let mut padded = wav.samples_i16;
            // Append 320 ms silence tail so causal GRU observes end-of-utterance readout.
            padded.resize(padded.len() + BACKCHANNEL_CHUNK_SAMPLES * 8, 0);

            let mut max_bc = 0.0f32;
            let mut max_ft = 0.0f32;
            let mut elapsed_sec = 0.0f32;
            for chunk in padded.chunks(480) {
                if let Some(v) = det
                    .push_samples(chunk, true, 1.5 + elapsed_sec, 1.5 + elapsed_sec, 0.0)
                    .unwrap()
                {
                    if v.p_backchannel > max_bc {
                        max_bc = v.p_backchannel;
                    }
                    if v.p_floor_take > max_ft {
                        max_ft = v.p_floor_take;
                    }
                }
                elapsed_sec += chunk.len() as f32 / 16_000.0;
            }
            (max_bc, max_ft)
        };

        let (bc1_bc, bc1_ft) = eval(&mut det, "bi_01_backchannel_mmhmm.wav");
        let (bc2_bc, bc2_ft) = eval(&mut det, "bi_02_backchannel_right.wav");
        let (ft3_bc, ft3_ft) = eval(&mut det, "bi_03_floortake_stop.wav");
        let (ft4_bc, ft4_ft) = eval(&mut det, "bi_04_floortake_no.wav");

        assert!(
            bc1_bc > bc1_ft,
            "bi_01 expected backchannel ({bc1_bc:.3}) > floor_take ({bc1_ft:.3})"
        );
        assert!(
            bc2_bc > bc2_ft,
            "bi_02 expected backchannel ({bc2_bc:.3}) > floor_take ({bc2_ft:.3})"
        );
        assert!(
            ft3_ft > ft3_bc,
            "bi_03 expected floor_take ({ft3_ft:.3}) > backchannel ({ft3_bc:.3})"
        );
        assert!(
            ft4_ft > ft4_bc,
            "bi_04 expected floor_take ({ft4_ft:.3}) > backchannel ({ft4_bc:.3})"
        );
    }
}
