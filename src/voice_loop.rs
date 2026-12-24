use crate::audio::{self, FRAME_MS, FRAME_SAMPLES};
use crate::backend::{
    AckPolicy, ApprovalPolicy, ConversationBackend, ConversationEvent, HydratedApproval,
    TurnOptions,
};
use crate::registry::{
    ApprovalDecision, RecentNotices, classify_approval_utterance, sanitize_spoken,
};
use crate::speech::{
    chunker::SmartClauseChunker,
    cloud::{CloudSttClient, CloudTtsClient},
    normalizer::{NormalizationProfile, normalize_for_tts},
    pcm_pipe::{PcmPipeWriter, PipeMediaSource, PlaybackTelemetry, warm_earcon_pcm16_le},
    stt::LocalSttEngine,
    t3_audio_cpp::T3AudioCppAdapter,
    tts::{PhononTtsSidecar, PocketTtsServer},
    turn::{BargeInAction, DuckAndVerifyGuard, SmartTurnDetector},
    vad::SileroVad,
};
use anyhow::Result;
use std::collections::{HashSet, VecDeque};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::{Mutex, mpsc, watch};
use tokio_util::sync::CancellationToken;

const EARCON_SILENCE_DELAY_MS: u64 = 350;

pub enum LiveStt {
    Local(Box<dyn LocalSttEngine>),
    Cloud(CloudSttClient),
    T3(Arc<T3AudioCppAdapter>),
}

impl LiveStt {
    pub async fn transcribe(&mut self, pcm16: &[i16], hotwords: &[String]) -> Result<String> {
        match self {
            LiveStt::Local(m) => Ok(m.transcribe(pcm16, hotwords)?.0),
            LiveStt::Cloud(c) => Ok(c.transcribe(pcm16, hotwords, None).await?.0),
            LiveStt::T3(t) => Ok(t.transcribe(pcm16, None).await?.0),
        }
    }
}

pub enum LiveTts {
    LocalPocket(PocketTtsServer),
    LocalPhonon(PhononTtsSidecar),
    Cloud(CloudTtsClient),
    T3(Arc<T3AudioCppAdapter>),
}

impl LiveTts {
    pub fn sample_rate(&self) -> u32 {
        match self {
            LiveTts::Cloud(c) => c.sample_rate(),
            LiveTts::LocalPocket(_) | LiveTts::LocalPhonon(_) | LiveTts::T3(_) => 24_000,
        }
    }

    pub fn normalization_profile(&self) -> NormalizationProfile {
        match self {
            LiveTts::LocalPocket(_) | LiveTts::LocalPhonon(_) | LiveTts::T3(_) => {
                NormalizationProfile::LocalPhonetic
            }
            LiveTts::Cloud(_) => NormalizationProfile::CloudSmart,
        }
    }

    pub async fn reap_if_idle(&self, max_idle: Duration) -> bool {
        match self {
            LiveTts::LocalPocket(s) => s.reap_if_idle(max_idle).await,
            _ => false,
        }
    }

    pub async fn synthesize_into_pipe(
        &self,
        text: &str,
        writer: &PcmPipeWriter,
        cancel: CancellationToken,
    ) -> Result<()> {
        match self {
            LiveTts::LocalPocket(s) => {
                let _ = s.synthesize_into_pipe(text, writer, cancel).await?;
            }
            LiveTts::LocalPhonon(s) => {
                let _ = s.synthesize_into_pipe(text, writer, cancel).await?;
            }
            LiveTts::Cloud(c) => {
                let _ = c.synthesize_into_pipe(text, writer, cancel).await?;
            }
            LiveTts::T3(t) => {
                let res = t.synthesize_streaming(text, cancel).await?;
                let mut unpacker = crate::speech::pcm_pipe::StreamingWavUnpacker::new(24_000);
                let mut pcm = Vec::new();
                unpacker.feed(&res.audio_bytes, |c| pcm.extend_from_slice(c));
                let _ = writer.push_pcm16_le_backpressured(&pcm).await;
            }
        }
        Ok(())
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
    pub sample_rate: u32,
    pub pipe_reader: PipeMediaSource,
    #[allow(dead_code)]
    pub spoken_text: String,
    pub cancel: CancellationToken,
    pub volume_rx: watch::Receiver<f32>,
    pub telemetry: Arc<PlaybackTelemetry>,
    pub companion_note_rx: tokio::sync::oneshot::Receiver<Option<CompanionNotice>>,
}

struct ActivePlayback {
    cancel: CancellationToken,
    volume_tx: watch::Sender<f32>,
    telemetry: Arc<PlaybackTelemetry>,
    pipe_writer: PcmPipeWriter,
}

impl ActivePlayback {
    fn hard_stop(&self) {
        self.pipe_writer.cancel_and_wake();
        self.cancel.cancel();
    }
}

struct QueuedProactive {
    spoken_text: String,
    notice: Option<CompanionNotice>,
}

pub struct VoicePipelineDeps {
    pub backend: Arc<dyn ConversationBackend>,
    pub vad: SileroVad,
    pub turn: SmartTurnDetector,
    pub stt: Arc<Mutex<LiveStt>>,
    pub tts: Arc<LiveTts>,
    pub approval_policy: ApprovalPolicy,
    pub ack_policy: AckPolicy,
    pub probe_ms: usize,
    pub fast_commit_ms: usize,
    pub walking_hold_ms: usize,
    pub hotwords_enabled: bool,
    pub verbose: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReflexContext {
    NormalTurn,
    BargeInInterrupt,
    #[allow(dead_code)]
    PendingApproval,
}

/// Stateless local reflex acknowledgment for opt-in `AckPolicy::ReflexAck`.
/// Skips greetings, cancel/stop words, pending approvals, and barge-in pivots.
pub fn plan_reflex_ack(utterance: &str, ctx: ReflexContext, turn_seq: u64) -> Option<&'static str> {
    if ctx == ReflexContext::PendingApproval {
        return None;
    }
    let clean = utterance.trim();
    if clean.is_empty() {
        return None;
    }
    let lower = clean.to_ascii_lowercase();
    let words: Vec<&str> = lower
        .split(|c: char| !c.is_ascii_alphanumeric() && c != '-' && c != '\'')
        .filter(|w| !w.is_empty())
        .collect();
    if words.is_empty() {
        return None;
    }

