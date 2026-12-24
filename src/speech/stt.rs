use crate::audio::pcm16_to_f32;
use crate::speech::load_session;
use anyhow::{Context, Result, bail};
use ort::session::{Session, SessionInputValue};
use ort::value::{DynValue, Tensor, TensorElementType, ValueType};
use serde_json::Value;
use std::borrow::Cow;
use std::collections::HashMap;
use std::path::Path;
use std::time::Instant;

/// Common interface for in-process ONNX local speech-to-text engines on PACE's shared `ort` runtime.
pub trait LocalSttEngine: Send {
    fn actual_device(&self) -> &str;
    fn engine_name(&self) -> &str;
    fn transcribe(&mut self, pcm16: &[i16], hotwords: &[String]) -> Result<(String, f64)>;
}

/// Loads the requested local STT engine from `models_dir`.
/// `auto` prefers `parakeet-v2`, then `cohere-nano`, then `moonshine-v2-small`, then `moonshine-tiny`.
pub fn load_local_stt(
    provider: &str,
    models_dir: &Path,
    actual_device: String,
    language: Option<&str>,
) -> Result<Box<dyn LocalSttEngine>> {
    let parakeet_dir = models_dir.join("parakeet-tdt-0.6b-v2-int8");
    let cohere_dir = models_dir.join("cohere-transcribe-2.0-nano-int8");
    let moonshine_v2_dir = models_dir.join("moonshine-v2-small");
    let moonshine_dir = models_dir.join("moonshine-tiny-en-int8");

    match provider {
        "parakeet" | "parakeet-v2" => Ok(Box::new(ParakeetTdtStt::load(
            &parakeet_dir,
            actual_device,
        )?)),
        "cohere" | "cohere-nano" => Ok(Box::new(CohereNanoStt::load(
            &cohere_dir,
            actual_device,
            language.unwrap_or("en"),
        )?)),
        "moonshine-v2" | "moonshine-v2-small" => Ok(Box::new(
            crate::speech::moonshine_v2::MoonshineV2StreamingStt::load(
                &moonshine_v2_dir,
                actual_device,
            )?,
        )),
        "moonshine" | "moonshine-tiny" => {
            Ok(Box::new(MoonshineStt::load(&moonshine_dir, actual_device)?))
        }
        "auto" => {
            if parakeet_dir.join("encoder-model.int8.onnx").is_file() {
                Ok(Box::new(ParakeetTdtStt::load(
                    &parakeet_dir,
                    actual_device,
                )?))
            } else if cohere_dir.join("encoder-model.int8.onnx").is_file() {
                Ok(Box::new(CohereNanoStt::load(
                    &cohere_dir,
                    actual_device,
                    language.unwrap_or("en"),
                )?))
            } else if moonshine_v2_dir.join("encoder.ort").is_file() {
                Ok(Box::new(
                    crate::speech::moonshine_v2::MoonshineV2StreamingStt::load(
                        &moonshine_v2_dir,
                        actual_device,
                    )?,
                ))
            } else {
                Ok(Box::new(MoonshineStt::load(&moonshine_dir, actual_device)?))
            }
        }
        other => bail!(
            "Unsupported local STT provider '{other}': expected parakeet-v2|cohere-nano|moonshine-v2-small|moonshine-tiny|auto"
        ),
    }
}

/// In-process Moonshine Tiny EN INT8 ONNX recognizer via `ort`.
pub struct MoonshineStt {
    preprocess: Session,
    encode: Session,
    uncached_decode: Session,
    cached_decode: Session,
    tokens: HashMap<i32, String>,
    actual_device: String,
}

impl MoonshineStt {
    pub fn load(model_dir: &Path, actual_device: String) -> Result<Self> {
        let mk_sess = |name: &str| -> Result<Session> { load_session(&model_dir.join(name), 4) };

        let preprocess = mk_sess("preprocess.onnx")?;
        let encode = mk_sess("encode.int8.onnx")?;
        let uncached_decode = mk_sess("uncached_decode.int8.onnx")?;
        let cached_decode = mk_sess("cached_decode.int8.onnx")?;
        let tokens = load_vocab_map(&model_dir.join("tokens.txt"))?;

        Ok(Self {
            preprocess,
            encode,
            uncached_decode,
            cached_decode,
            tokens,
            actual_device,
        })
    }

