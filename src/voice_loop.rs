use crate::audio;
use crate::backend::{
    AckPolicy, ApprovalPolicy, ConversationBackend, ConversationEvent, HydratedApproval,
    TurnOptions,
};
use crate::config::{HostDenoiserMode, ListeningConfig, ListeningMode};
use crate::registry::{
    ApprovalDecision, RecentNotices, classify_approval_utterance, format_thread_label,
    sanitize_spoken,
};
use crate::speech::{
    SpeakerVerdict,
    backchannel::{BackchannelDetector, BackchannelVerdict},
    chunker::SmartClauseChunker,
    cloud::{CloudSttClient, CloudTtsClient, SttTranscript},
    ddsd::{DdsdDecision, DdsdGate, DdsdInput},
    kws::{ECHO_TAIL_GUARD, WakeWindowState, WakeWindowStateMachine, Zipformer2Kws},
    normalizer::{NormalizationProfile, normalize_for_tts},
    pcm_pipe::{
        PcmPipeWriter, PipeMediaSource, PlaybackTelemetry, standby_earcon_pcm16_le,
        wake_earcon_pcm16_le, warm_earcon_pcm16_le,
    },
    speaker::{
        ENROLLMENT_MIN_VOICED_MS, SpeakerVerifier, VoiceprintProfile, cosine_similarity,
        evaluate_sv_score, should_drop_sv_before_stt,
    },
    stt::LocalSttEngine,
    t3_audio_cpp::T3AudioCppAdapter,
    tts::{PhononTtsSidecar, PocketTtsServer},
    turn::{BargeInAction, DuckAndVerifyGuard, SmartTurnDetector},
    vad::{
        IngressAudio, OnsetHysteresis, SILERO_CHUNK, SIREN_PEAK_BIN_CONC_MAX, SileroVad,
        VadStep512, evaluate_voiced_commit,
    },
};
use anyhow::{Result, anyhow};
use serde::Serialize;
use std::collections::{HashSet, VecDeque};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};
use tokio::sync::{Mutex, broadcast, mpsc, watch};
use tokio_util::sync::CancellationToken;

const EARCON_SILENCE_DELAY_MS: u64 = 350;
const STEP_MS: usize = 32; // 512 samples @ 16 kHz
const ENROLLMENT_CLIP_TARGET: usize = 5;

pub enum LiveStt {
    Local(Box<dyn LocalSttEngine>),
    Cloud(CloudSttClient),
    T3(Arc<T3AudioCppAdapter>),
}

impl LiveStt {
    pub async fn transcribe(
        &mut self,
        pcm16: &[i16],
        hotwords: &[String],
    ) -> Result<SttTranscript> {
        match self {
            LiveStt::Local(m) => {
                let (text, latency_ms) = m.transcribe(pcm16, hotwords)?;
                Ok(SttTranscript::simple(text, latency_ms, 0.0))
            }
            LiveStt::Cloud(c) => c.transcribe_detailed(pcm16, hotwords, None).await,
            LiveStt::T3(t) => {
                let (text, latency_ms, cost_usd) = t.transcribe(pcm16, None).await?;
                Ok(SttTranscript::simple(text, latency_ms, cost_usd))
            }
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

#[derive(Debug, Clone, Serialize)]
#[serde(tag = "event", content = "data")]
pub enum PipelineUiEvent {
    VoiceState {
        listening_state: String,
        mode: String,
        effective_mode: String,
        muted: bool,
        window_remaining_ms: Option<u64>,
    },
    Transcript {
        role: String,
        turn_id: u64,
        text: String,
        is_final: bool,
        stt_ms: Option<f64>,
        ttfa_ms: Option<f64>,
        ddsd_decision: Option<String>,
    },
    EnrollProgress {
        status: String,
        clip_index: usize,
        target_clips: usize,
        voiced_ms: Option<usize>,
        loo_mean: Option<f32>,
        t_base: Option<f32>,
        t_strict: Option<f32>,
        message: String,
    },
    ApprovalPending {
        request_id: String,
        thread_id: String,
        thread_title: String,
        project_title: String,
        command: String,
        voice_eligible: bool,
    },
    ApprovalCleared {
        request_id: String,
        resolution: String,
    },
    Notice {
        title: String,
        body: String,
    },
}

fn emit_ui(tx: &Option<broadcast::Sender<PipelineUiEvent>>, ev: PipelineUiEvent) {
    if let Some(tx) = tx {
        let _ = tx.send(ev);
    }
}

#[allow(clippy::large_enum_variant)]
pub enum PipelineControl {
    SetMode(ListeningMode),
    OpenActiveWindow,
    EnterStandby,
    SetMuted(bool),
    BargeInStop,
    CancelEnrollment,
    SetClientNsActive(bool),
    UpdateVoiceprint(Option<VoiceprintProfile>),
    StartEnrollment {
        profile: String,
        reply_tx: tokio::sync::oneshot::Sender<Result<VoiceprintProfile>>,
    },
    ReloadSpeech {
        stt: Option<Arc<Mutex<LiveStt>>>,
        tts: Option<Arc<LiveTts>>,
        ddsd: Arc<DdsdGate>,
        kws: Option<Zipformer2Kws>,
        speaker_verifier: Option<Arc<Mutex<SpeakerVerifier>>>,
        voiceprint: Option<VoiceprintProfile>,
        listening: ListeningConfig,
        ack_policy: AckPolicy,
        hotwords_enabled: bool,
        host_denoiser: HostDenoiserMode,
        vad: Option<SileroVad>,
        reply_tx: tokio::sync::oneshot::Sender<Result<()>>,
    },
    ReloadBackend {
        backend: Arc<dyn ConversationBackend>,
        approval_policy: ApprovalPolicy,
        reply_tx: tokio::sync::oneshot::Sender<Result<()>>,
    },
}

#[allow(dead_code)]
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

pub struct OutboundTurn {
    pub sample_rate: u32,
    pub pipe_reader: PipeMediaSource,
    #[allow(dead_code)]
    pub spoken_text: String,
    pub cancel: CancellationToken,
    pub volume_rx: watch::Receiver<f32>,
    pub telemetry: Arc<PlaybackTelemetry>,
    #[allow(dead_code)]
    pub companion_note_rx: tokio::sync::oneshot::Receiver<Option<CompanionNotice>>,
}

struct ActivePlayback {
    cancel: CancellationToken,
    volume_tx: watch::Sender<f32>,
    telemetry: Arc<PlaybackTelemetry>,
    pipe_writer: PcmPipeWriter,
    is_earcon: bool,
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
    is_approval: bool,
    thread_ids: Vec<String>,
}

async fn pop_deliverable_proactive(
    pending_proactive: &mut VecDeque<QueuedProactive>,
    recent_notices: &mut RecentNotices,
    backend: &dyn ConversationBackend,
    verbose: bool,
) -> Option<QueuedProactive> {
    while let Some(item) = pending_proactive.pop_front() {
        if !item.is_approval
            && !item.thread_ids.is_empty()
            && !backend.has_still_terminal_thread(&item.thread_ids).await
        {
            if verbose {
                eprintln!(
                    "[pace] dropping stale queued proactive notice for {:?}: no longer terminal",
                    item.thread_ids
                );
            }
            continue;
        }
        if !item.is_approval {
            recent_notices.record(item.spoken_text.clone());
        }
        return Some(item);
    }
    None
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
    pub host_denoiser: HostDenoiserMode,
    pub verbose: bool,
    pub listening: ListeningConfig,
    pub speaker_verifier: Option<Arc<Mutex<SpeakerVerifier>>>,
    pub voiceprint: Option<VoiceprintProfile>,
    pub backchannel: Option<BackchannelDetector>,
    pub kws: Option<Zipformer2Kws>,
    pub ddsd: Arc<DdsdGate>,
}

struct LiveEnrollmentState {
    profile: String,
    clips: Vec<Vec<i16>>,
    reply_tx: Option<tokio::sync::oneshot::Sender<Result<VoiceprintProfile>>>,
}

struct DialogState {
    mode: ListeningMode,
    effective_mode: ListeningMode,
    window: WakeWindowStateMachine,
    muted: bool,
    last_bot_utterance: Option<String>,
    last_bot_reply_at: Option<Instant>,
    voiceprint: Option<VoiceprintProfile>,
    enrollment: Option<LiveEnrollmentState>,
    warned_unenrolled: bool,
    active_playback_is_approval: bool,
    active_playback_started_at: Option<Instant>,
    last_bc_verdict: Option<BackchannelVerdict>,
    floor_take_streak: u8,
    barge_in_muted: bool,
}

impl DialogState {
    fn new(
        listening: &ListeningConfig,
        voiceprint: Option<VoiceprintProfile>,
        has_kws: bool,
    ) -> Self {
        let mode = listening.mode;
        let effective_mode = resolve_effective_mode(mode, voiceprint.is_some(), has_kws);
        let window = WakeWindowStateMachine::with_durations(
            Duration::from_millis(listening.active_window_ms),
            Duration::from_millis(listening.approval_window_ms),
            ECHO_TAIL_GUARD,
        );
        Self {
            mode,
            effective_mode,
            window,
            muted: false,
            last_bot_utterance: None,
            last_bot_reply_at: None,
            voiceprint,
            enrollment: None,
            warned_unenrolled: false,
            active_playback_is_approval: false,
            active_playback_started_at: None,
            last_bc_verdict: None,
            floor_take_streak: 0,
            barge_in_muted: false,
        }
    }

    fn update_window_durations(&mut self, listening: &ListeningConfig, now: Instant) {
        let prev_state = self.window.state();
        let was_tts = self.window.is_tts_playing();
        let mut next_window = WakeWindowStateMachine::with_durations(
            Duration::from_millis(listening.active_window_ms),
            Duration::from_millis(listening.approval_window_ms),
            ECHO_TAIL_GUARD,
        );
        if was_tts {
            next_window.on_tts_started();
        } else if let WakeWindowState::Active { is_approval, .. } = prev_state {
            next_window.open_active(now, is_approval);
        }
        self.window = next_window;
    }

    fn recompute_effective_mode(&mut self, has_kws: bool, verbose: bool) {
        self.effective_mode = resolve_effective_mode(self.mode, self.voiceprint.is_some(), has_kws);
        if self.mode == ListeningMode::VoiceprintSmart
            && self.voiceprint.is_none()
            && !self.warned_unenrolled
        {
            self.warned_unenrolled = true;
            eprintln!(
                "[pace] voiceprint-smart requested without an enrolled voiceprint; degrading to {} until enrolled (enroll in the PACE Android app or run `pace enroll`)",
                self.effective_mode
            );
        } else if verbose {
            eprintln!(
                "[pace] listening mode={} effective_mode={}",
                self.mode, self.effective_mode
            );
        }
    }
}

fn resolve_effective_mode(
    mode: ListeningMode,
    has_voiceprint: bool,
    has_kws: bool,
) -> ListeningMode {
    if mode == ListeningMode::VoiceprintSmart && !has_voiceprint {
        if has_kws {
            ListeningMode::WakeWindow
        } else {
            ListeningMode::OpenFiltered
        }
    } else {
        mode
    }
}

enum EvalOutcome {
    Approved {
        eval_cancel: CancellationToken,
        transcript: String,
        stt_ms: f64,
        sv_verdict: SpeakerVerdict,
        was_barge_in: bool,
        pending_approval: Option<HydratedApproval>,
    },
    PauseListening {
        eval_cancel: CancellationToken,
        transcript: Option<String>,
        stt_ms: Option<f64>,
    },
    SpeakDidntCatch {
        eval_cancel: CancellationToken,
    },
    Ignored {
        eval_cancel: CancellationToken,
        had_active_window: bool,
        notify_standby: bool,
        transcript: Option<String>,
        stt_ms: Option<f64>,
        ddsd_decision: Option<&'static str>,
    },
}

fn compute_denoiser_bypass(host_denoiser: HostDenoiserMode, client_ns_active: bool) -> bool {
    client_ns_active || host_denoiser == HostDenoiserMode::Off
}

trait PipelineVad: Send {
    fn process_ingress(&mut self, ingress: &IngressAudio) -> Result<Vec<VadStep512>>;
    fn reset(&mut self);
    fn noise_floor_rms(&self) -> f32;
    fn set_denoiser_bypass(&mut self, bypass: bool);
    fn replace_vad(&mut self, new_vad: SileroVad) {
        let _ = new_vad;
    }
}

impl PipelineVad for SileroVad {
    fn process_ingress(&mut self, ingress: &IngressAudio) -> Result<Vec<VadStep512>> {
        SileroVad::process_ingress(self, ingress)
    }

    fn reset(&mut self) {
        SileroVad::reset(self);
    }

    fn noise_floor_rms(&self) -> f32 {
        SileroVad::noise_floor_rms(self)
    }

    fn set_denoiser_bypass(&mut self, bypass: bool) {
        SileroVad::set_denoiser_bypass(self, bypass);
    }

    fn replace_vad(&mut self, new_vad: SileroVad) {
        *self = new_vad;
    }
}

trait PipelineTurnDetector: Send {
    fn min_fast_commit_samples(&self) -> usize;
    fn confident_eot_prob(&self) -> f32;
    fn probe_slice<'a>(&self, captured: &'a [i16], last_speech_end: usize) -> &'a [i16];
    fn predict_complete(&mut self, pcm16: &[i16]) -> Result<(f32, f64)>;
}

impl PipelineTurnDetector for SmartTurnDetector {
    fn min_fast_commit_samples(&self) -> usize {
        self.min_fast_commit_samples
    }

    fn confident_eot_prob(&self) -> f32 {
        self.confident_eot_prob
    }

    fn probe_slice<'a>(&self, captured: &'a [i16], last_speech_end: usize) -> &'a [i16] {
        SmartTurnDetector::probe_slice(self, captured, last_speech_end)
    }

    fn predict_complete(&mut self, pcm16: &[i16]) -> Result<(f32, f64)> {
        SmartTurnDetector::predict_complete(self, pcm16)
    }
}

struct CaptureState {
    pre_roll_steps: VecDeque<VadStep512>,
    kws_pre_roll: VecDeque<Vec<i16>>,
    kws_hangover_steps: usize,
    speech_steps: Vec<VadStep512>,
    captured: Vec<i16>,
    onset: OnsetHysteresis,
    speech_started: bool,
    in_speech: bool,
    silence_ms: usize,
    last_speech_end: usize,
    probe1_done: bool,
    rechecked: bool,
    commit_target_ms: usize,
    was_barge_in: bool,
    wake_hit_this_turn: bool,
    speech_onset_at: Option<Instant>,
}

impl CaptureState {
    fn new(walking_hold_ms: usize) -> Self {
        Self {
            pre_roll_steps: VecDeque::with_capacity(16),
            kws_pre_roll: VecDeque::with_capacity(12),
            kws_hangover_steps: 0,
            speech_steps: Vec::new(),
            captured: Vec::new(),
            onset: OnsetHysteresis::new(),
            speech_started: false,
            in_speech: false,
            silence_ms: 0,
            last_speech_end: 0,
            probe1_done: false,
            rechecked: false,
            commit_target_ms: walking_hold_ms,
            was_barge_in: false,
            wake_hit_this_turn: false,
            speech_onset_at: None,
        }
    }

    fn reset(&mut self, walking_hold_ms: usize) {
        self.pre_roll_steps.clear();
        self.kws_pre_roll.clear();
        self.kws_hangover_steps = 0;
        self.speech_steps.clear();
        self.captured.clear();
        self.onset.reset();
        self.speech_started = false;
        self.in_speech = false;
        self.silence_ms = 0;
        self.last_speech_end = 0;
        self.probe1_done = false;
        self.rechecked = false;
        self.commit_target_ms = walking_hold_ms;
        self.was_barge_in = false;
        self.wake_hit_this_turn = false;
        self.speech_onset_at = None;
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct VoiceStateKey {
    listening_state: &'static str,
    mode: ListeningMode,
    effective_mode: ListeningMode,
    muted: bool,
}

#[derive(Default)]
struct VoiceStateTracker {
    last: Option<VoiceStateKey>,
}

impl VoiceStateTracker {
    #[allow(clippy::too_many_arguments)]
    fn maybe_emit(
        &mut self,
        tx: &Option<broadcast::Sender<PipelineUiEvent>>,
        dialog: &DialogState,
        active_playback: &Option<ActivePlayback>,
        active_eval_worker: &Option<CancellationToken>,
        speech_started: bool,
        now: Instant,
        force: bool,
    ) {
        let listening_state = if dialog.muted {
            "muted"
        } else if dialog.enrollment.is_some() {
            "enrolling"
        } else if !dialog.barge_in_muted && is_bot_audio_actively_speaking(active_playback) {
            "speaking"
        } else if !dialog.barge_in_muted
            && (is_bot_reply_active(active_playback) || active_eval_worker.is_some())
        {
            "thinking"
        } else if speech_started {
            "listening"
        } else if active_eval_worker.is_some() {
            "thinking"
        } else {
            match dialog.window.state() {
                WakeWindowState::Active { .. } => "active",
                WakeWindowState::SoftMuted { .. } => "soft_muted",
                WakeWindowState::Standby => "standby",
            }
        };

        let key = VoiceStateKey {
            listening_state,
            mode: dialog.mode,
            effective_mode: dialog.effective_mode,
            muted: dialog.muted,
        };

        if !force && self.last.as_ref() == Some(&key) {
            return;
        }
        self.last = Some(key);

        let window_remaining_ms = match dialog.window.state() {
            WakeWindowState::Active { expires_at, .. } => {
                Some(expires_at.saturating_duration_since(now).as_millis() as u64)
            }
            WakeWindowState::SoftMuted { until } => {
                Some(until.saturating_duration_since(now).as_millis() as u64)
            }
            WakeWindowState::Standby => None,
        };

        emit_ui(
            tx,
            PipelineUiEvent::VoiceState {
                listening_state: listening_state.to_string(),
                mode: dialog.mode.to_string(),
                effective_mode: dialog.effective_mode.to_string(),
                muted: dialog.muted,
                window_remaining_ms,
            },
        );
    }
}

fn cancel_enrollment(
    dialog: &mut DialogState,
    ui_event_tx: &Option<broadcast::Sender<PipelineUiEvent>>,
) {
    let clip_index = if let Some(enr) = dialog.enrollment.take() {
        if let Some(tx) = enr.reply_tx {
            let _ = tx.send(Err(anyhow!("Enrollment cancelled")));
        }
        enr.clips.len()
    } else {
        0
    };
    emit_ui(
        ui_event_tx,
        PipelineUiEvent::EnrollProgress {
            status: "cancelled".to_string(),
            clip_index,
            target_clips: ENROLLMENT_CLIP_TARGET,
            voiced_ms: None,
            loo_mean: None,
            t_base: None,
            t_strict: None,
            message: "Voice enrollment cancelled.".to_string(),
        },
    );
}

fn elapsed_since_bot_reply_at(
    last_bot_reply_at: Option<Instant>,
    reference_at: Instant,
) -> Option<f32> {
    last_bot_reply_at.map(|t| reference_at.saturating_duration_since(t).as_secs_f32())
}

fn should_play_standby_chime_on_expiry(
    was_active: bool,
    transitioned: bool,
    effective_mode: ListeningMode,
    enrolling: bool,
) -> bool {
    was_active && transitioned && effective_mode == ListeningMode::WakeWindow && !enrolling
}

struct EnrollmentFinished {
    result: Result<VoiceprintProfile>,
    reply_tx: Option<tokio::sync::oneshot::Sender<Result<VoiceprintProfile>>>,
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
    evaluate_approval_gate_for_speaker(
        transcript,
        pending,
        policy,
        false,
        SpeakerVerdict::Unenrolled,
    )
}

/// Speaker-aware host-side approval gate: whenever a voiceprint is enrolled (`has_voiceprint`),
/// `ApprovalPolicy::VoiceStrict` strictly requires `SpeakerVerdict::VerifiedOwner`, downgrading
/// `Uncertain` or `RejectedBystander` to `NotifyOnlyIntercept`.
pub fn evaluate_approval_gate_for_speaker(
    transcript: &str,
    pending: &HydratedApproval,
    policy: ApprovalPolicy,
    has_voiceprint: bool,
    sv_verdict: SpeakerVerdict,
) -> ApprovalGateOutcome {
    let cls = classify_approval_utterance(transcript);
    if cls == ApprovalDecision::NotApprovalIntent {
        return ApprovalGateOutcome::PassThrough;
    }

    let speaker_ok = !has_voiceprint || sv_verdict == SpeakerVerdict::VerifiedOwner;
    let effective_strict =
        policy == ApprovalPolicy::VoiceStrict && pending.voice_eligible && speaker_ok;
    let target = format_thread_label(&pending.thread_title, &pending.project_title);
    if !effective_strict {
        let reason_note = if policy == ApprovalPolicy::VoiceStrict && !speaker_ok {
            "Speaker voiceprint was not verified for voice approval."
        } else if policy == ApprovalPolicy::VoiceStrict && !pending.voice_eligible {
            "That command is too long or unverified for voice approval."
        } else {
            "Voice approval is disabled."
        };
        return ApprovalGateOutcome::NotifyOnlyIntercept {
            spoken: sanitize_spoken(&format!(
                "{reason_note} Please review and approve {target} in the PACE app or T3."
            )),
        };
    }

    match cls {
        ApprovalDecision::ApproveOnce => ApprovalGateOutcome::Execute {
            decision: "accept",
            spoken: sanitize_spoken(&format!("Approved once for {target}.")),
        },
        ApprovalDecision::Decline => ApprovalGateOutcome::Execute {
            decision: "decline",
            spoken: sanitize_spoken(&format!("Declined command for {target}.")),
        },
        ApprovalDecision::RejectedFiller => ApprovalGateOutcome::RejectedFiller {
            spoken: sanitize_spoken(&format!(
                "Please say approve once or decline explicitly for {target}."
            )),
        },
        ApprovalDecision::NotApprovalIntent => ApprovalGateOutcome::PassThrough,
    }
}

pub fn format_approval_announcement(appr: &HydratedApproval, policy: ApprovalPolicy) -> String {
    let target = format_thread_label(&appr.thread_title, &appr.project_title);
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
            "Approval needed for {target}: {spoken_cmd}. Say approve once or decline."
        ))
    } else {
        sanitize_spoken(&format!(
            "Approval needed for {target}: {spoken_cmd}. Review and approve in the PACE app or T3."
        ))
    }
}