    if is_greeting_or_cancel(&words, &lower) {
        return None;
    }
    if ctx == ReflexContext::BargeInInterrupt
        && matches!(
            words[0],
            "actually" | "skip" | "wait" | "instead" | "nevermind" | "stop"
        )
    {
        return None;
    }

    let has = |targets: &[&str]| words.iter().any(|w| targets.contains(w));
    let pick = |choices: &'static [&'static str]| choices[(turn_seq as usize) % choices.len()];

    if has(&["start", "worktree", "launch", "create", "spin"]) {
        return Some(pick(&["Starting that now.", "On it, setting that up."]));
    }
    if has(&["tell", "send", "ask", "message", "notify"]) {
        return Some(pick(&[
            "Sending that over now.",
            "On it, passing that along.",
        ]));
    }
    if has(&["fail", "failed", "error", "deploy", "broken", "crash"]) {
        return Some(pick(&[
            "Checking the failure now.",
            "Looking into that error.",
        ]));
    }
    if has(&[
        "check",
        "status",
        "overview",
        "summarize",
        "diffs",
        "threads",
    ]) {
        return Some(pick(&["Checking that now.", "Pulling up the status."]));
    }
    if words.len() >= 3 {
        return Some(pick(&["On it.", "Checking now."]));
    }
    None
}

fn is_greeting_or_cancel(words: &[&str], lower: &str) -> bool {
    const STOP_WORDS: &[&str] = &["stop", "cancel", "abort", "quiet", "hush", "nevermind"];
    const GREETINGS: &[&str] = &["hi", "hello", "hey", "thanks", "thank", "bye", "goodbye"];
    if words.iter().any(|w| STOP_WORDS.contains(w)) && words.len() <= 5 {
        return true;
    }
    if lower.starts_with("never mind") && words.len() <= 4 {
        return true;
    }
    words.len() <= 2 && words.iter().all(|w| GREETINGS.contains(w))
}

