use crate::audio::pcm16_to_f32;
use crate::speech::load_session;
use anyhow::{Context, Result};
use ort::session::Session;
use ort::value::{DynValue, Tensor};
use std::collections::HashMap;
use std::path::Path;
use std::time::Instant;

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

        let tok_path = model_dir.join("tokens.txt");
        let tok_raw = std::fs::read_to_string(&tok_path)
            .with_context(|| format!("Failed to read {}", tok_path.display()))?;
        let mut tokens = HashMap::with_capacity(32768);
        for line in tok_raw.lines() {
            if line.is_empty() {
                continue;
            }
            let split = line.rsplit_once('\t').or_else(|| line.rsplit_once(' '));
            if let Some((tok, id_str)) = split
                && let Ok(id) = id_str.trim().parse::<i32>()
            {
                tokens.insert(id, tok.to_string());
            }
        }

        Ok(Self {
            preprocess,
            encode,
            uncached_decode,
            cached_decode,
            tokens,
            actual_device,
        })
    }

    pub fn actual_device(&self) -> &str {
        &self.actual_device
    }

    pub fn transcribe(&mut self, pcm16: &[i16]) -> Result<(String, f64)> {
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
            let mut inputs: Vec<(
                std::borrow::Cow<'static, str>,
                ort::session::SessionInputValue<'_>,
            )> = Vec::with_capacity(27);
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

fn argmax_last(shape: &[i64], data: &[f32]) -> i32 {
    let vocab = *shape.last().unwrap_or(&32768) as usize;
    let start = data.len().saturating_sub(vocab);
    let slice = &data[start..];
    let mut best_i = 2usize;
    let mut best_v = f32::NEG_INFINITY;
    for (i, &v) in slice.iter().enumerate() {
        if v > best_v {
            best_v = v;
            best_i = i;
        }
    }
    best_i as i32
}