    pub fn transcribe_plain(&mut self, pcm16: &[i16]) -> Result<(String, f64)> {
        let t0 = Instant::now();
        let audio_f32 = pcm16_to_f32(pcm16);
        let audio_len = audio_f32.len();

        let wav_tensor = Tensor::<f32>::from_array(([1usize, audio_len], audio_f32))?;
        let prep_out = self.preprocess.run(ort::inputs!["args_0" => wav_tensor])?;
        let (feat_shape, feat_slice) = prep_out["sequential"].try_extract_tensor::<f32>()?;
        let feat_dims: Vec<usize> = feat_shape.iter().map(|&d| d as usize).collect();
        let feat_frames = feat_dims[1] as i32;
        let feat_vec = feat_slice.to_vec();
        drop(prep_out);

        let feat_tensor = Tensor::<f32>::from_array((feat_dims, feat_vec))?;
        let len_tensor = Tensor::<i32>::from_array(([1usize], vec![feat_frames]))?;
        let enc_out = self.encode.run(ort::inputs![
            "args_0" => feat_tensor,
            "args_1" => len_tensor,
        ])?;
        let (enc_shape, enc_slice) =
            enc_out["layer_normalization_12"].try_extract_tensor::<f32>()?;
        let enc_dims: Vec<usize> = enc_shape.iter().map(|&d| d as usize).collect();
        let enc_vec = enc_slice.to_vec();
        drop(enc_out);

        let max_len = ((audio_len as f64 / 16_000.0) * 6.0 + 10.0).clamp(12.0, 192.0) as usize;
        let mut seq: Vec<i32> = vec![1];

        let tok0 = Tensor::<i32>::from_array(([1usize, 1], vec![1i32]))?;
        let enc_t0 = Tensor::<f32>::from_array((enc_dims.clone(), enc_vec.clone()))?;
        let seq_len0 = Tensor::<i32>::from_array(([1usize], vec![1i32]))?;
        let uout = self.uncached_decode.run(ort::inputs![
            "args_0" => tok0,
            "args_1" => enc_t0,
            "args_2" => seq_len0,
        ])?;

        let mut next_tok = {
            let (lshape, ldata) = uout[0].try_extract_tensor::<f32>()?;
            argmax_last(lshape, ldata)
        };

        let mut cache: Vec<DynValue> = Vec::with_capacity(24);
        for i in 1..uout.len() {
            let (cshape, cdata) = uout[i].try_extract_tensor::<f32>()?;
            let cdims: Vec<usize> = cshape.iter().map(|&d| d as usize).collect();
            cache.push(Tensor::<f32>::from_array((cdims, cdata.to_vec()))?.into_dyn());
        }
        drop(uout);

        static CACHE_NAMES: [&str; 24] = [
            "args_3", "args_4", "args_5", "args_6", "args_7", "args_8", "args_9", "args_10",
            "args_11", "args_12", "args_13", "args_14", "args_15", "args_16", "args_17", "args_18",
            "args_19", "args_20", "args_21", "args_22", "args_23", "args_24", "args_25", "args_26",
        ];

        while next_tok != 2 && seq.len() < max_len {
            seq.push(next_tok);
            let mut inputs: Vec<(Cow<'static, str>, SessionInputValue<'_>)> =
                Vec::with_capacity(27);
            let tok_t = Tensor::<i32>::from_array(([1usize, 1], vec![next_tok]))?;
            let enc_t = Tensor::<f32>::from_array((enc_dims.clone(), enc_vec.clone()))?;
            let sl_t = Tensor::<i32>::from_array(([1usize], vec![seq.len() as i32]))?;
            inputs.push(("args_0".into(), tok_t.into()));
            inputs.push(("args_1".into(), enc_t.into()));
            inputs.push(("args_2".into(), sl_t.into()));

            for (idx, val) in cache.drain(..).enumerate() {
                inputs.push((CACHE_NAMES[idx].into(), val.into()));
            }

            let cout = self.cached_decode.run(inputs)?;
            next_tok = {
                let (lshape, ldata) = cout[0].try_extract_tensor::<f32>()?;
                argmax_last(lshape, ldata)
            };
            for i in 1..cout.len() {
                let (cshape, cdata) = cout[i].try_extract_tensor::<f32>()?;
                let cdims: Vec<usize> = cshape.iter().map(|&d| d as usize).collect();
                cache.push(Tensor::<f32>::from_array((cdims, cdata.to_vec()))?.into_dyn());
            }
        }

        let mut raw = String::new();
        for &id in &seq[1..] {
            if let Some(tok) = self.tokens.get(&id) {
                raw.push_str(tok);
            }
        }
        let text = raw.replace('▁', " ").trim().to_string();
        Ok((text, t0.elapsed().as_secs_f64() * 1000.0))
    }
}

