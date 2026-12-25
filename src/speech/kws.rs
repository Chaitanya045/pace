//! Pure-Rust ONNX Streaming Zipformer2 KWS (`zh-en-3M` ARPAbet `chunk-8`),
//! Aho-Corasick `ContextGraph`, and Active Conversation Window state machine.

use crate::speech::load_session;
use anyhow::{Context, Result, anyhow, bail};
use ort::session::{Session, SessionInputValue};
use ort::value::{DynValue, Tensor, TensorElementType, ValueType};
use rustfft::{Fft, FftPlanner, num_complex::Complex};
use std::collections::{HashMap, VecDeque};
use std::f32::consts::PI;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

const BLANK_ID: i32 = 0;
const SOS_EOS_ID: i32 = 1;
const UNK_ID: i32 = 2;
const CONTEXT_SIZE: usize = 2;
const MAX_ACTIVE_PATHS: usize = 4;

pub const DEFAULT_ACTIVE_WINDOW: Duration = Duration::from_secs(20);
pub const APPROVAL_ACTIVE_WINDOW: Duration = Duration::from_secs(30);
pub const ECHO_TAIL_GUARD: Duration = Duration::from_millis(220);

/// Wake-word detection hit emitted by streaming `Zipformer2Kws`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WakeHit {
    pub keyword: String,
    pub timestamp_ms: u64,
}

/// Listening state for the Active Conversation Window state machine.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WakeWindowState {
    Standby,
    Active {
        expires_at: Instant,
        is_approval: bool,
    },
    SoftMuted {
        until: Instant,
    },
}

/// Active Conversation Window state machine:
/// - 20 s post-TTS countdown starting ONLY after TTS playout + echo tail clears
/// - 30 s approval window (`is_approval: true`)
/// - Timed `SoftMuted { until }` state
/// - Smart earcon suppression (`should_play_wake_earcon(in_speech)`)
#[derive(Debug, Clone)]
pub struct WakeWindowStateMachine {
    state: WakeWindowState,
    default_window: Duration,
    approval_window: Duration,
    echo_tail: Duration,
    tts_playing: bool,
    user_speaking: bool,
}

impl WakeWindowStateMachine {
    #[allow(dead_code)]
    pub fn new() -> Self {
        Self {
            state: WakeWindowState::Standby,
            default_window: DEFAULT_ACTIVE_WINDOW,
            approval_window: APPROVAL_ACTIVE_WINDOW,
            echo_tail: ECHO_TAIL_GUARD,
            tts_playing: false,
            user_speaking: false,
        }
    }

    pub fn with_durations(
        default_window: Duration,
        approval_window: Duration,
        echo_tail: Duration,
    ) -> Self {
        Self {
            state: WakeWindowState::Standby,
            default_window,
            approval_window,
            echo_tail,
            tts_playing: false,
            user_speaking: false,
        }
    }

    pub fn state(&self) -> WakeWindowState {
        self.state
    }

    pub fn is_tts_playing(&self) -> bool {
        self.tts_playing
    }

    /// Advances expiration timers at `now`. Returns `true` if a state transition occurred.
    pub fn tick(&mut self, now: Instant) -> bool {
        if self.tts_playing {
            return false;
        }
        match self.state {
            WakeWindowState::Active { expires_at, .. }
                if !self.user_speaking && now >= expires_at =>
            {
                self.state = WakeWindowState::Standby;
                true
            }
            WakeWindowState::SoftMuted { until } if now >= until => {
                self.state = WakeWindowState::Standby;
                true
            }
            _ => false,
        }
    }

    #[allow(dead_code)]
    pub fn is_active(&mut self, now: Instant) -> bool {
        self.tick(now);
        matches!(self.state, WakeWindowState::Active { .. })
    }

    #[allow(dead_code)]
    pub fn is_soft_muted(&mut self, now: Instant) -> bool {
        self.tick(now);
        matches!(self.state, WakeWindowState::SoftMuted { .. })
    }

    /// Opens or refreshes the Active Conversation Window (20 s normal, 30 s approval).
    pub fn open_active(&mut self, now: Instant, is_approval: bool) {
        let dur = if is_approval {
            self.approval_window
        } else {
            self.default_window
        };
        self.state = WakeWindowState::Active {
            expires_at: now + dur,
            is_approval,
        };
    }

    pub fn enter_standby(&mut self) {
        self.tts_playing = false;
        self.user_speaking = false;
        self.state = WakeWindowState::Standby;
    }

    #[allow(dead_code)]
    pub fn enter_soft_mute(&mut self, now: Instant, duration: Duration) {
        self.tts_playing = false;
        self.user_speaking = false;
        self.state = WakeWindowState::SoftMuted {
            until: now + duration,
        };
    }

    /// Marks user speech onset. Advances any already-elapsed expiration first, then pauses
    /// `Active` window expiration so a long utterance started inside the window is never
    /// dropped mid-sentence. Returns whether the window was active at onset.
    pub fn on_user_speech_started(&mut self, now: Instant) -> bool {
        self.tick(now);
        self.user_speaking = true;
        matches!(self.state, WakeWindowState::Active { .. })
    }

    /// Marks user speech end, returning whether the window remained active for the completed
    /// utterance, and then advances any now-elapsed expiration cleanly.
    pub fn on_user_speech_ended(&mut self, now: Instant) -> bool {
        let was_active = matches!(self.state, WakeWindowState::Active { .. });
        self.user_speaking = false;
        self.tick(now);
        was_active
    }

    /// Pauses active countdown while assistant TTS is playing.
    pub fn on_tts_started(&mut self) {
        self.tts_playing = true;
    }

    /// Starts the 20 s (or 30 s approval) countdown strictly AFTER TTS finishes + echo tail clears.
    pub fn on_tts_finished(&mut self, tts_ended_at: Instant, is_approval: bool) {
        self.tts_playing = false;
        if matches!(self.state, WakeWindowState::SoftMuted { .. }) {
            return;
        }
        let dur = if is_approval {
            self.approval_window
        } else {
            self.default_window
        };
        self.state = WakeWindowState::Active {
            expires_at: tts_ended_at + self.echo_tail + dur,
            is_approval,
        };
    }

    /// Smart wake earcon suppression: plays the rising earcon ONLY on bare wake when the user is
    /// not continuing a one-shot command (`!in_speech`) and not soft-muted.
    pub fn should_play_wake_earcon(&self, in_speech: bool) -> bool {
        !in_speech && !matches!(self.state, WakeWindowState::SoftMuted { .. })
    }
}

impl Default for WakeWindowStateMachine {
    fn default() -> Self {
        Self::new()
    }
}

