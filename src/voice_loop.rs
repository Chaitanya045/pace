use crate::audio::{self, FRAME_MS, FRAME_SAMPLES};
use crate::backend::t3code::T3CodeDualBackend;
use crate::brain::VoiceBrain;
use crate::registry::{SessionRegistry, sanitize_spoken};
use crate::speech::{
    cloud::{CloudSttClient, CloudTtsClient},
    stt::LocalSttEngine,
    t3_audio_cpp::T3AudioCppAdapter,
    tts::PocketTtsServer,
    turn::SmartTurnDetector,
    vad::SileroVad,
};
use anyhow::Result;
use std::collections::{HashSet, VecDeque};
use std::sync::Arc;
use tokio::sync::{Mutex, mpsc};
use tokio_util::sync::CancellationToken;

pub enum LiveStt {
    Local(Box<dyn LocalSttEngine>),
    Cloud(CloudSttClient),
    T3(Arc<T3AudioCppAdapter>),
    GeminiLiveBypass,
}

impl LiveStt {
    pub async fn transcribe(&mut self, pcm16: &[i16], hotwords: &[String]) -> Result<String> {
        match self {
            LiveStt::Local(m) => Ok(m.transcribe(pcm16, hotwords)?.0),
            LiveStt::Cloud(c) => Ok(c.transcribe(pcm16, hotwords, None).await?.0),
            LiveStt::T3(t) => Ok(t.transcribe(pcm16, None).await?.0),
            LiveStt::GeminiLiveBypass => Ok(String::new()),
        }
    }
}

pub enum LiveTts {
    Local(PocketTtsServer),
    Cloud(CloudTtsClient),
    T3(Arc<T3AudioCppAdapter>),
    GeminiLiveBypass,
}

impl LiveTts {
    pub async fn synthesize_wav(&self, text: &str, cancel: CancellationToken) -> Result<Vec<u8>> {
        let res = match self {
            LiveTts::Local(s) => s.synthesize_streaming(text, cancel).await?,
            LiveTts::Cloud(c) => c.synthesize_streaming(text, cancel).await?,
            LiveTts::T3(t) => t.synthesize_streaming(text, cancel).await?,
            LiveTts::GeminiLiveBypass => return Ok(Vec::new()),
        };
        Ok(res.audio_bytes)
    }
}

#[cfg_attr(not(feature = "discord-dave"), allow(dead_code))]
#[derive(Debug, Clone)]
pub enum CompanionNotice {
    Status {
        title: String,
        body: String,
    },
    Approval {
        request_id: String,
        thread_title: String,
        project_title: String,
        command: String,
    },
}

#[cfg_attr(not(feature = "discord-dave"), allow(dead_code))]
pub struct OutboundTurn {
    pub wav_bytes: Vec<u8>,
    pub spoken_text: String,
    pub cancel: CancellationToken,
    pub companion_note: Option<CompanionNotice>,
}

pub struct VoicePipelineDeps {
    pub registry: Arc<Mutex<SessionRegistry>>,
    pub backend: Arc<T3CodeDualBackend>,
    pub vad: SileroVad,
    pub turn: SmartTurnDetector,
    pub stt: LiveStt,
    pub tts: LiveTts,
    pub brain: VoiceBrain,
    pub probe_ms: usize,
    pub fast_commit_ms: usize,
    pub walking_hold_ms: usize,
    pub hotwords_enabled: bool,
    pub verbose: bool,
}