impl LocalSttEngine for MoonshineStt {
    fn actual_device(&self) -> &str {
        &self.actual_device
    }

    fn engine_name(&self) -> &str {
        "moonshine-tiny-int8"
    }

    fn transcribe(&mut self, pcm16: &[i16], _hotwords: &[String]) -> Result<(String, f64)> {
        self.transcribe_plain(pcm16)
    }
}

/// Pure-Rust prefix-trie hotword booster (TurboBias-style) applied over token logits.
#[derive(Debug)]
pub struct TurboBiasTrie {
    children: Vec<HashMap<i32, usize>>,
    is_terminal: Vec<bool>,
    alpha: f32,
}

impl Default for TurboBiasTrie {
    fn default() -> Self {
        Self {
            children: vec![HashMap::new()],
            is_terminal: vec![false],
            alpha: 0.0,
        }
    }
}

impl TurboBiasTrie {
    pub fn from_hotwords(
        hotwords: &[String],
        vocab_by_id: &HashMap<i32, String>,
        alpha: f32,
    ) -> Self {
        let mut trie = Self {
            children: vec![HashMap::new()],
            is_terminal: vec![false],
            alpha,
        };
        if hotwords.is_empty() || alpha <= 0.0 {
            return trie;
        }
        // Build greedy longest-piece lookup from lowercase piece strings (space -> ▁).
        let mut piece_to_id: HashMap<String, i32> = HashMap::with_capacity(vocab_by_id.len());
        let mut max_piece_chars = 1usize;
        for (&id, raw_piece) in vocab_by_id {
            if raw_piece.starts_with('<') && raw_piece.ends_with('>') {
                continue;
            }
            let norm = raw_piece.to_lowercase();
            if !norm.is_empty() {
                max_piece_chars = max_piece_chars.max(norm.chars().count());
                piece_to_id.entry(norm).or_insert(id);
            }
        }
        for phrase in hotwords {
            let trimmed = phrase.trim().to_lowercase();
            if trimmed.len() < 2 {
                continue;
            }
            let ids = greedy_encode_phrase(&trimmed, &piece_to_id, max_piece_chars);
            if !ids.is_empty() {
                trie.insert(&ids);
            }
        }
        trie
    }

    pub fn insert(&mut self, token_ids: &[i32]) {
        if self.children.is_empty() {
            self.children.push(HashMap::new());
            self.is_terminal.push(false);
        }
        let mut node = 0usize;
        for &tid in token_ids {
            let next = if let Some(&existing) = self.children[node].get(&tid) {
                existing
            } else {
                let idx = self.children.len();
                self.children.push(HashMap::new());
                self.is_terminal.push(false);
                self.children[node].insert(tid, idx);
                idx
            };
            node = next;
        }
        if let Some(term) = self.is_terminal.get_mut(node) {
            *term = true;
        }
    }

    pub fn is_active(&self) -> bool {
        self.children.first().is_some_and(|root| !root.is_empty())
    }

    /// Adds a mild additive logit boost to tokens continuing active hotword prefixes.
    pub fn apply_boost(&self, logits: &mut [f32], active_nodes: &[(usize, usize)]) {
        if !self.is_active() {
            return;
        }
        let Some(root) = self.children.first() else {
            return;
        };
        for &tok_id in root.keys() {
            if let Some(slot) = logits.get_mut(tok_id as usize) {
                *slot += self.alpha * 0.6;
            }
        }
        for &(node, depth) in active_nodes {
            let Some(edges) = self.children.get(node) else {
                continue;
            };
            let bonus = self.alpha * (1.0 + (depth as f32).ln_1p() * 0.35);
            for &tok_id in edges.keys() {
                if let Some(slot) = logits.get_mut(tok_id as usize) {
                    *slot += bonus;
                }
            }
        }
    }