pub fn is_pure_stop_command(transcript: &str) -> bool {
    let lower = transcript.trim().to_ascii_lowercase();
    let words: Vec<&str> = lower
        .split(|c: char| !c.is_ascii_alphanumeric() && c != '\'')
        .filter(|w| !w.is_empty())
        .collect();
    if words.is_empty() || words.len() > 4 {
        return false;
    }
    let joined = words.join(" ");
    matches!(
        joined.as_str(),
        "stop"
            | "cancel"
            | "abort"
            | "quiet"
            | "hush"
            | "never mind"
            | "nevermind"
            | "stop talking"
            | "cancel that"
            | "stop that"
            | "hold on"
    )
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ApprovalGateOutcome {
    PassThrough,
    NotifyOnlyIntercept {
        spoken: String,
    },
    RejectedFiller {
        spoken: String,
    },
    Execute {
        decision: &'static str,
        spoken: String,
    },
}

/// Pure host-side approval gate. Always intercepts approval/filler utterances locally
/// before the coordinator LLM ever sees them. Downgrades `voice_eligible == false`
/// approvals to `notify-only` even when `VoiceStrict` is configured.
pub fn evaluate_approval_gate(
    transcript: &str,
    pending: &HydratedApproval,
    policy: ApprovalPolicy,
) -> ApprovalGateOutcome {
    let cls = classify_approval_utterance(transcript);
    if cls == ApprovalDecision::NotApprovalIntent {
        return ApprovalGateOutcome::PassThrough;
    }

    let effective_strict = policy == ApprovalPolicy::VoiceStrict && pending.voice_eligible;
    if !effective_strict {
        let reason_note = if policy == ApprovalPolicy::VoiceStrict && !pending.voice_eligible {
            "That command is too long or unverified for voice approval."
        } else {
            "Voice approval is disabled."
        };
        return ApprovalGateOutcome::NotifyOnlyIntercept {
            spoken: sanitize_spoken(&format!(
                "{reason_note} Please review and approve {} in {} on Discord or T3.",
                pending.thread_title, pending.project_title
            )),
        };
    }

    match cls {
        ApprovalDecision::ApproveOnce => ApprovalGateOutcome::Execute {
            decision: "accept",
            spoken: sanitize_spoken(&format!(
                "Approved once for {} in {}.",
                pending.thread_title, pending.project_title
            )),
        },
        ApprovalDecision::Decline => ApprovalGateOutcome::Execute {
            decision: "decline",
            spoken: sanitize_spoken(&format!(
                "Declined command for {} in {}.",
                pending.thread_title, pending.project_title
            )),
        },
        ApprovalDecision::RejectedFiller => ApprovalGateOutcome::RejectedFiller {
            spoken: sanitize_spoken(&format!(
                "Please say approve once or decline explicitly for {} in {}.",
                pending.thread_title, pending.project_title
            )),
        },
        ApprovalDecision::NotApprovalIntent => ApprovalGateOutcome::PassThrough,
    }
}

pub fn format_approval_announcement(appr: &HydratedApproval, policy: ApprovalPolicy) -> String {
    let spoken_cmd = if appr.voice_eligible {
        appr.prompt.clone()
    } else if appr.prompt.chars().count() > 120 {
        format!(
            "{} (truncated)",
            appr.prompt.chars().take(120).collect::<String>()
        )
    } else {
        appr.prompt.clone()
    };
    if policy == ApprovalPolicy::VoiceStrict && appr.voice_eligible {
        sanitize_spoken(&format!(
            "Approval needed for {} in {}: {}. Say approve once or decline.",
            appr.thread_title, appr.project_title, spoken_cmd
        ))
    } else {
        sanitize_spoken(&format!(
            "Approval needed for {} in {}: {}. Review and approve on Discord or T3.",
            appr.thread_title, appr.project_title, spoken_cmd
        ))
    }
}

fn spawn_outbound_turn(
    shutdown: &CancellationToken,
    sample_rate: u32,
    initial_text: String,
    out_tx: &mpsc::UnboundedSender<OutboundTurn>,
    active_playback: &mut Option<ActivePlayback>,
) -> (
    ActivePlayback,
    tokio::sync::oneshot::Sender<Option<CompanionNotice>>,
) {
    if let Some(prev) = active_playback.take() {
        prev.hard_stop();
    }
    let cancel = shutdown.child_token();
    let (pipe_writer, pipe_reader, telemetry) = PipeMediaSource::pair(sample_rate, cancel.clone());
    let (volume_tx, volume_rx) = watch::channel(1.0_f32);
    let (note_tx, note_rx) = tokio::sync::oneshot::channel();
    let _ = out_tx.send(OutboundTurn {
        sample_rate,
        pipe_reader,
        spoken_text: initial_text,
        cancel: cancel.clone(),
        volume_rx,
        telemetry: telemetry.clone(),
        companion_note_rx: note_rx,
    });
    let active = ActivePlayback {
        cancel,
        volume_tx,
        telemetry,
        pipe_writer,
    };
    (active, note_tx)
}

fn speak_static_async(
    text: String,
    notice: Option<CompanionNotice>,
    tts: Arc<LiveTts>,
    shutdown: &CancellationToken,
    out_tx: &mpsc::UnboundedSender<OutboundTurn>,
    active_playback: &mut Option<ActivePlayback>,
) {
    let sr = tts.sample_rate();
    let profile = tts.normalization_profile();
    let (active, note_tx) =
        spawn_outbound_turn(shutdown, sr, text.clone(), out_tx, active_playback);
    let writer = active.pipe_writer.clone();
    let cancel = active.cancel.clone();
    *active_playback = Some(active);
    tokio::spawn(async move {
        let _ = note_tx.send(notice);
        let norm = normalize_for_tts(&text, profile);
        if !norm.is_empty() {
            let _ = tts.synthesize_into_pipe(&norm, &writer, cancel).await;
        }
        writer.finish();
    });
}

/// Non-blocking transport-agnostic VAD -> Smart Turn -> cancellable TurnWorker (STT ->
/// ConversationBackend -> SmartClauseChunker -> Normalizer -> TTS -> CancelAwarePcmPipe)
/// loop with Duck-and-Verify barge-in and host-side approval safety gate.
pub async fn run_voice_pipeline(
    deps: VoicePipelineDeps,
    shutdown: CancellationToken,
    mut in_rx: mpsc::UnboundedReceiver<Vec<i16>>,
    mut call_started_rx: mpsc::UnboundedReceiver<()>,
    out_tx: mpsc::UnboundedSender<OutboundTurn>,
) {
    let VoicePipelineDeps {
        backend,
        mut vad,
        mut turn,
        stt,
        tts,
        approval_policy,
        ack_policy,
        probe_ms,
        fast_commit_ms,
        walking_hold_ms,
        hotwords_enabled,
        verbose,
    } = deps;

    let min_fast_samples = turn.min_fast_commit_samples;
    let confident_eot = turn.confident_eot_prob;

    let mut backend_ev_rx = backend.subscribe_events();
    let mut hotwords: Vec<String> = backend.initial_vocabulary().await;
    let mut pending_approvals: VecDeque<HydratedApproval> =
        VecDeque::from(backend.pending_approvals().await);
    let mut seen_approvals: HashSet<String> = HashSet::new();
    let mut recent_notices = RecentNotices::new();
    let mut pending_proactive: VecDeque<QueuedProactive> = VecDeque::new();

    let mut pcm_fifo: VecDeque<i16> = VecDeque::new();
    let mut pre_roll: VecDeque<Vec<i16>> = VecDeque::new();
    let mut captured: Vec<i16> = Vec::new();
    let mut speech_started = false;
    let mut in_speech = false;
    let mut consec_speech_frames = 0u8;
    let mut silence_ms = 0usize;
    let mut last_speech_end = 0usize;
    let mut probe1_done = false;
    let mut rechecked = false;
    let mut commit_target_ms = walking_hold_ms;
    let mut was_barge_in = false;

    let mut active_playback: Option<ActivePlayback> = None;
    let mut active_worker: Option<CancellationToken> = None;
    let mut turn_seq: u64 = 0;
    let mut duck_guard = DuckAndVerifyGuard::default();
    let mut proactive_tick = tokio::time::interval(Duration::from_millis(250));
    let mut idle_reap_tick = tokio::time::interval(Duration::from_secs(60));

    loop {
        tokio::select! {
            biased;
            _ = shutdown.cancelled() => break,
            _ = idle_reap_tick.tick() => {
                if tts.reap_if_idle(Duration::from_secs(600)).await && verbose {
                    eprintln!("[pace] reaped idle local pocket-tts sidecar to free host RAM");
                }
            }
            Some(()) = call_started_rx.recv() => {
                pcm_fifo.clear();
                pre_roll.clear();
                captured.clear();
                speech_started = false;
                in_speech = false;
                consec_speech_frames = 0;
                silence_ms = 0;
                last_speech_end = 0;
                probe1_done = false;
                rechecked = false;
                commit_target_ms = walking_hold_ms;
                was_barge_in = false;
                seen_approvals.clear();
                pending_proactive.clear();
                duck_guard.reset();
                vad.reset();
                if let Some(prev_w) = active_worker.take() {
                    prev_w.cancel();
                }

                let greeting = "PACE connected. Ready when you are.".to_string();
                if verbose {
                    eprintln!("[pace] call connected; streaming greeting");
                }
                speak_static_async(greeting, None, tts.clone(), &shutdown, &out_tx, &mut active_playback);
            }
            ev_res = backend_ev_rx.recv() => {
                match ev_res {
                    Ok(ConversationEvent::VocabularyUpdated(terms)) => {
                        hotwords = terms;
                    }
                    Ok(ConversationEvent::ApprovalPending(appr)) => {
                        if !pending_approvals.iter().any(|a| a.request_id == appr.request_id) {
                            pending_approvals.push_back(appr.clone());
                        }
                        if seen_approvals.insert(appr.request_id.clone()) {
                            let spoken = format_approval_announcement(&appr, approval_policy);
                            recent_notices.record(spoken.clone());
                            let notice = CompanionNotice::Approval {
                                request_id: appr.request_id,
                                thread_title: appr.thread_title,
                                project_title: appr.project_title,
                                command: appr.prompt,
                            };
                            let playing_now = active_playback.as_ref().is_some_and(|p| {
                                p.telemetry.in_playback_or_echo_tail(220) && !p.cancel.is_cancelled()
                            });
                            if !speech_started && !playing_now {
                                speak_static_async(spoken, Some(notice), tts.clone(), &shutdown, &out_tx, &mut active_playback);
                            } else {
                                pending_proactive.push_back(QueuedProactive {
                                    spoken_text: spoken,
                                    notice: Some(notice),
                                });
                            }
                        }
                    }
                    Ok(ConversationEvent::ApprovalCleared { request_id }) => {
                        pending_approvals.retain(|a| a.request_id != request_id);
                    }
                    Ok(ConversationEvent::ProactiveBurst { summary, .. }) => {
                        recent_notices.record(summary.clone());
                        let notice = CompanionNotice::Status {
                            title: "Thread updates".to_string(),
                            body: summary.clone(),
                        };
                        let playing_now = active_playback.as_ref().is_some_and(|p| {
                            p.telemetry.in_playback_or_echo_tail(220) && !p.cancel.is_cancelled()
                        });
                        if !speech_started && !playing_now {
                            if verbose {
                                eprintln!("[pace] proactive burst: {summary}");
                            }
                            speak_static_async(summary, Some(notice), tts.clone(), &shutdown, &out_tx, &mut active_playback);
                        } else {
                            pending_proactive.push_back(QueuedProactive {
                                spoken_text: summary,
                                notice: Some(notice),
                            });
                        }
                    }
                    Ok(_) | Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {}
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                }
            }
            _ = proactive_tick.tick() => {
                if !speech_started {
                    let playing_now = active_playback.as_ref().is_some_and(|p| {
                        p.telemetry.in_playback_or_echo_tail(220) && !p.cancel.is_cancelled()
                    });
                    if !playing_now && let Some(item) = pending_proactive.pop_front() {
                        if verbose {
                            eprintln!("[pace] delivering queued notice: {:?}", item.spoken_text);
                        }
                        speak_static_async(
                            item.spoken_text,
                            item.notice,
                            tts.clone(),
                            &shutdown,
                            &out_tx,
                            &mut active_playback,
                        );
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

                    // Duck-and-Verify barge-in while bot audio is actively playing or within echo tail.
                    let playing_now = active_playback
                        .as_ref()
                        .is_some_and(|p| p.telemetry.in_playback_or_echo_tail(220) && !p.cancel.is_cancelled());
                    if playing_now {
                        pre_roll.push_back(frame);
                        if pre_roll.len() > 14 {
                            pre_roll.pop_front();
                        }
                        let rms = audio::pcm16_rms(pre_roll.back().map(Vec::as_slice).unwrap_or(&[]));
                        match duck_guard.on_playout_signal(prob, rms, FRAME_MS) {
                            BargeInAction::Duck { volume_pct } => {
                                if let Some(p) = active_playback.as_ref() {
                                    let v = volume_pct as f32 / 100.0;
                                    p.telemetry.set_volume(v);
                                    let _ = p.volume_tx.send(v);
                                }
                                if verbose {
                                    eprintln!("[pace] barge-in duck ({volume_pct}%)");
                                }
                                continue;
                            }
                            BargeInAction::ResumeFullVolume => {
                                if let Some(p) = active_playback.as_ref() {
                                    p.telemetry.set_volume(1.0);
                                    let _ = p.volume_tx.send(1.0);
                                }
                                if verbose {
                                    eprintln!("[pace] barge-in false alarm; restored 100% volume");
                                }
                                continue;
                            }
                            BargeInAction::HardStop => {
                                if let Some(p) = active_playback.take() {
                                    p.hard_stop();
                                }
                                if let Some(prev_w) = active_worker.take() {
                                    prev_w.cancel();
                                }
                                backend.suppress_active_output().await;
                                duck_guard.reset();
                                consec_speech_frames = 0;
                                speech_started = true;
                                in_speech = true;
                                was_barge_in = true;
                                captured.clear();
                                for pr in pre_roll.drain(..) {
                                    captured.extend_from_slice(&pr);
                                }
                                last_speech_end = captured.len();
                                silence_ms = 0;
                                probe1_done = false;
                                rechecked = false;
                                commit_target_ms = walking_hold_ms;
                                if verbose {
                                    eprintln!("[pace] barge-in hard stop; capturing interrupting turn");
                                }
                                continue;
                            }
                            BargeInAction::None => {
                                continue;
                            }
                        }
                    } else if duck_guard.is_ducked() {
                        duck_guard.reset();
                    }

                    let is_speech = if in_speech { prob >= 0.30 } else { prob >= 0.45 };
                    if !speech_started {
                        // Preserve 300 ms idle pre-roll (10 x 30 ms frames).
                        pre_roll.push_back(frame);
                        if pre_roll.len() > 10 {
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
                            if !playing_now
                                && let Some(prev) = active_playback.take()
                            {
                                prev.hard_stop();
                            }
                            speech_started = true;
                            in_speech = true;
                            was_barge_in = false;
                            for pr in pre_roll.drain(..) {
                                captured.extend_from_slice(&pr);
                            }
                            last_speech_end = captured.len();
                            silence_ms = 0;
                            probe1_done = false;
                            rechecked = false;
                            commit_target_ms = walking_hold_ms;
                        }
                    } else {
                        captured.extend_from_slice(&frame);
                        if is_speech {
                            in_speech = true;
                            last_speech_end = captured.len();
                            silence_ms = 0;
                            probe1_done = false;
                            rechecked = false;
                            commit_target_ms = walking_hold_ms;
                        } else {
                            in_speech = false;
                            silence_ms += FRAME_MS;
                            if silence_ms >= probe_ms && !probe1_done {
                                probe1_done = true;
                                let prefix = turn.probe_slice(&captured, last_speech_end);
                                if let Ok((p, _)) = turn.predict_complete(prefix) {
                                    commit_target_ms = if last_speech_end >= min_fast_samples
                                        && p >= confident_eot
                                    {
                                        fast_commit_ms
                                    } else {
                                        walking_hold_ms
                                    };
                                }
                            }

                            if silence_ms >= commit_target_ms {
                                if commit_target_ms >= walking_hold_ms && !rechecked {
                                    rechecked = true;
                                    if let Ok((p, _)) = turn.predict_complete(&captured)
                                        && p < 0.35
                                    {
                                        commit_target_ms += 400;
                                        continue;
                                    }
                                }
                                let end = (last_speech_end + 5 * FRAME_SAMPLES).min(captured.len());
                                let utt_raw = captured[..end].to_vec();
                                captured.clear();
                                speech_started = false;
                                in_speech = false;
                                let turn_barge_in = std::mem::take(&mut was_barge_in);
                                duck_guard.reset();
                                vad.reset();
                                let dur_ms = utt_raw.len() / 16;
                                let (utt, rms, peak) = audio::normalize_pcm16_for_stt(&utt_raw);
                                if verbose {
                                    eprintln!(
                                        "[pace] VAD speech end ({dur_ms} ms audio, rms={rms:.4}, peak={peak})"
                                    );
                                }
                                if rms < 0.008 {
                                    continue;
                                }

                                if let Some(prev_w) = active_worker.take() {
                                    prev_w.cancel();
                                }
                                let sr = tts.sample_rate();
                                let (active, note_tx) = spawn_outbound_turn(
                                    &shutdown,
                                    sr,
                                    String::new(),
                                    &out_tx,
                                    &mut active_playback,
                                );
                                let worker_cancel = active.cancel.clone();
                                let pipe_writer = active.pipe_writer.clone();
                                active_worker = Some(worker_cancel.clone());
                                active_playback = Some(active);

                                let stt_c = stt.clone();
                                let tts_c = tts.clone();
                                let backend_c = backend.clone();
                                let hw_c = if hotwords_enabled {
                                    hotwords.clone()
                                } else {
                                    Vec::new()
                                };
                                let pending_appr = pending_approvals.front().cloned();
                                let notices_c = recent_notices.take_unacked();
                                let seq = turn_seq;
                                turn_seq = turn_seq.wrapping_add(1);
                                tokio::spawn(async move {
                                    run_turn_worker(
                                        utt,
                                        dur_ms,
                                        rms,
                                        peak,
                                        hw_c,
                                        pending_appr,
                                        notices_c,
                                        turn_barge_in,
                                        approval_policy,
                                        ack_policy,
                                        verbose,
                                        seq,
                                        stt_c,
                                        tts_c,
                                        backend_c,
                                        pipe_writer,
                                        note_tx,
                                        worker_cancel,
                                    )
                                    .await;
                                });
                            }
                        }
                    }
                }
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn run_turn_worker(
    utt: Vec<i16>,
    dur_ms: usize,
    rms: f32,
    peak: i16,
    hotwords: Vec<String>,
    pending_approval: Option<HydratedApproval>,
    recent_notices: Vec<String>,
    was_barge_in: bool,
    approval_policy: ApprovalPolicy,
    ack_policy: AckPolicy,
    verbose: bool,
    turn_seq: u64,
    stt: Arc<Mutex<LiveStt>>,
    tts: Arc<LiveTts>,
    backend: Arc<dyn ConversationBackend>,
    pipe_writer: PcmPipeWriter,
    note_tx: tokio::sync::oneshot::Sender<Option<CompanionNotice>>,
    cancel: CancellationToken,
) {
    let t_stt = Instant::now();
    let res = tokio::select! {
        biased;
        _ = cancel.cancelled() => {
            let _ = note_tx.send(None);
            pipe_writer.cancel_and_wake();
            return;
        }
        r = async {
            let mut guard = stt.lock().await;
            guard.transcribe(&utt, &hotwords).await
        } => r,
    };
    if cancel.is_cancelled() {
        let _ = note_tx.send(None);
        pipe_writer.cancel_and_wake();
        return;
    }
    let transcript = match res {
        Ok(t) if is_intelligible_speech_transcript(&t) => {
            if verbose {
                eprintln!(
                    "[pace] STT done in {:.1} ms: {t:?}",
                    t_stt.elapsed().as_secs_f64() * 1000.0
                );
            }
            t
        }
        Ok(t) if !t.trim().is_empty() => {
            if verbose {
                eprintln!("[pace] ignored non-speech transcript: {t:?}");
            }
            let _ = note_tx.send(None);
            pipe_writer.finish();
            return;
        }
        Ok(_) => {
            if verbose {
                eprintln!(
                    "[pace] STT empty ({:.1} ms, dur={dur_ms} ms, peak={peak})",
                    t_stt.elapsed().as_secs_f64() * 1000.0
                );
            }
            let _ = note_tx.send(None);
            if dur_ms >= 900 && rms >= 0.015 {
                let norm =
                    normalize_for_tts("Sorry, I didn't catch that.", tts.normalization_profile());
                let _ = tts.synthesize_into_pipe(&norm, &pipe_writer, cancel).await;
            }
            pipe_writer.finish();
            return;
        }
        Err(e) => {
            if verbose {
                eprintln!("[pace] STT error: {e}");
            }
            let _ = note_tx.send(None);
            pipe_writer.finish();
            return;
        }
    };

    let sr = pipe_writer.sample_rate();
    let profile = tts.normalization_profile();

    // Local approval gate: ALWAYS runs when an approval is pending so approval/filler
    // utterances never leak to the coordinator LLM.
    if let Some(appr) = pending_approval {
        match evaluate_approval_gate(&transcript, &appr, approval_policy) {
            ApprovalGateOutcome::PassThrough => {}
            ApprovalGateOutcome::NotifyOnlyIntercept { spoken }
            | ApprovalGateOutcome::RejectedFiller { spoken } => {
                let _ = note_tx.send(None);
                let norm = normalize_for_tts(&spoken, profile);
                let _ = tts.synthesize_into_pipe(&norm, &pipe_writer, cancel).await;
                pipe_writer.finish();
                return;
            }
            ApprovalGateOutcome::Execute { decision, spoken } => {
                let reply = match backend
                    .respond_approval(&appr.thread_id, &appr.request_id, decision)
                    .await
                {
                    Ok(()) => spoken,
                    Err(e) => sanitize_spoken(&format!("Couldn't submit that approval: {e}")),
                };
                let _ = note_tx.send(Some(CompanionNotice::Status {
                    title: "Approval update".to_string(),
                    body: reply.clone(),
                }));
                let norm = normalize_for_tts(&reply, profile);
                let _ = tts.synthesize_into_pipe(&norm, &pipe_writer, cancel).await;
                pipe_writer.finish();
                return;
            }
        }
    }

    // Pure stop/cancel command after barge-in -> interrupt coordinator run and stay silent.
    if is_pure_stop_command(&transcript) {
        if let Err(e) = backend.interrupt("voice barge-in").await
            && verbose
        {
            eprintln!("[pace] interrupt error: {e}");
        }
        let _ = note_tx.send(None);
        pipe_writer.finish();
        return;
    }

    let delivery_intent = if was_barge_in { "steer" } else { "auto" };
    let reflex_ctx = if was_barge_in {
        ReflexContext::BargeInInterrupt
    } else {
        ReflexContext::NormalTurn
    };
    let reflex_ack = match ack_policy {
        AckPolicy::ReflexAck => plan_reflex_ack(&transcript, reflex_ctx, turn_seq),
        AckPolicy::Earcon | AckPolicy::None => None,
    };

    // Subscribe to backend events BEFORE dispatching so zero deltas can be missed.
    let mut ev_rx = backend.subscribe_events();
    let opts = TurnOptions {
        delivery_intent: delivery_intent.to_string(),
        already_acknowledged: reflex_ack.map(str::to_string),
        recent_notices,
    };

    let expected_gen = if let Some(ack_text) = reflex_ack {
        // Dispatch to coordinator in parallel while immediately speaking the reflex ack.
        let b_send = backend.clone();
        let tx_text = transcript.clone();
        let send_handle = tokio::spawn(async move { b_send.send_turn(&tx_text, opts).await });
        if verbose {
            eprintln!("[pace] reflex ack: {ack_text:?}");
        }
        let norm_ack = normalize_for_tts(ack_text, profile);
        if !norm_ack.is_empty() {
            let _ = tts
                .synthesize_into_pipe(&norm_ack, &pipe_writer, cancel.clone())
                .await;
        }
        if cancel.is_cancelled() {
            let _ = note_tx.send(None);
            pipe_writer.cancel_and_wake();
            return;
        }
        match send_handle.await {
            Ok(Ok(next_gen)) => next_gen,
            Ok(Err(e)) => {
                if verbose {
                    eprintln!("[pace] coordinator dispatch error: {e}");
                }
                let _ = note_tx.send(None);
                pipe_writer.finish();
                return;
            }
            Err(e) => {
                if verbose {
                    eprintln!("[pace] coordinator dispatch join error: {e}");
                }
                let _ = note_tx.send(None);
                pipe_writer.finish();
                return;
            }
        }
    } else {
        match backend.send_turn(&transcript, opts).await {
            Ok(next_gen) => next_gen,
            Err(e) => {
                if verbose {
                    eprintln!("[pace] coordinator dispatch error: {e}");
                }
                let _ = note_tx.send(None);
                pipe_writer.finish();
                return;
            }
        }
    };

    // Stream coordinator TextDeltas through SmartClauseChunker -> Normalizer -> TTS pipe.
    let (clause_tx, mut clause_rx) = mpsc::unbounded_channel::<String>();
    let (earcon_tx, mut earcon_rx) = mpsc::unbounded_channel::<()>();
    let tts_writer = pipe_writer.clone();
    let tts_cancel = cancel.clone();
    let tts_ref = tts.clone();

    let tts_worker = tokio::spawn(async move {
        let mut earcon_played = false;
        loop {
            tokio::select! {
                biased;
                _ = tts_cancel.cancelled() => break,
                Some(()) = earcon_rx.recv() => {
                    if !earcon_played {
                        earcon_played = true;
                        let _ = tts_writer.push_pcm16_le(warm_earcon_pcm16_le(sr));
                    }
                }
                maybe_clause = clause_rx.recv() => {
                    let Some(raw) = maybe_clause else { break };
                    let clean = sanitize_spoken(&raw);
                    let norm = normalize_for_tts(&clean, profile);
                    if norm.is_empty() {
                        continue;
                    }
                    if let Err(e) = tts_ref
                        .synthesize_into_pipe(&norm, &tts_writer, tts_cancel.clone())
                        .await
                        && verbose
                    {
                        eprintln!("[pace] TTS clause error: {e}");
                    }
                }
            }
        }
    });

    let mut chunker = SmartClauseChunker::new();
    let mut got_first_delta = false;
    let mut earcon_armed = ack_policy == AckPolicy::Earcon;
    let earcon_timer = tokio::time::sleep(Duration::from_millis(EARCON_SILENCE_DELAY_MS));
    tokio::pin!(earcon_timer);
    let mut flush_armed = false;
    let clause_flush_timer = tokio::time::sleep(Duration::from_millis(200));
    tokio::pin!(clause_flush_timer);

    let mut final_reply = String::new();
    loop {
        tokio::select! {
            biased;
            _ = cancel.cancelled() => break,
            _ = &mut earcon_timer, if earcon_armed && !got_first_delta => {
                earcon_armed = false;
                let _ = earcon_tx.send(());
            }
            _ = &mut clause_flush_timer, if flush_armed && chunker.has_pending() => {
                flush_armed = false;
                if let Some(tail) = chunker.flush_if_sentence_end() {
                    let _ = clause_tx.send(tail);
                }
            }
            ev = ev_rx.recv() => {
                match ev {
                    Ok(ConversationEvent::TextDelta {
                        turn_gen,
                        phase,
                        chunk,
                        done,
                    }) if turn_gen == expected_gen => {
                        if matches!(phase.as_str(), "reasoning" | "proposed_plan") {
                            continue;
                        }
                        got_first_delta = true;
                        earcon_armed = false;
                        if !chunk.is_empty() {
                            for clause in chunker.push_delta(&chunk) {
                                let _ = clause_tx.send(clause);
                            }
                        }
                        if done {
                            flush_armed = false;
                            if let Some(tail) = chunker.finish() {
                                let _ = clause_tx.send(tail);
                            }
                        } else if chunker.has_pending() {
                            flush_armed = true;
                            clause_flush_timer
                                .as_mut()
                                .reset(tokio::time::Instant::now() + Duration::from_millis(200));
                        } else {
                            flush_armed = false;
                        }
                    }
                    Ok(ConversationEvent::TurnComplete {
                        turn_gen,
                        full_text,
                    }) if turn_gen == expected_gen => {
                        if let Some(tail) = chunker.finish() {
                            let _ = clause_tx.send(tail);
                        }
                        final_reply = full_text;
                        break;
                    }
                    Ok(_) | Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {}
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                }
            }
        }
    }

    drop(clause_tx);
    drop(earcon_tx);
    let _ = tts_worker.await;

    if !cancel.is_cancelled() && !final_reply.is_empty() {
        let _ = note_tx.send(Some(CompanionNotice::Status {
            title: "PACE reply".to_string(),
            body: final_reply,
        }));
    } else {
        let _ = note_tx.send(None);
    }
    pipe_writer.finish();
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

    #[test]
    fn brief_cough_during_playout_never_hard_stops_while_sustained_voice_does() {
        let mut guard = DuckAndVerifyGuard::default();
        for _ in 0..5 {
            assert_ne!(
                guard.on_playout_signal(0.90, 0.04, FRAME_MS),
                BargeInAction::HardStop
            );
        }
        let mut resumed = false;
        for _ in 0..25 {
            if guard.on_playout_signal(0.05, 0.002, FRAME_MS) == BargeInAction::ResumeFullVolume {
                resumed = true;
            }
        }
        assert!(!resumed || !guard.is_ducked());

        let mut stopped = false;
        for _ in 0..10 {
            if guard.on_playout_signal(0.90, 0.04, FRAME_MS) == BargeInAction::HardStop {
                stopped = true;
            }
        }
        assert!(stopped);
    }

    #[test]
    fn plan_reflex_ack_handles_intents_and_skips_greetings_pivots_and_approvals() {
        assert_eq!(
            plan_reflex_ack("Check the auth thread", ReflexContext::NormalTurn, 0),
            Some("Checking that now.")
        );
        assert_eq!(
            plan_reflex_ack(
                "What failed in the deploy script?",
                ReflexContext::NormalTurn,
                0
            ),
            Some("Checking the failure now.")
        );
        assert_eq!(
            plan_reflex_ack(
                "Start a new worktree on api-server",
                ReflexContext::NormalTurn,
                0
            ),
            Some("Starting that now.")
        );
        assert_eq!(
            plan_reflex_ack("Tell frontend to rerun tests", ReflexContext::NormalTurn, 0),
            Some("Sending that over now.")
        );
        assert_eq!(plan_reflex_ack("Hey", ReflexContext::NormalTurn, 0), None);
        assert_eq!(
            plan_reflex_ack("Stop, cancel that", ReflexContext::NormalTurn, 0),
            None
        );
        assert_eq!(
            plan_reflex_ack(
                "Actually skip docs, just check api-server",
                ReflexContext::BargeInInterrupt,
                0
            ),
            None
        );
        assert_eq!(
            plan_reflex_ack(
                "Stop talking and just check api-server",
                ReflexContext::BargeInInterrupt,
                0
            ),
            None
        );
        assert_eq!(
            plan_reflex_ack("Approve once.", ReflexContext::PendingApproval, 0),
            None
        );
    }

    #[test]
    fn approval_gate_enforces_notify_only_voice_strict_and_long_command_downgrade() {
        let short_appr = HydratedApproval {
            thread_id: "thr-deploy".into(),
            thread_title: "Deploy Script".into(),
            project_title: "web-app".into(),
            request_id: "req-1".into(),
            prompt: "rm -rf dist && pnpm build".into(),
            reason: None,
            voice_eligible: true,
        };
        let long_appr = HydratedApproval {
            prompt: "x".repeat(200),
            voice_eligible: false,
            ..short_appr.clone()
        };

        // NotifyOnly intercepts "Approve once." locally instead of leaking to coordinator LLM.
        assert!(matches!(
            evaluate_approval_gate("Approve once.", &short_appr, ApprovalPolicy::NotifyOnly),
            ApprovalGateOutcome::NotifyOnlyIntercept { .. }
        ));
        // NotifyOnly lets real questions pass through to coordinator.
        assert_eq!(
            evaluate_approval_gate(
                "Okay, what does that command delete?",
                &short_appr,
                ApprovalPolicy::NotifyOnly
            ),
            ApprovalGateOutcome::PassThrough
        );

        // VoiceStrict approves explicit "Approve once.", declines negation, rejects filler.
        assert!(matches!(
            evaluate_approval_gate("Approve once.", &short_appr, ApprovalPolicy::VoiceStrict),
            ApprovalGateOutcome::Execute {
                decision: "accept",
                ..
            }
        ));
        assert!(matches!(
            evaluate_approval_gate(
                "Don't approve once",
                &short_appr,
                ApprovalPolicy::VoiceStrict
            ),
            ApprovalGateOutcome::Execute {
                decision: "decline",
                ..
            }
        ));
        assert!(matches!(
            evaluate_approval_gate(
                "Yeah, okay, uh-huh.",
                &short_appr,
                ApprovalPolicy::VoiceStrict
            ),
            ApprovalGateOutcome::RejectedFiller { .. }
        ));
        assert!(matches!(
            evaluate_approval_gate(
                "yeah approve once",
                &short_appr,
                ApprovalPolicy::VoiceStrict
            ),
            ApprovalGateOutcome::RejectedFiller { .. }
        ));

        // >160-char / unverified approval downgrades to NotifyOnly even under VoiceStrict.
        assert!(matches!(
            evaluate_approval_gate("Approve once.", &long_appr, ApprovalPolicy::VoiceStrict),
            ApprovalGateOutcome::NotifyOnlyIntercept { .. }
        ));
    }
}
