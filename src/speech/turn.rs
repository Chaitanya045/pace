use crate::audio::{FRAME_MS, FRAME_SAMPLES, WhisperMelExtractor, pcm16_to_f32};
use crate::speech::load_session;
use crate::speech::vad::SileroVad;
use anyhow::Result;
use ort::session::Session;
use ort::value::Tensor;
use std::path::Path;
use std::time::Instant;

const PRE_ROLL_FRAMES: usize = 7; // 210 ms pre-roll
const POST_ROLL_FRAMES: usize = 12; // 360 ms post-roll

/// Two-stage walking-safe turn detector combining Silero VAD v6 + Smart Turn v3.2.
/// Probes at `probe_ms` (default 300 ms): commits at `fast_commit_ms` (600 ms) only when
/// speech is at least 3.0 s long and end-of-turn confidence is >= 0.97, otherwise holds
/// up to `walking_hold_ms` (1500 ms) so mid-sentence walking pauses never cut off.
pub struct SmartTurnDetector {
    session: Session,
    mel: WhisperMelExtractor,
    pub probe_ms: usize,
    pub fast_commit_ms: usize,
    pub walking_hold_ms: usize,
    pub confident_eot_prob: f32,
    pub min_fast_commit_samples: usize,
}

#[derive(Debug, Clone)]
pub struct TurnCaptureResult {
    pub audio_pcm16: Vec<i16>,
    pub vad_ms: f64,
    pub turn_detect_ms: f64,
    pub premature_cutoffs: usize,
}

impl SmartTurnDetector {
    pub fn load(
        model_path: &Path,
        probe_ms: usize,
        fast_commit_ms: usize,
        walking_hold_ms: usize,
    ) -> Result<Self> {
        let session = load_session(model_path, 4)?;
        Ok(Self {
            session,
            mel: WhisperMelExtractor::new(),
            probe_ms,
            fast_commit_ms,
            walking_hold_ms,
            confident_eot_prob: 0.97,
            min_fast_commit_samples: 3 * 16_000,
        })
    }

    pub fn predict_complete(&mut self, pcm16: &[i16]) -> Result<(f32, f64)> {
        let t0 = Instant::now();
        let f32_audio = pcm16_to_f32(pcm16);
        let mel_vec = self.mel.extract_8s(&f32_audio);
        let feat_tensor = Tensor::<f32>::from_array(([1usize, 80, 800], mel_vec))?;
        let outputs = self.session.run(ort::inputs![
            "input_features" => feat_tensor,
        ])?;
        let (_, logits) = outputs["logits"].try_extract_tensor::<f32>()?;
        let prob = logits.first().copied().unwrap_or(0.5).clamp(0.0, 1.0);
        Ok((prob, t0.elapsed().as_secs_f64() * 1000.0))
    }

    pub fn process_stream(
        &mut self,
        vad: &mut SileroVad,
        frames_30ms: &[Vec<i16>],
    ) -> Result<TurnCaptureResult> {
        vad.reset();
        let mut vad_ms = 0.0f64;
        let mut turn_detect_ms = 0.0f64;

        let mut speech_started = false;
        let mut in_speech = false;
        let mut silence_ms = 0usize;
        let mut last_speech_sample_end = 0usize;
        let mut captured_pcm: Vec<i16> = Vec::new();
        let mut pre_roll: Vec<Vec<i16>> = Vec::with_capacity(PRE_ROLL_FRAMES + 1);
        let mut probed_this_pause = false;
        let mut rechecked_this_pause = false;
        let mut hold_open = false;
        let mut extra_hold_ms = 0usize;
        let mut premature_cutoffs = 0usize;

        for (idx, frame) in frames_30ms.iter().enumerate() {
            let t0 = Instant::now();
            let prob = vad.process_frame_30ms(frame)?;
            vad_ms += t0.elapsed().as_secs_f64() * 1000.0;

            let is_speech = if in_speech {
                prob >= 0.30
            } else {
                prob >= 0.45
            };

            if !speech_started {
                pre_roll.push(frame.clone());
                if pre_roll.len() > PRE_ROLL_FRAMES {
                    pre_roll.remove(0);
                }
                if is_speech {
                    speech_started = true;
                    in_speech = true;
                    for pr in pre_roll.drain(..) {
                        captured_pcm.extend_from_slice(&pr);
                    }
                    last_speech_sample_end = captured_pcm.len();
                    silence_ms = 0;
                    probed_this_pause = false;
                    rechecked_this_pause = false;
                    hold_open = false;
                    extra_hold_ms = 0;
                }
            } else {
                captured_pcm.extend_from_slice(frame);
                if is_speech {
                    in_speech = true;
                    last_speech_sample_end = captured_pcm.len();
                    silence_ms = 0;
                    probed_this_pause = false;
                    rechecked_this_pause = false;
                    hold_open = false;
                    extra_hold_ms = 0;
                } else {
                    in_speech = false;
                    silence_ms += FRAME_MS;

                    if silence_ms >= self.probe_ms && !probed_this_pause {
                        probed_this_pause = true;
                        let prefix =
                            &captured_pcm[..last_speech_sample_end.min(captured_pcm.len())];
                        let (p, ms) = self.predict_complete(prefix)?;
                        turn_detect_ms += ms;
                        hold_open = !(last_speech_sample_end >= self.min_fast_commit_samples
                            && p >= self.confident_eot_prob);
                    }

                    let base_limit_ms = if hold_open {
                        self.walking_hold_ms
                    } else {
                        self.fast_commit_ms
                    };
                    let limit_ms = base_limit_ms + extra_hold_ms;
                    if silence_ms >= limit_ms {
                        if hold_open && !rechecked_this_pause {
                            let (p, ms) = self.predict_complete(&captured_pcm)?;
                            turn_detect_ms += ms;
                            rechecked_this_pause = true;
                            if p < 0.50 {
                                extra_hold_ms = 500;
                                continue;
                            }
                        }
                        if idx + 1 < frames_30ms.len() {
                            premature_cutoffs += 1;
                        }
                        break;
                    }
                }
            }
        }

        if speech_started {
            let post_roll_end =
                (last_speech_sample_end + POST_ROLL_FRAMES * FRAME_SAMPLES).min(captured_pcm.len());
            captured_pcm.truncate(post_roll_end);
            if !probed_this_pause {
                let (_, ms) = self.predict_complete(&captured_pcm)?;
                turn_detect_ms += ms;
            }
        } else {
            for f in frames_30ms {
                captured_pcm.extend_from_slice(f);
            }
        }

        Ok(TurnCaptureResult {
            audio_pcm16: captured_pcm,
            vad_ms,
            turn_detect_ms,
            premature_cutoffs,
        })
    }
}
