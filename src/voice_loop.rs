use crate::audio::{self, FRAME_MS, FRAME_SAMPLES};
use crate::backend::t3code::T3CodeDualBackend;
use crate::brain::VoiceBrain;
use crate::registry::{SessionRegistry, sanitize_spoken};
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
                brain.reset_conversation().await;

                let greeting = "PACE connected. Ready when you are.".to_string();
                if verbose {
                    eprintln!("[pace] call connected; streaming greeting");
                }
                speak_static_async(greeting, None, tts.clone(), &shutdown, &out_tx, &mut active_playback);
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
                                tokio::spawn(async move {
                                    run_turn_worker(
                                        utt,
                                        dur_ms,
                                        rms,
                                        peak,
                                        hotwords_enabled,
                                        verbose,
                                        stt_c,
                                        tts_c,
                                        brain_c,
                                        reg_c,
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
    hotwords_enabled: bool,
    verbose: bool,
    stt: Arc<Mutex<LiveStt>>,
    tts: Arc<LiveTts>,
    brain: VoiceBrain,
    registry: Arc<Mutex<SessionRegistry>>,
    backend: Arc<T3CodeDualBackend>,
    pipe_writer: PcmPipeWriter,
    note_tx: tokio::sync::oneshot::Sender<Option<CompanionNotice>>,
    cancel: CancellationToken,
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

    let (clause_tx, mut clause_rx) = mpsc::unbounded_channel::<String>();
    let (earcon_tx, mut earcon_rx) = mpsc::unbounded_channel::<()>();
    let sr = pipe_writer.sample_rate();
    let profile = tts.normalization_profile();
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
}