// ---------------------------------------------------------------------------
// Aho-Corasick ContextGraph (sherpa-onnx / k2 open-vocabulary keyword biasing)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct KeywordEntry {
    pub tokens: Vec<i32>,
    pub boost_score: f32,
    pub ac_threshold: f32,
    pub label: String,
}

#[derive(Debug, Clone)]
#[allow(dead_code)]
pub struct ContextState {
    pub id: usize,
    pub token: i32,
    pub node_score: f32,
    pub output_score: f32,
    pub level: usize,
    pub is_end: bool,
    pub ac_threshold: f32,
    pub phrase: String,
    pub next: HashMap<i32, usize>,
    pub fail: usize,
    pub output_link: Option<usize>,
}

/// Aho-Corasick trie that grants `+boost_score` per matched prefix token and refunds accumulated
/// prefix bonuses through failure links whenever a partial match diverges.
#[derive(Debug, Clone)]
pub struct ContextGraph {
    pub nodes: Vec<ContextState>,
}

impl ContextGraph {
    pub fn build(entries: &[KeywordEntry]) -> Self {
        let root = ContextState {
            id: 0,
            token: -1,
            node_score: 0.0,
            output_score: 0.0,
            level: 0,
            is_end: false,
            ac_threshold: 0.25,
            phrase: String::new(),
            next: HashMap::new(),
            fail: 0,
            output_link: None,
        };
        let mut nodes = vec![root];

        for entry in entries {
            if entry.tokens.is_empty() {
                continue;
            }
            let mut cur = 0usize;
            for (idx, &tok) in entry.tokens.iter().enumerate() {
                let level = idx + 1;
                let candidate_score = level as f32 * entry.boost_score;
                let next_id = if let Some(&existing) = nodes[cur].next.get(&tok) {
                    if candidate_score > nodes[existing].node_score {
                        nodes[existing].node_score = candidate_score;
                    }
                    existing
                } else {
                    let id = nodes.len();
                    nodes.push(ContextState {
                        id,
                        token: tok,
                        node_score: candidate_score,
                        output_score: 0.0,
                        level,
                        is_end: false,
                        ac_threshold: entry.ac_threshold,
                        phrase: String::new(),
                        next: HashMap::new(),
                        fail: 0,
                        output_link: None,
                    });
                    nodes[cur].next.insert(tok, id);
                    id
                };
                cur = next_id;
            }
            nodes[cur].is_end = true;
            nodes[cur].output_score = nodes[cur].node_score;
            nodes[cur].ac_threshold = entry.ac_threshold;
            nodes[cur].phrase = entry.label.clone();
        }

        let mut queue = VecDeque::new();
        let root_children: Vec<usize> = nodes[0].next.values().copied().collect();
        for child in root_children {
            nodes[child].fail = 0;
            queue.push_back(child);
        }

        while let Some(u) = queue.pop_front() {
            let transitions: Vec<(i32, usize)> =
                nodes[u].next.iter().map(|(&t, &v)| (t, v)).collect();
            for (tok, v) in transitions {
                let mut f = nodes[u].fail;
                while f != 0 && !nodes[f].next.contains_key(&tok) {
                    f = nodes[f].fail;
                }
                let fail_target = nodes[f].next.get(&tok).copied().unwrap_or(0);
                nodes[v].fail = fail_target;
                nodes[v].output_link = if nodes[fail_target].is_end {
                    Some(fail_target)
                } else {
                    nodes[fail_target].output_link
                };
                queue.push_back(v);
            }
        }

        Self { nodes }
    }

    /// Advance one token from `state_id`, returning `(context_score_delta, next_state_id)`.
    /// Diverging partial matches automatically refund their accumulated prefix bonus.
    pub fn forward_one_step(&self, state_id: usize, token: i32) -> (f32, usize) {
        let cur = &self.nodes[state_id];
        if let Some(&next_id) = cur.next.get(&token) {
            let delta = self.nodes[next_id].node_score - cur.node_score;
            return (delta, next_id);
        }
        let mut f = cur.fail;
        while f != 0 && !self.nodes[f].next.contains_key(&token) {
            f = self.nodes[f].fail;
        }
        let next_id = self.nodes[f].next.get(&token).copied().unwrap_or(0);
        let delta = self.nodes[next_id].node_score - cur.node_score;
        (delta, next_id)
    }

    pub fn is_matched(&self, state_id: usize) -> Option<&ContextState> {
        let node = &self.nodes[state_id];
        if node.is_end {
            return Some(node);
        }
        node.output_link.map(|id| &self.nodes[id])
    }

    pub fn candidate_tokens(&self, state_id: usize) -> Vec<i32> {
        let mut out = Vec::new();
        for &tok in self.nodes[state_id].next.keys() {
            out.push(tok);
        }
        if state_id != 0 {
            let mut f = self.nodes[state_id].fail;
            while f != 0 {
                for &tok in self.nodes[f].next.keys() {
                    if !out.contains(&tok) {
                        out.push(tok);
                    }
                }
                f = self.nodes[f].fail;
            }
            for &tok in self.nodes[0].next.keys() {
                if !out.contains(&tok) {
                    out.push(tok);
                }
            }
        }
        out
    }
}

// ---------------------------------------------------------------------------
// Streaming Kaldi 80-dim Fbank for Zipformer2 KWS
// ---------------------------------------------------------------------------

struct OnlineKaldiFbank {
    fft: Arc<dyn Fft<f32>>,
    povey_window: [f32; Self::WINDOW_SIZE],
    mel_bins: Vec<(usize, Vec<f32>)>,
    fft_buf: Vec<Complex<f32>>,
    fft_scratch: Vec<Complex<f32>>,
    sample_buf: Vec<f32>,
}

impl OnlineKaldiFbank {
    const SAMPLE_RATE: f32 = 16_000.0;
    const WINDOW_SIZE: usize = 400; // 25 ms
    const WINDOW_SHIFT: usize = 160; // 10 ms
    const PADDED_SIZE: usize = 512;
    const NUM_MEL_BINS: usize = 80;
    const LOW_FREQ: f32 = 20.0;
    const HIGH_FREQ: f32 = 7600.0;
    const PREEMPH_COEFF: f32 = 0.97;