    pub fn advance(&self, active_nodes: &[(usize, usize)], chosen: i32) -> Vec<(usize, usize)> {
        let mut next_nodes = Vec::new();
        if let Some(root) = self.children.first()
            && let Some(&n) = root.get(&chosen)
            && !self.is_terminal.get(n).copied().unwrap_or(false)
        {
            next_nodes.push((n, 1));
        }
        for &(node, depth) in active_nodes {
            if let Some(edges) = self.children.get(node)
                && let Some(&n) = edges.get(&chosen)
                && !self.is_terminal.get(n).copied().unwrap_or(false)
                && next_nodes.len() < 16
            {
                next_nodes.push((n, depth + 1));
            }
        }
        next_nodes
    }
}

fn greedy_encode_phrase(
    phrase: &str,
    piece_to_id: &HashMap<String, i32>,
    max_piece_chars: usize,
) -> Vec<i32> {
    let sp_text = format!(
        "▁{}",
        phrase.split_whitespace().collect::<Vec<_>>().join("▁")
    );
    let chars: Vec<char> = sp_text.chars().collect();
    let mut ids = Vec::new();
    let mut i = 0usize;
    while i < chars.len() {
        let max_len = (chars.len() - i).min(max_piece_chars);
        let mut matched = None;
        for len in (1..=max_len).rev() {
            let cand: String = chars[i..i + len].iter().collect();
            if let Some(&id) = piece_to_id.get(&cand) {
                matched = Some((id, len));
                break;
            }
        }
        if let Some((id, len)) = matched {
            ids.push(id);
            i += len;
        } else {
            return Vec::new();
        }
    }
    ids
}

/// In-process NVIDIA Parakeet TDT 0.6B v2 INT8 ONNX recognizer (post-Dec-23-2026 non-VNNI export)
/// with dynamic NeMo TurboBias hotword boosting on PACE's shared `ort 2.0.0-rc.15` runtime.
pub struct ParakeetTdtStt {
    preprocessor: Session,
    encoder: Session,
    decoder_joint: Session,
    vocab: HashMap<i32, String>,
    blank_idx: i32,
    targets_i32: bool,
    target_len_i32: bool,
    state_layers: usize,
    state_hidden: usize,
    actual_device: String,
    cached_hotwords: Vec<String>,
    cached_trie: TurboBiasTrie,
}

impl ParakeetTdtStt {
    pub fn load(model_dir: &Path, actual_device: String) -> Result<Self> {
        let preprocessor = load_session(&model_dir.join("nemo128.onnx"), 2)?;
        let encoder = load_session(&model_dir.join("encoder-model.int8.onnx"), 4)?;
        let decoder_joint = load_session(&model_dir.join("decoder_joint-model.int8.onnx"), 2)?;
        let vocab = load_vocab_map(&model_dir.join("vocab.txt"))?;
        let blank_idx = vocab
            .iter()
            .find(|(_, tok)| tok.as_str() == "<blk>")
            .map(|(&id, _)| id)
            .unwrap_or(vocab.len().saturating_sub(1) as i32);

        let mut targets_i32 = true;
        let mut target_len_i32 = true;
        let mut state_layers = 2usize;
        let mut state_hidden = 640usize;
        for inp in decoder_joint.inputs() {
            match inp.name() {
                "targets" => {
                    if let ValueType::Tensor { ty, .. } = inp.dtype() {
                        targets_i32 = *ty == TensorElementType::Int32;
                    }
                }
                "target_length" => {
                    if let ValueType::Tensor { ty, .. } = inp.dtype() {
                        target_len_i32 = *ty == TensorElementType::Int32;
                    }
                }
                "input_states_1" => {
                    if let ValueType::Tensor { shape, .. } = inp.dtype()
                        && shape.len() >= 3
                    {
                        if shape[0] > 0 {
                            state_layers = shape[0] as usize;
                        }
                        if shape[2] > 0 {
                            state_hidden = shape[2] as usize;
                        }
                    }
                }
                _ => {}
            }
        }

        Ok(Self {
            preprocessor,
            encoder,
            decoder_joint,
            vocab,
            blank_idx,
            targets_i32,
            target_len_i32,
            state_layers,
            state_hidden,
            actual_device,
            cached_hotwords: Vec::new(),
            cached_trie: TurboBiasTrie::default(),
        })
    }

