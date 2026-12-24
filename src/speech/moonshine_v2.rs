use crate::audio::pcm16_to_f32;
use crate::speech::{load_ort_flatbuffer_session, stt::LocalSttEngine};
use anyhow::{Context, Result, anyhow, bail};
use ort::session::{Session, SessionInputValue};
use ort::value::Tensor;
use serde::Deserialize;
use std::borrow::Cow;
use std::collections::HashMap;
use std::path::Path;
use std::time::Instant;

const WORD_START_MARKER: &str = "▁";

#[derive(Debug, Clone, Deserialize)]
pub struct MoonshineStreamingConfig {
    pub encoder_dim: usize,
    pub decoder_dim: usize,
    pub depth: usize,
    pub nheads: usize,
    pub head_dim: usize,
    pub vocab_size: usize,
    pub bos_id: i64,
    pub eos_id: i64,
    #[allow(dead_code)]
    pub frame_len: usize,
    pub total_lookahead: usize,
    pub d_model_frontend: usize,
    pub c1: usize,
    #[allow(dead_code)]
    pub c2: usize,
    #[serde(default = "default_max_seq_len")]
    pub max_seq_len: usize,
}

fn default_max_seq_len() -> usize {
    448
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TokenizerEncoding {
    LongestMatch,
    Bpe,
}

pub struct BinTokenizer {
    tokens_to_bytes: Vec<Vec<u8>>,
    encoding: TokenizerEncoding,
    byte_fallback_base: Option<i32>,
    merge_ids: HashMap<Vec<u8>, i32>,
    tokens_by_first_byte: Vec<Vec<i32>>,
}

impl BinTokenizer {
    pub fn load(path: &Path) -> Result<Self> {
        let data = std::fs::read(path)
            .with_context(|| format!("Failed to read tokenizer.bin at {}", path.display()))?;
        Self::parse(&data)
    }

    fn parse(data: &[u8]) -> Result<Self> {
        const MAGIC: [u8; 6] = [0xFF, 0xFF, b'B', b'T', b'O', b'K'];
        const HEADER_SIZE: usize = 6 + 1 + 1 + 4 + 4;

        let mut offset = 0usize;
        let mut expected_count = 0usize;
        let mut encoding = TokenizerEncoding::Bpe;

        if data.len() >= HEADER_SIZE && data[..6] == MAGIC {
            offset = 6;
            let version = data[offset];
            offset += 1;
            if version != 1 {
                bail!("Unsupported tokenizer.bin version {version}");
            }
            let enc_byte = data[offset];
            offset += 1;
            encoding = match enc_byte {
                0 => TokenizerEncoding::LongestMatch,
                _ => TokenizerEncoding::Bpe,
            };
            expected_count =
                u32::from_le_bytes(data[offset..offset + 4].try_into().unwrap()) as usize;
            offset += 8;
        }

        let mut tokens_to_bytes: Vec<Vec<u8>> = Vec::with_capacity(expected_count.max(32_768));
        while offset < data.len() && (expected_count == 0 || tokens_to_bytes.len() < expected_count)
        {
            let first = data[offset] as usize;
            offset += 1;
            if first == 0 {
                tokens_to_bytes.push(Vec::new());
                continue;
            }
            let byte_count = if first < 128 {
                first
            } else {
                if offset >= data.len() {
                    bail!("Truncated tokenizer.bin length at offset {offset}");
                }
                let second = data[offset] as usize;
                offset += 1;
                (second * 128) + first - 128
            };
            if byte_count > data.len() - offset {
                bail!("Truncated tokenizer.bin token at offset {offset}");
            }
            tokens_to_bytes.push(data[offset..offset + byte_count].to_vec());
            offset += byte_count;
        }

        let mut tokens_by_first_byte = vec![Vec::new(); 256];
        for (idx, bytes) in tokens_to_bytes.iter().enumerate() {
            if let Some(&b0) = bytes.first() {
                tokens_by_first_byte[b0 as usize].push(idx as i32);
            }
        }

        let mut byte_fallback_base = None;
        for start in 0..=tokens_to_bytes.len().saturating_sub(256) {
            let mut ok = true;
            for off in 0..256 {
                let entry = &tokens_to_bytes[start + off];
                if entry.len() != 1 || entry[0] != off as u8 {
                    ok = false;
                    break;
                }
            }
            if ok {
                byte_fallback_base = Some(start as i32);
                break;
            }
        }

        let mut merge_ids = HashMap::new();
        if let Some(base) = byte_fallback_base {
            let first_piece = (base as usize) + 256;
            for (idx, bytes) in tokens_to_bytes.iter().enumerate().skip(first_piece) {
                if !bytes.is_empty() {
                    merge_ids.entry(bytes.clone()).or_insert(idx as i32);
                }
            }
        } else {
            encoding = TokenizerEncoding::LongestMatch;
        }

        Ok(Self {
            tokens_to_bytes,
            encoding,
            byte_fallback_base,
            merge_ids,
            tokens_by_first_byte,
        })
    }

    pub fn text_to_tokens(&self, text: &str) -> Vec<i32> {
        let replaced = text.replace(' ', WORD_START_MARKER);
        if self.encoding == TokenizerEncoding::Bpe
            && let Some(base) = self.byte_fallback_base
        {
            let mut pieces: Vec<Vec<u8>> = replaced
                .chars()
                .map(|c| {
                    let mut b = [0u8; 4];
                    c.encode_utf8(&mut b).as_bytes().to_vec()
                })
                .collect();

            while pieces.len() > 1 {
                let mut best_id: Option<i32> = None;
                let mut best_pos = 0usize;
                let mut cand = Vec::new();
                for pos in 0..pieces.len() - 1 {
                    cand.clear();
                    cand.extend_from_slice(&pieces[pos]);
                    cand.extend_from_slice(&pieces[pos + 1]);
                    if let Some(&id) = self.merge_ids.get(&cand)
                        && best_id.is_none_or(|b| id < b)
                    {
                        best_id = Some(id);
                        best_pos = pos;
                    }
                }
                let Some(_) = best_id else {
                    break;
                };
                let next = pieces.remove(best_pos + 1);
                pieces[best_pos].extend_from_slice(&next);
            }

            let mut out = Vec::new();
            for piece in pieces {
                if let Some(&id) = self.merge_ids.get(&piece) {
                    out.push(id);
                } else {
                    for b in piece {
                        out.push(base + b as i32);
                    }
                }
            }
            out
        } else {
            let mut rem = replaced.into_bytes();
            let mut out = Vec::new();
            while !rem.is_empty() {
                let mut best_len = 0usize;
                let mut best_tok = -1i32;
                for &idx in &self.tokens_by_first_byte[rem[0] as usize] {
                    let entry = &self.tokens_to_bytes[idx as usize];
                    if entry.len() > best_len && rem.starts_with(entry) {
                        best_len = entry.len();
                        best_tok = idx;
                    }
                }
                if best_tok < 0 || best_len == 0 {
                    rem.remove(0);
                } else {
                    out.push(best_tok);
                    rem.drain(0..best_len);
                }
            }
            out
        }
    }

    pub fn tokens_to_text(&self, tokens: &[i32]) -> String {
        let mut raw = Vec::new();
        for &tok in tokens {
            if tok < 0 || (tok as usize) >= self.tokens_to_bytes.len() {
                continue;
            }
            let bytes = &self.tokens_to_bytes[tok as usize];
            if bytes.len() > 2 && bytes[0] == b'<' && *bytes.last().unwrap() == b'>' {
                continue;
            }
            raw.extend_from_slice(bytes);
        }
        String::from_utf8_lossy(&raw)
            .replace(WORD_START_MARKER, " ")
            .trim()
            .to_string()
    }
}

#[derive(Debug, Default)]
struct TrieNode {
    children: HashMap<i32, usize>,
    depth: usize,
}

#[derive(Debug)]
pub struct ContextBiaser {
    nodes: Vec<TrieNode>,
    active: Vec<usize>,
    boost: f32,
    sequence_count: usize,
}

impl ContextBiaser {
    pub fn new(boost: f32) -> Self {
        Self {
            nodes: vec![TrieNode::default()],
            active: vec![0],
            boost,
            sequence_count: 0,
        }
    }

    pub fn from_keyterms(tokenizer: &BinTokenizer, keyterms: &[String], boost: f32) -> Self {
        let mut biaser = Self::new(boost);
        for term in keyterms {
            let trimmed = term.trim();
            if trimmed.is_empty() {
                continue;
            }
            let variants = if trimmed.starts_with(WORD_START_MARKER) {
                vec![trimmed.to_string()]
            } else {
                vec![trimmed.to_string(), format!(" {trimmed}")]
            };
            for v in variants {
                let toks = tokenizer.text_to_tokens(&v);
                biaser.add_token_sequence(&toks);
            }
        }
        biaser
    }

    fn add_token_sequence(&mut self, tokens: &[i32]) {
        if tokens.is_empty() {
            return;
        }
        let mut node_idx = 0usize;
        for &tok in tokens {
            if let Some(&child) = self.nodes[node_idx].children.get(&tok) {
                node_idx = child;
                continue;
            }
            let depth = self.nodes[node_idx].depth + 1;
            let child_idx = self.nodes.len();
            self.nodes[node_idx].children.insert(tok, child_idx);
            self.nodes.push(TrieNode {
                children: HashMap::new(),
                depth,
            });
            node_idx = child_idx;
        }
        self.sequence_count += 1;
    }

    fn reset(&mut self) {
        self.active.clear();
        self.active.push(0);
    }

    fn bonus_for_depth(&self, depth: usize) -> f32 {
        if depth == 0 {
            0.0
        } else {
            self.boost * (1.0 + (depth as f32).ln())
        }
    }

    fn apply(&self, logits: &mut [f32]) {
        if self.sequence_count == 0 {
            return;
        }
        let vocab = logits.len();
        let mut best: HashMap<i32, f32> = HashMap::new();
        for &node_idx in &self.active {
            let node = &self.nodes[node_idx];
            let bonus = self.bonus_for_depth(node.depth + 1);
            for &tok in node.children.keys() {
                if tok >= 0 && (tok as usize) < vocab {
                    best.entry(tok)
                        .and_modify(|v| {
                            if bonus > *v {
                                *v = bonus;
                            }
                        })
                        .or_insert(bonus);
                }
            }
        }
        for (tok, bonus) in best {
            logits[tok as usize] += bonus;
        }
    }

    fn advance(&mut self, token: i32) {
        if self.sequence_count == 0 {
            return;
        }
        let mut next = Vec::with_capacity(self.active.len() + 1);
        next.push(0);
        for &node_idx in &self.active {
            if let Some(&child) = self.nodes[node_idx].children.get(&token) {
                next.push(child);
            }
        }
        self.active = next;
    }
}

struct FrontendSplitWeight {
    name: String,
    shape: Vec<usize>,
    data: Vec<f32>,
}

struct StreamingState {
    sample_buffer: Vec<f32>,
    sample_len: i64,
    conv1_buffer: Vec<f32>,
    conv2_buffer: Vec<f32>,
    frame_count: i64,
    accumulated_features: Vec<f32>,
    accumulated_feature_count: usize,
    encoder_frames_emitted: usize,
    adapter_pos_offset: i64,
    memory: Vec<f32>,
    memory_len: usize,
    k_self: Vec<f32>,
    v_self: Vec<f32>,
    cache_seq_len: usize,
    k_cross: Vec<f32>,
    v_cross: Vec<f32>,
    cross_len: usize,
    cross_kv_valid: bool,
    encoder_cache: Vec<f32>,
    encoder_cache_len: i32,
}

impl StreamingState {
    fn new(cfg: &MoonshineStreamingConfig) -> Self {
        Self {
            sample_buffer: vec![0.0f32; 79],
            sample_len: 0,
            conv1_buffer: vec![0.0f32; cfg.d_model_frontend * 4],
            conv2_buffer: vec![0.0f32; cfg.c1 * 4],
            frame_count: 0,
            accumulated_features: Vec::new(),
            accumulated_feature_count: 0,
            encoder_frames_emitted: 0,
            adapter_pos_offset: 0,
            memory: Vec::new(),
            memory_len: 0,
            k_self: Vec::new(),
            v_self: Vec::new(),
            cache_seq_len: 0,
            k_cross: Vec::new(),
            v_cross: Vec::new(),
            cross_len: 0,
            cross_kv_valid: false,
            encoder_cache: Vec::new(),
            encoder_cache_len: 0,
        }
    }

    fn decoder_reset(&mut self) {
        self.k_self.clear();
        self.v_self.clear();
        self.cache_seq_len = 0;
    }
}

/// Pure-Rust `ort 2.0.0-rc.15` Moonshine v2 Small Streaming INT8 engine (MIT, `quantized_26_11_07`).
/// Supports both 1-input stateless and `dev-v0.1.7` 3-input cache-aware `encoder.ort` layouts.
pub struct MoonshineV2StreamingStt {
    config: MoonshineStreamingConfig,
    frontend: Session,
    frontend_weights: Vec<FrontendSplitWeight>,
    encoder: Session,
    encoder_has_cache: bool,
    encoder_cache_frames: usize,
    adapter: Session,
    cross_kv: Session,
    decoder_kv: Session,
    tokenizer: BinTokenizer,
    actual_device: String,
    keyterm_boost: f32,
}

impl MoonshineV2StreamingStt {
    pub fn load(model_dir: &Path, actual_device: String) -> Result<Self> {
        let cfg_raw = std::fs::read_to_string(model_dir.join("streaming_config.json"))
            .context("Failed to read moonshine-v2 streaming_config.json")?;
        let config: MoonshineStreamingConfig = serde_json::from_str(&cfg_raw)
            .context("Failed to parse moonshine-v2 streaming_config.json")?;

        let frontend = load_ort_flatbuffer_session(&model_dir.join("frontend.model.ort"), 2)?;
        let mut weights_sess =
            load_ort_flatbuffer_session(&model_dir.join("frontend.weights.ort"), 2)?;
        let out_names: Vec<String> = weights_sess
            .outputs()
            .iter()
            .map(|o| o.name().to_string())
            .collect();
        let empty_inputs: Vec<(Cow<'static, str>, SessionInputValue<'_>)> = Vec::new();
        let w_outputs = weights_sess
            .run(empty_inputs)
            .map_err(|e| anyhow!("frontend.weights.ort run failed: {e}"))?;
        let mut frontend_weights = Vec::with_capacity(out_names.len());
        for name in out_names {
            let (shape, data) = w_outputs[name.as_str()]
                .try_extract_tensor::<f32>()
                .map_err(|e| anyhow!("extract frontend split weight {name}: {e}"))?;
            let dims: Vec<usize> = shape.iter().map(|&d| d as usize).collect();
            frontend_weights.push(FrontendSplitWeight {
                name,
                shape: dims,
                data: data.to_vec(),
            });
        }
        drop(w_outputs);
        drop(weights_sess);

        let encoder = load_ort_flatbuffer_session(&model_dir.join("encoder.ort"), 4)?;
        let encoder_has_cache = encoder.inputs().len() == 3;
        let adapter = load_ort_flatbuffer_session(&model_dir.join("adapter.ort"), 2)?;
        let cross_kv = load_ort_flatbuffer_session(&model_dir.join("cross_kv.ort"), 2)?;
        let decoder_kv = load_ort_flatbuffer_session(&model_dir.join("decoder_kv.ort"), 4)?;
        let tokenizer = BinTokenizer::load(&model_dir.join("tokenizer.bin"))?;

        Ok(Self {
            config,
            frontend,
            frontend_weights,
            encoder,
            encoder_has_cache,
            encoder_cache_frames: 16,
            adapter,
            cross_kv,
            decoder_kv,
            tokenizer,
            actual_device,
            keyterm_boost: 2.5,
        })
    }

    fn process_audio_chunk(
        &mut self,
        state: &mut StreamingState,
        chunk_f32: &[f32],
    ) -> Result<usize> {
        if chunk_f32.is_empty() {
            return Ok(0);
        }
        let audio_t = Tensor::<f32>::from_array(([1usize, chunk_f32.len()], chunk_f32.to_vec()))?;
        let sb_t = Tensor::<f32>::from_array(([1usize, 79], state.sample_buffer.clone()))?;
        let sl_t = Tensor::<i64>::from_array(([1usize], vec![state.sample_len]))?;
        let c1_t = Tensor::<f32>::from_array((
            [1usize, self.config.d_model_frontend, 4],
            state.conv1_buffer.clone(),
        ))?;
        let c2_t =
            Tensor::<f32>::from_array(([1usize, self.config.c1, 4], state.conv2_buffer.clone()))?;
        let fc_t = Tensor::<i64>::from_array(([1usize], vec![state.frame_count]))?;

        let mut inputs: Vec<(Cow<'_, str>, SessionInputValue<'_>)> =
            Vec::with_capacity(6 + self.frontend_weights.len());
        inputs.push((Cow::Borrowed("audio_chunk"), audio_t.into()));
        inputs.push((Cow::Borrowed("sample_buffer"), sb_t.into()));
        inputs.push((Cow::Borrowed("sample_len"), sl_t.into()));
        inputs.push((Cow::Borrowed("conv1_buffer"), c1_t.into()));
        inputs.push((Cow::Borrowed("conv2_buffer"), c2_t.into()));
        inputs.push((Cow::Borrowed("frame_count"), fc_t.into()));
        for w in &self.frontend_weights {
            let wt = Tensor::<f32>::from_array((w.shape.clone(), w.data.clone()))?;
            inputs.push((Cow::Borrowed(w.name.as_str()), wt.into()));
        }

        let outputs = self
            .frontend
            .run(inputs)
            .map_err(|e| anyhow!("frontend.model.ort run failed: {e}"))?;

        let (fshape, fdata) = outputs["features"].try_extract_tensor::<f32>()?;
        let num_features = fshape[1] as usize;
        if num_features > 0 {
            state.accumulated_features.extend_from_slice(fdata);
            state.accumulated_feature_count += num_features;
        }
        let (_, sb_out) = outputs["sample_buffer_out"].try_extract_tensor::<f32>()?;
        state.sample_buffer.copy_from_slice(&sb_out[..79]);
        let (_, sl_out) = outputs["sample_len_out"].try_extract_tensor::<i64>()?;
        state.sample_len = sl_out[0];
        let (c1_shape, c1_out) = outputs["conv1_buffer_out"].try_extract_tensor::<f32>()?;
        update_conv_buffer(
            &mut state.conv1_buffer,
            self.config.d_model_frontend,
            4,
            c1_shape,
            c1_out,
        );
        let (c2_shape, c2_out) = outputs["conv2_buffer_out"].try_extract_tensor::<f32>()?;
        update_conv_buffer(&mut state.conv2_buffer, self.config.c1, 4, c2_shape, c2_out);
        let (_, fc_out) = outputs["frame_count_out"].try_extract_tensor::<i64>()?;
        state.frame_count = fc_out[0];
        Ok(num_features)
    }

    fn encode(&mut self, state: &mut StreamingState, is_final: bool) -> Result<usize> {
        let total_features = state.accumulated_feature_count;
        if total_features == 0 {
            return Ok(0);
        }
        let stable_count = if is_final {
            total_features
        } else {
            total_features.saturating_sub(self.config.total_lookahead)
        };
        if stable_count <= state.encoder_frames_emitted {
            return Ok(0);
        }
        let new_frames = stable_count - state.encoder_frames_emitted;
        let left_context_frames = self.encoder_cache_frames * self.config.depth;
        let emitted = state.encoder_frames_emitted;
        let expected_cached = self.encoder_cache_frames.min(emitted) as i32;
        let cache_ready = self.encoder_has_cache
            && state.encoder_cache_len == expected_cached
            && !state.encoder_cache.is_empty();
        let window_start = if cache_ready {
            emitted
        } else {
            emitted.saturating_sub(left_context_frames)
        };
        let window_size = total_features - window_start;
        let feat_slice = &state.accumulated_features
            [window_start * self.config.encoder_dim..total_features * self.config.encoder_dim];

        let new_encoded: Vec<f32> = if self.encoder_has_cache {
            let cache_size =
                self.config.depth * self.encoder_cache_frames * self.config.encoder_dim;
            if state.encoder_cache.len() != cache_size {
                state.encoder_cache.clear();
                state.encoder_cache.resize(cache_size, 0.0);
                state.encoder_cache_len = 0;
            }
            let mut cache_valid = vec![0.0f32; self.encoder_cache_frames];
            if cache_ready && state.encoder_cache_len > 0 {
                let valid_len = (state.encoder_cache_len as usize).min(self.encoder_cache_frames);
                for slot in &mut cache_valid[self.encoder_cache_frames - valid_len..] {
                    *slot = 1.0;
                }
            }
            let feat_t = Tensor::<f32>::from_array((
                [1usize, window_size, self.config.encoder_dim],
                feat_slice.to_vec(),
            ))?;
            let cache_t = Tensor::<f32>::from_array((
                [
                    self.config.depth,
                    1,
                    self.encoder_cache_frames,
                    self.config.encoder_dim,
                ],
                state.encoder_cache.clone(),
            ))?;
            let valid_t = Tensor::<f32>::from_array(([self.encoder_cache_frames], cache_valid))?;
            let enc_out = self
                .encoder
                .run(ort::inputs![
                    "features" => feat_t,
                    "cache" => cache_t,
                    "cache_valid" => valid_t,
                ])
                .map_err(|e| anyhow!("encoder.ort (cached) run failed: {e}"))?;
            let (_, enc_data) = enc_out["encoded"].try_extract_tensor::<f32>()?;
            if is_final {
                state.encoder_cache_len = -1;
            } else {
                let (_, cache_out) = enc_out["cache_out"].try_extract_tensor::<f32>()?;
                state.encoder_cache.copy_from_slice(cache_out);
                let emitted_after = total_features.saturating_sub(self.config.total_lookahead);
                state.encoder_cache_len = self.encoder_cache_frames.min(emitted_after) as i32;
            }
            let start_idx = emitted - window_start;
            let slice_start = start_idx * self.config.encoder_dim;
            let slice_end = (start_idx + new_frames) * self.config.encoder_dim;
            enc_data[slice_start..slice_end].to_vec()
        } else {
            let feat_t = Tensor::<f32>::from_array((
                [1usize, window_size, self.config.encoder_dim],
                feat_slice.to_vec(),
            ))?;
            let enc_out = self
                .encoder
                .run(ort::inputs!["features" => feat_t])
                .map_err(|e| anyhow!("encoder.ort run failed: {e}"))?;
            let (_, enc_data) = enc_out["encoded"].try_extract_tensor::<f32>()?;
            let start_idx = emitted - window_start;
            let slice_start = start_idx * self.config.encoder_dim;
            let slice_end = (start_idx + new_frames) * self.config.encoder_dim;
            enc_data[slice_start..slice_end].to_vec()
        };

        let enc_t = Tensor::<f32>::from_array((
            [1usize, new_frames, self.config.encoder_dim],
            new_encoded,
        ))?;
        let pos_t = Tensor::<i64>::from_array(([1usize], vec![state.adapter_pos_offset]))?;
        let ad_out = self
            .adapter
            .run(ort::inputs!["encoded" => enc_t, "pos_offset" => pos_t])
            .map_err(|e| anyhow!("adapter.ort run failed: {e}"))?;
        let (_, mem_data) = ad_out["memory"].try_extract_tensor::<f32>()?;
        state.memory.extend_from_slice(mem_data);
        state.memory_len += new_frames;
        state.cross_kv_valid = false;
        state.encoder_frames_emitted = stable_count;
        state.adapter_pos_offset += new_frames as i64;
        Ok(new_frames)
    }

    fn ensure_cross_kv(&mut self, state: &mut StreamingState) -> Result<()> {
        if state.cross_kv_valid || state.memory_len == 0 {
            return Ok(());
        }
        let mem_t = Tensor::<f32>::from_array((
            [1usize, state.memory_len, self.config.decoder_dim],
            state.memory.clone(),
        ))?;
        let out = self
            .cross_kv
            .run(ort::inputs!["memory" => mem_t])
            .map_err(|e| anyhow!("cross_kv.ort run failed: {e}"))?;
        let (kshape, kdata) = out["k_cross"].try_extract_tensor::<f32>()?;
        let (_, vdata) = out["v_cross"].try_extract_tensor::<f32>()?;
        state.cross_len = kshape[3] as usize;
        state.k_cross = kdata.to_vec();
        state.v_cross = vdata.to_vec();
        state.cross_kv_valid = true;
        Ok(())
    }

    fn run_decoder(&mut self, state: &mut StreamingState, tokens: &[i64]) -> Result<Vec<f32>> {
        self.ensure_cross_kv(state)?;
        let tok_t = Tensor::<i64>::from_array(([1usize, tokens.len()], tokens.to_vec()))?;
        let kv_self_size =
            self.config.depth * self.config.nheads * state.cache_seq_len * self.config.head_dim;
        if state.k_self.len() != kv_self_size {
            state.k_self.resize(kv_self_size, 0.0);
            state.v_self.resize(kv_self_size, 0.0);
        }
        let k_self_t = Tensor::<f32>::from_array((
            [
                self.config.depth,
                1,
                self.config.nheads,
                state.cache_seq_len,
                self.config.head_dim,
            ],
            state.k_self.clone(),
        ))?;
        let v_self_t = Tensor::<f32>::from_array((
            [
                self.config.depth,
                1,
                self.config.nheads,
                state.cache_seq_len,
                self.config.head_dim,
            ],
            state.v_self.clone(),
        ))?;
        let k_cross_t = Tensor::<f32>::from_array((
            [
                self.config.depth,
                1,
                self.config.nheads,
                state.cross_len,
                self.config.head_dim,
            ],
            state.k_cross.clone(),
        ))?;
        let v_cross_t = Tensor::<f32>::from_array((
            [
                self.config.depth,
                1,
                self.config.nheads,
                state.cross_len,
                self.config.head_dim,
            ],
            state.v_cross.clone(),
        ))?;

        let out = self
            .decoder_kv
            .run(ort::inputs![
                "token" => tok_t,
                "k_self" => k_self_t,
                "v_self" => v_self_t,
                "out_k_cross" => k_cross_t,
                "out_v_cross" => v_cross_t,
            ])
            .map_err(|e| anyhow!("decoder_kv.ort run failed: {e}"))?;

        let (_, logits) = out["logits"].try_extract_tensor::<f32>()?;
        let logits_vec = logits.to_vec();
        let (kshape, kout) = out["out_k_self"].try_extract_tensor::<f32>()?;
        let (_, vout) = out["out_v_self"].try_extract_tensor::<f32>()?;
        state.cache_seq_len = kshape[3] as usize;
        state.k_self = kout.to_vec();
        state.v_self = vout.to_vec();
        Ok(logits_vec)
    }

    fn decode_full(
        &mut self,
        state: &mut StreamingState,
        speculative_tokens: &[i32],
        mut biaser: Option<&mut ContextBiaser>,
    ) -> Result<Vec<i32>> {
        if state.memory_len == 0 {
            return Ok(Vec::new());
        }
        state.decoder_reset();
        self.ensure_cross_kv(state)?;

        let duration_sec = state.memory_len as f32 * 0.020;
        let max_tokens = ((duration_sec * 6.5).ceil() as usize).clamp(8, self.config.max_seq_len);
        let vocab = self.config.vocab_size;

        if let Some(b) = biaser.as_deref_mut() {
            b.reset();
        }

        let argmax = |row: &[f32]| -> i32 {
            let mut best = 0usize;
            let mut best_v = row[0];
            for (i, &v) in row.iter().enumerate().skip(1) {
                if v > best_v {
                    best_v = v;
                    best = i;
                }
            }
            best as i32
        };

        let mut result_tokens: Vec<i32> = Vec::new();
        let mut current_token: i32;

        if !speculative_tokens.is_empty() {
            let mut draft = Vec::with_capacity(speculative_tokens.len() + 1);
            draft.push(self.config.bos_id);
            for &t in speculative_tokens {
                draft.push(t as i64);
            }
            let mut logits = self.run_decoder(state, &draft)?;
            let mut preds = Vec::with_capacity(draft.len());
            for t in 0..draft.len() {
                let row = &mut logits[t * vocab..(t + 1) * vocab];
                if let Some(b) = biaser.as_deref() {
                    b.apply(row);
                }
                preds.push(argmax(row));
                if t + 1 < draft.len()
                    && let Some(b) = biaser.as_deref_mut()
                {
                    b.advance(draft[t + 1] as i32);
                }
            }

            let mut diverge = 0usize;
            for i in 0..speculative_tokens.len() {
                if preds[i] == speculative_tokens[i] {
                    diverge = i + 1;
                } else {
                    break;
                }
            }
            result_tokens.extend_from_slice(&speculative_tokens[..diverge]);

            if diverge == speculative_tokens.len() {
                current_token = preds[speculative_tokens.len()];
            } else {
                state.decoder_reset();
                let mut accepted = Vec::with_capacity(diverge + 1);
                accepted.push(self.config.bos_id);
                for &t in &speculative_tokens[..diverge] {
                    accepted.push(t as i64);
                }
                let mut logits2 = self.run_decoder(state, &accepted)?;
                if let Some(b) = biaser.as_deref_mut() {
                    b.reset();
                    for &t in &speculative_tokens[..diverge] {
                        b.advance(t);
                    }
                }
                let row = &mut logits2[diverge * vocab..(diverge + 1) * vocab];
                if let Some(b) = biaser.as_deref() {
                    b.apply(row);
                }
                current_token = argmax(row);
            }
        } else {
            let mut logits = self.run_decoder(state, &[self.config.bos_id])?;
            let row = &mut logits[..vocab];
            if let Some(b) = biaser.as_deref() {
                b.apply(row);
            }
            current_token = argmax(row);
        }

        while current_token != self.config.eos_id as i32 && result_tokens.len() < max_tokens {
            result_tokens.push(current_token);
            if let Some(b) = biaser.as_deref_mut() {
                b.advance(current_token);
            }
            let mut logits = self.run_decoder(state, &[current_token as i64])?;
            let row = &mut logits[..vocab];
            if let Some(b) = biaser.as_deref() {
                b.apply(row);
            }
            current_token = argmax(row);
        }

        Ok(result_tokens)
    }
}

impl LocalSttEngine for MoonshineV2StreamingStt {
    fn actual_device(&self) -> &str {
        &self.actual_device
    }

    fn engine_name(&self) -> &str {
        "moonshine-v2-small-streaming-int8"
    }

    fn transcribe(&mut self, pcm16: &[i16], hotwords: &[String]) -> Result<(String, f64)> {
        let t0 = Instant::now();
        let audio_f32 = pcm16_to_f32(pcm16);
        let mut state = StreamingState::new(&self.config);
        let mut biaser = if hotwords.is_empty() {
            None
        } else {
            Some(ContextBiaser::from_keyterms(
                &self.tokenizer,
                hotwords,
                self.keyterm_boost,
            ))
        };
        let mut draft_tokens: Vec<i32> = Vec::new();
        const CHUNK_SAMPLES: usize = 2560; // 160 ms @ 16 kHz
        for (idx, chunk) in audio_f32.chunks(CHUNK_SAMPLES).enumerate() {
            if chunk.len() < 960 {
                // Pad short trailing chunks to >= 960 samples so frontend conv buffers keep width 4.
                let mut padded = chunk.to_vec();
                padded.resize(960, 0.0);
                self.process_audio_chunk(&mut state, &padded)?;
            } else {
                self.process_audio_chunk(&mut state, chunk)?;
            }
            if (idx + 1) % 3 == 0 {
                let emitted = self.encode(&mut state, false)?;
                if emitted > 0 && state.memory_len >= 8 {
                    draft_tokens = self.decode_full(&mut state, &draft_tokens, biaser.as_mut())?;
                }
            }
        }
        self.encode(&mut state, true)?;
        let final_tokens = self.decode_full(&mut state, &draft_tokens, biaser.as_mut())?;
        let text = self.tokenizer.tokens_to_text(&final_tokens);
        Ok((text, t0.elapsed().as_secs_f64() * 1000.0))
    }
}

fn update_conv_buffer(dst: &mut [f32], channels: usize, width: usize, shape: &[i64], src: &[f32]) {
    if src.len() == dst.len() {
        dst.copy_from_slice(src);
        return;
    }
    let out_w = shape.get(2).copied().unwrap_or(0).max(0) as usize;
    if out_w == 0 || out_w > width || src.len() != channels * out_w {
        return;
    }
    let shift = width - out_w;
    for ch in 0..channels {
        let row = &mut dst[ch * width..(ch + 1) * width];
        row.copy_within(out_w..width, 0);
        row[shift..width].copy_from_slice(&src[ch * out_w..(ch + 1) * out_w]);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn update_conv_buffer_handles_short_width_without_panicking() {
        let mut dst = vec![1.0, 2.0, 3.0, 4.0, 10.0, 20.0, 30.0, 40.0];
        let src = vec![5.0, 6.0, 50.0, 60.0];
        update_conv_buffer(&mut dst, 2, 4, &[1, 2, 2], &src);
        assert_eq!(dst, vec![3.0, 4.0, 5.0, 6.0, 30.0, 40.0, 50.0, 60.0]);
    }
}