    fn new() -> Self {
        let mut planner = FftPlanner::<f32>::new();
        let fft = planner.plan_fft_forward(Self::PADDED_SIZE);
        let fft_scratch = vec![Complex::new(0.0, 0.0); fft.get_inplace_scratch_len()];

        let mut povey_window = [0.0f32; Self::WINDOW_SIZE];
        let a = 2.0 * PI / (Self::WINDOW_SIZE - 1) as f32;
        for (i, slot) in povey_window.iter_mut().enumerate() {
            let hann = (0.5 - 0.5 * (a * i as f32).cos()).max(0.0);
            *slot = hann.powf(0.85);
        }

        let mel_low = hz_to_mel(Self::LOW_FREQ);
        let mel_high = hz_to_mel(Self::HIGH_FREQ);
        let mel_delta = (mel_high - mel_low) / (Self::NUM_MEL_BINS + 1) as f32;
        let fft_bin_width = Self::SAMPLE_RATE / Self::PADDED_SIZE as f32;
        let num_fft_bins = Self::PADDED_SIZE / 2;

        let mut mel_bins = Vec::with_capacity(Self::NUM_MEL_BINS);
        for b in 0..Self::NUM_MEL_BINS {
            let left_mel = mel_low + (b as f32) * mel_delta;
            let center_mel = mel_low + ((b + 1) as f32) * mel_delta;
            let right_mel = mel_low + ((b + 2) as f32) * mel_delta;

            let mut first_bin = None;
            let mut weights = Vec::new();
            for k in 0..num_fft_bins {
                let freq = k as f32 * fft_bin_width;
                let m = hz_to_mel(freq);
                if m > left_mel && m < right_mel {
                    let w = if m <= center_mel {
                        (m - left_mel) / (center_mel - left_mel)
                    } else {
                        (right_mel - m) / (right_mel - center_mel)
                    };
                    if first_bin.is_none() {
                        first_bin = Some(k);
                    }
                    weights.push(w);
                } else if first_bin.is_some() {
                    break;
                }
            }
            mel_bins.push((first_bin.unwrap_or(0), weights));
        }

        Self {
            fft,
            povey_window,
            mel_bins,
            fft_buf: vec![Complex::new(0.0, 0.0); Self::PADDED_SIZE],
            fft_scratch,
            sample_buf: Vec::with_capacity(4096),
        }
    }

    fn reset(&mut self) {
        self.sample_buf.clear();
    }

    /// Push PCM16 samples and extract all newly available 10 ms 80-dim log-Fbank frames.
    fn push_pcm16(&mut self, pcm16: &[i16], out_frames: &mut VecDeque<[f32; 80]>) {
        self.sample_buf.reserve(pcm16.len());
        for &s in pcm16 {
            self.sample_buf.push(s as f32 / 32_768.0);
        }

        let mut window = [0.0f32; Self::WINDOW_SIZE];
        let mut power = [0.0f32; Self::PADDED_SIZE / 2 + 1];
        let mut consumed = 0usize;

        while consumed + Self::WINDOW_SIZE <= self.sample_buf.len() {
            window.copy_from_slice(&self.sample_buf[consumed..consumed + Self::WINDOW_SIZE]);
            consumed += Self::WINDOW_SHIFT;

            let mean = window.iter().sum::<f32>() / Self::WINDOW_SIZE as f32;
            for v in &mut window {
                *v -= mean;
            }
            for i in (1..Self::WINDOW_SIZE).rev() {
                window[i] -= Self::PREEMPH_COEFF * window[i - 1];
            }
            window[0] -= Self::PREEMPH_COEFF * window[0];

            for ((dst, &w), &pw) in self
                .fft_buf
                .iter_mut()
                .zip(window.iter())
                .zip(self.povey_window.iter())
            {
                *dst = Complex::new(w * pw, 0.0);
            }
            for slot in &mut self.fft_buf[Self::WINDOW_SIZE..Self::PADDED_SIZE] {
                *slot = Complex::new(0.0, 0.0);
            }
            self.fft
                .process_with_scratch(&mut self.fft_buf, &mut self.fft_scratch);

            for (p, c) in power.iter_mut().zip(self.fft_buf.iter()) {
                *p = c.norm_sqr();
            }

            let mut feat = [0.0f32; Self::NUM_MEL_BINS];
            for (b, (first_bin, weights)) in self.mel_bins.iter().enumerate() {
                let mut energy = 0.0f32;
                for (offset, &w) in weights.iter().enumerate() {
                    energy += power[*first_bin + offset] * w;
                }
                feat[b] = energy.max(f32::EPSILON).ln();
            }
            out_frames.push_back(feat);
        }

        if consumed > 0 {
            self.sample_buf.drain(0..consumed);
        }
    }
}

#[inline]
fn hz_to_mel(freq_hz: f32) -> f32 {
    1127.0 * (1.0 + freq_hz / 700.0).ln()
}

// ---------------------------------------------------------------------------
// Pure-Rust ONNX Streaming Zipformer2 KWS Engine
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
enum CacheTensor {
    F32 { shape: Vec<usize>, data: Vec<f32> },
    I64 { shape: Vec<usize>, data: Vec<i64> },
}

impl CacheTensor {
    fn to_ort_value(&self) -> Result<DynValue> {
        match self {
            CacheTensor::F32 { shape, data } => {
                Ok(Tensor::<f32>::from_array((shape.clone(), data.clone()))?.into_dyn())
            }
            CacheTensor::I64 { shape, data } => {
                Ok(Tensor::<i64>::from_array((shape.clone(), data.clone()))?.into_dyn())
            }
        }
    }

    fn zeroed(&self) -> Self {
        match self {
            CacheTensor::F32 { shape, data } => CacheTensor::F32 {
                shape: shape.clone(),
                data: vec![0.0; data.len()],
            },
            CacheTensor::I64 { shape, data } => CacheTensor::I64 {
                shape: shape.clone(),
                data: vec![0; data.len()],
            },
        }
    }
}

#[derive(Debug, Clone)]
struct StateSpec {
    input_name: String,
    output_name: String,
    initial: CacheTensor,
}

#[derive(Debug, Clone)]
struct Hypothesis {
    ys: Vec<i32>,
    ys_probs: Vec<f32>,
    timestamps: Vec<usize>,
    log_prob: f32,
    context_state: usize,
    num_trailing_blanks: usize,
    decoder_out: Option<Vec<f32>>,
}

/// Pure-Rust `ort` Streaming Zipformer2 KWS engine (`zh-en-3M` `chunk-8`).
pub struct Zipformer2Kws {
    encoder: Session,
    decoder: Session,
    joiner: Session,
    fbank: OnlineKaldiFbank,
    feat_buf: VecDeque<[f32; 80]>,
    context_graph: ContextGraph,
    #[allow(dead_code)]
    id_to_token: HashMap<i32, String>,
    #[allow(dead_code)]
    token_to_id: HashMap<String, i32>,
    chunk_len_t: usize,
    chunk_shift: usize,
    vocab_size: usize,
    joiner_dim: usize,
    state_specs: Vec<StateSpec>,
    states: Vec<CacheTensor>,
    hyps: Vec<Hypothesis>,
    global_frame: usize,
    num_trailing_blanks_req: usize,
}