    fn refresh_hotwords(&mut self, hotwords: &[String]) {
        if self.cached_hotwords != hotwords {
            self.cached_trie = TurboBiasTrie::from_hotwords(hotwords, &self.vocab, 1.5);
            self.cached_hotwords = hotwords.to_vec();
        }
    }
}

impl LocalSttEngine for ParakeetTdtStt {
    fn actual_device(&self) -> &str {
        &self.actual_device
    }

    fn engine_name(&self) -> &str {
        "parakeet-tdt-0.6b-v2-int8"
    }

    fn transcribe(&mut self, pcm16: &[i16], hotwords: &[String]) -> Result<(String, f64)> {
        let t0 = Instant::now();
        if pcm16.is_empty() {
            return Ok((String::new(), 0.0));
        }
        self.refresh_hotwords(hotwords);

        let audio_f32 = pcm16_to_f32(pcm16);
        let audio_len = audio_f32.len();
        let wav_t = Tensor::<f32>::from_array(([1usize, audio_len], audio_f32))?;
        let len_t = Tensor::<i64>::from_array(([1usize], vec![audio_len as i64]))?;
        let prep_out = self.preprocessor.run(ort::inputs![
            "waveforms" => wav_t,
            "waveforms_lens" => len_t,
        ])?;
        let (f_shape, f_data) = prep_out["features"].try_extract_tensor::<f32>()?;
        let f_dims: Vec<usize> = f_shape.iter().map(|&d| d as usize).collect();
        let f_vec = f_data.to_vec();
        let (_, fl_data) = prep_out["features_lens"].try_extract_tensor::<i64>()?;
        let fl_val = fl_data.first().copied().unwrap_or(0);
        drop(prep_out);

        let feat_t = Tensor::<f32>::from_array((f_dims, f_vec))?;
        let feat_len_t = Tensor::<i64>::from_array(([1usize], vec![fl_val]))?;
        let enc_out = self.encoder.run(ort::inputs![
            "audio_signal" => feat_t,
            "length" => feat_len_t,
        ])?;
        let (e_shape, e_data) = enc_out["outputs"].try_extract_tensor::<f32>()?;
        let hidden = e_shape.get(1).copied().unwrap_or(1024) as usize;
        let enc_frames_total = e_shape.get(2).copied().unwrap_or(0) as usize;
        let enc_raw = e_data.to_vec();
        let (_, el_data) = enc_out["encoded_lengths"].try_extract_tensor::<i64>()?;
        let enc_len = (el_data.first().copied().unwrap_or(enc_frames_total as i64) as usize)
            .min(enc_frames_total);
        drop(enc_out);

        let vocab_size = self.vocab.len().max(self.blank_idx as usize + 1);
        let state_elems = self.state_layers * self.state_hidden;
        let mut h_state = vec![0.0f32; state_elems];
        let mut c_state = vec![0.0f32; state_elems];
        let mut tokens: Vec<i32> = Vec::new();
        let mut active_nodes: Vec<(usize, usize)> = Vec::new();
        let mut t = 0usize;
        let max_tokens_per_step = 10usize;
        let mut step_vec = vec![0.0f32; hidden];

        while t < enc_len {
            for (h, slot) in step_vec.iter_mut().enumerate() {
                *slot = enc_raw[h * enc_frames_total + t];
            }
            let mut emitted = 0usize;
            let mut advance_step = 1usize;

            while emitted < max_tokens_per_step {
                let prev_tok = tokens.last().copied().unwrap_or(self.blank_idx);
                let enc_step = Tensor::<f32>::from_array(([1usize, hidden, 1], step_vec.clone()))?;
                let tgt_val: DynValue = if self.targets_i32 {
                    Tensor::<i32>::from_array(([1usize, 1], vec![prev_tok]))?.into_dyn()
                } else {
                    Tensor::<i64>::from_array(([1usize, 1], vec![prev_tok as i64]))?.into_dyn()
                };
                let tlen_val: DynValue = if self.target_len_i32 {
                    Tensor::<i32>::from_array(([1usize], vec![1i32]))?.into_dyn()
                } else {
                    Tensor::<i64>::from_array(([1usize], vec![1i64]))?.into_dyn()
                };
                let h_t = Tensor::<f32>::from_array((
                    [self.state_layers, 1, self.state_hidden],
                    h_state.clone(),
                ))?;
                let c_t = Tensor::<f32>::from_array((
                    [self.state_layers, 1, self.state_hidden],
                    c_state.clone(),
                ))?;

                let dec_out = self.decoder_joint.run(ort::inputs![
                    "encoder_outputs" => enc_step,
                    "targets" => tgt_val,
                    "target_length" => tlen_val,
                    "input_states_1" => h_t,
                    "input_states_2" => c_t,
                ])?;
                let (_, logits_raw) = dec_out["outputs"].try_extract_tensor::<f32>()?;
                let mut token_logits = logits_raw[..vocab_size.min(logits_raw.len())].to_vec();
                self.cached_trie
                    .apply_boost(&mut token_logits, &active_nodes);

                let (pred_tok, _) = argmax_slice(&token_logits);
                let dur = if logits_raw.len() > vocab_size {
                    argmax_slice(&logits_raw[vocab_size..]).0 as usize
                } else {
                    1
                };
                let next_h = dec_out["output_states_1"]
                    .try_extract_tensor::<f32>()?
                    .1
                    .to_vec();
                let next_c = dec_out["output_states_2"]
                    .try_extract_tensor::<f32>()?
                    .1
                    .to_vec();
                drop(dec_out);

                if pred_tok == self.blank_idx {
                    advance_step = dur.max(1);
                    break;
                }
                tokens.push(pred_tok);
                h_state = next_h;
                c_state = next_c;
                if self.cached_trie.is_active() {
                    active_nodes = self.cached_trie.advance(&active_nodes, pred_tok);
                }
                emitted += 1;
                if dur > 0 {
                    advance_step = dur;
                    break;
                }
            }
            t += advance_step.max(1);
        }

        let mut raw = String::new();
        for id in tokens {
            if let Some(tok) = self.vocab.get(&id)
                && tok != "<blk>"
                && !(tok.starts_with('<') && tok.ends_with('>'))
            {
                raw.push_str(tok);
            }
        }
        let text = raw.replace('▁', " ").trim().to_string();
        Ok((text, t0.elapsed().as_secs_f64() * 1000.0))
    }
}

