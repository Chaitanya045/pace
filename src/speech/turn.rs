use crate::audio::{FRAME_MS, FRAME_SAMPLES, WhisperMelExtractor, pcm16_to_f32};
use crate::speech::load_session;
use crate::speech::vad::SileroVad;
use anyhow::Result;
use ort::session::Session;
use ort::value::Tensor;
use std::path::Path;
use std::time::Instant;

pub const PRE_ROLL_FRAMES: usize = 7; // 210 ms pre-roll
pub const PROBE_TAIL_FRAMES: usize = 6; // 180 ms trailing silence kept in Smart Turn probe
pub const POST_ROLL_FRAMES: usize = 5; // 150 ms post-roll

/// Calibrated 2-tier walking-safe turn detector combining Silero VAD v6 + Smart Turn v3.2:
/// - Retains 180 ms of trailing silence inside the probe window (matches Smart Turn v3.2 training).
/// - Tier 1 (Probe at `probe_ms`, default 240 ms): `p >= 0.96 && speech_ms >= 500` -> `fast_commit_ms` (600 ms).
/// - Tier 2 (`p < 0.96` or incomplete linguistic tail): hold `walking_hold_ms` (1450 ms) + optional 400 ms recheck when `p < 0.35`.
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

pub type TailGuard<'a> = &'a mut dyn FnMut(&[i16]) -> bool;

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
            confident_eot_prob: 0.96,
            min_fast_commit_samples: 500 * 16,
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

    pub fn probe_slice<'a>(&self, captured: &'a [i16], last_speech_end: usize) -> &'a [i16] {
        let end = (last_speech_end + PROBE_TAIL_FRAMES * FRAME_SAMPLES).min(captured.len());
        &captured[..end]
    }

    pub fn process_stream(
        &mut self,
        vad: &mut SileroVad,
        frames_30ms: &[Vec<i16>],
    ) -> Result<TurnCaptureResult> {
        self.process_stream_with_tail_guard(vad, frames_30ms, None)
    }

    pub fn process_stream_with_tail_guard(
        &mut self,
        vad: &mut SileroVad,
        frames_30ms: &[Vec<i16>],
        mut tail_is_incomplete: Option<TailGuard<'_>>,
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
        let mut probe1_done = false;
        let mut rechecked = false;
        let mut commit_target_ms = self.walking_hold_ms;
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
                    probe1_done = false;
                    rechecked = false;
                    commit_target_ms = self.walking_hold_ms;
                }
            } else {
                captured_pcm.extend_from_slice(frame);
                if is_speech {
                    in_speech = true;
                    last_speech_sample_end = captured_pcm.len();
                    silence_ms = 0;
                    probe1_done = false;
                    rechecked = false;
                    commit_target_ms = self.walking_hold_ms;
                } else {
                    in_speech = false;
                    silence_ms += FRAME_MS;

                    if silence_ms >= self.probe_ms && !probe1_done {
                        probe1_done = true;
                        let prefix = self.probe_slice(&captured_pcm, last_speech_sample_end);
                        let (p, ms) = self.predict_complete(prefix)?;
                        turn_detect_ms += ms;
                        let incomplete = tail_is_incomplete
                            .as_mut()
                            .is_some_and(|check| check(&captured_pcm[..last_speech_sample_end]));
                        commit_target_ms = if !incomplete
                            && last_speech_sample_end >= self.min_fast_commit_samples
                            && p >= self.confident_eot_prob
                        {
                            self.fast_commit_ms
                        } else {
                            self.walking_hold_ms
                        };
                    }

                    if silence_ms >= commit_target_ms {
                        if commit_target_ms >= self.walking_hold_ms && !rechecked {
                            let (p, ms) = self.predict_complete(&captured_pcm)?;
                            turn_detect_ms += ms;
                            rechecked = true;
                            if p < 0.35 {
                                commit_target_ms += 400;
                                continue;
                            }
                        }
                        // Count a premature cutoff only if speech actually resumes in trailing frames
                        // (committing cleanly inside post-sentence silence before EOF is expected).
                        let mut speech_resumes = false;
                        for rem in &frames_30ms[idx + 1..] {
                            if vad.process_frame_30ms(rem).unwrap_or(0.0) >= 0.45 {
                                speech_resumes = true;
                                break;
                            }
                        }
                        if speech_resumes {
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
            if !probe1_done {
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

/// Linguistic incomplete-clause tail guard: holds open when an interim STT partial ends on a
/// dangling conjunction, preposition, or determiner (e.g., "Tell the frontend thread to").
#[allow(dead_code)]
pub fn ends_with_incomplete_clause_tail(partial: &str) -> bool {
    let last = partial
        .split_whitespace()
        .last()
        .unwrap_or("")
        .trim_matches(|c: char| !c.is_alphanumeric() && c != '\'')
        .to_ascii_lowercase();
    matches!(
        last.as_str(),
        "to" | "and"
            | "or"
            | "but"
            | "for"
            | "with"
            | "that"
            | "about"
            | "the"
            | "a"
            | "an"
            | "in"
            | "on"
            | "of"
            | "so"
            | "then"
            | "because"
            | "if"
            | "into"
            | "from"
    )
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BargeInAction {
    None,
    Duck { volume_pct: u8 },
    HardStop,
    ResumeFullVolume,
}

/// Playback-aware Duck-and-Verify barge-in guard:
/// - 180 ms sustained voice (`prob >= 0.72`, `rms >= 0.015`) -> soft duck to 12% volume.
/// - 300 ms sustained voice -> hard cancel + truncate history to `played_ms`.
/// - Brief cough/click stopping before 300 ms -> restore 100% volume after 700 ms silence.
#[derive(Debug, Clone)]
pub struct DuckAndVerifyGuard {
    pub duck_threshold_ms: usize,
    pub hard_stop_threshold_ms: usize,
    pub resume_silence_ms: usize,
    pub vad_prob_floor: f32,
    pub rms_floor: f32,
    speech_ms: usize,
    silence_since_duck_ms: usize,
    ducked: bool,
    stopped: bool,
}

impl Default for DuckAndVerifyGuard {
    fn default() -> Self {
        Self {
            duck_threshold_ms: 180,
            hard_stop_threshold_ms: 300,
            resume_silence_ms: 700,
            vad_prob_floor: 0.72,
            rms_floor: 0.015,
            speech_ms: 0,
            silence_since_duck_ms: 0,
            ducked: false,
            stopped: false,
        }
    }
}

impl DuckAndVerifyGuard {
    pub fn reset(&mut self) {
        self.speech_ms = 0;
        self.silence_since_duck_ms = 0;
        self.ducked = false;
        self.stopped = false;
    }

    #[allow(dead_code)]
    pub fn is_ducked(&self) -> bool {
        self.ducked
    }

    /// Transitions into the ducked state so subsequent silence cleanly restores 100% volume.
    pub fn trigger_duck(&mut self) -> BargeInAction {
        if self.stopped || self.ducked {
            return BargeInAction::None;
        }
        self.ducked = true;
        self.silence_since_duck_ms = 0;
        BargeInAction::Duck { volume_pct: 12 }
    }

    #[allow(dead_code)]
    pub fn on_playout_signal(&mut self, vad_prob: f32, rms: f32, frame_ms: usize) -> BargeInAction {
        self.on_playout_signal_adaptive(vad_prob, rms, 0.0, frame_ms)
    }

    /// Ambient-adaptive barge-in guard using `effective_rms_floor = self.rms_floor.max(noise_floor_rms * 2.5)`
    /// so elevated walking/street noise floors do not trigger false TTS ducking or hard stops.
    pub fn on_playout_signal_adaptive(
        &mut self,
        vad_prob: f32,
        rms: f32,
        noise_floor_rms: f32,
        frame_ms: usize,
    ) -> BargeInAction {
        if self.stopped {
            return BargeInAction::None;
        }
        let effective_rms_floor = self.rms_floor.max(noise_floor_rms.max(0.0) * 2.5);
        let active_voice = vad_prob >= self.vad_prob_floor && rms >= effective_rms_floor;
        if active_voice {
            self.speech_ms += frame_ms;
            self.silence_since_duck_ms = 0;
            if self.speech_ms >= self.hard_stop_threshold_ms {
                self.stopped = true;
                return BargeInAction::HardStop;
            }
            if !self.ducked && self.speech_ms >= self.duck_threshold_ms {
                self.ducked = true;
                return BargeInAction::Duck { volume_pct: 12 };
            }
        } else if self.ducked {
            self.silence_since_duck_ms += frame_ms;
            if self.silence_since_duck_ms >= self.resume_silence_ms {
                self.ducked = false;
                self.speech_ms = 0;
                self.silence_since_duck_ms = 0;
                return BargeInAction::ResumeFullVolume;
            }
        } else {
            self.speech_ms = 0;
        }
        BargeInAction::None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn incomplete_clause_tail_catches_dangling_words() {
        assert!(ends_with_incomplete_clause_tail(
            "Tell the frontend thread to"
        ));
        assert!(ends_with_incomplete_clause_tail(
            "Check auth middleware and,"
        ));
        assert!(!ends_with_incomplete_clause_tail("Check the auth thread."));
        assert!(!ends_with_incomplete_clause_tail("Approve once."));
    }

    #[test]
    fn duck_and_verify_resumes_false_click_and_hard_stops_sustained_speech() {
        let mut g = DuckAndVerifyGuard::default();
        // 90 ms click -> ignored
        for _ in 0..3 {
            assert_eq!(g.on_playout_signal(0.85, 0.025, 30), BargeInAction::None);
        }
        for _ in 0..4 {
            assert_eq!(g.on_playout_signal(0.05, 0.002, 30), BargeInAction::None);
        }
        assert!(!g.is_ducked());

        // 210 ms brief sound -> duck then silence 720 ms -> resume
        let mut saw_duck = false;
        for _ in 0..7 {
            if matches!(
                g.on_playout_signal(0.80, 0.025, 30),
                BargeInAction::Duck { volume_pct: 12 }
            ) {
                saw_duck = true;
            }
        }
        assert!(saw_duck);
        let mut saw_resume = false;
        for _ in 0..24 {
            if g.on_playout_signal(0.05, 0.002, 30) == BargeInAction::ResumeFullVolume {
                saw_resume = true;
            }
        }
        assert!(saw_resume);

        // 300 ms sustained speech -> HardStop
        let mut saw_stop = false;
        for _ in 0..10 {
            if g.on_playout_signal(0.85, 0.030, 30) == BargeInAction::HardStop {
                saw_stop = true;
            }
        }
        assert!(saw_stop);
    }

    #[test]
    fn adaptive_playout_guard_suppresses_elevated_ambient_floor_but_passes_loud_speech() {
        let mut g = DuckAndVerifyGuard::default();
        // Elevated street noise floor: 0.020 RMS -> effective_rms_floor = 0.050 (> default 0.015).
        let noise_floor_rms = 0.020;

        // Moderate 0.035 RMS (above static 0.015, below adaptive 0.050) must NOT duck or stop.
        for _ in 0..15 {
            assert_eq!(
                g.on_playout_signal_adaptive(0.88, 0.035, noise_floor_rms, 30),
                BargeInAction::None
            );
        }
        assert!(!g.is_ducked());

        // Loud close-mic speech (0.080 RMS >= 0.050) triggers Duck at 180 ms and HardStop at 300 ms.
        let mut saw_duck = false;
        let mut saw_stop = false;
        for _ in 0..10 {
            match g.on_playout_signal_adaptive(0.88, 0.080, noise_floor_rms, 30) {
                BargeInAction::Duck { volume_pct: 12 } => saw_duck = true,
                BargeInAction::HardStop => saw_stop = true,
                _ => {}
            }
        }
        assert!(saw_duck, "loud speech above adaptive floor should duck");
        assert!(saw_stop, "sustained loud speech should trigger HardStop");
    }
}