impl Zipformer2Kws {
    /// Load streaming Zipformer2 KWS from `kws_dir` (`encoder/decoder/joiner` ONNX + `tokens.txt`
    /// + optional `en.phone`) and compile `wake_keywords` into an Aho-Corasick `ContextGraph`.
    ///
    /// When `wake_keywords` is empty, registers the default CMU ARPAbet phrases
    /// (`"Hey PACE"`, `"Okay PACE"`, `"Stop listening"`).
    pub fn load(kws_dir: &Path, wake_keywords: &[String]) -> Result<Self> {
        let encoder_path = resolve_kws_file(
            kws_dir,
            "encoder-epoch-13-avg-2-chunk-8-left-64.int8.onnx",
            "encoder",
        )?;
        let decoder_path = resolve_kws_file(
            kws_dir,
            "decoder-epoch-13-avg-2-chunk-8-left-64.onnx",
            "decoder",
        )?;
        let joiner_path = resolve_kws_file(
            kws_dir,
            "joiner-epoch-13-avg-2-chunk-8-left-64.int8.onnx",
            "joiner",
        )?;
        let tokens_path = kws_dir.join("tokens.txt");
        let en_phone_path = kws_dir.join("en.phone");

        let (token_to_id, id_to_token) = load_tokens(&tokens_path)?;
        let en_lexicon = if en_phone_path.is_file() {
            load_en_phone(&en_phone_path)?
        } else {
            HashMap::new()
        };

        let encoder = load_session(&encoder_path, 1)?;
        let decoder = load_session(&decoder_path, 1)?;
        let joiner = load_session(&joiner_path, 1)?;

        let (chunk_len_t, chunk_shift) = read_encoder_chunk_params(&encoder);
        let state_specs = build_state_specs_from_encoder(&encoder)?;
        let states = state_specs.iter().map(|s| s.initial.clone()).collect();
        let vocab_size = token_to_id.len();
        let joiner_dim = read_joiner_dim(&joiner).unwrap_or(320);

        let entries =
            build_keyword_entries(wake_keywords, &token_to_id, &id_to_token, &en_lexicon)?;
        let context_graph = ContextGraph::build(&entries);

        let mut engine = Self {
            encoder,
            decoder,
            joiner,
            fbank: OnlineKaldiFbank::new(),
            feat_buf: VecDeque::with_capacity(chunk_len_t * 4),
            context_graph,
            id_to_token,
            token_to_id,
            chunk_len_t,
            chunk_shift,
            vocab_size,
            joiner_dim,
            state_specs,
            states,
            hyps: Vec::new(),
            global_frame: 0,
            num_trailing_blanks_req: 1,
        };
        engine.reset();
        Ok(engine)
    }

    pub fn reset(&mut self) {
        for (state, spec) in self.states.iter_mut().zip(self.state_specs.iter()) {
            *state = spec.initial.zeroed();
        }
        self.fbank.reset();
        self.feat_buf.clear();
        self.reset_hyps();
        self.global_frame = 0;
    }

    fn reset_hyps(&mut self) {
        self.hyps = vec![Hypothesis {
            ys: vec![BLANK_ID; CONTEXT_SIZE],
            ys_probs: Vec::new(),
            timestamps: Vec::new(),
            log_prob: 0.0,
            context_state: 0,
            num_trailing_blanks: 0,
            decoder_out: None,
        }];
    }

    /// Stream 16 kHz PCM16 audio into the Zipformer2 KWS encoder + 4-beam transducer decoder.
    pub fn accept_samples(&mut self, pcm16: &[i16]) -> Result<Option<WakeHit>> {
        if pcm16.is_empty() {
            return Ok(None);
        }
        self.fbank.push_pcm16(pcm16, &mut self.feat_buf);

        while self.feat_buf.len() >= self.chunk_len_t {
            let chunk: Vec<[f32; 80]> = self
                .feat_buf
                .iter()
                .take(self.chunk_len_t)
                .copied()
                .collect();
            for _ in 0..self.chunk_shift.min(self.feat_buf.len()) {
                self.feat_buf.pop_front();
            }

            let (enc_frames, enc_dim) = self.run_encoder_chunk(&chunk)?;
            let num_out = enc_frames.len() / enc_dim;
            for f in 0..num_out {
                let frame_slice = &enc_frames[f * enc_dim..(f + 1) * enc_dim];
                if let Some(hit) = self.decode_frame(frame_slice)? {
                    return Ok(Some(hit));
                }
                self.global_frame += 1;
            }
        }

        Ok(None)
    }

    /// Appends 0.5 s of silence to flush lookahead frames at the end of a bounded utterance.
    pub fn flush(&mut self) -> Result<Option<WakeHit>> {
        let pad = vec![0i16; 8000];
        self.accept_samples(&pad)
    }