const BARGE_IN_FLOOR_TAKE_DUCK_STREAK: u8 = 2;
const BARGE_IN_FLOOR_TAKE_STOP_STREAK: u8 = 4;
const BARGE_IN_QUALIFIED_VAD_FLOOR: f32 = 0.55;
const BARGE_IN_QUALIFIED_SNR_DB: f32 = 5.5;
const BARGE_IN_QUALIFIED_SFM_MAX: f32 = 0.45;
const BARGE_IN_BC_VAD_FLOOR: f32 = 0.55;

fn is_any_playing(active_playback: &Option<ActivePlayback>) -> bool {
    active_playback.as_ref().is_some_and(|p| {
        !p.cancel.is_cancelled()
            && (!p.pipe_writer.is_finished() || p.telemetry.in_playback_or_echo_tail(220))
    })
}

/// True while a non-earcon reply turn is still alive (thinking, streaming, or in echo tail).
fn is_bot_reply_active(active_playback: &Option<ActivePlayback>) -> bool {
    active_playback.as_ref().is_some_and(|p| {
        !p.is_earcon
            && !p.cancel.is_cancelled()
            && (!p.pipe_writer.is_finished() || p.telemetry.in_playback_or_echo_tail(220))
    })
}

/// True strictly while real synthesized TTS speech (not an earcon or silent tool-call wait)
/// is actively playing out or within its 220 ms acoustic echo tail.
fn is_bot_audio_actively_speaking(active_playback: &Option<ActivePlayback>) -> bool {
    active_playback.as_ref().is_some_and(|p| {
        !p.is_earcon && !p.cancel.is_cancelled() && p.telemetry.in_speech_playback_or_echo_tail(220)
    })
}

fn is_qualified_barge_in_step(
    step: &VadStep512,
    duck_guard: &DuckAndVerifyGuard,
    noise_floor_rms: f32,
) -> bool {
    let effective_rms_floor = duck_guard.rms_floor.max(noise_floor_rms.max(0.0) * 2.5);
    !step.is_dtx_zero
        && step.prob >= BARGE_IN_QUALIFIED_VAD_FLOOR
        && step.rms >= effective_rms_floor
        && step.snr_db >= BARGE_IN_QUALIFIED_SNR_DB
        && step.sfm < BARGE_IN_QUALIFIED_SFM_MAX
        && step.peak_bin_conc <= SIREN_PEAK_BIN_CONC_MAX
}

/// Evaluates one 32 ms playout step against `DuckAndVerifyGuard` and `BackchannelDetector`.
/// Ensures single-frame glitches, DTX zeros, and narrowband chimes (`conc > 0.82`) never
/// trigger a barge-in hard stop.
fn evaluate_barge_in_step(
    step: &VadStep512,
    duck_guard: &mut DuckAndVerifyGuard,
    noise_floor_rms: f32,
    bc_verdict: Option<BackchannelVerdict>,
    floor_take_streak: &mut u8,
    floor_take_threshold: f32,
    backchannel_threshold: f32,
) -> (BargeInAction, bool) {
    let qualified = is_qualified_barge_in_step(step, duck_guard, noise_floor_rms);
    let guard_prob = if step.is_dtx_zero || step.peak_bin_conc > SIREN_PEAK_BIN_CONC_MAX {
        0.0
    } else {
        step.prob
    };
    let raw_action =
        duck_guard.on_playout_signal_adaptive(guard_prob, step.rms, noise_floor_rms, STEP_MS);

    let suppress_for_backchannel = bc_verdict.is_some_and(|bc| {
        bc.p_backchannel >= backchannel_threshold && bc.p_floor_take < floor_take_threshold
    });
    let bc_says_floor_take = bc_verdict.is_some_and(|bc| {
        bc.p_floor_take >= floor_take_threshold && bc.vad_prob >= BARGE_IN_BC_VAD_FLOOR
    });

    if qualified && bc_says_floor_take {
        *floor_take_streak = floor_take_streak.saturating_add(1);
    } else {
        *floor_take_streak = 0;
    }

    if *floor_take_streak >= BARGE_IN_FLOOR_TAKE_STOP_STREAK {
        (BargeInAction::HardStop, false)
    } else if *floor_take_streak >= BARGE_IN_FLOOR_TAKE_DUCK_STREAK
        && raw_action == BargeInAction::None
    {
        (duck_guard.trigger_duck(), false)
    } else if suppress_for_backchannel
        && matches!(
            raw_action,
            BargeInAction::Duck { .. } | BargeInAction::HardStop
        )
    {
        duck_guard.reset();
        *floor_take_streak = 0;
        (BargeInAction::None, true)
    } else {
        (raw_action, false)
    }
}

fn restore_barge_in_mute_if_active(
    dialog: &mut DialogState,
    active_playback: &Option<ActivePlayback>,
    verbose: bool,
) {
    if !dialog.barge_in_muted {
        return;
    }
    dialog.barge_in_muted = false;
    if let Some(p) = active_playback.as_ref()
        && !p.cancel.is_cancelled()
    {
        p.telemetry.set_volume(1.0);
        let _ = p.volume_tx.send(1.0);
        if verbose {
            eprintln!("[pace] barge-in false alarm discarded; restored reply playback");
        }
    }
}

fn spawn_outbound_turn(
    shutdown: &CancellationToken,
    sample_rate: u32,
    initial_text: String,
    is_earcon: bool,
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
        is_earcon,
    };
    (active, note_tx)
}

fn play_earcon_if_idle(
    pcm16_le: Vec<u8>,
    sample_rate: u32,
    shutdown: &CancellationToken,
    out_tx: &mpsc::UnboundedSender<OutboundTurn>,
    active_playback: &mut Option<ActivePlayback>,
) {
    if is_any_playing(active_playback) || pcm16_le.is_empty() {
        return;
    }
    let (active, note_tx) = spawn_outbound_turn(
        shutdown,
        sample_rate,
        String::new(),
        true,
        out_tx,
        active_playback,
    );
    let _ = note_tx.send(None);
    let _ = active.pipe_writer.push_pcm16_le(&pcm16_le);
    active.pipe_writer.finish();
    *active_playback = Some(active);
}