/// In-process Cohere Transcribe 2.0 Nano INT8 ONNX recognizer (post-Dec-23-2026 non-VNNI export).
/// Excels at accented English (EdAcc 12.84%) and outdoor noise (Voices in the Wild 5.57%).
pub struct CohereNanoStt {
    preprocessor: Session,
    encoder: Session,
    decoder: Session,
    vocab: HashMap<i32, String>,
    token_to_id: HashMap<String, i32>,
    eos_id: i32,
    prompt_ids: Vec<i64>,
    max_seq_len: usize,
    cache_slots: usize,
    kv_size: usize,
    actual_device: String,
}

impl CohereNanoStt {
    pub fn load(model_dir: &Path, actual_device: String, language: &str) -> Result<Self> {
        let cfg_raw = std::fs::read_to_string(model_dir.join("config.json"))
            .with_context(|| format!("Missing config.json in {}", model_dir.display()))?;
        let cfg: Value = serde_json::from_str(&cfg_raw)?;
        let vocab = load_vocab_map(&model_dir.join("vocab.txt"))?;
        let mut token_to_id = HashMap::with_capacity(vocab.len());
        for (&id, tok) in &vocab {
            token_to_id.entry(tok.clone()).or_insert(id);
        }

        let preprocessor = load_session(&model_dir.join("nemo128.onnx"), 2)?;
        let encoder = load_session(&model_dir.join("encoder-model.int8.onnx"), 4)?;
        let decoder = load_session(&model_dir.join("decoder-model.int8.onnx"), 4)?;

        let mut cache_slots = cfg["decoder_layers"].as_u64().unwrap_or(4) as usize * 2;
        let mut kv_size = cfg["decoder_kv_size"].as_u64().unwrap_or(512) as usize;
        for inp in decoder.inputs() {
            if inp.name() == "decoder_mems"
                && let ValueType::Tensor { ty, shape, .. } = inp.dtype()
            {
                if *ty != TensorElementType::Float32 {
                    bail!(
                        "CohereNanoStt expects float32 decoder_mems in CPU INT8 export, got {ty:?}"
                    );
                }
                if shape.len() == 4 {
                    if shape[0] > 0 {
                        cache_slots = shape[0] as usize;
                    }
                    if shape[3] > 0 {
                        kv_size = shape[3] as usize;
                    }
                }
            }
        }

        let lang_key = if cfg["language_slots"].get(language).is_some() {
            language
        } else {
            "en"
        };
        let lang_id = cfg["language_slots"][lang_key]
            .as_i64()
            .context("Missing language slot in Cohere config.json")?;
        let need_tok = |name: &str| -> Result<i64> {
            token_to_id
                .get(name)
                .map(|&id| id as i64)
                .with_context(|| format!("Missing Cohere token '{name}' in vocab.txt"))
        };
        let prompt_ids = vec![
            need_tok(" ")?,
            need_tok("<|startofcontext|>")?,
            need_tok("<|startoftranscript|>")?,
            need_tok("<|pnc|>")?,
            need_tok("<|clean|>")?,
            lang_id,
        ];
        let eos_id = *token_to_id
            .get("<|endoftext|>")
            .context("Missing <|endoftext|> in Cohere vocab.txt")?;
        let max_seq_len = cfg["max_sequence_length"].as_u64().unwrap_or(512) as usize;

        Ok(Self {
            preprocessor,
            encoder,
            decoder,
            vocab,
            token_to_id,
            eos_id,
            prompt_ids,
            max_seq_len,
            cache_slots,
            kv_size,
            actual_device,
        })
    }
}