    fn run_encoder_chunk(&mut self, chunk_frames: &[[f32; 80]]) -> Result<(Vec<f32>, usize)> {
        let t = chunk_frames.len();
        let mut x_data = Vec::with_capacity(t * 80);
        for frame in chunk_frames {
            x_data.extend_from_slice(frame);
        }
        let x_val = Tensor::<f32>::from_array(([1usize, t, 80], x_data))?.into_dyn();

        let mut inputs: Vec<(String, SessionInputValue<'_>)> =
            Vec::with_capacity(1 + self.state_specs.len());
        inputs.push(("x".to_string(), SessionInputValue::from(x_val)));
        for (spec, state) in self.state_specs.iter().zip(self.states.iter()) {
            let val = state.to_ort_value()?;
            inputs.push((spec.input_name.clone(), SessionInputValue::from(val)));
        }

        let outputs = self.encoder.run(inputs)?;
        let (enc_shape, enc_slice) = outputs["encoder_out"].try_extract_tensor::<f32>()?;
        let enc_dim = *enc_shape.last().unwrap_or(&(self.joiner_dim as i64)) as usize;
        let enc_out = enc_slice.to_vec();

        for (spec, state) in self.state_specs.iter().zip(self.states.iter_mut()) {
            match state {
                CacheTensor::F32 { shape, data } => {
                    let (out_shape, out_slice) =
                        outputs[spec.output_name.as_str()].try_extract_tensor::<f32>()?;
                    *shape = out_shape.iter().map(|&d| d as usize).collect();
                    *data = out_slice.to_vec();
                }
                CacheTensor::I64 { shape, data } => {
                    let (out_shape, out_slice) =
                        outputs[spec.output_name.as_str()].try_extract_tensor::<i64>()?;
                    *shape = out_shape.iter().map(|&d| d as usize).collect();
                    *data = out_slice.to_vec();
                }
            }
        }

        Ok((enc_out, enc_dim))
    }

    fn ensure_decoder_outs(&mut self) -> Result<()> {
        let missing_indices: Vec<usize> = self
            .hyps
            .iter()
            .enumerate()
            .filter(|(_, h)| h.decoder_out.is_none())
            .map(|(i, _)| i)
            .collect();
        if missing_indices.is_empty() {
            return Ok(());
        }

        let batch = missing_indices.len();
        let mut y_data = Vec::with_capacity(batch * CONTEXT_SIZE);
        for &idx in &missing_indices {
            let ys = &self.hyps[idx].ys;
            let start = ys.len().saturating_sub(CONTEXT_SIZE);
            for &tok in &ys[start..] {
                y_data.push(tok as i64);
            }
        }

        let y_tensor = Tensor::<i64>::from_array(([batch, CONTEXT_SIZE], y_data))?;
        let outputs = self.decoder.run(ort::inputs!["y" => y_tensor])?;
        let (shape, out_slice) = outputs["decoder_out"].try_extract_tensor::<f32>()?;
        let dec_dim = *shape.last().unwrap_or(&(self.joiner_dim as i64)) as usize;

        for (b, &hyp_idx) in missing_indices.iter().enumerate() {
            let slice = &out_slice[b * dec_dim..(b + 1) * dec_dim];
            self.hyps[hyp_idx].decoder_out = Some(slice.to_vec());
        }
        Ok(())
    }

    fn decode_frame(&mut self, encoder_frame: &[f32]) -> Result<Option<WakeHit>> {
        self.ensure_decoder_outs()?;

        let batch = self.hyps.len();
        let dim = encoder_frame.len();
        let mut enc_batch = Vec::with_capacity(batch * dim);
        let mut dec_batch = Vec::with_capacity(batch * dim);
        for h in &self.hyps {
            enc_batch.extend_from_slice(encoder_frame);
            dec_batch.extend_from_slice(h.decoder_out.as_ref().unwrap());
        }

        let enc_tensor = Tensor::<f32>::from_array(([batch, dim], enc_batch))?;
        let dec_tensor = Tensor::<f32>::from_array(([batch, dim], dec_batch))?;
        let (vocab, logits) = {
            let outputs = self.joiner.run(ort::inputs![
                "encoder_out" => enc_tensor,
                "decoder_out" => dec_tensor,
            ])?;
            let (logit_shape, logits_slice) = outputs["logit"].try_extract_tensor::<f32>()?;
            let vocab = *logit_shape.last().unwrap_or(&(self.vocab_size as i64)) as usize;
            (vocab, logits_slice.to_vec())
        };

        let mut merged: HashMap<(Vec<i32>, usize), Hypothesis> = HashMap::new();
        for (b, hyp) in self.hyps.iter().enumerate() {
            let row = &logits[b * vocab..(b + 1) * vocab];
            let log_probs = log_softmax(row);

            let mut candidates = top_k_indices(&log_probs, MAX_ACTIVE_PATHS);
            if !candidates.contains(&(BLANK_ID as usize)) {
                candidates.push(BLANK_ID as usize);
            }
            for tok in self.context_graph.candidate_tokens(hyp.context_state) {
                let u = tok as usize;
                if u < vocab && !candidates.contains(&u) {
                    candidates.push(u);
                }
            }

            for &y_usize in &candidates {
                let y = y_usize as i32;
                if y == SOS_EOS_ID || y == UNK_ID {
                    continue;
                }
                let lp = log_probs[y_usize];
                if y == BLANK_ID {
                    let mut next_hyp = hyp.clone();
                    next_hyp.log_prob += lp;
                    next_hyp.num_trailing_blanks += 1;
                    insert_or_merge(&mut merged, next_hyp);
                } else {
                    let (ctx_score, next_ctx) =
                        self.context_graph.forward_one_step(hyp.context_state, y);
                    let mut next_hyp = hyp.clone();
                    next_hyp.ys.push(y);
                    next_hyp.ys_probs.push(lp.exp());
                    next_hyp.timestamps.push(self.global_frame);
                    next_hyp.log_prob += lp + ctx_score;
                    next_hyp.context_state = next_ctx;
                    next_hyp.num_trailing_blanks = 0;
                    next_hyp.decoder_out = None;
                    insert_or_merge(&mut merged, next_hyp);
                }
            }
        }

        let mut next_hyps: Vec<Hypothesis> = merged.into_values().collect();
        next_hyps.sort_by(|a, b| b.log_prob.total_cmp(&a.log_prob));
        next_hyps.truncate(MAX_ACTIVE_PATHS);

        for h in &mut next_hyps {
            if h.context_state == 0 && h.ys.len() > 64 {
                let drop_n = h.ys.len() - 32;
                h.ys.drain(0..drop_n);
                let prob_drop = h.ys_probs.len().saturating_sub(32);
                if prob_drop > 0 {
                    h.ys_probs.drain(0..prob_drop);
                    h.timestamps.drain(0..prob_drop);
                }
            }
        }
        self.hyps = next_hyps;

        let best_idx = self
            .hyps
            .iter()
            .enumerate()
            .max_by(|(_, a), (_, b)| {
                let sa = a.log_prob / (a.ys.len() as f32).max(1.0);
                let sb = b.log_prob / (b.ys.len() as f32).max(1.0);
                sa.total_cmp(&sb)
            })
            .map(|(i, _)| i);

        if let Some(idx) = best_idx {
            let best = &self.hyps[idx];
            if let Some(matched_state) = self.context_graph.is_matched(best.context_state) {
                let kw_len = matched_state.level;
                if best.num_trailing_blanks > self.num_trailing_blanks_req
                    && best.ys_probs.len() >= kw_len
                    && kw_len > 0
                {
                    let start_pos = best.ys_probs.len() - kw_len;
                    let avg_prob = best.ys_probs[start_pos..].iter().sum::<f32>() / kw_len as f32;
                    if avg_prob >= matched_state.ac_threshold {
                        let end_frame = *best.timestamps.last().unwrap_or(&self.global_frame);
                        let hit = WakeHit {
                            keyword: matched_state.phrase.clone(),
                            timestamp_ms: (end_frame as u64 + 1) * 40,
                        };
                        self.reset_hyps();
                        return Ok(Some(hit));
                    }
                }
            }
        }

        Ok(None)
    }
}

fn resolve_kws_file(kws_dir: &Path, preferred: &str, prefix: &str) -> Result<PathBuf> {
    let direct = kws_dir.join(preferred);
    if direct.is_file() {
        return Ok(direct);
    }
    if let Ok(entries) = fs::read_dir(kws_dir) {
        let mut candidates: Vec<PathBuf> = entries
            .filter_map(|e| e.ok().map(|e| e.path()))
            .filter(|p| {
                p.is_file()
                    && p.file_name()
                        .and_then(|n| n.to_str())
                        .is_some_and(|n| n.starts_with(prefix) && n.ends_with(".onnx"))
            })
            .collect();
        candidates.sort();
        if let Some(found) = candidates.into_iter().next() {
            return Ok(found);
        }
    }
    bail!(
        "KWS ONNX model '{}' (or '{prefix}*.onnx') not found in {}",
        preferred,
        kws_dir.display()
    )
}

fn default_keyword_specs() -> &'static [&'static str] {
    &[
        "HH EY1 P EY1 S :1.5 #0.25 @Hey PACE",
        "HH EY1 P EH1 S :1.2 #0.30 @Hey PACE",
        "OW2 K EY1 P EY1 S :1.5 #0.25 @Okay PACE",
        "OW1 K EY1 P EY1 S :1.5 #0.25 @Okay PACE",
        "S T AA1 P L IH1 S AH0 N IH0 NG :1.5 #0.30 @Stop listening",
    ]
}