/// Transport-agnostic VAD -> Smart Turn -> STT -> Brain -> TTS -> barge-in coordinator loop.
pub async fn run_voice_pipeline(
    deps: VoicePipelineDeps,
    shutdown: CancellationToken,
    mut in_rx: mpsc::UnboundedReceiver<Vec<i16>>,
    mut call_started_rx: mpsc::UnboundedReceiver<()>,
    out_tx: mpsc::UnboundedSender<OutboundTurn>,
) {
    let VoicePipelineDeps {
        registry,
        backend,
        mut vad,
        mut turn,
        mut stt,
        tts,
        brain,
        probe_ms,
        fast_commit_ms,
        walking_hold_ms,
        hotwords_enabled,
        verbose,
    } = deps;

    let min_fast_samples = turn.min_fast_commit_samples;
    let confident_eot = turn.confident_eot_prob;

    let mut pcm_fifo: VecDeque<i16> = VecDeque::new();
    let mut pre_roll: VecDeque<Vec<i16>> = VecDeque::new();
    let mut captured: Vec<i16> = Vec::new();
    let mut speech_started = false;
    let mut in_speech = false;
    let mut consec_speech_frames = 0u8;
    let mut silence_ms = 0usize;
    let mut last_speech_end = 0usize;
    let mut probed = false;
    let mut rechecked = false;
    let mut hold_open = false;
    let mut extra_hold_ms = 0usize;
    let mut active_playback: Option<CancellationToken> = None;
    let mut seen_approvals: HashSet<String> = HashSet::new();
    let mut burst_tick = tokio::time::interval(std::time::Duration::from_millis(250));

    loop {
        tokio::select! {
            biased;
            _ = shutdown.cancelled() => break,
            Some(()) = call_started_rx.recv() => {
                // Clear stale audio/VAD buffers from any previous call or reconnect.
                pcm_fifo.clear();
                pre_roll.clear();
                captured.clear();
                speech_started = false;
                in_speech = false;
                consec_speech_frames = 0;
                silence_ms = 0;
                last_speech_end = 0;
                probed = false;
                rechecked = false;
                hold_open = false;
                extra_hold_ms = 0;
                seen_approvals.clear();
                vad.reset();

                let greeting = "PACE connected. Ready when you are.";
                if verbose {
                    eprintln!("[pace] call connected; synthesizing greeting");
                }
                let tok = shutdown.child_token();
                match tts.synthesize_wav(greeting, tok.clone()).await {
                    Ok(wav) if !wav.is_empty() => {
                        if let Some(prev) = active_playback.replace(tok.clone()) {
                            prev.cancel();
                        }
                        let _ = out_tx.send(OutboundTurn {
                            wav_bytes: wav,
                            spoken_text: greeting.to_string(),
                            cancel: tok,
                            companion_note: None,
                        });
                    }
                    Err(e) if verbose => eprintln!("[pace] greeting TTS error: {e}"),
                    _ => {}
                }
            }
            _ = burst_tick.tick() => {
                if !speech_started {
                    let pending_new = {
                        let reg = registry.lock().await;
                        reg.peek_approval().cloned().filter(|a| !seen_approvals.contains(&a.request_id))
                    };
                    if let Some(appr) = pending_new {
                        seen_approvals.insert(appr.request_id.clone());
                        let spoken = sanitize_spoken(&format!(
                            "Approval needed for {} in {}: {}. Say approve once or decline.",
                            appr.thread_title, appr.project_title, appr.command
                        ));
                        let tok = shutdown.child_token();
                        let wav = tts.synthesize_wav(&spoken, tok.clone()).await.unwrap_or_default();
                        if let Some(prev) = active_playback.replace(tok.clone()) {
                            prev.cancel();
                        }
                        let _ = out_tx.send(OutboundTurn {
                            wav_bytes: wav,
                            spoken_text: spoken,
                            cancel: tok,
                            companion_note: Some(CompanionNotice::Approval {
                                request_id: appr.request_id,
                                thread_title: appr.thread_title,
                                project_title: appr.project_title,
                                command: appr.command,
                            }),
                        });
                    }

                    let burst_msg = {
                        let mut reg = registry.lock().await;
                        if reg.burst_ready() {
                            reg.flush_burst_announcement()
                        } else {
                            None
                        }
                    };
                    if let Some(text) = burst_msg {
                        if verbose {
                            eprintln!("[pace] proactive burst: {text}");
                        }
                        let tok = shutdown.child_token();
                        let wav = tts.synthesize_wav(&text, tok.clone()).await.unwrap_or_default();
                        if let Some(prev) = active_playback.replace(tok.clone()) {
                            prev.cancel();
                        }
                        let _ = out_tx.send(OutboundTurn {
                            wav_bytes: wav,
                            spoken_text: text.clone(),
                            cancel: tok,
                            companion_note: Some(CompanionNotice::Status {
                                title: "Completed threads".to_string(),
                                body: text,
                            }),
                        });
                    }
                }
            }
            chunk = in_rx.recv() => {
                let Some(samples) = chunk else { break };
                pcm_fifo.extend(samples);
                while pcm_fifo.len() >= FRAME_SAMPLES {
                    let mut frame = Vec::with_capacity(FRAME_SAMPLES);
                    for _ in 0..FRAME_SAMPLES {
                        frame.push(pcm_fifo.pop_front().unwrap_or(0));
                    }
                    let Ok(prob) = vad.process_frame_30ms(&frame) else {
                        continue;
                    };
                    let is_speech = if in_speech { prob >= 0.35 } else { prob >= 0.55 };
                    if !speech_started {
                        pre_roll.push_back(frame);
                        if pre_roll.len() > 7 {
                            pre_roll.pop_front();
                        }
                        if is_speech {
                            consec_speech_frames = consec_speech_frames.saturating_add(1);
                        } else {
                            consec_speech_frames = 0;
                        }
                        if consec_speech_frames >= 2 {
                            consec_speech_frames = 0;
                            if verbose {
                                eprintln!("[pace] VAD speech start (prob={prob:.2})");
                            }
                            if let Some(prev) = active_playback.take() {
                                prev.cancel();
                            }
                            speech_started = true;
                            in_speech = true;
                            for pr in pre_roll.drain(..) {
                                captured.extend_from_slice(&pr);
                            }
                            last_speech_end = captured.len();
                            silence_ms = 0;
                            probed = false;
                            rechecked = false;
                            hold_open = false;
                            extra_hold_ms = 0;
                        }
                    } else {
                        captured.extend_from_slice(&frame);
                        if is_speech {
                            in_speech = true;
                            last_speech_end = captured.len();
                            silence_ms = 0;
                            probed = false;
                            rechecked = false;
                            hold_open = false;
                            extra_hold_ms = 0;
                        } else {
                            in_speech = false;
                            silence_ms += FRAME_MS;
                            if silence_ms >= probe_ms && !probed {
                                probed = true;
                                if let Ok((p, _)) = turn.predict_complete(&captured[..last_speech_end.min(captured.len())]) {
                                    hold_open = !(last_speech_end >= min_fast_samples && p >= confident_eot);
                                }
                            }
                            let limit_ms = if hold_open { walking_hold_ms } else { fast_commit_ms } + extra_hold_ms;
                            if silence_ms >= limit_ms {
                                if hold_open && !rechecked {
                                    rechecked = true;
                                    if let Ok((p, _)) = turn.predict_complete(&captured)
                                        && p < 0.50
                                    {
                                        extra_hold_ms = 500;
                                        continue;
                                    }
                                }
                                let end = (last_speech_end + 12 * FRAME_SAMPLES).min(captured.len());
                                let utt_raw = captured[..end].to_vec();
                                captured.clear();
                                speech_started = false;
                                in_speech = false;
                                vad.reset();
                                let dur_ms = utt_raw.len() / 16;
                                let (utt, rms, peak) = audio::normalize_pcm16_for_stt(&utt_raw);
                                if verbose {
                                    eprintln!(
                                        "[pace] VAD speech end ({dur_ms} ms audio, rms={rms:.4}, peak={peak})"
                                    );
                                }
                                if rms < 0.008 {
                                    if verbose {
                                        eprintln!(
                                            "[pace] ignored low-energy noise (dur={dur_ms} ms, rms={rms:.4}, peak={peak})"
                                        );
                                    }
                                    continue;
                                }

                                let uses_gem = matches!(stt, LiveStt::GeminiLiveBypass);
                                let hotwords = if hotwords_enabled {
                                    registry.lock().await.vocabulary_terms(60)
                                } else {
                                    Vec::new()
                                };
                                let t_stt = std::time::Instant::now();
                                let transcript_opt = if uses_gem {
                                    Some(String::new())
                                } else {
                                    match stt.transcribe(&utt, &hotwords).await {
                                        Ok(t) if is_intelligible_speech_transcript(&t) => {
                                            if verbose {
                                                eprintln!("[pace] STT done in {:.1} ms", t_stt.elapsed().as_secs_f64() * 1000.0);
                                            }
                                            Some(t)
                                        }
                                        Ok(t) if !t.trim().is_empty() => {
                                            if verbose {
                                                eprintln!("[pace] ignored non-speech transcript: {t:?}");
                                            }
                                            None
                                        }
                                        Ok(_) => {
                                            if verbose {
                                                eprintln!(
                                                    "[pace] STT empty transcript ({:.1} ms, dur={dur_ms} ms, peak={peak})",
                                                    t_stt.elapsed().as_secs_f64() * 1000.0
                                                );
                                            }
                                            if dur_ms >= 900 && rms >= 0.015 {
                                                let msg = "Sorry, I didn't catch that.";
                                                let tok = shutdown.child_token();
                                                if let Ok(wav) = tts.synthesize_wav(msg, tok.clone()).await
                                                    && !wav.is_empty()
                                                {
                                                    if let Some(prev) = active_playback.replace(tok.clone()) {
                                                        prev.cancel();
                                                    }
                                                    let _ = out_tx.send(OutboundTurn {
                                                        wav_bytes: wav,
                                                        spoken_text: msg.to_string(),
                                                        cancel: tok,
                                                        companion_note: None,
                                                    });
                                                }
                                            }
                                            None
                                        }
                                        Err(e) => {
                                            if verbose {
                                                eprintln!("[pace] STT error: {e}");
                                            }
                                            None
                                        }
                                    }
                                };
                                if let Some(transcript) = transcript_opt {
                                    if verbose {
                                        eprintln!("[pace] heard: {transcript:?}");
                                    }
                                    match brain.handle_turn(&transcript, Some(&utt), &registry, &backend).await {
                                        Ok(out) => {
                                            if verbose {
                                                eprintln!("[pace] reply: {:?}", out.reply_text);
                                            }
                                            let tok = shutdown.child_token();
                                            let wav_opt = match out.gemini_audio_wav {
                                                Some(w) => Some(w),
                                                None => tts.synthesize_wav(&out.reply_text, tok.clone()).await.ok(),
                                            };
                                            if let Some(wav) = wav_opt
                                                && !wav.is_empty()
                                            {
                                                if let Some(prev) = active_playback.replace(tok.clone()) {
                                                    prev.cancel();
                                                }
                                                let _ = out_tx.send(OutboundTurn {
                                                    wav_bytes: wav,
                                                    spoken_text: out.reply_text.clone(),
                                                    cancel: tok,
                                                    companion_note: Some(CompanionNotice::Status {
                                                        title: "PACE reply".to_string(),
                                                        body: out.reply_text,
                                                    }),
                                                });
                                            }
                                        }
                                        Err(e) if verbose => {
                                            eprintln!("[pace] brain error: {e}");
                                        }
                                        Err(_) => {}
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
    }
}

pub fn is_intelligible_speech_transcript(text: &str) -> bool {
    text.chars().any(|c| c.is_ascii_alphanumeric())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn filters_non_ascii_and_punctuation_hallucinations() {
        assert!(is_intelligible_speech_transcript("Hello."));
        assert!(is_intelligible_speech_transcript("List threads"));
        assert!(!is_intelligible_speech_transcript("嗯。"));
        assert!(!is_intelligible_speech_transcript("嗯嗯"));
        assert!(!is_intelligible_speech_transcript("..."));
        assert!(!is_intelligible_speech_transcript("   "));
    }
}