#[allow(clippy::too_many_arguments)]
fn speak_static_async(
    text: String,
    notice: Option<CompanionNotice>,
    is_approval: bool,
    tts: Arc<LiveTts>,
    shutdown: &CancellationToken,
    out_tx: &mpsc::UnboundedSender<OutboundTurn>,
    active_playback: &mut Option<ActivePlayback>,
    dialog: &mut DialogState,
    backchannel: &mut Option<BackchannelDetector>,
    ui_event_tx: &Option<broadcast::Sender<PipelineUiEvent>>,
) {
    if let Some(CompanionNotice::Status {
        ref title,
        ref body,
    }) = notice
    {
        emit_ui(
            ui_event_tx,
            PipelineUiEvent::Notice {
                title: title.clone(),
                body: body.clone(),
            },
        );
    }
    if !text.trim().is_empty() {
        emit_ui(
            ui_event_tx,
            PipelineUiEvent::Transcript {
                role: "status".to_string(),
                turn_id: 0,
                text: text.clone(),
                is_final: true,
                stt_ms: None,
                ttfa_ms: None,
                ddsd_decision: None,
            },
        );
    }
    let sr = tts.sample_rate();
    let profile = tts.normalization_profile();
    let (active, note_tx) =
        spawn_outbound_turn(shutdown, sr, text.clone(), false, out_tx, active_playback);
    dialog.window.on_tts_started();
    dialog.active_playback_is_approval = is_approval;
    dialog.active_playback_started_at = None;
    dialog.last_bc_verdict = None;
    dialog.floor_take_streak = 0;
    dialog.barge_in_muted = false;
    dialog.last_bot_utterance = Some(text.clone());
    dialog.last_bot_reply_at = Some(Instant::now());
    if let Some(bc) = backchannel.as_mut() {
        bc.reset();
    }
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

fn sync_window_playback_finished(
    dialog: &mut DialogState,
    active_playback: &Option<ActivePlayback>,
) {
    if dialog.window.is_tts_playing() && !is_bot_reply_active(active_playback) {
        let now = Instant::now();
        dialog
            .window
            .on_tts_finished(now, dialog.active_playback_is_approval);
        dialog.last_bot_reply_at = Some(now);
        dialog.active_playback_is_approval = false;
        dialog.active_playback_started_at = None;
        dialog.floor_take_streak = 0;
        dialog.barge_in_muted = false;
    }
}

fn tick_window_and_chime(
    dialog: &mut DialogState,
    now: Instant,
    tts: &LiveTts,
    shutdown: &CancellationToken,
    out_tx: &mpsc::UnboundedSender<OutboundTurn>,
    active_playback: &mut Option<ActivePlayback>,
) {
    let was_active = matches!(dialog.window.state(), WakeWindowState::Active { .. });
    let transitioned = dialog.window.tick(now);
    if should_play_standby_chime_on_expiry(
        was_active,
        transitioned,
        dialog.effective_mode,
        dialog.enrollment.is_some(),
    ) {
        play_earcon_if_idle(
            standby_earcon_pcm16_le(tts.sample_rate()),
            tts.sample_rate(),
            shutdown,
            out_tx,
            active_playback,
        );
    }
}

/// Non-blocking transport-agnostic 4-stage intentional-voice pipeline:
/// Stage 1: Hardened Silero VAD v6 + 80 Hz HPF + SFM/pitch/siren + 5-of-7 onset + voiced commit
/// Stage 2: Local CAM++ Speaker Verification on raw 80 Hz HPF voiced PCM + streaming backchannel-fp32
/// Stage 3/4: Pre-dispatch DDSD fast-path + OpenRouter ZDR micro-gate (strictly BEFORE playback cancel)
/// Dispatch: Approval safety gate -> ConversationBackend -> SmartClauseChunker -> TTS -> CancelAwarePcmPipe.
#[allow(dead_code)]
pub async fn run_voice_pipeline(
    deps: VoicePipelineDeps,
    shutdown: CancellationToken,
    in_rx: mpsc::UnboundedReceiver<IngressAudio>,
    call_started_rx: mpsc::UnboundedReceiver<()>,
    control_rx: mpsc::UnboundedReceiver<PipelineControl>,
    out_tx: mpsc::UnboundedSender<OutboundTurn>,
) {
    run_voice_pipeline_with_events(
        deps,
        shutdown,
        in_rx,
        call_started_rx,
        control_rx,
        out_tx,
        None,
    )
    .await;
}

/// Same as `run_voice_pipeline`, with an optional broadcast channel for structured `PipelineUiEvent`s.
pub async fn run_voice_pipeline_with_events(
    deps: VoicePipelineDeps,
    shutdown: CancellationToken,
    in_rx: mpsc::UnboundedReceiver<IngressAudio>,
    call_started_rx: mpsc::UnboundedReceiver<()>,
    control_rx: mpsc::UnboundedReceiver<PipelineControl>,
    out_tx: mpsc::UnboundedSender<OutboundTurn>,
    ui_event_tx: Option<broadcast::Sender<PipelineUiEvent>>,
) {
    let VoicePipelineDeps {
        backend,
        vad,
        turn,
        stt,
        tts,
        approval_policy,
        ack_policy,
        probe_ms,
        fast_commit_ms,
        walking_hold_ms,
        hotwords_enabled,
        host_denoiser,
        verbose,
        listening,
        speaker_verifier,
        voiceprint,
        backchannel,
        kws,
        ddsd,
    } = deps;

    run_voice_pipeline_inner(
        backend,
        vad,
        turn,
        stt,
        tts,
        approval_policy,
        ack_policy,
        probe_ms,
        fast_commit_ms,
        walking_hold_ms,
        hotwords_enabled,
        host_denoiser,
        verbose,
        listening,
        speaker_verifier,
        voiceprint,
        backchannel,
        kws,
        ddsd,
        shutdown,
        in_rx,
        call_started_rx,
        control_rx,
        out_tx,
        ui_event_tx,
    )
    .await;
}

#[allow(clippy::too_many_arguments)]
async fn run_voice_pipeline_inner<V: PipelineVad, T: PipelineTurnDetector>(
    mut backend: Arc<dyn ConversationBackend>,
    mut vad: V,
    mut turn: T,
    mut stt: Arc<Mutex<LiveStt>>,
    mut tts: Arc<LiveTts>,
    mut approval_policy: ApprovalPolicy,
    mut ack_policy: AckPolicy,
    probe_ms: usize,
    fast_commit_ms: usize,
    walking_hold_ms: usize,
    mut hotwords_enabled: bool,
    mut host_denoiser: HostDenoiserMode,
    verbose: bool,
    mut listening: ListeningConfig,
    mut speaker_verifier: Option<Arc<Mutex<SpeakerVerifier>>>,
    voiceprint: Option<VoiceprintProfile>,
    mut backchannel: Option<BackchannelDetector>,
    mut kws: Option<Zipformer2Kws>,
    mut ddsd: Arc<DdsdGate>,
    shutdown: CancellationToken,
    mut in_rx: mpsc::UnboundedReceiver<IngressAudio>,
    mut call_started_rx: mpsc::UnboundedReceiver<()>,
    mut control_rx: mpsc::UnboundedReceiver<PipelineControl>,
    out_tx: mpsc::UnboundedSender<OutboundTurn>,
    ui_event_tx: Option<broadcast::Sender<PipelineUiEvent>>,
) {
    let min_fast_samples = turn.min_fast_commit_samples();
    let confident_eot = turn.confident_eot_prob();
    let mut client_ns_active = false;
    vad.set_denoiser_bypass(compute_denoiser_bypass(host_denoiser, client_ns_active));

    let mut dialog = DialogState::new(&listening, voiceprint, kws.is_some());
    dialog.recompute_effective_mode(kws.is_some(), verbose);

    let mut backend_ev_rx = backend.subscribe_events();
    let mut hotwords: Vec<String> = backend.initial_vocabulary().await;
    let mut pending_approvals: VecDeque<HydratedApproval> =
        VecDeque::from(backend.pending_approvals().await);
    let mut seen_approvals: HashSet<String> = HashSet::new();
    for appr in &pending_approvals {
        emit_ui(
            &ui_event_tx,
            PipelineUiEvent::ApprovalPending {
                request_id: appr.request_id.clone(),
                thread_id: appr.thread_id.clone(),
                thread_title: appr.thread_title.clone(),
                project_title: appr.project_title.clone(),
                command: appr.prompt.clone(),
                voice_eligible: appr.voice_eligible,
            },
        );
    }
    let mut recent_notices = RecentNotices::new();
    let mut pending_proactive: VecDeque<QueuedProactive> = VecDeque::new();

    let (eval_tx, mut eval_rx) = mpsc::unbounded_channel::<EvalOutcome>();
    let (enroll_done_tx, mut enroll_done_rx) = mpsc::unbounded_channel::<EnrollmentFinished>();
    let (bot_reply_tx, mut bot_reply_rx) = mpsc::unbounded_channel::<String>();

    let mut capture = CaptureState::new(walking_hold_ms);

    let mut active_playback: Option<ActivePlayback> = None;
    let mut active_eval_worker: Option<CancellationToken> = None;
    let mut active_reply_worker: Option<CancellationToken> = None;
    let mut turn_seq: u64 = 0;
    let mut duck_guard = DuckAndVerifyGuard::default();
    let mut voice_state = VoiceStateTracker::default();
    let mut proactive_tick = tokio::time::interval(Duration::from_millis(250));
    let mut idle_reap_tick = tokio::time::interval(Duration::from_secs(60));
    let mut control_closed = false;
    let mut call_started_closed = false;

    voice_state.maybe_emit(
        &ui_event_tx,
        &dialog,
        &active_playback,
        &active_eval_worker,
        capture.speech_started,
        Instant::now(),
        true,
    );

    loop {
        tokio::select! {
            biased;
            _ = shutdown.cancelled() => break,
            _ = idle_reap_tick.tick() => {
                if tts.reap_if_idle(Duration::from_secs(600)).await && verbose {
                    eprintln!("[pace] reaped idle local pocket-tts sidecar to free host RAM");
                }
            }
            ctrl = control_rx.recv(), if !control_closed => {
                let Some(ctrl) = ctrl else {
                    control_closed = true;
                    continue;
                };
                match ctrl {
                    PipelineControl::SetMode(m) => {
                        if let Some(prev_eval) = active_eval_worker.take() {
                            prev_eval.cancel();
                        }
                        restore_barge_in_mute_if_active(&mut dialog, &active_playback, verbose);
                        dialog.floor_take_streak = 0;
                        dialog.mode = m;
                        dialog.warned_unenrolled = false;
                        dialog.recompute_effective_mode(kws.is_some(), verbose);
                        dialog.window.enter_standby();
                        if let Some(k) = kws.as_mut() {
                            k.reset();
                        }
                        if m == ListeningMode::WakeWindow && kws.is_none() {
                            eprintln!("[pace] wake-window mode active without local Zipformer2 KWS weights; falling back to text wake-prefix detection");
                        }
                        voice_state.maybe_emit(
                            &ui_event_tx,
                            &dialog,
                            &active_playback,
                            &active_eval_worker,
                            capture.speech_started,
                            Instant::now(),
                            false,
                        );
                    }
                    PipelineControl::OpenActiveWindow => {
                        let now = Instant::now();
                        dialog.window.open_active(now, false);
                        play_earcon_if_idle(
                            wake_earcon_pcm16_le(tts.sample_rate()),
                            tts.sample_rate(),
                            &shutdown,
                            &out_tx,
                            &mut active_playback,
                        );
                        voice_state.maybe_emit(
                            &ui_event_tx,
                            &dialog,
                            &active_playback,
                            &active_eval_worker,
                            capture.speech_started,
                            now,
                            true,
                        );
                    }
                    PipelineControl::EnterStandby => {
                        if let Some(prev_eval) = active_eval_worker.take() {
                            prev_eval.cancel();
                        }
                        restore_barge_in_mute_if_active(&mut dialog, &active_playback, verbose);
                        dialog.floor_take_streak = 0;
                        dialog.window.enter_standby();
                        if let Some(k) = kws.as_mut() {
                            k.reset();
                        }
                        play_earcon_if_idle(
                            standby_earcon_pcm16_le(tts.sample_rate()),
                            tts.sample_rate(),
                            &shutdown,
                            &out_tx,
                            &mut active_playback,
                        );
                        voice_state.maybe_emit(
                            &ui_event_tx,
                            &dialog,
                            &active_playback,
                            &active_eval_worker,
                            capture.speech_started,
                            Instant::now(),
                            false,
                        );
                    }
                    PipelineControl::SetMuted(muted) => {
                        let now = Instant::now();
                        let was_muted = dialog.muted;
                        dialog.muted = muted;
                        let mut opened_window = false;
                        if muted {
                            if let Some(prev_eval) = active_eval_worker.take() {
                                prev_eval.cancel();
                            }
                            restore_barge_in_mute_if_active(&mut dialog, &active_playback, verbose);
                            capture.reset(walking_hold_ms);
                            let _ = dialog.window.on_user_speech_ended(now);
                            duck_guard.reset();
                            dialog.last_bc_verdict = None;
                            dialog.floor_take_streak = 0;
                            vad.reset();
                            if let Some(k) = kws.as_mut() {
                                k.reset();
                            }
                            if let Some(bc) = backchannel.as_mut() {
                                bc.reset();
                            }
                        } else if was_muted && listening.unmute_opens_window {
                            dialog.window.open_active(now, false);
                            opened_window = true;
                            play_earcon_if_idle(
                                wake_earcon_pcm16_le(tts.sample_rate()),
                                tts.sample_rate(),
                                &shutdown,
                                &out_tx,
                                &mut active_playback,
                            );
                        }
                        voice_state.maybe_emit(
                            &ui_event_tx,
                            &dialog,
                            &active_playback,
                            &active_eval_worker,
                            capture.speech_started,
                            now,
                            opened_window,
                        );
                    }
                    PipelineControl::BargeInStop => {
                        let now = Instant::now();
                        if let Some(prev_eval) = active_eval_worker.take() {
                            prev_eval.cancel();
                        }
                        if let Some(prev_reply) = active_reply_worker.take() {
                            prev_reply.cancel();
                        }
                        if let Some(p) = active_playback.take() {
                            p.hard_stop();
                        }
                        backend.suppress_active_output().await;
                        sync_window_playback_finished(&mut dialog, &active_playback);
                        capture.reset(walking_hold_ms);
                        let _ = dialog.window.on_user_speech_ended(now);
                        duck_guard.reset();
                        dialog.last_bc_verdict = None;
                        dialog.floor_take_streak = 0;
                        dialog.barge_in_muted = false;
                        vad.reset();
                        if let Some(k) = kws.as_mut() {
                            k.reset();
                        }
                        if let Some(bc) = backchannel.as_mut() {
                            bc.reset();
                        }
                        voice_state.maybe_emit(
                            &ui_event_tx,
                            &dialog,
                            &active_playback,
                            &active_eval_worker,
                            capture.speech_started,
                            now,
                            false,
                        );
                    }
                    PipelineControl::CancelEnrollment => {
                        cancel_enrollment(&mut dialog, &ui_event_tx);
                        voice_state.maybe_emit(
                            &ui_event_tx,
                            &dialog,
                            &active_playback,
                            &active_eval_worker,
                            capture.speech_started,
                            Instant::now(),
                            false,
                        );
                    }
                    PipelineControl::SetClientNsActive(active) => {
                        client_ns_active = active;
                        vad.set_denoiser_bypass(compute_denoiser_bypass(
                            host_denoiser,
                            client_ns_active,
                        ));
                    }
                    PipelineControl::UpdateVoiceprint(new_vp) => {
                        let now = Instant::now();
                        if new_vp.is_none() && dialog.enrollment.is_some() {
                            cancel_enrollment(&mut dialog, &ui_event_tx);
                        }
                        let validated_vp = match (new_vp, &speaker_verifier) {
                            (Some(vp), Some(sv_arc)) => {
                                let expected_sha = sv_arc.lock().await.model_sha256().to_string();
                                if vp.model_sha256.eq_ignore_ascii_case(&expected_sha) {
                                    Some(vp)
                                } else {
                                    None
                                }
                            }
                            (vp, _) => vp,
                        };
                        dialog.voiceprint = validated_vp;
                        dialog.warned_unenrolled = false;
                        dialog.recompute_effective_mode(kws.is_some(), verbose);
                        voice_state.maybe_emit(
                            &ui_event_tx,
                            &dialog,
                            &active_playback,
                            &active_eval_worker,
                            capture.speech_started,
                            now,
                            true,
                        );
                    }
                    PipelineControl::StartEnrollment { profile, reply_tx } => {
                        if speaker_verifier.is_none() {
                            let msg = "Speaker verifier (CAM++) model is not loaded; run `pace setup` first";
                            emit_ui(
                                &ui_event_tx,
                                PipelineUiEvent::EnrollProgress {
                                    status: "failed".to_string(),
                                    clip_index: 0,
                                    target_clips: ENROLLMENT_CLIP_TARGET,
                                    voiced_ms: None,
                                    loo_mean: None,
                                    t_base: None,
                                    t_strict: None,
                                    message: msg.to_string(),
                                },
                            );
                            let _ = reply_tx.send(Err(anyhow!("{msg}")));
                        } else {
                            if let Some(prev_eval) = active_eval_worker.take() {
                                prev_eval.cancel();
                            }
                            if dialog.enrollment.is_some() {
                                cancel_enrollment(&mut dialog, &ui_event_tx);
                            }
                            if dialog.muted {
                                dialog.muted = false;
                                capture.reset(walking_hold_ms);
                                duck_guard.reset();
                                vad.reset();
                            }
                            dialog.enrollment = Some(LiveEnrollmentState {
                                profile,
                                clips: Vec::with_capacity(ENROLLMENT_CLIP_TARGET),
                                reply_tx: Some(reply_tx),
                            });
                            let prompt = "Voice enrollment started. Say a full sentence when ready. Clip 1 of 5.";
                            emit_ui(
                                &ui_event_tx,
                                PipelineUiEvent::EnrollProgress {
                                    status: "prompt".to_string(),
                                    clip_index: 0,
                                    target_clips: ENROLLMENT_CLIP_TARGET,
                                    voiced_ms: None,
                                    loo_mean: None,
                                    t_base: None,
                                    t_strict: None,
                                    message: prompt.to_string(),
                                },
                            );
                            speak_static_async(
                                prompt.to_string(),
                                None,
                                false,
                                tts.clone(),
                                &shutdown,
                                &out_tx,
                                &mut active_playback,
                                &mut dialog,
                                &mut backchannel,
                                &ui_event_tx,
                            );
                            voice_state.maybe_emit(
                                &ui_event_tx,
                                &dialog,
                                &active_playback,
                                &active_eval_worker,
                                capture.speech_started,
                                Instant::now(),
                                true,
                            );
                        }
                    }
                    PipelineControl::ReloadSpeech {
                        stt: new_stt,
                        tts: new_tts,
                        ddsd: new_ddsd,
                        kws: new_kws,
                        speaker_verifier: new_sv,
                        voiceprint: new_vp,
                        listening: new_listening,
                        ack_policy: new_ack_policy,
                        hotwords_enabled: new_hotwords_enabled,
                        host_denoiser: new_host_denoiser,
                        vad: new_vad,
                        reply_tx,
                    } => {
                        let now = Instant::now();
                        if let Some(prev_eval) = active_eval_worker.take() {
                            prev_eval.cancel();
                        }
                        restore_barge_in_mute_if_active(&mut dialog, &active_playback, verbose);
                        if let Some(replacement_vad) = new_vad {
                            vad.replace_vad(replacement_vad);
                        }
                        host_denoiser = new_host_denoiser;
                        vad.set_denoiser_bypass(compute_denoiser_bypass(
                            host_denoiser,
                            client_ns_active,
                        ));
                        if let Some(replacement_stt) = new_stt {
                            stt = replacement_stt;
                        }
                        if let Some(replacement_tts) = new_tts {
                            tts = replacement_tts;
                        }
                        ddsd = new_ddsd;
                        kws = new_kws;
                        speaker_verifier = new_sv;
                        listening = new_listening;
                        ack_policy = new_ack_policy;
                        hotwords_enabled = new_hotwords_enabled;
                        dialog.mode = listening.mode;
                        dialog.voiceprint = new_vp;
                        dialog.warned_unenrolled = false;
                        dialog.update_window_durations(&listening, now);
                        dialog.recompute_effective_mode(kws.is_some(), verbose);
                        voice_state.maybe_emit(
                            &ui_event_tx,
                            &dialog,
                            &active_playback,
                            &active_eval_worker,
                            capture.speech_started,
                            now,
                            true,
                        );
                        let _ = reply_tx.send(Ok(()));
                    }
                    PipelineControl::ReloadBackend {
                        backend: new_backend,
                        approval_policy: new_approval_policy,
                        reply_tx,
                    } => {
                        let now = Instant::now();
                        if let Some(prev_eval) = active_eval_worker.take() {
                            prev_eval.cancel();
                        }
                        if let Some(prev_reply) = active_reply_worker.take() {
                            prev_reply.cancel();
                        }
                        if let Some(p) = active_playback.take() {
                            p.hard_stop();
                        }
                        sync_window_playback_finished(&mut dialog, &active_playback);
                        dialog.barge_in_muted = false;
                        dialog.floor_take_streak = 0;
                        dialog.last_bc_verdict = None;
                        pending_proactive.clear();
                        recent_notices = RecentNotices::new();
                        for old_appr in pending_approvals.drain(..) {
                            emit_ui(
                                &ui_event_tx,
                                PipelineUiEvent::ApprovalCleared {
                                    request_id: old_appr.request_id,
                                    resolution: "backend_reloaded".to_string(),
                                },
                            );
                        }
                        let old_backend = std::mem::replace(&mut backend, new_backend);
                        approval_policy = new_approval_policy;
                        backend_ev_rx = backend.subscribe_events();
                        hotwords = backend.initial_vocabulary().await;
                        pending_approvals = VecDeque::from(backend.pending_approvals().await);
                        seen_approvals.clear();
                        for appr in &pending_approvals {
                            if seen_approvals.insert(appr.request_id.clone()) {
                                emit_ui(
                                    &ui_event_tx,
                                    PipelineUiEvent::ApprovalPending {
                                        request_id: appr.request_id.clone(),
                                        thread_id: appr.thread_id.clone(),
                                        thread_title: appr.thread_title.clone(),
                                        project_title: appr.project_title.clone(),
                                        command: appr.prompt.clone(),
                                        voice_eligible: appr.voice_eligible,
                                    },
                                );
                            }
                        }
                        tokio::spawn(async move {
                            let _ = old_backend.disconnect().await;
                        });
                        voice_state.maybe_emit(
                            &ui_event_tx,
                            &dialog,
                            &active_playback,
                            &active_eval_worker,
                            capture.speech_started,
                            now,
                            true,
                        );
                        let _ = reply_tx.send(Ok(()));
                    }
                }
            }
            Some(done) = enroll_done_rx.recv() => {
                match done.result {
                    Ok(vp) => {
                        let msg = "Voice enrollment complete. Voiceprint-smart mode is active.";
                        emit_ui(
                            &ui_event_tx,
                            PipelineUiEvent::EnrollProgress {
                                status: "completed".to_string(),
                                clip_index: vp.clip_count,
                                target_clips: ENROLLMENT_CLIP_TARGET,
                                voiced_ms: None,
                                loo_mean: Some(vp.loo_mean),
                                t_base: Some(vp.t_base),
                                t_strict: Some(vp.t_strict),
                                message: msg.to_string(),
                            },
                        );
                        dialog.voiceprint = Some(vp.clone());
                        dialog.mode = ListeningMode::VoiceprintSmart;
                        dialog.warned_unenrolled = false;
                        dialog.recompute_effective_mode(kws.is_some(), verbose);
                        if let Some(tx) = done.reply_tx {
                            let _ = tx.send(Ok(vp));
                        }
                        speak_static_async(
                            msg.to_string(),
                            None,
                            false,
                            tts.clone(),
                            &shutdown,
                            &out_tx,
                            &mut active_playback,
                            &mut dialog,
                            &mut backchannel,
                            &ui_event_tx,
                        );
                        voice_state.maybe_emit(
                            &ui_event_tx,
                            &dialog,
                            &active_playback,
                            &active_eval_worker,
                            capture.speech_started,
                            Instant::now(),
                            true,
                        );
                    }
                    Err(e) => {
                        if verbose {
                            eprintln!("[pace] voice enrollment failed: {e}");
                        }
                        let err_msg = format!("Voice enrollment failed: {e}");
                        emit_ui(
                            &ui_event_tx,
                            PipelineUiEvent::EnrollProgress {
                                status: "failed".to_string(),
                                clip_index: 0,
                                target_clips: ENROLLMENT_CLIP_TARGET,
                                voiced_ms: None,
                                loo_mean: None,
                                t_base: None,
                                t_strict: None,
                                message: err_msg,
                            },
                        );
                        if let Some(tx) = done.reply_tx {
                            let _ = tx.send(Err(e));
                        }
                        speak_static_async(
                            "Voice enrollment failed. Please try again.".to_string(),
                            None,
                            false,
                            tts.clone(),
                            &shutdown,
                            &out_tx,
                            &mut active_playback,
                            &mut dialog,
                            &mut backchannel,
                            &ui_event_tx,
                        );
                        voice_state.maybe_emit(
                            &ui_event_tx,
                            &dialog,
                            &active_playback,
                            &active_eval_worker,
                            capture.speech_started,
                            Instant::now(),
                            false,
                        );
                    }
                }
            }
            Some(reply_text) = bot_reply_rx.recv() => {
                dialog.last_bot_utterance = Some(reply_text);
                dialog.last_bot_reply_at = Some(Instant::now());
            }
            Some(outcome) = eval_rx.recv() => {
                match outcome {
                    EvalOutcome::PauseListening {
                        eval_cancel,
                        transcript,
                        stt_ms,
                    } => {
                        if eval_cancel.is_cancelled() {
                            continue;
                        }
                        active_eval_worker = None;
                        if let Some(text) = transcript {
                            emit_ui(
                                &ui_event_tx,
                                PipelineUiEvent::Transcript {
                                    role: "user".to_string(),
                                    turn_id: 0,
                                    text,
                                    is_final: true,
                                    stt_ms,
                                    ttfa_ms: None,
                                    ddsd_decision: Some("pause_listening".to_string()),
                                },
                            );
                        }
                        if dialog.barge_in_muted {
                            dialog.barge_in_muted = false;
                            if let Some(p) = active_playback.take() {
                                p.hard_stop();
                            }
                            if let Some(prev_reply) = active_reply_worker.take() {
                                prev_reply.cancel();
                            }
                            backend.suppress_active_output().await;
                        }
                        dialog.window.enter_standby();
                        if let Some(k) = kws.as_mut() {
                            k.reset();
                        }
                        play_earcon_if_idle(
                            standby_earcon_pcm16_le(tts.sample_rate()),
                            tts.sample_rate(),
                            &shutdown,
                            &out_tx,
                            &mut active_playback,
                        );
                        voice_state.maybe_emit(
                            &ui_event_tx,
                            &dialog,
                            &active_playback,
                            &active_eval_worker,
                            capture.speech_started,
                            Instant::now(),
                            false,
                        );
                    }
                    EvalOutcome::SpeakDidntCatch { eval_cancel } => {
                        if eval_cancel.is_cancelled() {
                            continue;
                        }
                        active_eval_worker = None;
                        dialog.barge_in_muted = false;
                        if let Some(prev_reply) = active_reply_worker.take() {
                            prev_reply.cancel();
                        }
                        speak_static_async(
                            "Sorry, I didn't catch that.".to_string(),
                            None,
                            false,
                            tts.clone(),
                            &shutdown,
                            &out_tx,
                            &mut active_playback,
                            &mut dialog,
                            &mut backchannel,
                            &ui_event_tx,
                        );
                        voice_state.maybe_emit(
                            &ui_event_tx,
                            &dialog,
                            &active_playback,
                            &active_eval_worker,
                            capture.speech_started,
                            Instant::now(),
                            false,
                        );
                    }
                    EvalOutcome::Ignored {
                        eval_cancel,
                        had_active_window,
                        notify_standby,
                        transcript,
                        stt_ms,
                        ddsd_decision,
                    } => {
                        if eval_cancel.is_cancelled() {
                            continue;
                        }
                        active_eval_worker = None;
                        if let Some(text) = transcript {
                            emit_ui(
                                &ui_event_tx,
                                PipelineUiEvent::Transcript {
                                    role: "user".to_string(),
                                    turn_id: 0,
                                    text,
                                    is_final: true,
                                    stt_ms,
                                    ttfa_ms: None,
                                    ddsd_decision: ddsd_decision.map(str::to_string),
                                },
                            );
                        }
                        restore_barge_in_mute_if_active(&mut dialog, &active_playback, verbose);
                        if notify_standby
                            && had_active_window
                            && dialog.effective_mode == ListeningMode::WakeWindow
                            && dialog.enrollment.is_none()
                            && matches!(dialog.window.state(), WakeWindowState::Standby)
                        {
                            play_earcon_if_idle(
                                standby_earcon_pcm16_le(tts.sample_rate()),
                                tts.sample_rate(),
                                &shutdown,
                                &out_tx,
                                &mut active_playback,
                            );
                        }
                        voice_state.maybe_emit(
                            &ui_event_tx,
                            &dialog,
                            &active_playback,
                            &active_eval_worker,
                            capture.speech_started,
                            Instant::now(),
                            false,
                        );
                    }
                    EvalOutcome::Approved {
                        eval_cancel,
                        transcript,
                        stt_ms,
                        sv_verdict,
                        was_barge_in: turn_barge_in,
                        pending_approval,
                    } => {
                        if eval_cancel.is_cancelled() {
                            continue;
                        }
                        active_eval_worker = None;
                        let pending_approval = match pending_approval {
                            Some(appr)
                                if !pending_approvals
                                    .iter()
                                    .any(|cur| cur.request_id == appr.request_id) =>
                            {
                                if classify_approval_utterance(&transcript)
                                    != ApprovalDecision::NotApprovalIntent
                                {
                                    if verbose {
                                        eprintln!(
                                            "[pace] dropping stale approval utterance (request_id={} already resolved)",
                                            appr.request_id
                                        );
                                    }
                                    restore_barge_in_mute_if_active(
                                        &mut dialog,
                                        &active_playback,
                                        verbose,
                                    );
                                    voice_state.maybe_emit(
                                        &ui_event_tx,
                                        &dialog,
                                        &active_playback,
                                        &active_eval_worker,
                                        capture.speech_started,
                                        Instant::now(),
                                        false,
                                    );
                                    continue;
                                }
                                None
                            }
                            other => other,
                        };
                        let seq = turn_seq;
                        turn_seq = turn_seq.wrapping_add(1);
                        emit_ui(
                            &ui_event_tx,
                            PipelineUiEvent::Transcript {
                                role: "user".to_string(),
                                turn_id: seq,
                                text: transcript.clone(),
                                is_final: true,
                                stt_ms: Some(stt_ms),
                                ttfa_ms: None,
                                ddsd_decision: Some("accept".to_string()),
                            },
                        );
                        let interrupted_reply =
                            dialog.barge_in_muted || is_bot_reply_active(&active_playback);
                        dialog.barge_in_muted = false;
                        dialog.floor_take_streak = 0;
                        if let Some(prev_reply) = active_reply_worker.take() {
                            prev_reply.cancel();
                        }
                        let sr = tts.sample_rate();
                        let (active, note_tx) = spawn_outbound_turn(
                            &shutdown,
                            sr,
                            String::new(),
                            false,
                            &out_tx,
                            &mut active_playback,
                        );
                        let worker_cancel = active.cancel.clone();
                        let pipe_writer = active.pipe_writer.clone();
                        active_reply_worker = Some(worker_cancel.clone());
                        active_playback = Some(active);
                        dialog.window.on_tts_started();
                        dialog.active_playback_is_approval = false;
                        dialog.active_playback_started_at = None;
                        dialog.last_bc_verdict = None;
                        if let Some(bc) = backchannel.as_mut() {
                            bc.reset();
                        }
                        voice_state.maybe_emit(
                            &ui_event_tx,
                            &dialog,
                            &active_playback,
                            &active_eval_worker,
                            capture.speech_started,
                            Instant::now(),
                            false,
                        );

                        let tts_c = tts.clone();
                        let backend_c = backend.clone();
                        let notices_c = recent_notices.take_unacked();
                        let has_voiceprint =
                            speaker_verifier.is_some() && dialog.voiceprint.is_some();
                        let reply_tx = bot_reply_tx.clone();
                        let ui_tx_c = ui_event_tx.clone();
                        let effective_barge_in = turn_barge_in || interrupted_reply;
                        tokio::spawn(async move {
                            run_approved_turn_worker(
                                transcript,
                                sv_verdict,
                                has_voiceprint,
                                pending_approval,
                                notices_c,
                                effective_barge_in,
                                approval_policy,
                                ack_policy,
                                verbose,
                                seq,
                                tts_c,
                                backend_c,
                                pipe_writer,
                                note_tx,
                                reply_tx,
                                ui_tx_c,
                                worker_cancel,
                            )
                            .await;
                        });
                    }
                }
            }
            cs = call_started_rx.recv(), if !call_started_closed => {
                let Some(()) = cs else {
                    call_started_closed = true;
                    continue;
                };
                capture.reset(walking_hold_ms);
                let _ = dialog.window.on_user_speech_ended(Instant::now());
                seen_approvals.clear();
                pending_proactive.clear();
                duck_guard.reset();
                dialog.last_bc_verdict = None;
                dialog.floor_take_streak = 0;
                dialog.barge_in_muted = false;
                vad.reset();
                if let Some(k) = kws.as_mut() {
                    k.reset();
                }
                if let Some(bc) = backchannel.as_mut() {
                    bc.reset();
                }
                if let Some(prev_eval) = active_eval_worker.take() {
                    prev_eval.cancel();
                }
                if let Some(prev_reply) = active_reply_worker.take() {
                    prev_reply.cancel();
                }

                let greeting = "PACE connected. Ready when you are.".to_string();
                if verbose {
                    eprintln!("[pace] call connected; streaming greeting");
                }
                speak_static_async(
                    greeting,
                    None,
                    false,
                    tts.clone(),
                    &shutdown,
                    &out_tx,
                    &mut active_playback,
                    &mut dialog,
                    &mut backchannel,
                    &ui_event_tx,
                );
                voice_state.maybe_emit(
                    &ui_event_tx,
                    &dialog,
                    &active_playback,
                    &active_eval_worker,
                    capture.speech_started,
                    Instant::now(),
                    false,
                );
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
                            emit_ui(
                                &ui_event_tx,
                                PipelineUiEvent::ApprovalPending {
                                    request_id: appr.request_id.clone(),
                                    thread_id: appr.thread_id.clone(),
                                    thread_title: appr.thread_title.clone(),
                                    project_title: appr.project_title.clone(),
                                    command: appr.prompt.clone(),
                                    voice_eligible: appr.voice_eligible,
                                },
                            );
                            let spoken = format_approval_announcement(&appr, approval_policy);
                            recent_notices.record(spoken.clone());
                            let now = Instant::now();
                            dialog.window.open_active(now, true);
                            let notice = CompanionNotice::Approval {
                                request_id: appr.request_id,
                                thread_title: appr.thread_title,
                                project_title: appr.project_title,
                                command: appr.prompt,
                            };
                            if !capture.speech_started
                                && !is_any_playing(&active_playback)
                                && active_eval_worker.is_none()
                            {
                                speak_static_async(
                                    spoken,
                                    Some(notice),
                                    true,
                                    tts.clone(),
                                    &shutdown,
                                    &out_tx,
                                    &mut active_playback,
                                    &mut dialog,
                                    &mut backchannel,
                                    &ui_event_tx,
                                );
                            } else {
                                pending_proactive.push_back(QueuedProactive {
                                    spoken_text: spoken,
                                    notice: Some(notice),
                                    is_approval: true,
                                    thread_ids: Vec::new(),
                                });
                            }
                            voice_state.maybe_emit(
                                &ui_event_tx,
                                &dialog,
                                &active_playback,
                                &active_eval_worker,
                                capture.speech_started,
                                now,
                                false,
                            );
                        }
                    }
                    Ok(ConversationEvent::ApprovalCleared { request_id }) => {
                        pending_approvals.retain(|a| a.request_id != request_id);
                        seen_approvals.remove(&request_id);
                        emit_ui(
                            &ui_event_tx,
                            PipelineUiEvent::ApprovalCleared {
                                request_id,
                                resolution: "cleared".to_string(),
                            },
                        );
                    }
                    Ok(ConversationEvent::ProactiveBurst {
                        summary,
                        thread_ids,
                        ..
                    }) => {
                        let now = Instant::now();
                        let notice = CompanionNotice::Status {
                            title: "Thread updates".to_string(),
                            body: summary.clone(),
                        };
                        if !capture.speech_started
                            && !is_any_playing(&active_playback)
                            && active_eval_worker.is_none()
                        {
                            if !backend.has_still_terminal_thread(&thread_ids).await {
                                if verbose {
                                    eprintln!(
                                        "[pace] skipping stale proactive burst for {:?}: no longer terminal",
                                        thread_ids
                                    );
                                }
                            } else {
                                recent_notices.record(summary.clone());
                                dialog.window.open_active(now, false);
                                if verbose {
                                    eprintln!("[pace] proactive burst: {summary}");
                                }
                                speak_static_async(
                                    summary,
                                    Some(notice),
                                    false,
                                    tts.clone(),
                                    &shutdown,
                                    &out_tx,
                                    &mut active_playback,
                                    &mut dialog,
                                    &mut backchannel,
                                    &ui_event_tx,
                                );
                            }
                        } else {
                            pending_proactive.push_back(QueuedProactive {
                                spoken_text: summary,
                                notice: Some(notice),
                                is_approval: false,
                                thread_ids,
                            });
                        }
                        voice_state.maybe_emit(
                            &ui_event_tx,
                            &dialog,
                            &active_playback,
                            &active_eval_worker,
                            capture.speech_started,
                            now,
                            false,
                        );
                    }
                    Ok(_) | Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {}
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                }
            }
            _ = proactive_tick.tick() => {
                let now = Instant::now();
                sync_window_playback_finished(&mut dialog, &active_playback);
                tick_window_and_chime(
                    &mut dialog,
                    now,
                    &tts,
                    &shutdown,
                    &out_tx,
                    &mut active_playback,
                );
                if !capture.speech_started
                    && !is_any_playing(&active_playback)
                    && active_eval_worker.is_none()
                    && let Some(item) = pop_deliverable_proactive(
                        &mut pending_proactive,
                        &mut recent_notices,
                        backend.as_ref(),
                        verbose,
                    )
                    .await
                {
                    if verbose {
                        eprintln!("[pace] delivering queued notice: {:?}", item.spoken_text);
                    }
                    dialog.window.open_active(now, item.is_approval);
                    speak_static_async(
                        item.spoken_text,
                        item.notice,
                        item.is_approval,
                        tts.clone(),
                        &shutdown,
                        &out_tx,
                        &mut active_playback,
                        &mut dialog,
                        &mut backchannel,
                        &ui_event_tx,
                    );
                }
                voice_state.maybe_emit(
                    &ui_event_tx,
                    &dialog,
                    &active_playback,
                    &active_eval_worker,
                    capture.speech_started,
                    now,
                    false,
                );
            }
            chunk = in_rx.recv() => {
                let Some(ingress) = chunk else { break };
                if dialog.muted {
                    continue;
                }
                let Ok(steps) = vad.process_ingress(&ingress) else {
                    continue;
                };
                for step in steps {
                    let now = Instant::now();
                    sync_window_playback_finished(&mut dialog, &active_playback);
                    tick_window_and_chime(
                        &mut dialog,
                        now,
                        &tts,
                        &shutdown,
                        &out_tx,
                        &mut active_playback,
                    );

                    let playing_now = !capture.speech_started
                        && !dialog.barge_in_muted
                        && is_bot_audio_actively_speaking(&active_playback);
                    if playing_now {
                        if dialog.active_playback_started_at.is_none()
                            && active_playback.as_ref().is_some_and(|p| {
                                !p.is_earcon && p.telemetry.speech_playing.load(Ordering::Relaxed)
                            })
                        {
                            dialog.active_playback_started_at = Some(now);
                        }
                        capture.pre_roll_steps.push_back(step.clone());
                        if capture.pre_roll_steps.len() > 14 {
                            capture.pre_roll_steps.pop_front();
                        }

                        if !step.is_dtx_zero && step.peak_bin_conc <= SIREN_PEAK_BIN_CONC_MAX {
                            if let Some(bc_det) = backchannel.as_mut() {
                                let bot_onset_sec = dialog
                                    .active_playback_started_at
                                    .map(|t| t.elapsed().as_secs_f32())
                                    .unwrap_or(0.0);
                                if let Ok(Some(v)) = bc_det.push_samples(
                                    &step.denoised_pcm16,
                                    true,
                                    bot_onset_sec,
                                    bot_onset_sec,
                                    0.0,
                                ) {
                                    dialog.last_bc_verdict = Some(v);
                                }
                            }
                        } else {
                            dialog.last_bc_verdict = None;
                            dialog.floor_take_streak = 0;
                        }

                        let (action, suppressed_backchannel) = evaluate_barge_in_step(
                            &step,
                            &mut duck_guard,
                            vad.noise_floor_rms(),
                            dialog.last_bc_verdict,
                            &mut dialog.floor_take_streak,
                            listening.backchannel.floor_take_threshold,
                            listening.backchannel.backchannel_threshold,
                        );
                        if suppressed_backchannel {
                            if let Some(p) = active_playback.as_ref()
                                && p.telemetry.ducked.load(Ordering::Relaxed)
                            {
                                p.telemetry.set_volume(1.0);
                                let _ = p.volume_tx.send(1.0);
                            }
                            if verbose {
                                eprintln!("[pace] suppressed barge-in on backchannel nod");
                            }
                        }

                        match action {
                            BargeInAction::Duck { volume_pct } => {
                                if let Some(p) = active_playback.as_ref() {
                                    let v = volume_pct as f32 / 100.0;
                                    p.telemetry.set_volume(v);
                                    let _ = p.volume_tx.send(v);
                                }
                                if verbose {
                                    eprintln!("[pace] barge-in duck ({volume_pct}%)");
                                }
                                voice_state.maybe_emit(
                                    &ui_event_tx,
                                    &dialog,
                                    &active_playback,
                                    &active_eval_worker,
                                    capture.speech_started,
                                    now,
                                    false,
                                );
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
                                voice_state.maybe_emit(
                                    &ui_event_tx,
                                    &dialog,
                                    &active_playback,
                                    &active_eval_worker,
                                    capture.speech_started,
                                    now,
                                    false,
                                );
                                continue;
                            }
                            BargeInAction::HardStop => {
                                // Mute playback immediately for clean user capture, but defer
                                // cancelling active_reply_worker / backend stream until Stage-1,
                                // SV, and DDSD approve the interrupting turn.
                                if let Some(prev_eval) = active_eval_worker.take() {
                                    prev_eval.cancel();
                                }
                                if let Some(p) = active_playback.as_ref() {
                                    p.telemetry.set_volume(0.0);
                                    let _ = p.volume_tx.send(0.0);
                                }
                                dialog.barge_in_muted = true;
                                duck_guard.reset();
                                dialog.last_bc_verdict = None;
                                dialog.floor_take_streak = 0;
                                if let Some(bc_det) = backchannel.as_mut() {
                                    bc_det.reset();
                                }
                                dialog.window.open_active(now, dialog.active_playback_is_approval);
                                capture.onset.reset();
                                capture.speech_started = true;
                                capture.speech_onset_at = Some(now);
                                let _ = dialog.window.on_user_speech_started(now);
                                capture.in_speech = true;
                                capture.was_barge_in = true;
                                capture.wake_hit_this_turn = false;
                                capture.captured.clear();
                                capture.speech_steps.clear();
                                for pr in capture.pre_roll_steps.drain(..) {
                                    capture.captured.extend_from_slice(&pr.denoised_pcm16);
                                    capture.speech_steps.push(pr);
                                }
                                capture.last_speech_end = capture.captured.len();
                                capture.silence_ms = 0;
                                capture.probe1_done = false;
                                capture.rechecked = false;
                                capture.commit_target_ms = walking_hold_ms;
                                if verbose {
                                    eprintln!("[pace] barge-in muted playback; verifying interrupting turn");
                                }
                                voice_state.maybe_emit(
                                    &ui_event_tx,
                                    &dialog,
                                    &active_playback,
                                    &active_eval_worker,
                                    capture.speech_started,
                                    now,
                                    false,
                                );
                                continue;
                            }
                            BargeInAction::None => {
                                voice_state.maybe_emit(
                                    &ui_event_tx,
                                    &dialog,
                                    &active_playback,
                                    &active_eval_worker,
                                    capture.speech_started,
                                    now,
                                    false,
                                );
                                continue;
                            }
                        }
                    } else {
                        if !dialog.barge_in_muted
                            && let Some(p) = active_playback.as_ref()
                            && p.telemetry.ducked.load(Ordering::Relaxed)
                        {
                            p.telemetry.set_volume(1.0);
                            let _ = p.volume_tx.send(1.0);
                        }
                        duck_guard.reset();
                        dialog.last_bc_verdict = None;
                        dialog.floor_take_streak = 0;
                    }

                    // Idle WakeWindow KWS scanning when in Standby/SoftMuted and not enrolling.
                    let in_standby = matches!(
                        dialog.window.state(),
                        WakeWindowState::Standby | WakeWindowState::SoftMuted { .. }
                    );
                    if dialog.effective_mode == ListeningMode::WakeWindow
                        && in_standby
                        && dialog.enrollment.is_none()
                        && let Some(kws_engine) = kws.as_mut()
                    {
                        let vad_gate = !step.is_dtx_zero && step.prob >= 0.35;
                        let mut wake_hit = None;
                        if vad_gate {
                            if capture.kws_hangover_steps == 0 {
                                for pre in capture.kws_pre_roll.drain(..) {
                                    if let Ok(Some(hit)) = kws_engine.accept_samples(&pre) {
                                        wake_hit = Some(hit);
                                        break;
                                    }
                                }
                            }
                            capture.kws_hangover_steps = 11; // 11 * 32 ms = 352 ms hangover
                        }
                        if wake_hit.is_none() && capture.kws_hangover_steps > 0 {
                            if let Ok(Some(hit)) = kws_engine.accept_samples(&step.denoised_pcm16) {
                                wake_hit = Some(hit);
                            }
                            if !vad_gate {
                                capture.kws_hangover_steps =
                                    capture.kws_hangover_steps.saturating_sub(1);
                            }
                        } else if !vad_gate {
                            capture.kws_pre_roll.push_back(step.denoised_pcm16.clone());
                            if capture.kws_pre_roll.len() > 10 {
                                capture.kws_pre_roll.pop_front();
                            }
                        }

                        if let Some(hit) = wake_hit {
                            if verbose {
                                eprintln!(
                                    "[pace] KWS hit: {:?} ({} ms)",
                                    hit.keyword, hit.timestamp_ms
                                );
                            }
                            if hit.keyword.to_ascii_lowercase().contains("stop listening") {
                                dialog.window.enter_standby();
                                kws_engine.reset();
                                play_earcon_if_idle(
                                    standby_earcon_pcm16_le(tts.sample_rate()),
                                    tts.sample_rate(),
                                    &shutdown,
                                    &out_tx,
                                    &mut active_playback,
                                );
                            } else {
                                dialog.window.open_active(Instant::now(), false);
                                capture.wake_hit_this_turn = true;
                                if dialog.window.should_play_wake_earcon(capture.in_speech) {
                                    play_earcon_if_idle(
                                        wake_earcon_pcm16_le(tts.sample_rate()),
                                        tts.sample_rate(),
                                        &shutdown,
                                        &out_tx,
                                        &mut active_playback,
                                    );
                                }
                            }
                            voice_state.maybe_emit(
                                &ui_event_tx,
                                &dialog,
                                &active_playback,
                                &active_eval_worker,
                                capture.speech_started,
                                now,
                                true,
                            );
                        }
                    }

                    let is_speech = !step.is_dtx_zero
                        && if capture.in_speech {
                            step.prob >= 0.30
                        } else {
                            step.prob >= 0.45
                        };

                    if !capture.speech_started {
                        // Preserve ~320 ms idle pre-roll (10 x 32 ms steps).
                        capture.pre_roll_steps.push_back(step.clone());
                        if capture.pre_roll_steps.len() > 10 {
                            capture.pre_roll_steps.pop_front();
                        }
                        if capture.onset.push_step(&step) {
                            capture.onset.reset();
                            if verbose {
                                eprintln!(
                                    "[pace] VAD 5-of-7 onset (prob={:.2}, snr={:.1} dB)",
                                    step.prob, step.snr_db
                                );
                            }
                            capture.speech_started = true;
                            capture.speech_onset_at = Some(now);
                            let _ = dialog.window.on_user_speech_started(now);
                            capture.in_speech = true;
                            capture.was_barge_in = false;
                            capture.captured.clear();
                            capture.speech_steps.clear();
                            for pr in capture.pre_roll_steps.drain(..) {
                                capture.captured.extend_from_slice(&pr.denoised_pcm16);
                                capture.speech_steps.push(pr);
                            }
                            capture.last_speech_end = capture.captured.len();
                            capture.silence_ms = 0;
                            capture.probe1_done = false;
                            capture.rechecked = false;
                            capture.commit_target_ms = walking_hold_ms;
                        }
                    } else {
                        capture.captured.extend_from_slice(&step.denoised_pcm16);
                        capture.speech_steps.push(step);
                        if is_speech {
                            capture.in_speech = true;
                            capture.last_speech_end = capture.captured.len();
                            capture.silence_ms = 0;
                            capture.probe1_done = false;
                            capture.rechecked = false;
                            capture.commit_target_ms = walking_hold_ms;
                        } else {
                            capture.in_speech = false;
                            capture.silence_ms += STEP_MS;
                            if capture.silence_ms >= probe_ms && !capture.probe1_done {
                                capture.probe1_done = true;
                                let prefix = turn
                                    .probe_slice(&capture.captured, capture.last_speech_end);
                                if let Ok((p, _)) = turn.predict_complete(prefix) {
                                    capture.commit_target_ms =
                                        if capture.last_speech_end >= min_fast_samples
                                            && p >= confident_eot
                                        {
                                            fast_commit_ms
                                        } else {
                                            walking_hold_ms
                                        };
                                }
                            }

                            if capture.silence_ms >= capture.commit_target_ms {
                                if capture.commit_target_ms >= walking_hold_ms && !capture.rechecked
                                {
                                    capture.rechecked = true;
                                    if let Ok((p, _)) = turn.predict_complete(&capture.captured)
                                        && p < 0.35
                                    {
                                        capture.commit_target_ms += 400;
                                        continue;
                                    }
                                }

                                let end = (capture.last_speech_end + 5 * SILERO_CHUNK)
                                    .min(capture.captured.len());
                                let utt_raw = capture.captured[..end].to_vec();
                                let turn_steps = std::mem::take(&mut capture.speech_steps);
                                capture.captured.clear();
                                capture.speech_started = false;
                                let turn_onset_at = capture.speech_onset_at.take();
                                let mut active_window_open =
                                    dialog.window.on_user_speech_ended(Instant::now());
                                capture.in_speech = false;
                                capture.onset.reset();
                                let turn_barge_in = std::mem::take(&mut capture.was_barge_in);
                                let mut turn_wake_hit =
                                    std::mem::take(&mut capture.wake_hit_this_turn);
                                duck_guard.reset();
                                vad.reset();

                                let commit_stats = evaluate_voiced_commit(&turn_steps);
                                if !commit_stats.passed {
                                    if verbose {
                                        eprintln!(
                                            "[pace] Stage-1 discarded turn (voiced_ms={}, snr_p90={:.1} dB, harm={:.2}, conc={:.2})",
                                            commit_stats.voiced_ms,
                                            commit_stats.voiced_snr_p90_db,
                                            commit_stats.harmonic_ratio,
                                            commit_stats.max_peak_bin_conc
                                        );
                                    }
                                    restore_barge_in_mute_if_active(
                                        &mut dialog,
                                        &active_playback,
                                        verbose,
                                    );
                                    voice_state.maybe_emit(
                                        &ui_event_tx,
                                        &dialog,
                                        &active_playback,
                                        &active_eval_worker,
                                        capture.speech_started,
                                        now,
                                        false,
                                    );
                                    continue;
                                }

                                // Tap A: raw 80 Hz HPF voiced PCM strictly preserved for CAM++ and voiceprint enrollment.
                                let turn_hpf_raw: Vec<i16> = turn_steps
                                    .iter()
                                    .filter(|s| {
                                        !s.is_dtx_zero
                                            && s.voiced_like
                                            && s.peak_bin_conc <= SIREN_PEAK_BIN_CONC_MAX
                                    })
                                    .flat_map(|s| s.hpf_pcm16.iter().copied())
                                    .collect();
                                let turn_hpf_raw = if turn_hpf_raw.is_empty() {
                                    let all_hpf: Vec<i16> = turn_steps
                                        .iter()
                                        .flat_map(|s| s.hpf_pcm16.iter().copied())
                                        .collect();
                                    if all_hpf.is_empty() {
                                        utt_raw.clone()
                                    } else {
                                        all_hpf
                                    }
                                } else {
                                    turn_hpf_raw
                                };

                                // Live 5-clip voice enrollment path.
                                if let Some(enr) = dialog.enrollment.as_mut() {
                                    if commit_stats.voiced_ms < ENROLLMENT_MIN_VOICED_MS {
                                        let next_clip = enr.clips.len() + 1;
                                        if verbose {
                                            eprintln!(
                                                "[pace] enrollment clip {next_clip} rejected: voiced_ms={} < {ENROLLMENT_MIN_VOICED_MS}",
                                                commit_stats.voiced_ms
                                            );
                                        }
                                        let prompt = format!(
                                            "That was too short. Please say a full sentence for clip {next_clip} of {ENROLLMENT_CLIP_TARGET}."
                                        );
                                        emit_ui(
                                            &ui_event_tx,
                                            PipelineUiEvent::EnrollProgress {
                                                status: "clip_too_short".to_string(),
                                                clip_index: enr.clips.len(),
                                                target_clips: ENROLLMENT_CLIP_TARGET,
                                                voiced_ms: Some(commit_stats.voiced_ms),
                                                loo_mean: None,
                                                t_base: None,
                                                t_strict: None,
                                                message: prompt.clone(),
                                            },
                                        );
                                        speak_static_async(
                                            prompt,
                                            None,
                                            false,
                                            tts.clone(),
                                            &shutdown,
                                            &out_tx,
                                            &mut active_playback,
                                            &mut dialog,
                                            &mut backchannel,
                                            &ui_event_tx,
                                        );
                                        voice_state.maybe_emit(
                                            &ui_event_tx,
                                            &dialog,
                                            &active_playback,
                                            &active_eval_worker,
                                            capture.speech_started,
                                            now,
                                            false,
                                        );
                                        continue;
                                    }
                                    enr.clips.push(turn_hpf_raw);
                                    let collected = enr.clips.len();
                                    if collected < ENROLLMENT_CLIP_TARGET {
                                        let prompt = format!(
                                            "Got it, {collected} of {ENROLLMENT_CLIP_TARGET}. Say another full sentence."
                                        );
                                        emit_ui(
                                            &ui_event_tx,
                                            PipelineUiEvent::EnrollProgress {
                                                status: "clip_accepted".to_string(),
                                                clip_index: collected,
                                                target_clips: ENROLLMENT_CLIP_TARGET,
                                                voiced_ms: Some(commit_stats.voiced_ms),
                                                loo_mean: None,
                                                t_base: None,
                                                t_strict: None,
                                                message: prompt.clone(),
                                            },
                                        );
                                        speak_static_async(
                                            prompt,
                                            None,
                                            false,
                                            tts.clone(),
                                            &shutdown,
                                            &out_tx,
                                            &mut active_playback,
                                            &mut dialog,
                                            &mut backchannel,
                                            &ui_event_tx,
                                        );
                                    } else {
                                        emit_ui(
                                            &ui_event_tx,
                                            PipelineUiEvent::EnrollProgress {
                                                status: "clip_accepted".to_string(),
                                                clip_index: collected,
                                                target_clips: ENROLLMENT_CLIP_TARGET,
                                                voiced_ms: Some(commit_stats.voiced_ms),
                                                loo_mean: None,
                                                t_base: None,
                                                t_strict: None,
                                                message: format!(
                                                    "Got clip {collected} of {ENROLLMENT_CLIP_TARGET}."
                                                ),
                                            },
                                        );
                                        let finished_enr = dialog.enrollment.take().unwrap();
                                        if let Some(sv_arc) = speaker_verifier.clone() {
                                            emit_ui(
                                                &ui_event_tx,
                                                PipelineUiEvent::EnrollProgress {
                                                    status: "calibrating".to_string(),
                                                    clip_index: collected,
                                                    target_clips: ENROLLMENT_CLIP_TARGET,
                                                    voiced_ms: Some(commit_stats.voiced_ms),
                                                    loo_mean: None,
                                                    t_base: None,
                                                    t_strict: None,
                                                    message: "Calibrating voiceprint...".to_string(),
                                                },
                                            );
                                            let done_tx = enroll_done_tx.clone();
                                            tokio::spawn(async move {
                                                let mut sv_guard = sv_arc.lock_owned().await;
                                                let profile_name = finished_enr.profile;
                                                let clips = finished_enr.clips;
                                                let res = tokio::task::spawn_blocking(move || {
                                                    sv_guard.enroll_from_voiced_clips(
                                                        &profile_name,
                                                        &clips,
                                                    )
                                                })
                                                .await
                                                .unwrap_or_else(|e| {
                                                    Err(anyhow!("Enrollment task panicked: {e}"))
                                                });
                                                let _ = done_tx.send(EnrollmentFinished {
                                                    result: res,
                                                    reply_tx: finished_enr.reply_tx,
                                                });
                                            });
                                        } else {
                                            let msg =
                                                "Speaker verifier unavailable during enrollment";
                                            emit_ui(
                                                &ui_event_tx,
                                                PipelineUiEvent::EnrollProgress {
                                                    status: "failed".to_string(),
                                                    clip_index: collected,
                                                    target_clips: ENROLLMENT_CLIP_TARGET,
                                                    voiced_ms: None,
                                                    loo_mean: None,
                                                    t_base: None,
                                                    t_strict: None,
                                                    message: msg.to_string(),
                                                },
                                            );
                                            if let Some(tx) = finished_enr.reply_tx {
                                                let _ = tx.send(Err(anyhow!("{msg}")));
                                            }
                                        }
                                    }
                                    voice_state.maybe_emit(
                                        &ui_event_tx,
                                        &dialog,
                                        &active_playback,
                                        &active_eval_worker,
                                        capture.speech_started,
                                        now,
                                        false,
                                    );
                                    continue;
                                }

                                // WakeWindow standby gate: when KWS is loaded and window is closed,
                                // flush KWS lookahead once; if still not woken, drop silently (0 STT).
                                if dialog.effective_mode == ListeningMode::WakeWindow
                                    && !active_window_open
                                    && !turn_wake_hit
                                    && let Some(kws_engine) = kws.as_mut()
                                {
                                    if let Ok(Some(hit)) = kws_engine.flush()
                                        && !hit.keyword.to_ascii_lowercase().contains("stop listening")
                                    {
                                        dialog.window.open_active(Instant::now(), false);
                                        turn_wake_hit = true;
                                        active_window_open = true;
                                    }
                                    kws_engine.reset();
                                    if !turn_wake_hit {
                                        if verbose {
                                            eprintln!("[pace] WakeWindow standby dropped utterance (0 STT)");
                                        }
                                        restore_barge_in_mute_if_active(
                                            &mut dialog,
                                            &active_playback,
                                            verbose,
                                        );
                                        voice_state.maybe_emit(
                                            &ui_event_tx,
                                            &dialog,
                                            &active_playback,
                                            &active_eval_worker,
                                            capture.speech_started,
                                            now,
                                            false,
                                        );
                                        continue;
                                    }
                                }

                                // Pre-dispatch cancellable evaluation worker (SV -> STT -> DDSD).
                                // CRITICAL: Never cancels active playback or emits earcons until Approved!
                                if let Some(prev_eval) = active_eval_worker.take() {
                                    prev_eval.cancel();
                                }
                                let eval_cancel = shutdown.child_token();
                                active_eval_worker = Some(eval_cancel.clone());

                                let stt_c = stt.clone();
                                let sv_c = speaker_verifier.clone();
                                let vp_c = dialog.voiceprint.clone();
                                let ddsd_c = ddsd.clone();
                                let hw_c = if hotwords_enabled {
                                    hotwords.clone()
                                } else {
                                    Vec::new()
                                };
                                let pending_appr = pending_approvals.front().cloned();
                                let last_bot_utt = dialog.last_bot_utterance.clone();
                                let sec_since_bot = elapsed_since_bot_reply_at(
                                    dialog.last_bot_reply_at,
                                    turn_onset_at.unwrap_or_else(Instant::now),
                                );
                                let min_score_floor = listening.speaker_verif.min_score_floor;
                                let strict_floor = listening.speaker_verif.strict_floor;
                                let eval_tx_c = eval_tx.clone();

                                tokio::spawn(async move {
                                    run_pre_dispatch_eval(
                                        utt_raw,
                                        turn_hpf_raw,
                                        commit_stats.voiced_ms,
                                        commit_stats.voiced_snr_p90_db,
                                        hw_c,
                                        pending_appr,
                                        turn_barge_in,
                                        turn_wake_hit,
                                        active_window_open,
                                        last_bot_utt,
                                        sec_since_bot,
                                        min_score_floor,
                                        strict_floor,
                                        verbose,
                                        sv_c,
                                        vp_c,
                                        stt_c,
                                        ddsd_c,
                                        eval_tx_c,
                                        eval_cancel,
                                    )
                                    .await;
                                });
                            }
                        }
                    }

                    voice_state.maybe_emit(
                        &ui_event_tx,
                        &dialog,
                        &active_playback,
                        &active_eval_worker,
                        capture.speech_started,
                        now,
                        false,
                    );
                }
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn run_pre_dispatch_eval(
    utt_raw: Vec<i16>,
    turn_hpf_raw: Vec<i16>,
    voiced_ms: usize,
    voiced_snr_p90_db: f32,
    hotwords: Vec<String>,
    pending_approval: Option<HydratedApproval>,
    was_barge_in: bool,
    wake_hit: bool,
    active_window_open: bool,
    last_bot_utterance: Option<String>,
    sec_since_bot_reply: Option<f32>,
    min_score_floor: f32,
    strict_floor: f32,
    verbose: bool,
    speaker_verifier: Option<Arc<Mutex<SpeakerVerifier>>>,
    voiceprint: Option<VoiceprintProfile>,
    stt: Arc<Mutex<LiveStt>>,
    ddsd: Arc<DdsdGate>,
    eval_tx: mpsc::UnboundedSender<EvalOutcome>,
    cancel: CancellationToken,
) {
    // Stage 2: CAM++ Speaker Verification on raw 80 Hz HPF voiced PCM (NOT STT-normalized audio!).
    let sv_verdict = if let (Some(sv_arc), Some(vp)) = (speaker_verifier, voiceprint) {
        let sv_guard = tokio::select! {
            biased;
            _ = cancel.cancelled() => return,
            g = sv_arc.lock_owned() => g,
        };
        if cancel.is_cancelled() {
            return;
        }
        let emb_res = tokio::task::spawn_blocking(move || {
            let mut guard = sv_guard;
            guard.embed(&turn_hpf_raw)
        })
        .await;
        if cancel.is_cancelled() {
            return;
        }
        match emb_res {
            Ok(Ok(emb)) => {
                let cos = cosine_similarity(&emb, &vp.centroid);
                let verdict = evaluate_sv_score(
                    cos,
                    voiced_ms,
                    active_window_open,
                    pending_approval.is_some(),
                    min_score_floor,
                    strict_floor,
                    &vp,
                );
                if verbose {
                    eprintln!(
                        "[pace] SV cosine={cos:.3} voiced_ms={voiced_ms} verdict={verdict:?}"
                    );
                }
                if should_drop_sv_before_stt(verdict, voiced_ms, active_window_open, was_barge_in) {
                    if verbose && verdict == SpeakerVerdict::Uncertain {
                        eprintln!(
                            "[pace] SV dropped Uncertain before STT (voiced_ms={voiced_ms}, active_window={active_window_open}, barge_in={was_barge_in})"
                        );
                    }
                    if !cancel.is_cancelled() {
                        let _ = eval_tx.send(EvalOutcome::Ignored {
                            eval_cancel: cancel,
                            had_active_window: active_window_open,
                            notify_standby: false,
                            transcript: None,
                            stt_ms: None,
                            ddsd_decision: None,
                        });
                    }
                    return;
                }
                verdict
            }
            Ok(Err(e)) => {
                if verbose {
                    eprintln!("[pace] SV embed error: {e}");
                }
                SpeakerVerdict::Uncertain
            }
            Err(e) => {
                if verbose {
                    eprintln!("[pace] SV join error: {e}");
                }
                SpeakerVerdict::Uncertain
            }
        }
    } else {
        SpeakerVerdict::Unenrolled
    };

    // STT normalization (SNR-capped) + transcription.
    let (norm_pcm, _rms, peak) = audio::normalize_pcm16_for_stt_capped(&utt_raw, voiced_snr_p90_db);
    let t_stt = Instant::now();
    let stt_res = tokio::select! {
        biased;
        _ = cancel.cancelled() => return,
        r = async {
            let mut guard = stt.lock().await;
            guard.transcribe(&norm_pcm, &hotwords).await
        } => r,
    };
    if cancel.is_cancelled() {
        return;
    }

    let stt_elapsed_ms = t_stt.elapsed().as_secs_f64() * 1000.0;
    let stt_tr = match stt_res {
        Ok(tr) if is_intelligible_speech_transcript(&tr.text) => {
            if verbose {
                eprintln!("[pace] STT done in {:.1} ms: {:?}", stt_elapsed_ms, tr.text);
            }
            tr
        }
        Ok(tr) if !tr.text.trim().is_empty() => {
            if verbose {
                eprintln!("[pace] ignored non-speech transcript: {:?}", tr.text);
            }
            if !cancel.is_cancelled() {
                let _ = eval_tx.send(EvalOutcome::Ignored {
                    eval_cancel: cancel,
                    had_active_window: active_window_open,
                    notify_standby: false,
                    transcript: None,
                    stt_ms: None,
                    ddsd_decision: None,
                });
            }
            return;
        }
        Ok(_) => {
            if verbose {
                eprintln!(
                    "[pace] STT empty ({:.1} ms, voiced_ms={voiced_ms}, snr={voiced_snr_p90_db:.1} dB, peak={peak})",
                    stt_elapsed_ms
                );
            }
            let should_prompt = wake_hit
                || (active_window_open
                    && sv_verdict == SpeakerVerdict::VerifiedOwner
                    && voiced_ms >= 900
                    && voiced_snr_p90_db >= 12.0);
            if !cancel.is_cancelled() {
                if should_prompt {
                    let _ = eval_tx.send(EvalOutcome::SpeakDidntCatch {
                        eval_cancel: cancel,
                    });
                } else {
                    let _ = eval_tx.send(EvalOutcome::Ignored {
                        eval_cancel: cancel,
                        had_active_window: active_window_open,
                        notify_standby: false,
                        transcript: None,
                        stt_ms: None,
                        ddsd_decision: None,
                    });
                }
            }
            return;
        }
        Err(e) => {
            eprintln!("[pace] STT error: {e}");
            if !cancel.is_cancelled() {
                let _ = eval_tx.send(EvalOutcome::Ignored {
                    eval_cancel: cancel,
                    had_active_window: active_window_open,
                    notify_standby: false,
                    transcript: None,
                    stt_ms: None,
                    ddsd_decision: None,
                });
            }
            return;
        }
    };
    let stt_ms = if stt_tr.latency_ms > 0.0 {
        stt_tr.latency_ms
    } else {
        stt_elapsed_ms
    };

    // Stages 3 & 4: Pre-dispatch DDSD intentionality gate.
    let ddsd_input = DdsdInput {
        transcript: stt_tr.text.clone(),
        stt_confidence: stt_tr.confidence,
        no_speech_prob: stt_tr.no_speech_prob,
        avg_logprob: stt_tr.avg_logprob,
        audio_snr_db: Some(voiced_snr_p90_db),
        speaker_verdict: sv_verdict,
        wake_word_hit: wake_hit,
        active_window_open,
        is_speaking_now: was_barge_in,
        pending_approval: pending_approval.is_some(),
        last_bot_utterance,
        sec_since_bot_reply,
    };

    let ddsd_res = tokio::select! {
        biased;
        _ = cancel.cancelled() => return,
        r = ddsd.evaluate(&ddsd_input) => r,
    };
    if cancel.is_cancelled() {
        return;
    }

    if verbose {
        eprintln!(
            "[pace] DDSD {:?} ({}, llm={}, {:.1} ms, ${:.6})",
            ddsd_res.decision,
            ddsd_res.reason,
            ddsd_res.used_llm,
            ddsd_res.latency_ms,
            ddsd_res.cost_usd
        );
    }

    match ddsd_res.decision {
        DdsdDecision::Ignore => {
            if !cancel.is_cancelled() {
                let _ = eval_tx.send(EvalOutcome::Ignored {
                    eval_cancel: cancel,
                    had_active_window: active_window_open,
                    notify_standby: true,
                    transcript: Some(stt_tr.text),
                    stt_ms: Some(stt_ms),
                    ddsd_decision: Some("ignore"),
                });
            }
        }
        DdsdDecision::PauseListening => {
            let _ = eval_tx.send(EvalOutcome::PauseListening {
                eval_cancel: cancel,
                transcript: Some(stt_tr.text),
                stt_ms: Some(stt_ms),
            });
        }
        DdsdDecision::Accept => {
            let transcript = if ddsd_res.stripped_transcript.trim().is_empty() {
                stt_tr.text
            } else {
                ddsd_res.stripped_transcript
            };
            if !cancel.is_cancelled() {
                let _ = eval_tx.send(EvalOutcome::Approved {
                    eval_cancel: cancel,
                    transcript,
                    stt_ms,
                    sv_verdict,
                    was_barge_in,
                    pending_approval,
                });
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn run_approved_turn_worker(
    transcript: String,
    sv_verdict: SpeakerVerdict,
    has_voiceprint: bool,
    pending_approval: Option<HydratedApproval>,
    recent_notices: Vec<String>,
    was_barge_in: bool,
    approval_policy: ApprovalPolicy,
    ack_policy: AckPolicy,
    verbose: bool,
    turn_seq: u64,
    tts: Arc<LiveTts>,
    backend: Arc<dyn ConversationBackend>,
    pipe_writer: PcmPipeWriter,
    note_tx: tokio::sync::oneshot::Sender<Option<CompanionNotice>>,
    bot_reply_tx: mpsc::UnboundedSender<String>,
    ui_event_tx: Option<broadcast::Sender<PipelineUiEvent>>,
    cancel: CancellationToken,
) {
    let turn_t0 = Instant::now();
    if cancel.is_cancelled() {
        let _ = note_tx.send(None);
        pipe_writer.cancel_and_wake();
        return;
    }

    let sr = pipe_writer.sample_rate();
    let profile = tts.normalization_profile();

    // Local approval gate: ALWAYS runs when an approval is pending so approval/filler
    // utterances never leak to the coordinator LLM. When a voiceprint is enrolled,
    // `VoiceStrict` strictly requires `SpeakerVerdict::VerifiedOwner`.
    if let Some(appr) = pending_approval {
        match evaluate_approval_gate_for_speaker(
            &transcript,
            &appr,
            approval_policy,
            has_voiceprint,
            sv_verdict,
        ) {
            ApprovalGateOutcome::PassThrough => {}
            ApprovalGateOutcome::NotifyOnlyIntercept { spoken }
            | ApprovalGateOutcome::RejectedFiller { spoken } => {
                let _ = bot_reply_tx.send(spoken.clone());
                emit_ui(
                    &ui_event_tx,
                    PipelineUiEvent::Transcript {
                        role: "assistant".to_string(),
                        turn_id: turn_seq,
                        text: spoken.clone(),
                        is_final: true,
                        stt_ms: None,
                        ttfa_ms: Some(turn_t0.elapsed().as_secs_f64() * 1000.0),
                        ddsd_decision: None,
                    },
                );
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
                    Ok(()) => {
                        emit_ui(
                            &ui_event_tx,
                            PipelineUiEvent::ApprovalCleared {
                                request_id: appr.request_id.clone(),
                                resolution: decision.to_string(),
                            },
                        );
                        spoken
                    }
                    Err(e) => sanitize_spoken(&format!("Couldn't submit that approval: {e}")),
                };
                let _ = bot_reply_tx.send(reply.clone());
                emit_ui(
                    &ui_event_tx,
                    PipelineUiEvent::Transcript {
                        role: "assistant".to_string(),
                        turn_id: turn_seq,
                        text: reply.clone(),
                        is_final: true,
                        stt_ms: None,
                        ttfa_ms: Some(turn_t0.elapsed().as_secs_f64() * 1000.0),
                        ddsd_decision: None,
                    },
                );
                emit_ui(
                    &ui_event_tx,
                    PipelineUiEvent::Notice {
                        title: "Approval update".to_string(),
                        body: reply.clone(),
                    },
                );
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
    let mut ttfa_ms: Option<f64> = None;
    let mut earcon_armed = ack_policy == AckPolicy::Earcon;
    let earcon_timer = tokio::time::sleep(Duration::from_millis(EARCON_SILENCE_DELAY_MS));
    tokio::pin!(earcon_timer);
    let mut flush_armed = false;
    let clause_flush_timer = tokio::time::sleep(Duration::from_millis(200));
    tokio::pin!(clause_flush_timer);

    let mut note_tx = Some(note_tx);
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
                        if !got_first_delta {
                            ttfa_ms = Some(turn_t0.elapsed().as_secs_f64() * 1000.0);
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
                        // Post the companion text card immediately on TurnComplete
                        // rather than waiting for TTS drain so an interruption mid-playout
                        // never drops the written reply.
                        if !full_text.is_empty() {
                            let _ = bot_reply_tx.send(full_text.clone());
                            emit_ui(
                                &ui_event_tx,
                                PipelineUiEvent::Transcript {
                                    role: "assistant".to_string(),
                                    turn_id: turn_seq,
                                    text: full_text.clone(),
                                    is_final: true,
                                    stt_ms: None,
                                    ttfa_ms: Some(
                                        ttfa_ms
                                            .unwrap_or_else(|| turn_t0.elapsed().as_secs_f64() * 1000.0),
                                    ),
                                    ddsd_decision: None,
                                },
                            );
                            emit_ui(
                                &ui_event_tx,
                                PipelineUiEvent::Notice {
                                    title: "PACE reply".to_string(),
                                    body: full_text.clone(),
                                },
                            );
                            if let Some(tx) = note_tx.take() {
                                let _ = tx.send(Some(CompanionNotice::Status {
                                    title: "PACE reply".to_string(),
                                    body: full_text,
                                }));
                            }
                        }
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

    if let Some(tx) = note_tx.take() {
        let _ = tx.send(None);
    }
    pipe_writer.finish();
}

pub fn is_intelligible_speech_transcript(text: &str) -> bool {
    text.chars().any(|c| c.is_ascii_alphanumeric())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::audio::FRAME_MS;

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

    #[test]
    fn voice_strict_requires_verified_owner_when_voiceprint_enrolled() {
        let appr = HydratedApproval {
            thread_id: "thr-deploy".into(),
            thread_title: "Deploy Script".into(),
            project_title: "web-app".into(),
            request_id: "req-1".into(),
            prompt: "rm -rf dist && pnpm build".into(),
            reason: None,
            voice_eligible: true,
        };

        assert!(matches!(
            evaluate_approval_gate_for_speaker(
                "Approve once.",
                &appr,
                ApprovalPolicy::VoiceStrict,
                true,
                SpeakerVerdict::VerifiedOwner,
            ),
            ApprovalGateOutcome::Execute {
                decision: "accept",
                ..
            }
        ));
        assert!(matches!(
            evaluate_approval_gate_for_speaker(
                "Approve once.",
                &appr,
                ApprovalPolicy::VoiceStrict,
                true,
                SpeakerVerdict::Uncertain,
            ),
            ApprovalGateOutcome::NotifyOnlyIntercept { .. }
        ));
        assert!(matches!(
            evaluate_approval_gate_for_speaker(
                "Approve once.",
                &appr,
                ApprovalPolicy::VoiceStrict,
                true,
                SpeakerVerdict::RejectedBystander,
            ),
            ApprovalGateOutcome::NotifyOnlyIntercept { .. }
        ));
        assert!(matches!(
            evaluate_approval_gate_for_speaker(
                "Approve once.",
                &appr,
                ApprovalPolicy::VoiceStrict,
                true,
                SpeakerVerdict::Unenrolled,
            ),
            ApprovalGateOutcome::NotifyOnlyIntercept { .. }
        ));
    }

    #[test]
    fn approval_notices_omit_no_project_placeholder() {
        let no_proj = HydratedApproval {
            thread_id: "thr-chore".into(),
            thread_title: "Pace chore".into(),
            project_title: "No project".into(),
            request_id: "req-1".into(),
            prompt: "echo ok".into(),
            reason: None,
            voice_eligible: true,
        };
        let ann = format_approval_announcement(&no_proj, ApprovalPolicy::NotifyOnly);
        assert!(ann.contains("Approval needed for Pace chore:"));
        assert!(!ann.contains("in No project"));

        match evaluate_approval_gate("approve once", &no_proj, ApprovalPolicy::NotifyOnly) {
            ApprovalGateOutcome::NotifyOnlyIntercept { spoken } => {
                assert!(spoken.contains("approve Pace chore in the PACE app or T3."));
                assert!(!spoken.contains("in No project"));
            }
            other => panic!("unexpected outcome: {other:?}"),
        }

        let real_proj = HydratedApproval {
            project_title: "web-app".into(),
            thread_title: "Deploy Script".into(),
            ..no_proj
        };
        assert!(
            format_approval_announcement(&real_proj, ApprovalPolicy::NotifyOnly)
                .contains("Approval needed for Deploy Script in web-app:")
        );
    }

    #[test]
    fn elapsed_since_bot_reply_uses_speech_onset_not_commit_time() {
        let reply_at = Instant::now();
        let onset_at = reply_at + Duration::from_secs(6);
        assert_eq!(elapsed_since_bot_reply_at(None, onset_at), None);
        let dt = elapsed_since_bot_reply_at(Some(reply_at), onset_at).unwrap();
        assert!((dt - 6.0).abs() < 0.05, "expected ~6.0s, got {dt}");

        // Pre-reply onset saturates cleanly to 0.0 instead of panicking or going negative.
        let earlier = reply_at
            .checked_sub(Duration::from_secs(1))
            .unwrap_or(reply_at);
        assert_eq!(
            elapsed_since_bot_reply_at(Some(reply_at), earlier),
            Some(0.0)
        );
    }

    #[test]
    fn standby_chime_fires_only_on_active_to_standby_in_wake_window() {
        assert!(should_play_standby_chime_on_expiry(
            true,
            true,
            ListeningMode::WakeWindow,
            false
        ));
        assert!(!should_play_standby_chime_on_expiry(
            false,
            true,
            ListeningMode::WakeWindow,
            false
        ));
        assert!(!should_play_standby_chime_on_expiry(
            true,
            false,
            ListeningMode::WakeWindow,
            false
        ));
        assert!(!should_play_standby_chime_on_expiry(
            true,
            true,
            ListeningMode::VoiceprintSmart,
            false
        ));
        assert!(!should_play_standby_chime_on_expiry(
            true,
            true,
            ListeningMode::OpenFiltered,
            false
        ));
        assert!(!should_play_standby_chime_on_expiry(
            true,
            true,
            ListeningMode::WakeWindow,
            true
        ));
    }

    fn make_vad_step(
        prob: f32,
        rms: f32,
        snr_db: f32,
        sfm: f32,
        peak_bin_conc: f32,
        is_dtx_zero: bool,
    ) -> VadStep512 {
        VadStep512 {
            prob,
            rms,
            snr_db,
            sfm,
            pitch_rmax: 0.70,
            peak_bin_conc,
            is_dtx_zero,
            voiced_like: !is_dtx_zero && prob >= 0.35 && peak_bin_conc <= SIREN_PEAK_BIN_CONC_MAX,
            hpf_pcm16: vec![0i16; SILERO_CHUNK],
            denoised_pcm16: vec![0i16; SILERO_CHUNK],
        }
    }

    #[test]
    fn barge_in_step_rejects_short_glitches_and_narrowband_chimes_but_accepts_sustained_floor_take()
    {
        let strong_ft = Some(BackchannelVerdict {
            p_backchannel: 0.02,
            p_floor_take: 0.96,
            p_non_speech: 0.02,
            vad_prob: 0.92,
        });

        // 1. Narrowband chime/earcon echo (conc=0.84 / 0.96, matching live logs at 20:16:04 & 20:18:21)
        //    must NEVER duck or hard-stop even across 12 consecutive frames with strong p_floor_take.
        let mut guard = DuckAndVerifyGuard::default();
        let mut streak = 0u8;
        let chime_step = make_vad_step(0.95, 0.08, 22.0, 0.10, 0.84, false);
        for _ in 0..12 {
            let (act, _) = evaluate_barge_in_step(
                &chime_step,
                &mut guard,
                0.004,
                strong_ft,
                &mut streak,
                0.7,
                0.7,
            );
            assert_eq!(act, BargeInAction::None);
        }
        assert_eq!(streak, 0);

        // 2. DTX zero frame with stale floor_take verdict must never trigger barge-in.
        let dtx_step = make_vad_step(0.0, 0.0, -60.0, 1.0, 0.0, true);
        let (dtx_act, _) = evaluate_barge_in_step(
            &dtx_step,
            &mut guard,
            0.004,
            strong_ft,
            &mut streak,
            0.7,
            0.7,
        );
        assert_eq!(dtx_act, BargeInAction::None);

        // 3. Brief 96 ms burst (3 steps) ducks on step 2, never hard-stops, then restores 100% on silence.
        let voice_step = make_vad_step(0.90, 0.06, 20.0, 0.15, 0.35, false);
        let silent_step = make_vad_step(0.05, 0.002, 0.0, 0.80, 0.20, false);
        let (a1, _) = evaluate_barge_in_step(
            &voice_step,
            &mut guard,
            0.004,
            strong_ft,
            &mut streak,
            0.7,
            0.7,
        );
        assert_eq!(a1, BargeInAction::None);
        let (a2, _) = evaluate_barge_in_step(
            &voice_step,
            &mut guard,
            0.004,
            strong_ft,
            &mut streak,
            0.7,
            0.7,
        );
        assert_eq!(a2, BargeInAction::Duck { volume_pct: 12 });
        let (a3, _) = evaluate_barge_in_step(
            &voice_step,
            &mut guard,
            0.004,
            strong_ft,
            &mut streak,
            0.7,
            0.7,
        );
        assert_eq!(a3, BargeInAction::None);
        let mut resumed = false;
        for _ in 0..25 {
            let (act, _) = evaluate_barge_in_step(
                &silent_step,
                &mut guard,
                0.004,
                None,
                &mut streak,
                0.7,
                0.7,
            );
            if act == BargeInAction::ResumeFullVolume {
                resumed = true;
            }
        }
        assert!(resumed, "ducked false alarm must restore 100% volume");
        assert!(!guard.is_ducked());

        // 4. Sustained qualified floor-take (4 steps = 128 ms) ducks at step 2 and hard-stops at step 4.
        let mut saw_duck = false;
        let mut saw_stop = false;
        for _ in 0..4 {
            let (act, _) = evaluate_barge_in_step(
                &voice_step,
                &mut guard,
                0.004,
                strong_ft,
                &mut streak,
                0.7,
                0.7,
            );
            if act == (BargeInAction::Duck { volume_pct: 12 }) {
                saw_duck = true;
            }
            if act == BargeInAction::HardStop {
                saw_stop = true;
            }
        }
        assert!(saw_duck);
        assert!(saw_stop);

        // 5. Backchannel nod suppresses DuckAndVerifyGuard barge-in.
        let mut bc_guard = DuckAndVerifyGuard::default();
        let mut bc_streak = 0u8;
        let nod = Some(BackchannelVerdict {
            p_backchannel: 0.88,
            p_floor_take: 0.04,
            p_non_speech: 0.08,
            vad_prob: 0.85,
        });
        let mut suppressed_any = false;
        for _ in 0..10 {
            let (act, suppressed) = evaluate_barge_in_step(
                &voice_step,
                &mut bc_guard,
                0.004,
                nod,
                &mut bc_streak,
                0.7,
                0.7,
            );
            assert_eq!(act, BargeInAction::None);
            if suppressed {
                suppressed_any = true;
            }
        }
        assert!(suppressed_any);
    }

    #[test]
    fn silent_thinking_turn_is_not_actively_speaking_and_false_barge_in_unmutes_cleanly() {
        let shutdown = CancellationToken::new();
        let (out_tx, mut out_rx) = mpsc::unbounded_channel();
        let mut active_playback = None;
        let (active, _note_tx) = spawn_outbound_turn(
            &shutdown,
            24_000,
            String::new(),
            false,
            &out_tx,
            &mut active_playback,
        );
        let outbound = out_rx.try_recv().unwrap();
        active_playback = Some(active);

        // While waiting on agent tool calls (before real speech PCM), reply is active
        // (keeps wake window paused) but NOT actively speaking (barge-in gate stays off).
        assert!(is_bot_reply_active(&active_playback));
        assert!(!is_bot_audio_actively_speaking(&active_playback));

        // Muting during barge-in capture and discarding on false alarm restores 100% volume
        // without cancelling the underlying reply turn.
        let mut dialog = DialogState::new(&ListeningConfig::default(), None, false);
        dialog.barge_in_muted = true;
        if let Some(p) = active_playback.as_ref() {
            p.telemetry.set_volume(0.0);
            let _ = p.volume_tx.send(0.0);
        }
        assert_eq!(*outbound.volume_rx.borrow(), 0.0);

        restore_barge_in_mute_if_active(&mut dialog, &active_playback, false);
        assert!(!dialog.barge_in_muted);
        assert_eq!(*outbound.volume_rx.borrow(), 1.0);
        assert!(!outbound.cancel.is_cancelled());
        assert!(is_bot_reply_active(&active_playback));
    }

    struct StubTurnBackend {
        events_tx: tokio::sync::broadcast::Sender<ConversationEvent>,
    }

    #[async_trait::async_trait]
    impl ConversationBackend for StubTurnBackend {
        async fn connect(&self) -> Result<()> {
            Ok(())
        }
        fn subscribe_events(&self) -> tokio::sync::broadcast::Receiver<ConversationEvent> {
            self.events_tx.subscribe()
        }
        async fn send_turn(&self, _text: &str, _opts: TurnOptions) -> Result<u64> {
            let tx = self.events_tx.clone();
            tokio::spawn(async move {
                let _ = tx.send(ConversationEvent::TextDelta {
                    turn_gen: 1,
                    phase: "final_answer".to_string(),
                    chunk: "All 119 tests passed and the release is ready.".to_string(),
                    done: true,
                });
                let _ = tx.send(ConversationEvent::TurnComplete {
                    turn_gen: 1,
                    full_text: "All 119 tests passed and the release is ready.".to_string(),
                });
            });
            Ok(1)
        }
        async fn interrupt(&self, _reason: &str) -> Result<()> {
            Ok(())
        }
        async fn respond_approval(&self, _t: &str, _r: &str, _d: &str) -> Result<()> {
            Ok(())
        }
        async fn status_summary(&self) -> Result<String> {
            Ok(String::new())
        }
        async fn disconnect(&self) -> Result<()> {
            Ok(())
        }
    }

    #[tokio::test]
    async fn turn_complete_posts_companion_notice_even_if_tts_cancelled_before_drain() {
        // Loopback TTS endpoint that accepts the HTTP request and stalls until cancelled,
        // simulating a slow TTS drain interrupted mid-playout.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let _stall_tts = tokio::spawn(async move {
            if let Ok((_sock, _)) = listener.accept().await {
                tokio::time::sleep(Duration::from_secs(5)).await;
            }
        });

        let tts = Arc::new(LiveTts::Cloud(CloudTtsClient::new(
            "openai".to_string(),
            None,
            None,
            Some(format!("http://{addr}/tts")),
            Some("test-key".to_string()),
            None,
        )));
        let (events_tx, _) = tokio::sync::broadcast::channel(16);
        let backend: Arc<dyn ConversationBackend> = Arc::new(StubTurnBackend { events_tx });
        let cancel = CancellationToken::new();
        let (pipe_writer, _pipe_reader, _tel) = PipeMediaSource::pair(24_000, cancel.clone());
        let (note_tx, note_rx) = tokio::sync::oneshot::channel();
        let (bot_reply_tx, mut bot_reply_rx) = mpsc::unbounded_channel();

        let worker_cancel = cancel.clone();
        let handle = tokio::spawn(async move {
            run_approved_turn_worker(
                "What's the status?".to_string(),
                SpeakerVerdict::VerifiedOwner,
                true,
                None,
                Vec::new(),
                false,
                ApprovalPolicy::NotifyOnly,
                AckPolicy::None,
                false,
                1,
                tts,
                backend,
                pipe_writer,
                note_tx,
                bot_reply_tx,
                None,
                worker_cancel,
            )
            .await;
        });

        // Companion notice must arrive immediately on TurnComplete even while TTS is still stalled.
        let notice = tokio::time::timeout(Duration::from_secs(2), note_rx)
            .await
            .expect("companion notice timed out waiting for TTS drain")
            .expect("note_tx dropped")
            .expect("expected Some(CompanionNotice::Status)");
        match notice {
            CompanionNotice::Status { title, body } => {
                assert_eq!(title, "PACE reply");
                assert_eq!(body, "All 119 tests passed and the release is ready.");
            }
            other => panic!("unexpected companion notice: {other:?}"),
        }
        assert_eq!(
            bot_reply_rx.try_recv().unwrap(),
            "All 119 tests passed and the release is ready."
        );

        // Cancelling TTS mid-drain now completes cleanly without losing the posted notice.
        cancel.cancel();
        tokio::time::timeout(Duration::from_secs(2), handle)
            .await
            .expect("worker did not exit after cancel")
            .unwrap();
    }

    struct StubLocalStt {
        transcript: String,
    }

    impl LocalSttEngine for StubLocalStt {
        fn actual_device(&self) -> &str {
            "cpu"
        }
        fn engine_name(&self) -> &str {
            "stub"
        }
        fn transcribe(&mut self, _pcm16: &[i16], _hotwords: &[String]) -> Result<(String, f64)> {
            Ok((self.transcript.clone(), 5.0))
        }
    }

    struct DelayedTurnBackend {
        events_tx: tokio::sync::broadcast::Sender<ConversationEvent>,
        delay_ms: u64,
        reply: String,
    }

    #[async_trait::async_trait]
    impl ConversationBackend for DelayedTurnBackend {
        async fn connect(&self) -> Result<()> {
            Ok(())
        }
        fn subscribe_events(&self) -> tokio::sync::broadcast::Receiver<ConversationEvent> {
            self.events_tx.subscribe()
        }
        async fn send_turn(&self, _text: &str, _opts: TurnOptions) -> Result<u64> {
            let tx = self.events_tx.clone();
            let delay = self.delay_ms;
            let reply = self.reply.clone();
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_millis(delay)).await;
                let _ = tx.send(ConversationEvent::TextDelta {
                    turn_gen: 1,
                    phase: "final_answer".to_string(),
                    chunk: reply.clone(),
                    done: true,
                });
                let _ = tx.send(ConversationEvent::TurnComplete {
                    turn_gen: 1,
                    full_text: reply,
                });
            });
            Ok(1)
        }
        async fn interrupt(&self, _reason: &str) -> Result<()> {
            Ok(())
        }
        async fn respond_approval(&self, _t: &str, _r: &str, _d: &str) -> Result<()> {
            Ok(())
        }
        async fn status_summary(&self) -> Result<String> {
            Ok(String::new())
        }
        async fn disconnect(&self) -> Result<()> {
            Ok(())
        }
    }

    fn build_pcm16_wav_24k(samples_i16: &[i16]) -> Vec<u8> {
        let data_len = (samples_i16.len() * 2) as u32;
        let mut wav = Vec::with_capacity(44 + data_len as usize);
        wav.extend_from_slice(b"RIFF");
        wav.extend_from_slice(&(36 + data_len).to_le_bytes());
        wav.extend_from_slice(b"WAVEfmt ");
        wav.extend_from_slice(&16u32.to_le_bytes());
        wav.extend_from_slice(&1u16.to_le_bytes());
        wav.extend_from_slice(&1u16.to_le_bytes());
        wav.extend_from_slice(&24_000u32.to_le_bytes());
        wav.extend_from_slice(&48_000u32.to_le_bytes());
        wav.extend_from_slice(&2u16.to_le_bytes());
        wav.extend_from_slice(&16u16.to_le_bytes());
        wav.extend_from_slice(b"data");
        wav.extend_from_slice(&data_len.to_le_bytes());
        for &s in samples_i16 {
            wav.extend_from_slice(&s.to_le_bytes());
        }
        wav
    }

    #[tokio::test]
    async fn real_pipeline_survives_earcon_echo_and_short_blip_when_models_env_set() {
        let Ok(models_dir) = std::env::var("PACE_REAL_MODELS_DIR") else {
            return;
        };
        let models_dir = std::path::Path::new(&models_dir);
        let ort_dylib = models_dir
            .parent()
            .unwrap_or(models_dir)
            .join("lib")
            .join(crate::speech::ort_dylib_filename());
        crate::speech::init_ort(&ort_dylib, "cpu").unwrap();

        let vad = SileroVad::load(&crate::assets::resolve_silero_vad_path(models_dir)).unwrap();
        let turn =
            SmartTurnDetector::load(&models_dir.join("smart-turn-v3.2-cpu.onnx"), 240, 600, 800)
                .unwrap();
        let backchannel =
            Some(BackchannelDetector::load(&models_dir.join("backchannel-fp32.onnx")).unwrap());

        // Loopback TTS server returning 1.0 s of 24 kHz WAV speech.
        let tts_samples: Vec<i16> = (0..24_000)
            .map(|i| ((i as f32 * 0.08).sin() * 6000.0) as i16)
            .collect();
        let wav_bytes = build_pcm16_wav_24k(&tts_samples);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let tts_server = tokio::spawn(async move {
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            if let Ok((mut sock, _)) = listener.accept().await {
                let mut req = [0u8; 4096];
                let _ = sock.read(&mut req).await;
                let hdr = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: audio/wav\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    wav_bytes.len()
                );
                let _ = sock.write_all(hdr.as_bytes()).await;
                let _ = sock.write_all(&wav_bytes).await;
            }
        });

        let (events_tx, _) = tokio::sync::broadcast::channel(16);
        let expected_reply = "All 119 tests passed and the release is ready.".to_string();
        let backend: Arc<dyn ConversationBackend> = Arc::new(DelayedTurnBackend {
            events_tx,
            delay_ms: 600,
            reply: expected_reply.clone(),
        });
        let stt = Arc::new(Mutex::new(LiveStt::Local(Box::new(StubLocalStt {
            transcript: "Hey PACE, check the release status.".to_string(),
        }))));
        let tts = Arc::new(LiveTts::Cloud(CloudTtsClient::new(
            "openai".to_string(),
            None,
            None,
            Some(format!("http://{addr}/tts")),
            Some("test-key".to_string()),
            None,
        )));

        let mut listening = ListeningConfig {
            mode: ListeningMode::OpenFiltered,
            ..Default::default()
        };
        listening.backchannel.enabled = true;
        let ddsd = Arc::new(DdsdGate::new(listening.ddsd.clone(), None, None));

        let deps = VoicePipelineDeps {
            backend,
            vad,
            turn,
            stt,
            tts,
            approval_policy: ApprovalPolicy::NotifyOnly,
            ack_policy: AckPolicy::Earcon,
            probe_ms: 240,
            fast_commit_ms: 600,
            walking_hold_ms: 800,
            hotwords_enabled: false,
            host_denoiser: HostDenoiserMode::Gtcrn,
            verbose: false,
            listening,
            speaker_verifier: None,
            voiceprint: None,
            backchannel,
            kws: None,
            ddsd,
        };

        let shutdown = CancellationToken::new();
        let (in_tx, in_rx) = mpsc::unbounded_channel();
        let (_cs_tx, cs_rx) = mpsc::unbounded_channel();
        let (_ctrl_tx, ctrl_rx) = mpsc::unbounded_channel();
        let (out_tx, mut out_rx) = mpsc::unbounded_channel();

        let pipe_task = tokio::spawn(run_voice_pipeline(
            deps,
            shutdown.clone(),
            in_rx,
            cs_rx,
            ctrl_rx,
            out_tx,
        ));

        // 1. Feed a real multi-harmonic speech-like utterance (640 ms) + trailing silence so VAD commits.
        let mut speech_utt = Vec::with_capacity(16_000);
        for i in 0..10_240 {
            let t = i as f32 / 16_000.0;
            let f0 = 150.0 + 30.0 * (2.0 * std::f32::consts::PI * 3.0 * t).sin();
            let s = 0.25 * (2.0 * std::f32::consts::PI * f0 * t).sin()
                + 0.20 * (2.0 * std::f32::consts::PI * 2.0 * f0 * t).sin()
                + 0.15 * (2.0 * std::f32::consts::PI * 3.0 * f0 * t).sin()
                + 0.10 * (2.0 * std::f32::consts::PI * 5.0 * f0 * t).sin();
            speech_utt.push((s * 24_000.0).clamp(-32_767.0, 32_767.0) as i16);
        }
        for chunk in speech_utt.chunks(320) {
            in_tx.send(IngressAudio::live(chunk.to_vec())).unwrap();
        }
        for _ in 0..80 {
            in_tx
                .send(IngressAudio::synthetic_silence(vec![0i16; 320]))
                .unwrap();
        }

        // Wait for the OutboundTurn spawned when the user's utterance is approved.
        let mut outbound = tokio::time::timeout(Duration::from_secs(5), out_rx.recv())
            .await
            .expect("timed out waiting for outbound turn")
            .expect("out_rx closed");

        // Drain pipe_reader in background just like live audio egress does so earcon & TTS telemetry advance.
        let reader_task = tokio::task::spawn_blocking(move || {
            use std::io::Read;
            let mut total_bytes = 0usize;
            let mut buf = [0u8; 1920];
            loop {
                match outbound.pipe_reader.read(&mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        if buf[..n].iter().any(|&b| b != 0) {
                            total_bytes += n;
                        }
                    }
                }
            }
            total_bytes
        });

        // 2. At t=420 ms (right after warm earcon plays during silent tool-call wait), inject
        //    an acoustic echo of the 90 ms warm marimba earcon + a 64 ms pure-tone blip.
        tokio::time::sleep(Duration::from_millis(420)).await;
        let earcon_echo: Vec<i16> = (0..1440)
            .map(|i| {
                let t = i as f32 / 16_000.0;
                let s = (2.0 * std::f32::consts::PI * 523.25 * t).sin() * 0.5
                    + (2.0 * std::f32::consts::PI * 783.99 * t).sin() * 0.25;
                (s * 18_000.0) as i16
            })
            .collect();
        for chunk in earcon_echo.chunks(320) {
            in_tx.send(IngressAudio::live(chunk.to_vec())).unwrap();
        }
        for _ in 0..40 {
            in_tx
                .send(IngressAudio::synthetic_silence(vec![0i16; 320]))
                .unwrap();
        }

        // 3. Observable result: companion notice MUST arrive intact, turn MUST NOT be cancelled,
        //    and non-zero synthesized speech bytes MUST drain through the pipe!
        let notice = tokio::time::timeout(Duration::from_secs(5), outbound.companion_note_rx)
            .await
            .expect("timed out waiting for companion notice")
            .expect("note_tx dropped")
            .expect("companion notice was dropped (None)");
        match notice {
            CompanionNotice::Status { title, body } => {
                assert_eq!(title, "PACE reply");
                assert_eq!(body, expected_reply);
            }
            other => panic!("unexpected notice: {other:?}"),
        }
        assert!(
            !outbound.cancel.is_cancelled(),
            "outbound turn must not be cancelled by earcon echo during thinking wait"
        );
        let non_zero_bytes = tokio::time::timeout(Duration::from_secs(5), reader_task)
            .await
            .expect("timed out draining pipe")
            .unwrap();
        assert!(
            non_zero_bytes >= 24_000 * 4,
            "expected full 1.0 s of f32le TTS audio (96000 bytes), got {non_zero_bytes}"
        );

        shutdown.cancel();
        let _ = tokio::time::timeout(Duration::from_secs(2), pipe_task).await;
        let _ = tts_server.await;
    }

    struct FakeVad {
        process_calls: Arc<std::sync::atomic::AtomicUsize>,
        bypass_state: Arc<std::sync::atomic::AtomicBool>,
        /// Optional queued steps to emit per `process_ingress` call (if empty, emits 1 silence step).
        scripted_steps: VecDeque<VadStep512>,
    }

    impl FakeVad {
        fn new(
            process_calls: Arc<std::sync::atomic::AtomicUsize>,
            bypass_state: Arc<std::sync::atomic::AtomicBool>,
        ) -> Self {
            Self {
                process_calls,
                bypass_state,
                scripted_steps: VecDeque::new(),
            }
        }
    }

    impl PipelineVad for FakeVad {
        fn process_ingress(&mut self, ingress: &IngressAudio) -> Result<Vec<VadStep512>> {
            self.process_calls.fetch_add(1, Ordering::SeqCst);
            if let Some(step) = self.scripted_steps.pop_front() {
                return Ok(vec![step]);
            }
            if ingress.is_synthetic_silence {
                Ok(vec![make_vad_step(0.02, 0.001, 0.0, 0.90, 0.15, true)])
            } else {
                Ok(vec![make_vad_step(0.05, 0.002, 0.0, 0.85, 0.20, false)])
            }
        }

        fn reset(&mut self) {}

        fn noise_floor_rms(&self) -> f32 {
            0.003
        }

        fn set_denoiser_bypass(&mut self, bypass: bool) {
            self.bypass_state.store(bypass, Ordering::SeqCst);
        }
    }

    struct FakeTurnDetector;

    impl PipelineTurnDetector for FakeTurnDetector {
        fn min_fast_commit_samples(&self) -> usize {
            512 * 4
        }

        fn confident_eot_prob(&self) -> f32 {
            0.90
        }

        fn probe_slice<'a>(&self, captured: &'a [i16], last_speech_end: usize) -> &'a [i16] {
            &captured[..last_speech_end.min(captured.len())]
        }

        fn predict_complete(&mut self, _pcm16: &[i16]) -> Result<(f32, f64)> {
            Ok((0.99, 1.0))
        }
    }

    struct RecordingStt {
        transcript: String,
        recorded_hotwords: Arc<std::sync::Mutex<Vec<Vec<String>>>>,
        recorded_max_abs: Arc<std::sync::Mutex<Vec<i16>>>,
    }

    impl LocalSttEngine for RecordingStt {
        fn actual_device(&self) -> &str {
            "cpu"
        }

        fn engine_name(&self) -> &str {
            "recording-stub"
        }

        fn transcribe(&mut self, pcm16: &[i16], hotwords: &[String]) -> Result<(String, f64)> {
            self.recorded_hotwords
                .lock()
                .unwrap()
                .push(hotwords.to_vec());
            let max_abs = pcm16.iter().map(|&s| s.saturating_abs()).max().unwrap_or(0);
            self.recorded_max_abs.lock().unwrap().push(max_abs);
            Ok((self.transcript.clone(), 12.5))
        }
    }

    type RecordedTurns = Arc<std::sync::Mutex<Vec<(String, Option<String>)>>>;

    struct ConfigurableStubBackend {
        events_tx: broadcast::Sender<ConversationEvent>,
        vocabulary: Vec<String>,
        approvals: Vec<HydratedApproval>,
        reply: String,
        disconnected: Arc<std::sync::atomic::AtomicBool>,
        turns_received: RecordedTurns,
    }

    #[async_trait::async_trait]
    impl ConversationBackend for ConfigurableStubBackend {
        async fn connect(&self) -> Result<()> {
            Ok(())
        }

        fn subscribe_events(&self) -> broadcast::Receiver<ConversationEvent> {
            self.events_tx.subscribe()
        }

        async fn initial_vocabulary(&self) -> Vec<String> {
            self.vocabulary.clone()
        }

        async fn pending_approvals(&self) -> Vec<HydratedApproval> {
            self.approvals.clone()
        }

        async fn send_turn(&self, text: &str, opts: TurnOptions) -> Result<u64> {
            self.turns_received
                .lock()
                .unwrap()
                .push((text.to_string(), opts.already_acknowledged));
            let tx = self.events_tx.clone();
            let reply = self.reply.clone();
            tokio::spawn(async move {
                let _ = tx.send(ConversationEvent::TextDelta {
                    turn_gen: 1,
                    phase: "final_answer".to_string(),
                    chunk: reply.clone(),
                    done: true,
                });
                let _ = tx.send(ConversationEvent::TurnComplete {
                    turn_gen: 1,
                    full_text: reply,
                });
            });
            Ok(1)
        }

        async fn interrupt(&self, _reason: &str) -> Result<()> {
            Ok(())
        }

        async fn respond_approval(&self, _t: &str, _r: &str, _d: &str) -> Result<()> {
            Ok(())
        }

        async fn status_summary(&self) -> Result<String> {
            Ok(String::new())
        }

        async fn disconnect(&self) -> Result<()> {
            self.disconnected.store(true, Ordering::SeqCst);
            Ok(())
        }
    }

    async fn spawn_fast_loopback_tts() -> (Arc<LiveTts>, tokio::task::JoinHandle<()>) {
        let wav_bytes = build_pcm16_wav_24k(&vec![0i16; 480]);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = tokio::spawn(async move {
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            while let Ok((mut sock, _)) = listener.accept().await {
                let wav = wav_bytes.clone();
                tokio::spawn(async move {
                    let mut req = [0u8; 4096];
                    let _ = sock.read(&mut req).await;
                    let hdr = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: audio/wav\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        wav.len()
                    );
                    let _ = sock.write_all(hdr.as_bytes()).await;
                    let _ = sock.write_all(&wav).await;
                });
            }
        });
        let tts = Arc::new(LiveTts::Cloud(CloudTtsClient::new(
            "openai".to_string(),
            None,
            None,
            Some(format!("http://{addr}/v1")),
            Some("test-key".to_string()),
            None,
        )));
        (tts, handle)
    }

    async fn recv_ui_event_matching<F>(
        rx: &mut broadcast::Receiver<PipelineUiEvent>,
        pred: F,
    ) -> PipelineUiEvent
    where
        F: Fn(&PipelineUiEvent) -> bool,
    {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
        loop {
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            assert!(
                !remaining.is_zero(),
                "timed out waiting for PipelineUiEvent"
            );
            match tokio::time::timeout(remaining, rx.recv()).await {
                Ok(Ok(ev)) if pred(&ev) => return ev,
                Ok(Ok(_)) => continue,
                Ok(Err(broadcast::error::RecvError::Lagged(_))) => continue,
                Ok(Err(broadcast::error::RecvError::Closed)) => {
                    panic!("ui_event channel closed before expected event")
                }
                Err(_) => panic!("timed out waiting for PipelineUiEvent"),
            }
        }
    }

    #[tokio::test]
    async fn pipeline_control_mute_barge_in_cancel_enrollment_and_events() {
        let (tts, tts_server) = spawn_fast_loopback_tts().await;
        let (events_tx, _) = broadcast::channel(16);
        let backend: Arc<dyn ConversationBackend> = Arc::new(ConfigurableStubBackend {
            events_tx,
            vocabulary: vec!["pace".to_string()],
            approvals: Vec::new(),
            reply: "Ready.".to_string(),
            disconnected: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            turns_received: Arc::new(std::sync::Mutex::new(Vec::new())),
        });

        let process_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let bypass_state = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let vad = FakeVad::new(process_calls.clone(), bypass_state.clone());

        let stt = Arc::new(Mutex::new(LiveStt::Local(Box::new(StubLocalStt {
            transcript: "Hey PACE, check status.".to_string(),
        }))));
        let mut listening = ListeningConfig {
            mode: ListeningMode::WakeWindow,
            unmute_opens_window: true,
            ..Default::default()
        };
        listening.ddsd.enabled = false;
        let ddsd = Arc::new(DdsdGate::new(listening.ddsd.clone(), None, None));

        let shutdown = CancellationToken::new();
        let (in_tx, in_rx) = mpsc::unbounded_channel();
        let (cs_tx, cs_rx) = mpsc::unbounded_channel();
        let (ctrl_tx, ctrl_rx) = mpsc::unbounded_channel();
        let (out_tx, mut out_rx) = mpsc::unbounded_channel();
        let (ui_tx, mut ui_rx) = broadcast::channel(64);

        let pipe_task = tokio::spawn(run_voice_pipeline_inner(
            backend,
            vad,
            FakeTurnDetector,
            stt,
            tts,
            ApprovalPolicy::NotifyOnly,
            AckPolicy::None,
            128,
            128,
            128,
            true,
            HostDenoiserMode::Gtcrn,
            false,
            listening.clone(),
            None,
            None,
            None,
            None,
            ddsd,
            shutdown.clone(),
            in_rx,
            cs_rx,
            ctrl_rx,
            out_tx,
            Some(ui_tx.clone()),
        ));

        // 1. Initial VoiceState event emitted on startup.
        let init_ev = recv_ui_event_matching(&mut ui_rx, |ev| {
            matches!(ev, PipelineUiEvent::VoiceState { .. })
        })
        .await;
        let init_json = serde_json::to_value(&init_ev).unwrap();
        assert_eq!(init_json["event"], "VoiceState");
        assert_eq!(init_json["data"]["listening_state"], "standby");
        assert_eq!(init_json["data"]["muted"], false);

        // 2. SetClientNsActive toggles denoiser bypass on VAD.
        ctrl_tx
            .send(PipelineControl::SetClientNsActive(true))
            .unwrap();
        tokio::time::sleep(Duration::from_millis(30)).await;
        assert!(bypass_state.load(Ordering::SeqCst));
        ctrl_tx
            .send(PipelineControl::SetClientNsActive(false))
            .unwrap();
        tokio::time::sleep(Duration::from_millis(30)).await;
        assert!(!bypass_state.load(Ordering::SeqCst));

        // 3. SetMuted(true) emits muted VoiceState and ignores live IngressAudio frames.
        ctrl_tx.send(PipelineControl::SetMuted(true)).unwrap();
        let muted_ev = recv_ui_event_matching(&mut ui_rx, |ev| {
            matches!(
                ev,
                PipelineUiEvent::VoiceState {
                    muted: true,
                    listening_state,
                    ..
                } if listening_state == "muted"
            )
        })
        .await;
        assert!(matches!(
            muted_ev,
            PipelineUiEvent::VoiceState { muted: true, .. }
        ));

        for _ in 0..5 {
            in_tx
                .send(IngressAudio::live(vec![500i16; SILERO_CHUNK]))
                .unwrap();
        }
        tokio::time::sleep(Duration::from_millis(40)).await;
        assert_eq!(
            process_calls.load(Ordering::SeqCst),
            0,
            "muted pipeline must ignore live IngressAudio frames"
        );

        // 4. SetMuted(false) with unmute_opens_window opens active window & plays wake earcon.
        ctrl_tx.send(PipelineControl::SetMuted(false)).unwrap();
        let unmuted_ev = recv_ui_event_matching(&mut ui_rx, |ev| {
            matches!(
                ev,
                PipelineUiEvent::VoiceState {
                    muted: false,
                    listening_state,
                    window_remaining_ms: Some(_),
                    ..
                } if listening_state == "active"
            )
        })
        .await;
        assert!(matches!(
            unmuted_ev,
            PipelineUiEvent::VoiceState {
                muted: false,
                window_remaining_ms: Some(ms),
                ..
            } if ms > 0
        ));
        let earcon_turn = tokio::time::timeout(Duration::from_secs(2), out_rx.recv())
            .await
            .expect("expected wake earcon on unmute")
            .unwrap();
        drop(earcon_turn);

        // 5. BargeInStop hard-stops active playback cleanly.
        cs_tx.send(()).unwrap();
        let greeting_turn = tokio::time::timeout(Duration::from_secs(2), out_rx.recv())
            .await
            .expect("expected greeting outbound turn")
            .unwrap();
        ctrl_tx.send(PipelineControl::BargeInStop).unwrap();
        tokio::time::timeout(Duration::from_secs(2), greeting_turn.cancel.cancelled())
            .await
            .expect("BargeInStop must cancel active playback");

        // 6. CancelEnrollment via control channel emits EnrollProgress { status: "cancelled" }.
        ctrl_tx.send(PipelineControl::CancelEnrollment).unwrap();
        let cancel_ev = recv_ui_event_matching(&mut ui_rx, |ev| {
            matches!(
                ev,
                PipelineUiEvent::EnrollProgress { status, .. } if status == "cancelled"
            )
        })
        .await;
        assert!(matches!(
            cancel_ev,
            PipelineUiEvent::EnrollProgress {
                status,
                target_clips: ENROLLMENT_CLIP_TARGET,
                ..
            } if status == "cancelled"
        ));

        // 7. Active LiveEnrollmentState cancellation drops enrollment & notifies reply_tx.
        let mut dialog = DialogState::new(&listening, None, false);
        let (enr_tx, enr_rx) = tokio::sync::oneshot::channel();
        dialog.enrollment = Some(LiveEnrollmentState {
            profile: "owner".to_string(),
            clips: vec![vec![1i16; 100], vec![2i16; 100]],
            reply_tx: Some(enr_tx),
        });
        cancel_enrollment(&mut dialog, &Some(ui_tx.clone()));
        assert!(dialog.enrollment.is_none());
        let enr_err = enr_rx.await.unwrap().unwrap_err();
        assert!(enr_err.to_string().contains("Enrollment cancelled"));
        let active_cancel_ev = recv_ui_event_matching(&mut ui_rx, |ev| {
            matches!(
                ev,
                PipelineUiEvent::EnrollProgress {
                    status,
                    clip_index: 2,
                    ..
                } if status == "cancelled"
            )
        })
        .await;
        assert!(matches!(
            active_cancel_ev,
            PipelineUiEvent::EnrollProgress { clip_index: 2, .. }
        ));

        shutdown.cancel();
        let _ = tokio::time::timeout(Duration::from_secs(2), pipe_task).await;
        tts_server.abort();
    }

    #[tokio::test]
    async fn pipeline_control_reload_speech_and_backend() {
        let (tts1, tts_server1) = spawn_fast_loopback_tts().await;
        let (tts2, tts_server2) = spawn_fast_loopback_tts().await;

        let (events_tx1, _) = broadcast::channel(16);
        let backend1_disconnected = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let backend1_turns = Arc::new(std::sync::Mutex::new(Vec::new()));
        let backend1: Arc<dyn ConversationBackend> = Arc::new(ConfigurableStubBackend {
            events_tx: events_tx1,
            vocabulary: vec!["alpha-old".to_string()],
            approvals: Vec::new(),
            reply: "Old backend reply.".to_string(),
            disconnected: backend1_disconnected.clone(),
            turns_received: backend1_turns.clone(),
        });

        let (events_tx2, _) = broadcast::channel(16);
        let backend2_disconnected = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let backend2_turns = Arc::new(std::sync::Mutex::new(Vec::new()));
        let reloaded_approval = HydratedApproval {
            thread_id: "thr-reloaded".to_string(),
            thread_title: "Release Pipeline".to_string(),
            project_title: "pace".to_string(),
            request_id: "req-reloaded".to_string(),
            prompt: "cargo test --locked".to_string(),
            reason: None,
            voice_eligible: true,
        };
        let backend2: Arc<dyn ConversationBackend> = Arc::new(ConfigurableStubBackend {
            events_tx: events_tx2,
            vocabulary: vec!["omega-hotword".to_string()],
            approvals: vec![reloaded_approval.clone()],
            reply: "New backend reply ready.".to_string(),
            disconnected: backend2_disconnected.clone(),
            turns_received: backend2_turns.clone(),
        });

        // Script 10 voiced steps with DISTINCT Tap A (hpf_pcm16 = 0) vs Tap B (denoised_pcm16 = 6000)
        // followed by 8 silent steps so the pipeline commits one turn and routes Tap B to STT.
        let process_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let bypass_state = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let mut vad = FakeVad::new(process_calls, bypass_state);
        for _ in 0..10 {
            let mut st = make_vad_step(0.92, 0.08, 16.0, 0.14, 0.25, false);
            st.hpf_pcm16 = vec![0i16; SILERO_CHUNK];
            st.denoised_pcm16 = (0..SILERO_CHUNK)
                .map(|i| ((i as f32 * 0.12).sin() * 6000.0) as i16)
                .collect();
            vad.scripted_steps.push_back(st);
        }
        for _ in 0..8 {
            vad.scripted_steps
                .push_back(make_vad_step(0.02, 0.001, 0.0, 0.90, 0.15, false));
        }

        let stt1 = Arc::new(Mutex::new(LiveStt::Local(Box::new(StubLocalStt {
            transcript: "old stt".to_string(),
        }))));
        let recorded_hotwords = Arc::new(std::sync::Mutex::new(Vec::new()));
        let recorded_max_abs = Arc::new(std::sync::Mutex::new(Vec::new()));
        let stt2 = Arc::new(Mutex::new(LiveStt::Local(Box::new(RecordingStt {
            transcript: "Hey PACE, check the release status.".to_string(),
            recorded_hotwords: recorded_hotwords.clone(),
            recorded_max_abs: recorded_max_abs.clone(),
        }))));

        let mut listening1 = ListeningConfig {
            mode: ListeningMode::WakeWindow,
            ..Default::default()
        };
        listening1.ddsd.enabled = false;
        let ddsd1 = Arc::new(DdsdGate::new(listening1.ddsd.clone(), None, None));

        let mut listening2 = ListeningConfig {
            mode: ListeningMode::OpenFiltered,
            active_window_ms: 45_000,
            ..Default::default()
        };
        listening2.ddsd.enabled = false;
        let ddsd2 = Arc::new(DdsdGate::new(listening2.ddsd.clone(), None, None));

        let shutdown = CancellationToken::new();
        let (in_tx, in_rx) = mpsc::unbounded_channel();
        let (_cs_tx, cs_rx) = mpsc::unbounded_channel();
        let (ctrl_tx, ctrl_rx) = mpsc::unbounded_channel();
        let (out_tx, mut out_rx) = mpsc::unbounded_channel();
        let (ui_tx, mut ui_rx) = broadcast::channel(64);

        let pipe_task = tokio::spawn(run_voice_pipeline_inner(
            backend1,
            vad,
            FakeTurnDetector,
            stt1,
            tts1,
            ApprovalPolicy::NotifyOnly,
            AckPolicy::None,
            64,
            96,
            128,
            false,
            HostDenoiserMode::Gtcrn,
            false,
            listening1,
            None,
            None,
            None,
            None,
            ddsd1,
            shutdown.clone(),
            in_rx,
            cs_rx,
            ctrl_rx,
            out_tx,
            Some(ui_tx),
        ));

        // 1. ReloadBackend: swaps backend, refreshes hotwords & approvals, disconnects old backend.
        let (rb_tx, rb_rx) = tokio::sync::oneshot::channel();
        ctrl_tx
            .send(PipelineControl::ReloadBackend {
                backend: backend2,
                approval_policy: ApprovalPolicy::VoiceStrict,
                reply_tx: rb_tx,
            })
            .unwrap();
        tokio::time::timeout(Duration::from_secs(2), rb_rx)
            .await
            .expect("ReloadBackend reply timed out")
            .unwrap()
            .unwrap();

        let appr_ev = recv_ui_event_matching(&mut ui_rx, |ev| {
            matches!(
                ev,
                PipelineUiEvent::ApprovalPending { request_id, .. } if request_id == "req-reloaded"
            )
        })
        .await;
        assert!(matches!(
            appr_ev,
            PipelineUiEvent::ApprovalPending {
                thread_id,
                voice_eligible: true,
                ..
            } if thread_id == "thr-reloaded"
        ));

        tokio::time::timeout(Duration::from_secs(2), async {
            while !backend1_disconnected.load(Ordering::SeqCst) {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("old backend must be disconnected after ReloadBackend");

        // 2. ReloadSpeech: swaps STT, TTS, DDSD, listening mode, ack_policy, hotwords_enabled.
        let (rs_tx, rs_rx) = tokio::sync::oneshot::channel();
        ctrl_tx
            .send(PipelineControl::ReloadSpeech {
                stt: Some(stt2),
                tts: Some(tts2),
                ddsd: ddsd2,
                kws: None,
                speaker_verifier: None,
                voiceprint: None,
                listening: listening2,
                ack_policy: AckPolicy::ReflexAck,
                hotwords_enabled: true,
                host_denoiser: HostDenoiserMode::Gtcrn,
                vad: None,
                reply_tx: rs_tx,
            })
            .unwrap();
        tokio::time::timeout(Duration::from_secs(2), rs_rx)
            .await
            .expect("ReloadSpeech reply timed out")
            .unwrap()
            .unwrap();

        let mode_ev = recv_ui_event_matching(&mut ui_rx, |ev| {
            matches!(
                ev,
                PipelineUiEvent::VoiceState { mode, .. } if mode == "open-filtered"
            )
        })
        .await;
        assert!(matches!(
            mode_ev,
            PipelineUiEvent::VoiceState {
                effective_mode,
                ..
            } if effective_mode == "open-filtered"
        ));

        // 3. Feed 18 ingress chunks to drive the reloaded speech & backend path end-to-end.
        for _ in 0..18 {
            in_tx
                .send(IngressAudio::live(vec![100i16; SILERO_CHUNK]))
                .unwrap();
        }

        let outbound = tokio::time::timeout(Duration::from_secs(3), out_rx.recv())
            .await
            .expect("expected outbound turn after reload")
            .unwrap();
        let notice = tokio::time::timeout(Duration::from_secs(3), outbound.companion_note_rx)
            .await
            .expect("expected companion notice from new backend")
            .unwrap()
            .unwrap();
        match notice {
            CompanionNotice::Status { body, .. } => assert_eq!(body, "New backend reply ready."),
            other => panic!("unexpected notice: {other:?}"),
        }

        // Verify reloaded STT received the reloaded backend's hotwords AND Tap B denoised audio!
        let seen_hw = recorded_hotwords.lock().unwrap().clone();
        assert_eq!(seen_hw, vec![vec!["omega-hotword".to_string()]]);
        let seen_peaks = recorded_max_abs.lock().unwrap().clone();
        assert!(
            seen_peaks.first().copied().unwrap_or(0) > 1000,
            "STT must consume non-zero Tap B denoised_pcm16, got peaks {seen_peaks:?}"
        );

        // Verify new backend received turn with ReflexAck already_acknowledged, old backend got 0.
        assert!(backend1_turns.lock().unwrap().is_empty());
        let b2_turns = backend2_turns.lock().unwrap().clone();
        assert_eq!(b2_turns.len(), 1);
        assert!(
            b2_turns[0].1.is_some(),
            "reloaded AckPolicy::ReflexAck must populate already_acknowledged"
        );

        // Verify user + assistant Transcript UI events arrived.
        let user_tr = recv_ui_event_matching(&mut ui_rx, |ev| {
            matches!(
                ev,
                PipelineUiEvent::Transcript {
                    role,
                    ddsd_decision: Some(dec),
                    stt_ms: Some(_),
                    ..
                } if role == "user" && dec == "accept"
            )
        })
        .await;
        assert!(matches!(
            user_tr,
            PipelineUiEvent::Transcript { is_final: true, .. }
        ));

        let asst_tr = recv_ui_event_matching(&mut ui_rx, |ev| {
            matches!(
                ev,
                PipelineUiEvent::Transcript { role, text, .. }
                    if role == "assistant" && text == "New backend reply ready."
            )
        })
        .await;
        assert!(matches!(
            asst_tr,
            PipelineUiEvent::Transcript { is_final: true, .. }
        ));

        assert!(!backend2_disconnected.load(Ordering::SeqCst));
        shutdown.cancel();
        let _ = tokio::time::timeout(Duration::from_secs(2), pipe_task).await;
        tts_server1.abort();
        tts_server2.abort();
    }

    #[test]
    fn voice_state_tracker_exits_speaking_while_barge_in_muted() {
        let mut tracker = VoiceStateTracker::default();
        let (tx, mut rx) = broadcast::channel(8);
        let ui_tx = Some(tx);
        let listening = ListeningConfig::default();
        let mut dialog = DialogState::new(&listening, None, false);
        let (volume_tx, _volume_rx) = watch::channel(1.0f32);
        let cancel = CancellationToken::new();
        let (writer, _reader, telemetry) = PipeMediaSource::pair(24_000, cancel.clone());
        telemetry.mark_speech_playing();
        let active_playback = Some(ActivePlayback {
            cancel,
            volume_tx,
            telemetry,
            pipe_writer: writer,
            is_earcon: false,
        });
        let now = Instant::now();

        tracker.maybe_emit(&ui_tx, &dialog, &active_playback, &None, false, now, true);
        match rx.try_recv().unwrap() {
            PipelineUiEvent::VoiceState {
                listening_state, ..
            } => assert_eq!(listening_state, "speaking"),
            other => panic!("expected speaking state, got {other:?}"),
        }

        dialog.barge_in_muted = true;
        tracker.maybe_emit(&ui_tx, &dialog, &active_playback, &None, true, now, false);
        match rx.try_recv().unwrap() {
            PipelineUiEvent::VoiceState {
                listening_state, ..
            } => assert_eq!(listening_state, "listening"),
            other => panic!("expected listening state during barge-in, got {other:?}"),
        }

        let eval = Some(CancellationToken::new());
        tracker.maybe_emit(&ui_tx, &dialog, &active_playback, &eval, false, now, false);
        match rx.try_recv().unwrap() {
            PipelineUiEvent::VoiceState {
                listening_state, ..
            } => assert_eq!(listening_state, "thinking"),
            other => panic!("expected thinking state during barge-in eval, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn start_enrollment_while_muted_unmutes_and_captures_clip_when_campplus_present() {
        let model_path = crate::assets::default_data_dir()
            .join("models")
            .join("3dspeaker_speech_campplus_sv_en_voxceleb_16k.onnx");
        let ort_lib = crate::assets::default_data_dir()
            .join("lib")
            .join(crate::speech::ort_dylib_filename());
        if !model_path.is_file() || !ort_lib.is_file() {
            return;
        }
        crate::speech::init_ort(&ort_lib, "cpu").unwrap();
        let sv = Arc::new(Mutex::new(SpeakerVerifier::load(&model_path).unwrap()));

        let (tts, tts_server) = spawn_fast_loopback_tts().await;
        let (events_tx, _) = broadcast::channel(8);
        let backend: Arc<dyn ConversationBackend> = Arc::new(ConfigurableStubBackend {
            events_tx,
            vocabulary: Vec::new(),
            approvals: Vec::new(),
            reply: "ok".to_string(),
            disconnected: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            turns_received: Arc::new(std::sync::Mutex::new(Vec::new())),
        });
        let stt = Arc::new(Mutex::new(LiveStt::Local(Box::new(StubLocalStt {
            transcript: "ok".to_string(),
        }))));
        let listening = ListeningConfig {
            mode: ListeningMode::WakeWindow,
            unmute_opens_window: false,
            ..ListeningConfig::default()
        };
        let ddsd = Arc::new(DdsdGate::new(listening.ddsd.clone(), None, None));

        let mut vad = FakeVad::new(
            Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            Arc::new(std::sync::atomic::AtomicBool::new(false)),
        );
        // 50 voiced steps = 1600 ms (>= ENROLLMENT_MIN_VOICED_MS = 1500 ms), followed by 6 silent steps.
        for _ in 0..50 {
            let mut step = make_vad_step(0.95, 0.15, 22.0, 0.12, 0.15, false);
            step.hpf_pcm16 = vec![5_000i16; SILERO_CHUNK];
            step.denoised_pcm16 = vec![5_000i16; SILERO_CHUNK];
            vad.scripted_steps.push_back(step);
        }
        for _ in 0..6 {
            vad.scripted_steps
                .push_back(make_vad_step(0.02, 0.001, 0.0, 0.90, 0.15, true));
        }

        let shutdown = CancellationToken::new();
        let (in_tx, in_rx) = mpsc::unbounded_channel();
        let (_cs_tx, cs_rx) = mpsc::unbounded_channel();
        let (ctrl_tx, ctrl_rx) = mpsc::unbounded_channel();
        let (out_tx, mut out_rx) = mpsc::unbounded_channel();
        let (ui_tx, mut ui_rx) = broadcast::channel(64);

        let pipe_task = tokio::spawn(run_voice_pipeline_inner(
            backend,
            vad,
            FakeTurnDetector,
            stt,
            tts,
            ApprovalPolicy::NotifyOnly,
            AckPolicy::None,
            64,
            96,
            128,
            false,
            HostDenoiserMode::Gtcrn,
            false,
            listening,
            Some(sv),
            None,
            None,
            None,
            ddsd,
            shutdown.clone(),
            in_rx,
            cs_rx,
            ctrl_rx,
            out_tx,
            Some(ui_tx),
        ));

        // 1. Mute pipeline first.
        ctrl_tx.send(PipelineControl::SetMuted(true)).unwrap();
        let muted_ev = recv_ui_event_matching(&mut ui_rx, |ev| {
            matches!(
                ev,
                PipelineUiEvent::VoiceState {
                    listening_state,
                    muted: true,
                    ..
                } if listening_state == "muted"
            )
        })
        .await;
        assert!(matches!(
            muted_ev,
            PipelineUiEvent::VoiceState { muted: true, .. }
        ));

        // 2. Start enrollment while muted -> pipeline must unmute and enter "enrolling".
        let (enr_tx, _enr_rx) = tokio::sync::oneshot::channel();
        ctrl_tx
            .send(PipelineControl::StartEnrollment {
                profile: "owner".to_string(),
                reply_tx: enr_tx,
            })
            .unwrap();
        let enrolling_ev = recv_ui_event_matching(&mut ui_rx, |ev| {
            matches!(
                ev,
                PipelineUiEvent::VoiceState {
                    listening_state,
                    muted: false,
                    ..
                } if listening_state == "enrolling"
            )
        })
        .await;
        assert!(matches!(
            enrolling_ev,
            PipelineUiEvent::VoiceState { muted: false, .. }
        ));

        // Drain the enrollment start TTS prompt so spoken audio does not collide with playback.
        if let Ok(Some(turn)) = tokio::time::timeout(Duration::from_secs(2), out_rx.recv()).await {
            turn.cancel.cancel();
            drop(turn);
        }
        tokio::time::sleep(Duration::from_millis(30)).await;

        // 3. Feed 56 chunks (50 voiced + 6 silence) -> clip 1 must be captured instead of dropped by mute.
        for _ in 0..56 {
            in_tx
                .send(IngressAudio::live(vec![1000i16; SILERO_CHUNK]))
                .unwrap();
        }
        let captured_ev = recv_ui_event_matching(&mut ui_rx, |ev| {
            matches!(
                ev,
                PipelineUiEvent::EnrollProgress {
                    status,
                    clip_index: 1,
                    ..
                } if status == "clip_accepted"
            )
        })
        .await;
        assert!(matches!(
            captured_ev,
            PipelineUiEvent::EnrollProgress { clip_index: 1, .. }
        ));

        shutdown.cancel();
        let _ = tokio::time::timeout(Duration::from_secs(2), pipe_task).await;
        tts_server.abort();
    }

    #[tokio::test]
    async fn pipeline_control_host_denoiser_reload_and_client_ns_interaction() {
        assert!(!compute_denoiser_bypass(HostDenoiserMode::Gtcrn, false));
        assert!(compute_denoiser_bypass(HostDenoiserMode::Gtcrn, true));
        assert!(compute_denoiser_bypass(HostDenoiserMode::Off, false));
        assert!(compute_denoiser_bypass(HostDenoiserMode::Off, true));

        let (tts1, tts_server1) = spawn_fast_loopback_tts().await;
        let (tts2, tts_server2) = spawn_fast_loopback_tts().await;
        let (events_tx, _) = broadcast::channel(8);
        let backend: Arc<dyn ConversationBackend> = Arc::new(ConfigurableStubBackend {
            events_tx,
            vocabulary: Vec::new(),
            approvals: Vec::new(),
            reply: "ok".to_string(),
            disconnected: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            turns_received: Arc::new(std::sync::Mutex::new(Vec::new())),
        });

        let process_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let bypass_state = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let vad = FakeVad::new(process_calls, bypass_state.clone());

        fn make_stub_stt() -> Arc<Mutex<LiveStt>> {
            Arc::new(Mutex::new(LiveStt::Local(Box::new(StubLocalStt {
                transcript: "ok".to_string(),
            }))))
        }
        let mut listening = ListeningConfig {
            mode: ListeningMode::OpenFiltered,
            ..Default::default()
        };
        listening.ddsd.enabled = false;
        let ddsd = Arc::new(DdsdGate::new(listening.ddsd.clone(), None, None));

        let shutdown = CancellationToken::new();
        let (_in_tx, in_rx) = mpsc::unbounded_channel();
        let (_cs_tx, cs_rx) = mpsc::unbounded_channel();
        let (ctrl_tx, ctrl_rx) = mpsc::unbounded_channel();
        let (out_tx, _out_rx) = mpsc::unbounded_channel();

        let pipe_task = tokio::spawn(run_voice_pipeline_inner(
            backend,
            vad,
            FakeTurnDetector,
            make_stub_stt(),
            tts1.clone(),
            ApprovalPolicy::NotifyOnly,
            AckPolicy::None,
            64,
            96,
            128,
            false,
            HostDenoiserMode::Gtcrn,
            false,
            listening.clone(),
            None,
            None,
            None,
            None,
            ddsd.clone(),
            shutdown.clone(),
            in_rx,
            cs_rx,
            ctrl_rx,
            out_tx,
            None,
        ));

        let send_reload = |mode: HostDenoiserMode| {
            let ctrl_tx = ctrl_tx.clone();
            let tts = tts2.clone();
            let ddsd = ddsd.clone();
            let listening = listening.clone();
            async move {
                let (reply_tx, reply_rx) = tokio::sync::oneshot::channel();
                ctrl_tx
                    .send(PipelineControl::ReloadSpeech {
                        stt: Some(make_stub_stt()),
                        tts: Some(tts),
                        ddsd,
                        kws: None,
                        speaker_verifier: None,
                        voiceprint: None,
                        listening,
                        ack_policy: AckPolicy::None,
                        hotwords_enabled: false,
                        host_denoiser: mode,
                        vad: None,
                        reply_tx,
                    })
                    .unwrap();
                tokio::time::timeout(Duration::from_secs(2), reply_rx)
                    .await
                    .expect("ReloadSpeech timed out")
                    .unwrap()
                    .unwrap();
            }
        };

        // Initial Gtcrn + client_ns=false -> bypass is false.
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert!(!bypass_state.load(Ordering::SeqCst));

        // 1. Toggle host_denoiser gtcrn -> off -> bypass immediately becomes true.
        send_reload(HostDenoiserMode::Off).await;
        assert!(bypass_state.load(Ordering::SeqCst));

        // 2. Client NS toggling false while host_denoiser is off must keep bypass true.
        ctrl_tx
            .send(PipelineControl::SetClientNsActive(false))
            .unwrap();
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert!(bypass_state.load(Ordering::SeqCst));

        // 3. Client NS active + toggle host_denoiser off -> gtcrn must stay bypassed while client NS is on.
        ctrl_tx
            .send(PipelineControl::SetClientNsActive(true))
            .unwrap();
        tokio::time::sleep(Duration::from_millis(20)).await;
        send_reload(HostDenoiserMode::Gtcrn).await;
        assert!(
            bypass_state.load(Ordering::SeqCst),
            "host denoiser must stay bypassed while client_ns_active=true"
        );

        // 4. Clearing client NS while host_denoiser is gtcrn re-enables host denoiser (bypass=false).
        ctrl_tx
            .send(PipelineControl::SetClientNsActive(false))
            .unwrap();
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert!(
            !bypass_state.load(Ordering::SeqCst),
            "host denoiser must un-bypass once client_ns_active=false"
        );

        shutdown.cancel();
        let _ = tokio::time::timeout(Duration::from_secs(2), pipe_task).await;
        tts_server1.abort();
        tts_server2.abort();
    }

    #[tokio::test]
    async fn pipeline_control_update_voiceprint_clears_and_recomputes_mode() {
        let (tts, tts_server) = spawn_fast_loopback_tts().await;
        let (events_tx, _) = broadcast::channel(8);
        let backend: Arc<dyn ConversationBackend> = Arc::new(ConfigurableStubBackend {
            events_tx,
            vocabulary: Vec::new(),
            approvals: Vec::new(),
            reply: "ok".to_string(),
            disconnected: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            turns_received: Arc::new(std::sync::Mutex::new(Vec::new())),
        });

        let process_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let bypass_state = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let vad = FakeVad::new(process_calls, bypass_state);
        let stt = Arc::new(Mutex::new(LiveStt::Local(Box::new(StubLocalStt {
            transcript: "ok".to_string(),
        }))));

        let mut listening = ListeningConfig {
            mode: ListeningMode::VoiceprintSmart,
            ..Default::default()
        };
        listening.ddsd.enabled = false;
        let ddsd = Arc::new(DdsdGate::new(listening.ddsd.clone(), None, None));

        let initial_vp = VoiceprintProfile {
            name: "default".to_string(),
            model_sha256: "deadbeef".to_string(),
            centroid: vec![1.0, 0.0, 0.0],
            loo_min: 0.7,
            loo_mean: 0.8,
            loo_max: 0.9,
            t_base: 0.55,
            t_strict: 0.65,
            clip_count: 5,
            enrolled_at_unix: 1_700_000_000,
        };

        let shutdown = CancellationToken::new();
        let (_in_tx, in_rx) = mpsc::unbounded_channel();
        let (_cs_tx, cs_rx) = mpsc::unbounded_channel();
        let (ctrl_tx, ctrl_rx) = mpsc::unbounded_channel();
        let (out_tx, _out_rx) = mpsc::unbounded_channel();
        let (ui_tx, mut ui_rx) = broadcast::channel(32);

        let pipe_task = tokio::spawn(run_voice_pipeline_inner(
            backend,
            vad,
            FakeTurnDetector,
            stt,
            tts,
            ApprovalPolicy::NotifyOnly,
            AckPolicy::None,
            64,
            96,
            128,
            false,
            HostDenoiserMode::Gtcrn,
            false,
            listening,
            None,
            Some(initial_vp),
            None,
            None,
            ddsd,
            shutdown.clone(),
            in_rx,
            cs_rx,
            ctrl_rx,
            out_tx,
            Some(ui_tx),
        ));

        // Initial mode is voiceprint-smart because an enrolled voiceprint is loaded.
        let init_ev = recv_ui_event_matching(&mut ui_rx, |ev| {
            matches!(ev, PipelineUiEvent::VoiceState { .. })
        })
        .await;
        assert!(matches!(
            init_ev,
            PipelineUiEvent::VoiceState {
                mode,
                effective_mode,
                ..
            } if mode == "voiceprint-smart" && effective_mode == "voiceprint-smart"
        ));

        // Clearing the live voiceprint immediately degrades effective_mode to open-filtered (no KWS).
        ctrl_tx
            .send(PipelineControl::UpdateVoiceprint(None))
            .unwrap();
        let cleared_ev = recv_ui_event_matching(&mut ui_rx, |ev| {
            matches!(
                ev,
                PipelineUiEvent::VoiceState { effective_mode, .. } if effective_mode == "open-filtered"
            )
        })
        .await;
        assert!(matches!(
            cleared_ev,
            PipelineUiEvent::VoiceState {
                mode,
                effective_mode,
                ..
            } if mode == "voiceprint-smart" && effective_mode == "open-filtered"
        ));

        shutdown.cancel();
        let _ = tokio::time::timeout(Duration::from_secs(2), pipe_task).await;
        tts_server.abort();
    }

    #[tokio::test]
    async fn queued_proactive_burst_skips_stale_thread_and_delivers_terminal_thread() {
        struct TerminalCheckBackend {
            terminal_ids: HashSet<String>,
            events_tx: broadcast::Sender<ConversationEvent>,
        }

        #[async_trait::async_trait]
        impl ConversationBackend for TerminalCheckBackend {
            async fn connect(&self) -> Result<()> {
                Ok(())
            }
            fn subscribe_events(&self) -> broadcast::Receiver<ConversationEvent> {
                self.events_tx.subscribe()
            }
            async fn send_turn(&self, _text: &str, _opts: TurnOptions) -> Result<u64> {
                Ok(1)
            }
            async fn has_still_terminal_thread(&self, thread_ids: &[String]) -> bool {
                thread_ids.is_empty() || thread_ids.iter().any(|id| self.terminal_ids.contains(id))
            }
            async fn interrupt(&self, _reason: &str) -> Result<()> {
                Ok(())
            }
            async fn respond_approval(
                &self,
                _thread_id: &str,
                _request_id: &str,
                _decision: &str,
            ) -> Result<()> {
                Ok(())
            }
            async fn status_summary(&self) -> Result<String> {
                Ok(String::new())
            }
            async fn disconnect(&self) -> Result<()> {
                Ok(())
            }
        }

        let (events_tx, _) = broadcast::channel(4);
        let backend = TerminalCheckBackend {
            terminal_ids: HashSet::from(["thr-done".to_string()]),
            events_tx,
        };

        let mut queue = VecDeque::new();
        let mut recent_notices = RecentNotices::new();

        queue.push_back(QueuedProactive {
            spoken_text: "Resumed Worker finished.".to_string(),
            notice: None,
            is_approval: false,
            thread_ids: vec!["thr-resumed".to_string()],
        });
        assert!(
            pop_deliverable_proactive(&mut queue, &mut recent_notices, &backend, false)
                .await
                .is_none()
        );
        assert!(recent_notices.take_unacked().is_empty());

        queue.push_back(QueuedProactive {
            spoken_text: "Resumed Worker finished.".to_string(),
            notice: None,
            is_approval: false,
            thread_ids: vec!["thr-resumed".to_string()],
        });
        queue.push_back(QueuedProactive {
            spoken_text: "Done Worker finished.".to_string(),
            notice: None,
            is_approval: false,
            thread_ids: vec!["thr-done".to_string()],
        });
        let delivered = pop_deliverable_proactive(&mut queue, &mut recent_notices, &backend, false)
            .await
            .expect("expected terminal queued burst to be delivered");
        assert_eq!(delivered.spoken_text, "Done Worker finished.");
        assert_eq!(
            recent_notices.take_unacked(),
            vec!["Done Worker finished.".to_string()]
        );
    }
}