fn builtin_specs_for_phrase(phrase: &str) -> Option<&'static [&'static str]> {
    let norm = phrase
        .trim()
        .to_ascii_lowercase()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    match norm.as_str() {
        "hey pace" => Some(&[
            "HH EY1 P EY1 S :1.5 #0.25 @Hey PACE",
            "HH EY1 P EH1 S :1.2 #0.30 @Hey PACE",
        ]),
        "okay pace" | "ok pace" => Some(&[
            "OW2 K EY1 P EY1 S :1.5 #0.25 @Okay PACE",
            "OW1 K EY1 P EY1 S :1.5 #0.25 @Okay PACE",
        ]),
        "stop listening" => Some(&["S T AA1 P L IH1 S AH0 N IH0 NG :1.5 #0.30 @Stop listening"]),
        _ => None,
    }
}

fn build_keyword_entries(
    wake_keywords: &[String],
    token_to_id: &HashMap<String, i32>,
    id_to_token: &HashMap<i32, String>,
    en_lexicon: &HashMap<String, Vec<String>>,
) -> Result<Vec<KeywordEntry>> {
    let mut entries = Vec::new();
    if wake_keywords.is_empty() {
        for &spec in default_keyword_specs() {
            entries.push(parse_keyword_spec(spec, token_to_id, id_to_token)?);
        }
        return Ok(entries);
    }

    for kw in wake_keywords {
        let trimmed = kw.trim();
        if trimmed.is_empty() {
            continue;
        }
        if let Some(builtins) = builtin_specs_for_phrase(trimmed) {
            for &spec in builtins {
                entries.push(parse_keyword_spec(spec, token_to_id, id_to_token)?);
            }
            continue;
        }
        // Support direct sherpa-onnx phoneme spec lines if all non-meta tokens exist in tokens.txt.
        if let Ok(direct) = parse_keyword_spec(trimmed, token_to_id, id_to_token) {
            entries.push(direct);
            continue;
        }
        // Otherwise look up each English word in `en.phone`.
        let mut tokens = Vec::new();
        for raw_word in trimmed.split_whitespace() {
            let clean = raw_word
                .trim_matches(|c: char| !c.is_ascii_alphanumeric() && c != '\'')
                .to_ascii_uppercase();
            if clean.is_empty() {
                continue;
            }
            let phones = en_lexicon.get(&clean).ok_or_else(|| {
                anyhow!(
                    "Word '{raw_word}' in wake keyword '{trimmed}' not found in en.phone lexicon"
                )
            })?;
            for ph in phones {
                let id = token_to_id.get(ph).copied().ok_or_else(|| {
                    anyhow!("Phoneme '{ph}' for word '{raw_word}' not found in tokens.txt")
                })?;
                tokens.push(id);
            }
        }
        if !tokens.is_empty() {
            entries.push(KeywordEntry {
                tokens,
                boost_score: 1.5,
                ac_threshold: 0.25,
                label: trimmed.to_string(),
            });
        }
    }

    if entries.is_empty() {
        for &spec in default_keyword_specs() {
            entries.push(parse_keyword_spec(spec, token_to_id, id_to_token)?);
        }
    }
    Ok(entries)
}

fn parse_keyword_spec(
    line: &str,
    token_to_id: &HashMap<String, i32>,
    id_to_token: &HashMap<i32, String>,
) -> Result<KeywordEntry> {
    let mut tokens = Vec::new();
    let mut boost_score = 1.5f32;
    let mut ac_threshold = 0.25f32;
    let mut label: Option<String> = None;

    // Support `@Multi Word Label` at the end of a spec line as well as single-token `@LABEL`.
    let (body, trailing_label) = if let Some(at_pos) = line.find('@') {
        (&line[..at_pos], Some(line[at_pos + 1..].trim().to_string()))
    } else {
        (line, None)
    };
    if let Some(lbl) = trailing_label
        && !lbl.is_empty()
    {
        label = Some(lbl);
    }

    for part in body.split_whitespace() {
        if let Some(rest) = part.strip_prefix(':') {
            boost_score = rest
                .parse::<f32>()
                .with_context(|| format!("invalid boost score in '{line}'"))?;
        } else if let Some(rest) = part.strip_prefix('#') {
            ac_threshold = rest
                .parse::<f32>()
                .with_context(|| format!("invalid ac threshold in '{line}'"))?;
        } else {
            let id = token_to_id.get(part).copied().ok_or_else(|| {
                anyhow!("token '{part}' in keyword '{line}' not found in tokens.txt")
            })?;
            tokens.push(id);
        }
    }
    if tokens.is_empty() {
        bail!("Keyword spec '{line}' contained zero tokens");
    }
    let phrase_label = label.unwrap_or_else(|| {
        tokens
            .iter()
            .filter_map(|id| id_to_token.get(id))
            .cloned()
            .collect::<Vec<_>>()
            .join(" ")
    });
    Ok(KeywordEntry {
        tokens,
        boost_score,
        ac_threshold,
        label: phrase_label,
    })
}