impl LocalSttEngine for CohereNanoStt {
    fn actual_device(&self) -> &str {
        &self.actual_device
    }

    fn engine_name(&self) -> &str {
        "cohere-transcribe-2.0-nano-int8"
    }

    fn transcribe(&mut self, pcm16: &[i16], _hotwords: &[String]) -> Result<(String, f64)> {
        let _ = &self.token_to_id;
        let t0 = Instant::now();
        if pcm16.is_empty() {
            return Ok((String::new(), 0.0));
        }
        let audio_f32 = pcm16_to_f32(pcm16);
        let audio_len = audio_f32.len();
        let wav_t = Tensor::<f32>::from_array(([1usize, audio_len], audio_f32))?;
        let len_t = Tensor::<i64>::from_array(([1usize], vec![audio_len as i64]))?;
        let prep_out = self.preprocessor.run(ort::inputs![
            "waveforms" => wav_t,
            "waveforms_lens" => len_t,
        ])?;
        let (f_shape, f_data) = prep_out["features"].try_extract_tensor::<f32>()?;
        let f_dims: Vec<usize> = f_shape.iter().map(|&d| d as usize).collect();
        let f_vec = f_data.to_vec();
        let (_, fl_data) = prep_out["features_lens"].try_extract_tensor::<i64>()?;
        let fl_val = fl_data.first().copied().unwrap_or(0);
        drop(prep_out);

        let feat_t = Tensor::<f32>::from_array((f_dims, f_vec))?;
        let feat_len_t = Tensor::<i64>::from_array(([1usize], vec![fl_val]))?;
        let mut enc_out = self.encoder.run(ort::inputs![
            "audio_signal" => feat_t,
            "length" => feat_len_t,
        ])?;
        let enc_emb = enc_out
            .remove("encoder_embeddings")
            .context("Missing encoder_embeddings output")?;
        let enc_mask = enc_out
            .remove("encoder_mask")
            .context("Missing encoder_mask output")?;

        let mut mems: DynValue = Tensor::<f32>::from_array((
            [self.cache_slots, 1usize, 0usize, self.kv_size],
            Vec::<f32>::new(),
        ))?
        .into_dyn();
        let mut input_ids = self.prompt_ids.clone();
        let mut byte_buf: Vec<u8> = Vec::new();
        let steps = self.max_seq_len.saturating_sub(self.prompt_ids.len());

        for _ in 0..steps {
            let ids_len = input_ids.len();
            let ids_t = Tensor::<i64>::from_array(([1usize, ids_len], input_ids.clone()))?;
            let mut dec_out = self.decoder.run(ort::inputs![
                "input_ids" => ids_t,
                "encoder_embeddings" => &enc_emb,
                "encoder_mask" => &enc_mask,
                "decoder_mems" => &mems,
            ])?;
            let (lshape, ldata) = dec_out["logits"].try_extract_tensor::<f32>()?;
            let next_id = argmax_last(lshape, ldata);
            mems = dec_out
                .remove("decoder_hidden_states")
                .context("Missing decoder_hidden_states output")?;
            if next_id == self.eos_id {
                break;
            }
            if let Some(piece) = self.vocab.get(&next_id) {
                append_cohere_piece(piece, &mut byte_buf);
            }
            input_ids = vec![next_id as i64];
        }

        let text = String::from_utf8_lossy(&byte_buf)
            .replace('▁', " ")
            .trim()
            .to_string();
        Ok((text, t0.elapsed().as_secs_f64() * 1000.0))
    }
}

