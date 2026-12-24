use crate::audio::{self, FRAME_MS, FRAME_SAMPLES};
use crate::backend::t3code::T3CodeDualBackend;
use crate::brain::{VoiceBrain, is_list_threads_query};
use crate::registry::{
    ApprovalDecision, MatchResult, SessionRegistry, classify_approval_utterance, sanitize_spoken,
};
use crate::speech::{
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
    LocalPocket(PocketTtsServer),
    LocalPhonon(PhononTtsSidecar),
    Cloud(CloudTtsClient),
    T3(Arc<T3AudioCppAdapter>),
    GeminiLiveBypass,
}

impl LiveTts {
    pub fn sample_rate(&self) -> u32 {
        match self {
            LiveTts::Cloud(c) => c.sample_rate(),
            LiveTts::LocalPocket(_)
            | LiveTts::LocalPhonon(_)
            | LiveTts::T3(_)
            | LiveTts::GeminiLiveBypass => 24_000,
        }
    }

    pub fn normalization_profile(&self) -> NormalizationProfile {
        match self {
            LiveTts::LocalPocket(_) | LiveTts::LocalPhonon(_) | LiveTts::T3(_) => {
                NormalizationProfile::LocalPhonetic
            }
            LiveTts::Cloud(_) | LiveTts::GeminiLiveBypass => NormalizationProfile::CloudSmart,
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
            LiveTts::GeminiLiveBypass => {}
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

struct BackgroundFollowUp {
    spoken_text: String,
    notice: Option<CompanionNotice>,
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

pub struct VoicePipelineDeps {
    pub registry: Arc<Mutex<SessionRegistry>>,
    pub backend: Arc<T3CodeDualBackend>,
    pub vad: SileroVad,
    pub turn: SmartTurnDetector,
    pub stt: Arc<Mutex<LiveStt>>,
    pub tts: Arc<LiveTts>,
    pub brain: VoiceBrain,
    pub probe_ms: usize,
    pub fast_commit_ms: usize,
    pub walking_hold_ms: usize,
    pub hotwords_enabled: bool,
    pub verbose: bool,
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
        if !norm.is_empty() && !matches!(*tts, LiveTts::GeminiLiveBypass) {
            let _ = tts.synthesize_into_pipe(&norm, &writer, cancel).await;
        }
        writer.finish();
    });
}

/// Non-blocking transport-agnostic VAD -> Smart Turn -> cancellable TurnWorker (STT -> Brain SSE
/// -> SmartClauseChunker -> Normalizer -> TTS -> CancelAwarePcmPipe) loop with Duck-and-Verify barge-in.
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
        stt,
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
    let mut probe1_done = false;
    let mut rechecked = false;
    let mut commit_target_ms = walking_hold_ms;
    let mut active_playback: Option<ActivePlayback> = None;
    let mut active_worker: Option<CancellationToken> = None;
    let mut call_cancel = shutdown.child_token();
    let (bg_tx, mut bg_rx) = mpsc::unbounded_channel::<BackgroundFollowUp>();
    let mut pending_bg_followups: VecDeque<BackgroundFollowUp> = VecDeque::new();
    let mut turn_seq: u64 = 0;
    let mut duck_guard = DuckAndVerifyGuard::default();
    let mut seen_approvals: HashSet<String> = HashSet::new();
    let mut burst_tick = tokio::time::interval(Duration::from_millis(250));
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
                seen_approvals.clear();
                duck_guard.reset();
                vad.reset();
                if let Some(prev_w) = active_worker.take() {
                    prev_w.cancel();
                }
                call_cancel.cancel();
                call_cancel = shutdown.child_token();
                pending_bg_followups.clear();
                brain.reset_conversation().await;

                let greeting = "PACE connected. Ready when you are.".to_string();
                if verbose {
                    eprintln!("[pace] call connected; streaming greeting");
                }
                speak_static_async(greeting, None, tts.clone(), &shutdown, &out_tx, &mut active_playback);
            }
            Some(followup) = bg_rx.recv() => {
                let playing_now = active_playback
                    .as_ref()
                    .is_some_and(|p| p.telemetry.in_playback_or_echo_tail(220) && !p.cancel.is_cancelled());
                if !speech_started && !playing_now {
                    if verbose {
                        eprintln!("[pace] delivering background reply: {:?}", followup.spoken_text);
                    }
                    speak_static_async(
                        followup.spoken_text,
                        followup.notice,
                        tts.clone(),
                        &shutdown,
                        &out_tx,
                        &mut active_playback,
                    );
                } else {
                    pending_bg_followups.push_back(followup);
                }
            }
            _ = burst_tick.tick() => {
                if !speech_started {
                    let playing_now = active_playback
                        .as_ref()
                        .is_some_and(|p| p.telemetry.in_playback_or_echo_tail(220) && !p.cancel.is_cancelled());
                    if !playing_now && let Some(followup) = pending_bg_followups.pop_front() {
                        if verbose {
                            eprintln!("[pace] delivering queued background reply: {:?}", followup.spoken_text);
                        }
                        speak_static_async(
                            followup.spoken_text,
                            followup.notice,
                            tts.clone(),
                            &shutdown,
                            &out_tx,
                            &mut active_playback,
                        );
                        continue;
                    }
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
                        let notice = CompanionNotice::Approval {
                            request_id: appr.request_id,
                            thread_title: appr.thread_title,
                            project_title: appr.project_title,
                            command: appr.command,
                        };
                        speak_static_async(spoken, Some(notice), tts.clone(), &shutdown, &out_tx, &mut active_playback);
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
                        let notice = CompanionNotice::Status {
                            title: "Completed threads".to_string(),
                            body: text.clone(),
                        };
                        speak_static_async(text, Some(notice), tts.clone(), &shutdown, &out_tx, &mut active_playback);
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
                                    let played = p.telemetry.played_ms();
                                    let approx_total = p.telemetry.pushed_ms().max(played + 800);
                                    p.hard_stop();
                                    let b = brain.clone();
                                    tokio::spawn(async move {
                                        b.truncate_last_assistant_to_played_ms(played, approx_total).await;
                                    });
                                }
                                if let Some(prev_w) = active_worker.take() {
                                    prev_w.cancel();
                                }
                                duck_guard.reset();
                                consec_speech_frames = 0;
                                speech_started = true;
                                in_speech = true;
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
                                    eprintln!(
                                        "[pace] barge-in hard stop; capturing interrupting turn"
                                    );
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

                                // Cancel any superseded worker + playback and spawn one cancellable TurnWorker.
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
                                let brain_c = brain.clone();
                                let reg_c = registry.clone();
                                let backend_c = backend.clone();
                                let call_cancel_c = call_cancel.clone();
                                let bg_tx_c = bg_tx.clone();
                                let seq = turn_seq;
                                turn_seq = turn_seq.wrapping_add(1);
                                tokio::spawn(async move {
                                    run_turn_worker(
                                        utt,
                                        dur_ms,
                                        rms,
                                        peak,
                                        hotwords_enabled,
                                        verbose,
                                        seq,
                                        stt_c,
                                        tts_c,
                                        brain_c,
                                        reg_c,
                                        backend_c,
                                        pipe_writer,
                                        note_tx,
                                        worker_cancel,
                                        call_cancel_c,
                                        bg_tx_c,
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
    hotwords_enabled: bool,
    verbose: bool,
    turn_seq: u64,
    stt: Arc<Mutex<LiveStt>>,
    tts: Arc<LiveTts>,
    brain: VoiceBrain,
    registry: Arc<Mutex<SessionRegistry>>,
    backend: Arc<T3CodeDualBackend>,
    pipe_writer: PcmPipeWriter,
    note_tx: tokio::sync::oneshot::Sender<Option<CompanionNotice>>,
    cancel: CancellationToken,
    call_cancel: CancellationToken,
    bg_tx: mpsc::UnboundedSender<BackgroundFollowUp>,
) {
    let uses_gem = matches!(*stt.lock().await, LiveStt::GeminiLiveBypass);
    let hotwords = if hotwords_enabled {
        registry.lock().await.vocabulary_terms(60)
    } else {
        Vec::new()
    };

    let t_stt = Instant::now();
    let transcript = if uses_gem {
        String::new()
    } else {
        let res = {
            let mut guard = stt.lock().await;
            guard.transcribe(&utt, &hotwords).await
        };
        if cancel.is_cancelled() {
            pipe_writer.cancel_and_wake();
            return;
        }
        match res {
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
                    let msg = "Sorry, I didn't catch that.";
                    let norm = normalize_for_tts(msg, tts.normalization_profile());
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
        }
    };

    let ack_opt = if !uses_gem && brain.uses_llm() {
        let reg = registry.lock().await;
        plan_immediate_ack(&transcript, &reg, turn_seq)
    } else {
        None
    };

    let sr = pipe_writer.sample_rate();
    let profile = tts.normalization_profile();

    if let Some(ack_text) = ack_opt {
        let bg_cancel = call_cancel.child_token();
        let (bg_clause_tx, mut bg_clause_rx) = mpsc::unbounded_channel::<String>();
        let (bg_earcon_tx, _bg_earcon_rx) = mpsc::unbounded_channel::<()>();
        let bg_brain = brain.clone();
        let bg_transcript = transcript.clone();
        let bg_utt = utt.clone();
        let bg_reg = registry.clone();
        let bg_backend = backend.clone();
        let bg_cancel_task = bg_cancel.clone();
        let bg_ack = ack_text.clone();

        let bg_handle = tokio::spawn(async move {
            bg_brain
                .handle_turn_streaming(
                    &bg_transcript,
                    Some(&bg_utt),
                    &bg_reg,
                    &bg_backend,
                    bg_clause_tx,
                    bg_earcon_tx,
                    None,
                    bg_cancel_task,
                    Some(&bg_ack),
                )
                .await
        });

        if verbose {
            eprintln!("[pace] immediate ack: {ack_text:?}");
        }
        let norm_ack = normalize_for_tts(&ack_text, profile);
        if !norm_ack.is_empty() && !matches!(*tts, LiveTts::GeminiLiveBypass) {
            let _ = tts
                .synthesize_into_pipe(&norm_ack, &pipe_writer, cancel.clone())
                .await;
        }
        if cancel.is_cancelled() {
            bg_cancel.cancel();
            let _ = note_tx.send(None);
            pipe_writer.cancel_and_wake();
            return;
        }

        let first_clause_opt = tokio::select! {
            biased;
            _ = cancel.cancelled() => {
                bg_cancel.cancel();
                let _ = note_tx.send(None);
                pipe_writer.cancel_and_wake();
                return;
            }
            res = tokio::time::timeout(Duration::from_millis(350), bg_clause_rx.recv()) => {
                match res {
                    Ok(Some(c)) => Some(c),
                    _ => None,
                }
            }
        };

        if let Some(first_clause) = first_clause_opt {
            if verbose {
                eprintln!("[pace] fast-chained follow-up clause");
            }
            let pause_bytes = vec![0u8; (sr as usize * 180 / 1000) * 2];
            pipe_writer.push_pcm16_le(&pause_bytes);

            let norm_first = normalize_for_tts(&first_clause, profile);
            if !norm_first.is_empty()
                && let Err(e) = tts
                    .synthesize_into_pipe(&norm_first, &pipe_writer, cancel.clone())
                    .await
                && verbose
            {
                eprintln!("[pace] TTS clause error: {e}");
            }

            while !cancel.is_cancelled() {
                let next_clause = tokio::select! {
                    biased;
                    _ = cancel.cancelled() => break,
                    c = bg_clause_rx.recv() => c,
                };
                let Some(raw) = next_clause else { break };
                let norm = normalize_for_tts(&raw, profile);
                if norm.is_empty() {
                    continue;
                }
                if let Err(e) = tts
                    .synthesize_into_pipe(&norm, &pipe_writer, cancel.clone())
                    .await
                    && verbose
                {
                    eprintln!("[pace] TTS clause error: {e}");
                }
            }

            if cancel.is_cancelled() {
                bg_cancel.cancel();
                let _ = note_tx.send(None);
                pipe_writer.cancel_and_wake();
                return;
            }

            match bg_handle.await {
                Ok(Ok(out)) => {
                    if verbose {
                        eprintln!(
                            "[pace] reply (fast-chained, {:.0} ms ttft / {:.0} ms total): {:?}",
                            out.ttft_ms, out.brain_ms, out.reply_text
                        );
                    }
                    if !out.streamed_to_pipe && !out.streamed_clauses && !out.reply_text.is_empty()
                    {
                        let norm = normalize_for_tts(&out.reply_text, profile);
                        let _ = tts
                            .synthesize_into_pipe(&norm, &pipe_writer, cancel.clone())
                            .await;
                    }
                    let _ = note_tx.send(Some(CompanionNotice::Status {
                        title: "PACE reply".to_string(),
                        body: out.reply_text,
                    }));
                }
                Ok(Err(e)) => {
                    if verbose {
                        eprintln!("[pace] brain error: {e}");
                    }
                    let _ = note_tx.send(None);
                }
                Err(e) => {
                    if verbose {
                        eprintln!("[pace] brain task join error: {e}");
                    }
                    let _ = note_tx.send(None);
                }
            }
            pipe_writer.finish();
            return;
        }

        // Background-handoff path: detach bg_cancel from this ack turn so barge-in doesn't kill the check.
        drop(bg_clause_rx);
        if verbose {
            eprintln!("[pace] background-handoff for {transcript:?}");
        }
        let _ = note_tx.send(None);
        pipe_writer.finish();
        tokio::spawn(async move {
            let bg_res = tokio::select! {
                biased;
                _ = bg_cancel.cancelled() => return,
                r = bg_handle => r,
            };
            if bg_cancel.is_cancelled() {
                return;
            }
            match bg_res {
                Ok(Ok(out)) => {
                    let spoken = out.reply_text.trim().to_string();
                    if !spoken.is_empty() {
                        if verbose {
                            eprintln!(
                                "[pace] background reply ready ({:.0} ms ttft / {:.0} ms total): {spoken:?}",
                                out.ttft_ms, out.brain_ms
                            );
                        }
                        let _ = bg_tx.send(BackgroundFollowUp {
                            notice: Some(CompanionNotice::Status {
                                title: "PACE reply".to_string(),
                                body: spoken.clone(),
                            }),
                            spoken_text: spoken,
                        });
                    }
                }
                Ok(Err(e)) => {
                    if verbose {
                        eprintln!("[pace] background brain error: {e}");
                    }
                }
                Err(e) => {
                    if verbose {
                        eprintln!("[pace] background brain join error: {e}");
                    }
                }
            }
        });
        return;
    }

    let (clause_tx, mut clause_rx) = mpsc::unbounded_channel::<String>();
    let (earcon_tx, mut earcon_rx) = mpsc::unbounded_channel::<()>();
    let tts_task_writer = pipe_writer.clone();
    let tts_task_cancel = cancel.clone();
    let tts_task_ref = tts.clone();

    let tts_worker = tokio::spawn(async move {
        let mut earcon_played = false;
        loop {
            tokio::select! {
                biased;
                _ = tts_task_cancel.cancelled() => break,
                Some(()) = earcon_rx.recv() => {
                    if !earcon_played {
                        earcon_played = true;
                        let _ = tts_task_writer.push_pcm16_le(warm_earcon_pcm16_le(sr));
                    }
                }
                maybe_clause = clause_rx.recv() => {
                    let Some(raw) = maybe_clause else { break };
                    let norm = normalize_for_tts(&raw, profile);
                    if norm.is_empty() {
                        continue;
                    }
                    if let Err(e) = tts_task_ref
                        .synthesize_into_pipe(&norm, &tts_task_writer, tts_task_cancel.clone())
                        .await
                        && verbose
                    {
                        eprintln!("[pace] TTS clause error: {e}");
                    }
                }
            }
        }
    });

    let brain_res = brain
        .handle_turn_streaming(
            &transcript,
            Some(&utt),
            &registry,
            &backend,
            clause_tx,
            earcon_tx,
            Some(&pipe_writer),
            cancel.clone(),
            None,
        )
        .await;

    let _ = tts_worker.await;

    match brain_res {
        Ok(out) => {
            if verbose {
                eprintln!(
                    "[pace] reply ({:.0} ms ttft / {:.0} ms total): {:?}",
                    out.ttft_ms, out.brain_ms, out.reply_text
                );
            }
            if !out.streamed_to_pipe && !out.streamed_clauses && !out.reply_text.is_empty() {
                let norm = normalize_for_tts(&out.reply_text, profile);
                let _ = tts
                    .synthesize_into_pipe(&norm, &pipe_writer, cancel.clone())
                    .await;
            }
            let _ = note_tx.send(Some(CompanionNotice::Status {
                title: "PACE reply".to_string(),
                body: out.reply_text,
            }));
        }
        Err(e) => {
            if verbose {
                eprintln!("[pace] brain error: {e}");
            }
            let _ = note_tx.send(None);
        }
    }
    pipe_writer.finish();
}

pub fn plan_immediate_ack(
    transcript: &str,
    reg: &SessionRegistry,
    turn_seq: u64,
) -> Option<String> {
    if reg.peek_approval().is_some()
        && classify_approval_utterance(transcript) != ApprovalDecision::NotApprovalIntent
    {
        return None;
    }

    let low = transcript.trim().to_lowercase();
    let words: Vec<String> = low
        .split(|c: char| !c.is_ascii_alphanumeric() && c != '\'')
        .filter(|w| !w.is_empty())
        .map(str::to_string)
        .collect();
    if words.is_empty() {
        return None;
    }

    let joined = words.join(" ");
    if words.len() <= 3
        && matches!(
            joined.as_str(),
            "hi" | "hello"
                | "hey"
                | "yo"
                | "thanks"
                | "thank you"
                | "cool"
                | "ok"
                | "okay"
                | "got it"
                | "bye"
                | "stop"
                | "cancel"
                | "never mind"
                | "nevermind"
                | "wait"
                | "hold on"
                | "what"
                | "huh"
        )
    {
        return None;
    }

    let idx = turn_seq % 3;
    let phrase = if low.contains("worktree")
        || low.contains("work tree")
        || low.contains("start a new")
        || low.contains("launch")
        || low.contains("create a thread")
        || low.contains("new thread")
    {
        match idx {
            0 => "Sure, I'll start that thread now.".to_string(),
            1 => "On it, spinning up a new thread.".to_string(),
            _ => "Got it, setting up that new thread.".to_string(),
        }
    } else if low.starts_with("tell ")
        || low.starts_with("ask ")
        || low.starts_with("send ")
        || low.starts_with("tend ")
        || low.starts_with("queue ")
        || low.starts_with("message ")
        || low.starts_with("have ")
        || low.contains("tell the ")
        || low.contains("ask the ")
        || low.contains("send to ")
    {
        match reg.match_threads(&low) {
            MatchResult::Exact(t) => match idx {
                0 => format!("Sure, I'll pass that to {}.", t.title),
                1 => format!("On it, sending that to {}.", t.title),
                _ => format!("Got it, letting {} know now.", t.title),
            },
            _ => match idx {
                0 => "Sure, I'll pass that instruction along.".to_string(),
                1 => "On it, sending that update now.".to_string(),
                _ => "Got it, forwarding that now.".to_string(),
            },
        }
    } else if is_list_threads_query(&low)
        || (words.len() <= 5 && (low.contains("my thread") || low.contains("threads")))
    {
        match idx {
            0 => "Sure, pulling up your threads now.".to_string(),
            1 => "On it, checking what threads are running.".to_string(),
            _ => "Got it, grabbing your thread list.".to_string(),
        }
    } else if low.contains("fail")
        || low.contains("error")
        || low.contains("timeout")
        || low.contains("broken")
        || low.contains("crash")
        || low.contains("bug")
    {
        match idx {
            0 => "Sure, checking for any errors now.".to_string(),
            1 => "On it, looking into what failed.".to_string(),
            _ => "Got it, scanning for errors.".to_string(),
        }
    } else {
        match reg.match_threads(&low) {
            MatchResult::Exact(t) => match idx {
                0 => format!("Sure, checking {} now.", t.title),
                1 => format!("On it, looking at {}.", t.title),
                _ => format!("Got it, checking on {}.", t.title),
            },
            MatchResult::Ambiguous(cands) if cands.len() == 2 => match idx {
                0 => format!("Sure, checking {} and {}.", cands[0].title, cands[1].title),
                1 => format!(
                    "On it, looking at {} and {}.",
                    cands[0].title, cands[1].title
                ),
                _ => format!(
                    "Got it, checking both {} and {}.",
                    cands[0].title, cands[1].title
                ),
            },
            MatchResult::Ambiguous(_) => match idx {
                0 => "Sure, checking those matching threads now.".to_string(),
                1 => "On it, looking at the matching threads.".to_string(),
                _ => "Got it, checking those threads.".to_string(),
            },
            MatchResult::None if words.len() >= 3 => match idx {
                0 => "Sure, checking on that now.".to_string(),
                1 => "On it, give me a second.".to_string(),
                _ => "Got it, looking into that.".to_string(),
            },
            MatchResult::None => return None,
        }
    };

    Some(sanitize_spoken(&phrase))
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
        // 150 ms cough (5 x 30 ms frames): must never hard-stop.
        for _ in 0..5 {
            assert_ne!(
                guard.on_playout_signal(0.90, 0.04, FRAME_MS),
                BargeInAction::HardStop
            );
        }
        // Followed by 750 ms silence: resumes full volume.
        let mut resumed = false;
        for _ in 0..25 {
            if guard.on_playout_signal(0.05, 0.002, FRAME_MS) == BargeInAction::ResumeFullVolume {
                resumed = true;
            }
        }
        assert!(!resumed || !guard.is_ducked());

        // 300 ms sustained voice (10 x 30 ms frames): must hard-stop.
        let mut stopped = false;
        for _ in 0..10 {
            if guard.on_playout_signal(0.90, 0.04, FRAME_MS) == BargeInAction::HardStop {
                stopped = true;
            }
        }
        assert!(stopped);
    }

    fn sample_registry(with_pending_approval: bool) -> SessionRegistry {
        use crate::backend::{Project, ThreadInfo};
        use crate::registry::PendingApproval;
        let mut reg = SessionRegistry::new(2000);
        reg.projects.insert(
            "p1".to_string(),
            Project {
                id: "p1".to_string(),
                title: "api-server".to_string(),
                workspace_root: None,
            },
        );
        reg.projects.insert(
            "p2".to_string(),
            Project {
                id: "p2".to_string(),
                title: "web-app".to_string(),
                workspace_root: None,
            },
        );
        reg.threads.insert(
            "t1".to_string(),
            ThreadInfo {
                id: "t1".to_string(),
                project_id: "p1".to_string(),
                title: "Auth Middleware".to_string(),
                branch: Some("fix/auth-mw".to_string()),
                status: "running".to_string(),
                last_error: None,
                pending_runtime_request: None,
                latest_visible_message: None,
            },
        );
        reg.threads.insert(
            "t2".to_string(),
            ThreadInfo {
                id: "t2".to_string(),
                project_id: "p1".to_string(),
                title: "Auth Refresh".to_string(),
                branch: Some("fix/auth-refresh".to_string()),
                status: "running".to_string(),
                last_error: None,
                pending_runtime_request: None,
                latest_visible_message: None,
            },
        );
        reg.threads.insert(
            "t3".to_string(),
            ThreadInfo {
                id: "t3".to_string(),
                project_id: "p2".to_string(),
                title: "Frontend UI".to_string(),
                branch: Some("feat/frontend-ui".to_string()),
                status: "running".to_string(),
                last_error: None,
                pending_runtime_request: None,
                latest_visible_message: None,
            },
        );
        if with_pending_approval {
            reg.approval_queue.push_back(PendingApproval {
                request_id: "req-1".to_string(),
                thread_id: "t1".to_string(),
                thread_title: "Auth Middleware".to_string(),
                project_title: "api-server".to_string(),
                command: "npm test".to_string(),
            });
        }
        reg
    }

    #[test]
    fn plan_immediate_ack_handles_ambiguous_threads_sends_greetings_and_approvals() {
        let reg = sample_registry(false);
        let auth_ack = plan_immediate_ack("Check the auth thread", &reg, 0).unwrap();
        assert!(auth_ack.contains("Auth Middleware"));
        assert!(auth_ack.contains("Auth Refresh"));

        let send_ack = plan_immediate_ack(
            "Tell the frontend thread to rerun the button tests",
            &reg,
            1,
        )
        .unwrap();
        assert!(send_ack.contains("Frontend UI"));

        assert!(plan_immediate_ack("hi", &reg, 0).is_none());
        assert!(plan_immediate_ack("thank you!", &reg, 1).is_none());
        assert!(plan_immediate_ack("never mind", &reg, 2).is_none());

        let appr_reg = sample_registry(true);
        assert!(plan_immediate_ack("approve once", &appr_reg, 0).is_none());
        assert!(plan_immediate_ack("don't approve once", &appr_reg, 1).is_none());
        assert!(plan_immediate_ack("Check the auth thread", &appr_reg, 2).is_some());
    }
}