fn load_tokens(path: &Path) -> Result<(HashMap<String, i32>, HashMap<i32, String>)> {
    let text = fs::read_to_string(path)
        .with_context(|| format!("failed to read tokens file {}", path.display()))?;
    let mut token_to_id = HashMap::new();
    let mut id_to_token = HashMap::new();
    for line in text.lines() {
        let mut parts = line.split_whitespace();
        let Some(tok) = parts.next() else {
            continue;
        };
        let Some(id_str) = parts.next() else {
            continue;
        };
        let id: i32 = id_str
            .parse()
            .with_context(|| format!("invalid token id '{id_str}' in {}", path.display()))?;
        token_to_id.insert(tok.to_string(), id);
        id_to_token.insert(id, tok.to_string());
    }
    Ok((token_to_id, id_to_token))
}

fn load_en_phone(path: &Path) -> Result<HashMap<String, Vec<String>>> {
    let text = fs::read_to_string(path)
        .with_context(|| format!("failed to read en.phone lexicon {}", path.display()))?;
    let mut lexicon = HashMap::new();
    for line in text.lines() {
        let mut parts = line.split_whitespace();
        let Some(word) = parts.next() else {
            continue;
        };
        let phones: Vec<String> = parts.map(|p| p.to_string()).collect();
        if !phones.is_empty() {
            lexicon.entry(word.to_ascii_uppercase()).or_insert(phones);
        }
    }
    Ok(lexicon)
}

fn read_encoder_chunk_params(encoder: &Session) -> (usize, usize) {
    const DEFAULT_T: usize = 29;
    const DEFAULT_SHIFT: usize = 16;
    let Ok(meta) = encoder.metadata() else {
        return (DEFAULT_T, DEFAULT_SHIFT);
    };
    let t = meta
        .custom("T")
        .and_then(|s| s.parse::<usize>().ok())
        .unwrap_or(DEFAULT_T);
    let shift = meta
        .custom("decode_chunk_len")
        .and_then(|s| s.parse::<usize>().ok())
        .unwrap_or(DEFAULT_SHIFT);
    (t, shift)
}

fn read_joiner_dim(joiner: &Session) -> Option<usize> {
    let meta = joiner.metadata().ok()?;
    meta.custom("joiner_dim")?.parse::<usize>().ok()
}

/// Introspects streaming cache inputs directly from the ONNX encoder session.
/// Relaxed to `specs.is_empty()` for future checkpoint portability across Zipformer revisions.
fn build_state_specs_from_encoder(encoder: &Session) -> Result<Vec<StateSpec>> {
    let mut specs = Vec::new();
    for outlet in encoder.inputs() {
        let name = outlet.name().to_string();
        if name == "x" {
            continue;
        }
        let output_name = format!("new_{name}");
        match outlet.dtype() {
            ValueType::Tensor { ty, shape, .. } => {
                let dims: Vec<usize> = shape
                    .iter()
                    .map(|&d| if d <= 0 { 1usize } else { d as usize })
                    .collect();
                let numel: usize = dims.iter().product();
                let initial = match ty {
                    TensorElementType::Float32 => CacheTensor::F32 {
                        shape: dims,
                        data: vec![0.0; numel],
                    },
                    TensorElementType::Int64 => CacheTensor::I64 {
                        shape: dims,
                        data: vec![0; numel],
                    },
                    other => {
                        bail!("Unsupported Zipformer2 cache tensor type {other:?} for '{name}'")
                    }
                };
                specs.push(StateSpec {
                    input_name: name,
                    output_name,
                    initial,
                });
            }
            other => bail!("Unexpected non-tensor encoder input '{name}': {other:?}"),
        }
    }
    if specs.is_empty() {
        bail!("Expected streaming state inputs in Zipformer2 encoder, found 0");
    }
    Ok(specs)
}

fn log_softmax(logits: &[f32]) -> Vec<f32> {
    let max_val = logits.iter().copied().fold(f32::NEG_INFINITY, f32::max);
    let sum_exp: f32 = logits.iter().map(|&x| (x - max_val).exp()).sum();
    let log_denom = max_val + sum_exp.ln();
    logits.iter().map(|&x| x - log_denom).collect()
}

fn top_k_indices(scores: &[f32], k: usize) -> Vec<usize> {
    let mut pairs: Vec<(usize, f32)> = scores.iter().copied().enumerate().collect();
    pairs.sort_by(|a, b| b.1.total_cmp(&a.1));
    pairs.truncate(k);
    pairs.into_iter().map(|(i, _)| i).collect()
}

fn log_add_exp(a: f32, b: f32) -> f32 {
    if a == f32::NEG_INFINITY {
        return b;
    }
    if b == f32::NEG_INFINITY {
        return a;
    }
    let m = a.max(b);
    m + ((a - m).exp() + (b - m).exp()).ln()
}