pub fn append_cohere_piece(piece: &str, out: &mut Vec<u8>) {
    if piece.starts_with("<|") || piece == "<unk>" || piece == "<pad>" {
        return;
    }
    if piece.len() == 6
        && piece.starts_with("<0x")
        && piece.ends_with('>')
        && let Ok(byte) = u8::from_str_radix(&piece[3..5], 16)
    {
        out.push(byte);
        return;
    }
    out.extend_from_slice(piece.as_bytes());
}

fn load_vocab_map(path: &Path) -> Result<HashMap<i32, String>> {
    let raw = std::fs::read_to_string(path)
        .with_context(|| format!("Failed to read vocab file {}", path.display()))?;
    let mut map = HashMap::with_capacity(32_768);
    for line in raw.lines() {
        if line.is_empty() {
            continue;
        }
        let split = line.rsplit_once('\t').or_else(|| line.rsplit_once(' '));
        if let Some((tok, id_str)) = split
            && let Ok(id) = id_str.trim().parse::<i32>()
        {
            map.insert(id, tok.to_string());
        }
    }
    Ok(map)
}

fn argmax_slice(slice: &[f32]) -> (i32, f32) {
    let mut best_i = 0usize;
    let mut best_v = f32::NEG_INFINITY;
    for (i, &v) in slice.iter().enumerate() {
        if v > best_v {
            best_v = v;
            best_i = i;
        }
    }
    (best_i as i32, best_v)
}

fn argmax_last(shape: &[i64], data: &[f32]) -> i32 {
    let vocab = *shape.last().unwrap_or(&32768) as usize;
    let start = data.len().saturating_sub(vocab);
    argmax_slice(&data[start..]).0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn turbo_bias_trie_boosts_matching_hotword_tokens() {
        let mut vocab = HashMap::new();
        vocab.insert(0, "▁auth".to_string());
        vocab.insert(1, "▁off".to_string());
        vocab.insert(2, "▁middle".to_string());
        vocab.insert(3, "ware".to_string());

        let trie = TurboBiasTrie::from_hotwords(&["Auth Middleware".to_string()], &vocab, 2.0);
        assert!(trie.is_active());
        let mut logits = vec![0.0f32, 0.5, 0.0, 0.0];
        trie.apply_boost(&mut logits, &[]);
        assert!(logits[0] > logits[1]);
        let next = trie.advance(&[], 0);
        assert_eq!(next.len(), 1);
        let mut step2 = vec![0.0f32; 4];
        trie.apply_boost(&mut step2, &next);
        assert!(step2[2] > 2.0);
    }

    #[test]
    fn turbo_bias_trie_default_is_safe_when_empty() {
        let trie = TurboBiasTrie::default();
        assert!(!trie.is_active());
        let mut logits = vec![1.0f32, 2.0, 3.0];
        trie.apply_boost(&mut logits, &[]);
        assert_eq!(logits, vec![1.0, 2.0, 3.0]);
        assert!(trie.advance(&[], 1).is_empty());
    }

    #[test]
    fn cohere_piece_decoder_handles_hex_bytes_and_skips_specials() {
        let mut buf = Vec::new();
        append_cohere_piece("<|startoftranscript|>", &mut buf);
        append_cohere_piece("<unk>", &mut buf);
        append_cohere_piece("▁Auth", &mut buf);
        append_cohere_piece("<0x20>", &mut buf);
        append_cohere_piece("OK", &mut buf);
        assert_eq!(String::from_utf8(buf).unwrap(), "▁Auth OK");
    }
}