fn insert_or_merge(map: &mut HashMap<(Vec<i32>, usize), Hypothesis>, cand: Hypothesis) {
    let key_tail_start = cand.ys.len().saturating_sub(12);
    let key = (cand.ys[key_tail_start..].to_vec(), cand.context_state);
    if let Some(existing) = map.get_mut(&key) {
        let merged_lp = log_add_exp(existing.log_prob, cand.log_prob);
        if cand.log_prob > existing.log_prob {
            *existing = cand;
        }
        existing.log_prob = merged_lp;
    } else {
        map.insert(key, cand);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn context_graph_aho_corasick_failure_link_refunds_partial_bonus() {
        let graph = ContextGraph::build(&[KeywordEntry {
            tokens: vec![10, 20, 30],
            boost_score: 1.5,
            ac_threshold: 0.25,
            label: "Hey PACE".to_string(),
        }]);

        // Match first two tokens: +1.5, +1.5 -> cumulative bonus +3.0.
        let (d1, s1) = graph.forward_one_step(0, 10);
        assert!((d1 - 1.5).abs() < 1e-6);
        let (d2, s2) = graph.forward_one_step(s1, 20);
        assert!((d2 - 1.5).abs() < 1e-6);
        assert!(graph.is_matched(s2).is_none());

        // Mismatch token 99 -> returns to root (0) and refunds -3.0 so net bonus is 0.0!
        let (d_fail, s_fail) = graph.forward_one_step(s2, 99);
        assert_eq!(s_fail, 0);
        assert!((d_fail + 3.0).abs() < 1e-6);
        assert!((d1 + d2 + d_fail).abs() < 1e-6);

        // Full match: 10 -> 20 -> 30 reaches end state.
        let (_, s3) = graph.forward_one_step(s2, 30);
        let matched = graph.is_matched(s3).expect("expected terminal match");
        assert_eq!(matched.phrase, "Hey PACE");
        assert_eq!(matched.level, 3);
    }

    #[test]
    fn phonetic_wake_prefix_stripping_handles_common_stt_confusions() {
        let cases = [
            ("Hey PACE, check the tests", true, "check the tests"),
            ("hey base check status", true, "check status"),
            ("Okay paste, run cargo build", true, "run cargo build"),
            ("ok face: summarize the diff", true, "summarize the diff"),
            ("hi space what failed?", true, "what failed?"),
            ("Hey pays", true, ""),
            ("Hey place, stop", true, "stop"),
            ("Okay peace, continue", true, "continue"),
            ("Hey case check logs", true, "check logs"),
            ("hi pase!", true, ""),
            ("PACE, check the auth thread", true, "check the auth thread"),
            ("Pace yourself", false, "Pace yourself"),
            (
                "Pace of the build is slow",
                false,
                "Pace of the build is slow",
            ),
            ("check the auth thread", false, "check the auth thread"),
            (
                "paced myself on the walk",
                false,
                "paced myself on the walk",
            ),
        ];

        for (input, exp_matched, exp_rest) in cases {
            let (matched, rest) = crate::speech::ddsd::strip_wake_word_prefix(input);
            assert_eq!(matched, exp_matched, "input: {input}");
            assert_eq!(rest, exp_rest, "input: {input}");
        }
    }

    #[test]
    fn active_window_and_soft_mute_lifecycle() {
        let t0 = Instant::now();
        let mut sm = WakeWindowStateMachine::new();
        assert_eq!(sm.state(), WakeWindowState::Standby);
        assert!(sm.should_play_wake_earcon(false));
        assert!(!sm.should_play_wake_earcon(true));

        // TTS starts -> countdown paused; TTS finishes -> 20 s starts ONLY after 220 ms echo tail.
        sm.on_tts_started();
        assert!(sm.is_tts_playing());
        sm.on_tts_finished(t0, false);
        assert!(!sm.is_tts_playing());
        assert!(sm.is_active(t0 + Duration::from_secs(20)));
        assert!(sm.is_active(t0 + Duration::from_millis(20_219)));
        assert!(!sm.is_active(t0 + Duration::from_millis(20_220)));
        assert_eq!(sm.state(), WakeWindowState::Standby);

        // Approval window holds 30 s + echo tail.
        sm.on_tts_finished(t0, true);
        assert!(matches!(
            sm.state(),
            WakeWindowState::Active {
                is_approval: true,
                ..
            }
        ));
        assert!(sm.is_active(t0 + Duration::from_millis(30_219)));
        assert!(!sm.is_active(t0 + Duration::from_millis(30_220)));

        // Soft mute suppresses earcons and expires cleanly back to Standby.
        sm.enter_soft_mute(t0, Duration::from_secs(60));
        assert!(sm.is_soft_muted(t0 + Duration::from_secs(30)));
        assert!(!sm.should_play_wake_earcon(false));
        assert!(!sm.is_soft_muted(t0 + Duration::from_secs(60)));
        assert_eq!(sm.state(), WakeWindowState::Standby);
    }

    #[test]
    fn active_window_does_not_expire_mid_user_speech() {
        let t0 = Instant::now();
        let mut sm = WakeWindowStateMachine::new();

        // 1. Speech started inside an active window survives past the 20.22 s TTL and closes on end.
        sm.on_tts_finished(t0, false);
        assert!(sm.on_user_speech_started(t0 + Duration::from_secs(9)));
        assert!(!sm.tick(t0 + Duration::from_secs(21)));
        assert!(sm.is_active(t0 + Duration::from_secs(35)));
        assert!(sm.on_user_speech_ended(t0 + Duration::from_secs(36)));
        assert_eq!(sm.state(), WakeWindowState::Standby);

        // 2. Speech starting after expiration stays inactive.
        assert!(!sm.on_user_speech_started(t0 + Duration::from_secs(25)));
        assert!(!sm.on_user_speech_ended(t0 + Duration::from_secs(26)));
        assert_eq!(sm.state(), WakeWindowState::Standby);

        // 3. One-shot wake word mid-utterance keeps the window open until the utterance ends.
        assert!(!sm.on_user_speech_started(t0));
        sm.open_active(t0 + Duration::from_secs(1), false);
        assert!(!sm.tick(t0 + Duration::from_secs(25)));
        assert!(matches!(sm.state(), WakeWindowState::Active { .. }));
        assert!(sm.on_user_speech_ended(t0 + Duration::from_secs(26)));
        assert_eq!(sm.state(), WakeWindowState::Standby);
    }

    #[test]
    fn real_zipformer2_kws_spots_hey_pace_when_models_env_set() {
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

        let kws_dir = models_dir.join("kws-zh-en-3m");
        let mut kws = Zipformer2Kws::load(&kws_dir, &[]).unwrap();

        let wav =
            crate::audio::WavAudio::load_pcm16(&corpus_dir.join("pos_02_clean_wake_only.wav"))
                .unwrap();
        let mut hit = None;
        for chunk in wav.samples_i16.chunks(480) {
            if let Some(h) = kws.accept_samples(chunk).unwrap() {
                hit = Some(h);
                break;
            }
        }
        if hit.is_none() {
            hit = kws.flush().unwrap();
        }
        let hit = hit.expect("expected Zipformer2Kws to spot 'Hey PACE' on pos_02");
        assert_eq!(hit.keyword, "Hey PACE");
        assert!(hit.timestamp_ms > 0);
    }

    #[test]
    fn custom_wake_keyword_uses_en_phone_lexicon_lookup() {
        let mut token_to_id = HashMap::new();
        let mut id_to_token = HashMap::new();
        for (idx, tok) in [
            "<blk>",
            "<sos/eos>",
            "<unk>",
            "HH",
            "EY1",
            "K",
            "AH0",
            "M",
            "P",
            "Y",
            "UW1",
            "T",
            "ER0",
        ]
        .iter()
        .enumerate()
        {
            token_to_id.insert((*tok).to_string(), idx as i32);
            id_to_token.insert(idx as i32, (*tok).to_string());
        }
        let mut lexicon = HashMap::new();
        lexicon.insert("HEY".to_string(), vec!["HH".into(), "EY1".into()]);
        lexicon.insert(
            "COMPUTER".to_string(),
            vec![
                "K".into(),
                "AH0".into(),
                "M".into(),
                "P".into(),
                "Y".into(),
                "UW1".into(),
                "T".into(),
                "ER0".into(),
            ],
        );

        let entries = build_keyword_entries(
            &["Hey computer".to_string()],
            &token_to_id,
            &id_to_token,
            &lexicon,
        )
        .unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].label, "Hey computer");
        assert_eq!(entries[0].tokens.len(), 10);
    }
}
