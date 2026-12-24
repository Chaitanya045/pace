use crate::audio::{SAMPLE_RATE, encode_wav_pcm16};
use crate::config::{
    PROD_DEEPGRAM_URL, PROD_FISH_URL, PROD_GROQ_URL, PROD_INWORLD_URL, PROD_MISTRAL_URL,
    PROD_OPENAI_URL, PROD_OPENCODE_GO_URL,
};
use crate::speech::tts::TtsResult;
use anyhow::{Context, Result, bail};
use base64::Engine;
use futures_util::StreamExt;
use reqwest::{Client, multipart};
use serde_json::{Value, json};
use std::time::{Duration, Instant};
use tokio_util::sync::CancellationToken;

/// Cloud STT client supporting Groq Whisper, Deepgram Nova-3 (`en-IN` + `keyterm` + `mip_opt_out`),
/// OpenCode Go (`mimo-v2.6-flash` audio input), Mistral Voxtral, and `--cloud-base-url` simulator.
pub struct CloudSttClient {
    client: Client,
    provider: String,
    model: String,
    language: Option<String>,
    endpoint: Option<String>,
    api_key: Option<String>,
    sim_base_url: Option<String>,
    session_id: String,
}

impl CloudSttClient {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        provider: String,
        model: Option<String>,
        language: Option<String>,
        endpoint: Option<String>,
        api_key: Option<String>,
        sim_base_url: Option<String>,
    ) -> Self {
        let default_model = match provider.as_str() {
            "groq" => "whisper-large-v3-turbo",
            "opencode-go" => "mimo-v2.6-flash",
            "mistral" => "voxtral-mini-transcribe-3.1",
            _ => "nova-3",
        };
        Self {
            client: Client::builder()
                .user_agent(concat!("pace/", env!("CARGO_PKG_VERSION")))
                .timeout(Duration::from_secs(30))
                .build()
                .unwrap_or_else(|_| Client::new()),
            provider,
            model: model.unwrap_or_else(|| default_model.to_string()),
            language,
            endpoint: endpoint.map(|s| s.trim_end_matches('/').to_string()),
            api_key,
            sim_base_url: sim_base_url.map(|s| s.trim_end_matches('/').to_string()),
            session_id: format!("pace-{}", uuid::Uuid::new_v4().simple()),
        }
    }

    pub async fn transcribe(
        &self,
        pcm16: &[i16],
        hotwords: &[String],
        sim_transcript_hint: Option<&str>,
    ) -> Result<(String, f64, f64)> {
        let t0 = Instant::now();
        let wav = encode_wav_pcm16(pcm16, SAMPLE_RATE);
        let fallback_sec = pcm16.len() as f64 / SAMPLE_RATE as f64;
        let prompt_vocab = build_hotword_prompt(hotwords, 400);

        match self.provider.as_str() {
            "groq" => {
                let (url, is_sim) = if let Some(base) = &self.sim_base_url {
                    (format!("{base}/cloud-sim/groq/stt"), true)
                } else {
                    let ep = self.endpoint.as_deref().unwrap_or(PROD_GROQ_URL);
                    (format!("{ep}/audio/transcriptions"), false)
                };
                let mut form = multipart::Form::new()
                    .part(
                        "file",
                        multipart::Part::bytes(wav)
                            .file_name("audio.wav")
                            .mime_str("audio/wav")?,
                    )
                    .text("model", self.model.clone())
                    .text(
                        "language",
                        self.language.clone().unwrap_or_else(|| "en".to_string()),
                    )
                    .text("response_format", "json")
                    .text("temperature", "0");
                if !prompt_vocab.is_empty() {
                    form = form.text("prompt", prompt_vocab);
                }
                let mut req = self.client.post(&url).multipart(form);
                if is_sim {
                    if let Some(hint) = sim_transcript_hint {
                        req = req.header("X-Sim-Transcript", hint);
                    }
                } else {
                    let key = self
                        .api_key
                        .as_deref()
                        .context("Missing GROQ_API_KEY for Groq Whisper STT")?;
                    req = req.bearer_auth(key);
                }
                let body: Value = req.send().await?.error_for_status()?.json().await?;
                let text = body["text"].as_str().unwrap_or("").trim().to_string();
                let audio_sec = body["duration"]
                    .as_f64()
                    .or_else(|| body["audio_seconds"].as_f64())
                    .unwrap_or(fallback_sec);
                let rate_per_hr = if self.model == "whisper-large-v3" {
                    0.111
                } else {
                    0.04
                };
                // Groq bills a 10-second minimum per transcription request.
                let cost_usd = (audio_sec.max(10.0) / 3600.0) * rate_per_hr;
                Ok((text, t0.elapsed().as_secs_f64() * 1000.0, cost_usd))
            }
            "opencode-go" => {
                let (url, is_sim) = if let Some(base) = &self.sim_base_url {
                    (format!("{base}/cloud-sim/opencode-go/stt"), true)
                } else {
                    let ep = self.endpoint.as_deref().unwrap_or(PROD_OPENCODE_GO_URL);
                    (format!("{ep}/chat/completions"), false)
                };
                let b64 = base64::engine::general_purpose::STANDARD.encode(&wav);
                let lang_name = self
                    .language
                    .as_deref()
                    .filter(|s| !s.is_empty())
                    .unwrap_or("English");
                let base_sys = format!(
                    "Transcribe the user's speech verbatim in {lang_name} using plain text with no commentary or quotes. If the audio contains only silence, breathing, clicks, or background noise with no clear intelligible speech, output an empty string."
                );
                let sys = if prompt_vocab.is_empty() {
                    base_sys
                } else {
                    format!("{base_sys} Known project and thread vocabulary: {prompt_vocab}")
                };
                let mut req = self
                    .client
                    .post(&url)
                    .header("x-opencode-session", &self.session_id)
                    .json(&json!({
                        "model": self.model,
                        "temperature": 0.0,
                        "max_tokens": 256,
                        "reasoning_effort": "none",
                        "messages": [
                            { "role": "system", "content": sys },
                            {
                                "role": "user",
                                "content": [
                                    {
                                        "type": "input_audio",
                                        "input_audio": { "data": b64, "format": "wav" }
                                    }
                                ]
                            }
                        ]
                    }));
                if is_sim {
                    if let Some(hint) = sim_transcript_hint {
                        req = req.header("X-Sim-Transcript", hint);
                    }
                } else {
                    let key = self
                        .api_key
                        .as_deref()
                        .context("Missing OPENCODE_API_KEY for OpenCode Go audio STT")?;
                    req = req.bearer_auth(key);
                }
                let body: Value = req.send().await?.error_for_status()?.json().await?;
                let msg = &body["choices"][0]["message"];
                let text = msg["content"]
                    .as_str()
                    .filter(|s| !s.trim().is_empty())
                    .or_else(|| msg["reasoning"].as_str())
                    .unwrap_or("")
                    .trim()
                    .to_string();
                // Covered by OpenCode Go subscription allowance.
                Ok((text, t0.elapsed().as_secs_f64() * 1000.0, 0.0))
            }
            "deepgram" => {
                let is_nova3 = self.model.starts_with("nova-3");
                let has_keyterms = is_nova3 && !hotwords.is_empty();
                let (url, is_sim) = if let Some(base) = &self.sim_base_url {
                    (
                        format!("{base}/cloud-sim/deepgram-stt?sample_rate={SAMPLE_RATE}"),
                        true,
                    )
                } else {
                    let ep = self.endpoint.as_deref().unwrap_or(PROD_DEEPGRAM_URL);
                    let mut u = format!(
                        "{ep}/listen?model={}&smart_format=true&mip_opt_out=true",
                        percent_encode(&self.model)
                    );
                    if let Some(lang) = &self.language {
                        u.push_str("&language=");
                        u.push_str(&percent_encode(lang));
                    } else {
                        u.push_str("&language=en-IN");
                    }
                    if has_keyterms {
                        for term in hotwords.iter().take(40) {
                            u.push_str("&keyterm=");
                            u.push_str(&percent_encode(term));
                        }
                    }
                    (u, false)
                };

                let mut req = self
                    .client
                    .post(&url)
                    .header("Content-Type", "audio/wav")
                    .body(wav);
                if is_sim {
                    if let Some(hint) = sim_transcript_hint {
                        req = req.header("X-Sim-Transcript", hint);
                    }
                } else {
                    let key = self
                        .api_key
                        .as_deref()
                        .context("Missing DEEPGRAM_API_KEY for production cloud STT")?;
                    req = req.header("Authorization", format!("Token {key}"));
                }

                let body: Value = req.send().await?.error_for_status()?.json().await?;
                let text = body["results"]["channels"][0]["alternatives"][0]["transcript"]
                    .as_str()
                    .unwrap_or("")
                    .to_string();
                let audio_sec = body["metadata"]["duration"]
                    .as_f64()
                    .or_else(|| body["audio_seconds"].as_f64())
                    .unwrap_or(fallback_sec);
                let rate_per_min = 0.0048 + if has_keyterms { 0.0013 } else { 0.0 };
                let cost_usd = (audio_sec / 60.0) * rate_per_min;
                Ok((text, t0.elapsed().as_secs_f64() * 1000.0, cost_usd))
            }
            "mistral" => {
                let (url, is_sim) = if let Some(base) = &self.sim_base_url {
                    (format!("{base}/cloud-sim/groq/stt"), true)
                } else {
                    let ep = self.endpoint.as_deref().unwrap_or(PROD_MISTRAL_URL);
                    (format!("{ep}/audio/transcriptions"), false)
                };
                let mut form = multipart::Form::new()
                    .part(
                        "file",
                        multipart::Part::bytes(wav)
                            .file_name("audio.wav")
                            .mime_str("audio/wav")?,
                    )
                    .text("model", self.model.clone());
                if !prompt_vocab.is_empty() {
                    form = form.text("context_bias", prompt_vocab);
                }
                let mut req = self.client.post(&url).multipart(form);
                if is_sim {
                    if let Some(hint) = sim_transcript_hint {
                        req = req.header("X-Sim-Transcript", hint);
                    }
                } else {
                    let key = self
                        .api_key
                        .as_deref()
                        .context("Missing MISTRAL_API_KEY for Mistral Voxtral STT")?;
                    req = req.bearer_auth(key);
                }
                let body: Value = req.send().await?.error_for_status()?.json().await?;
                let text = body["text"].as_str().unwrap_or("").trim().to_string();
                let audio_sec = body["usage"]["seconds"].as_f64().unwrap_or(fallback_sec);
                let cost_usd = (audio_sec / 60.0) * 0.0035;
                Ok((text, t0.elapsed().as_secs_f64() * 1000.0, cost_usd))
            }
            other => bail!(
                "Unsupported cloud STT provider '{other}': expected groq|deepgram|opencode-go|mistral"
            ),
        }
    }
}

/// Cloud TTS client supporting Deepgram Aura-2, Inworld (`inworld-tts-2-flash`),
/// Fish Audio (`s3-pro` with required `model` header), OpenAI-compat, and `--cloud-base-url` simulator.
pub struct CloudTtsClient {
    client: Client,
    provider: String,
    model: String,
    voice: Option<String>,
    endpoint: Option<String>,
    api_key: Option<String>,
    sim_base_url: Option<String>,
}

impl CloudTtsClient {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        provider: String,
        model: Option<String>,
        voice: Option<String>,
        endpoint: Option<String>,
        api_key: Option<String>,
        sim_base_url: Option<String>,
    ) -> Self {
        let default_model = match provider.as_str() {
            "fish" => "s3-pro",
            "inworld" => "inworld-tts-2-flash",
            "deepgram" => "aura-2-thalia-en",
            _ => "tts-1",
        };
        Self {
            client: Client::builder()
                .timeout(Duration::from_secs(30))
                .build()
                .unwrap_or_else(|_| Client::new()),
            provider,
            model: model.unwrap_or_else(|| default_model.to_string()),
            voice,
            endpoint: endpoint.map(|s| s.trim_end_matches('/').to_string()),
            api_key,
            sim_base_url: sim_base_url.map(|s| s.trim_end_matches('/').to_string()),
        }
    }

    pub async fn synthesize_streaming(
        &self,
        text: &str,
        cancel: CancellationToken,
    ) -> Result<TtsResult> {
        let t0 = Instant::now();
        let (req, cost_per_m_chars) = if let Some(base) = &self.sim_base_url {
            match self.provider.as_str() {
                "deepgram" => {
                    let url = format!("{base}/cloud-sim/deepgram-tts?model={}", self.model);
                    (self.client.post(&url).json(&json!({ "text": text })), 30.0)
                }
                _ => {
                    let url = format!("{base}/cloud-sim/openai-tts");
                    (
                        self.client.post(&url).json(&json!({
                            "model": self.model,
                            "voice": self.voice.as_deref().unwrap_or("Dennis"),
                            "input": text,
                        })),
                        15.0,
                    )
                }
            }
        } else {
            match self.provider.as_str() {
                "deepgram" => {
                    let key = self
                        .api_key
                        .as_deref()
                        .context("Missing DEEPGRAM_API_KEY for Deepgram Aura-2 TTS")?;
                    let ep = self.endpoint.as_deref().unwrap_or(PROD_DEEPGRAM_URL);
                    let voice_model = self.voice.as_deref().unwrap_or(&self.model);
                    let url = format!(
                        "{ep}/speak?model={}&encoding=linear16&container=wav&sample_rate=24000&mip_opt_out=true",
                        percent_encode(voice_model)
                    );
                    (
                        self.client
                            .post(&url)
                            .header("Authorization", format!("Token {key}"))
                            .json(&json!({ "text": text })),
                        30.0,
                    )
                }
                "inworld" => {
                    let key = self
                        .api_key
                        .as_deref()
                        .context("Missing INWORLD_API_KEY for Inworld TTS")?;
                    let ep = self.endpoint.as_deref().unwrap_or(PROD_INWORLD_URL);
                    let url = format!("{ep}/audio/speech");
                    (
                        self.client.post(&url).bearer_auth(key).json(&json!({
                            "model": self.model,
                            "voice": self.voice.as_deref().unwrap_or("Dennis"),
                            "input": text,
                            "response_format": "wav",
                        })),
                        15.0,
                    )
                }
                "fish" => {
                    let key = self
                        .api_key
                        .as_deref()
                        .context("Missing FISH_API_KEY for production Fish Audio TTS")?;
                    let ep = self.endpoint.as_deref().unwrap_or(PROD_FISH_URL);
                    let url = format!("{ep}/tts");
                    let mut payload = json!({
                        "text": text,
                        "format": "wav",
                        "latency": "low",
                        "sample_rate": 24000,
                    });
                    if let Some(ref_id) = self.voice.as_deref()
                        && !ref_id.is_empty()
                        && ref_id != "alloy"
                    {
                        payload["reference_id"] = json!(ref_id);
                    }
                    (
                        self.client
                            .post(&url)
                            .bearer_auth(key)
                            .header("model", &self.model)
                            .json(&payload),
                        if self.model == "s3-pro-free" {
                            0.0
                        } else {
                            15.0
                        },
                    )
                }
                "openai" => {
                    let key = self
                        .api_key
                        .as_deref()
                        .context("Missing OPENAI_API_KEY for production OpenAI TTS")?;
                    let ep = self.endpoint.as_deref().unwrap_or(PROD_OPENAI_URL);
                    let url = format!("{ep}/audio/speech");
                    (
                        self.client.post(&url).bearer_auth(key).json(&json!({
                            "model": self.model,
                            "voice": self.voice.as_deref().unwrap_or("alloy"),
                            "input": text,
                            "response_format": "wav",
                        })),
                        15.0,
                    )
                }
                other => bail!(
                    "Unsupported cloud TTS provider '{other}': expected deepgram|inworld|fish|openai"
                ),
            }
        };

        let cost_usd = (text.len() as f64 / 1_000_000.0) * cost_per_m_chars;
        let resp = tokio::select! {
            biased;
            _ = cancel.cancelled() => {
                let dt = t0.elapsed().as_secs_f64() * 1000.0;
                return Ok(TtsResult {
                    audio_bytes: Vec::new(),
                    first_byte_ms: dt,
                    total_ms: dt,
                    cancelled: true,
                    cloud_cost_usd: cost_usd,
                });
            }
            r = req.send() => r?.error_for_status()?
        };

        let mut stream = resp.bytes_stream();
        let mut audio = Vec::with_capacity(32_768);
        let mut first_pcm_ms = None;
        let mut cancelled = false;
        loop {
            tokio::select! {
                biased;
                _ = cancel.cancelled() => {
                    cancelled = true;
                    break;
                }
                next = stream.next() => {
                    match next {
                        Some(Ok(chunk)) => {
                            audio.extend_from_slice(&chunk);
                            if first_pcm_ms.is_none() && audio.len() > 44 {
                                first_pcm_ms = Some(t0.elapsed().as_secs_f64() * 1000.0);
                            }
                        }
                        Some(Err(e)) => return Err(e.into()),
                        None => break,
                    }
                }
            }
        }

        let total_ms = t0.elapsed().as_secs_f64() * 1000.0;
        Ok(TtsResult {
            audio_bytes: audio,
            first_byte_ms: first_pcm_ms.unwrap_or(total_ms),
            total_ms,
            cancelled,
            cloud_cost_usd: cost_usd,
        })
    }
}

pub fn build_hotword_prompt(hotwords: &[String], max_chars: usize) -> String {
    let mut out = String::new();
    for term in hotwords {
        let t = term.trim();
        if t.is_empty() {
            continue;
        }
        let add_len = if out.is_empty() { t.len() } else { t.len() + 2 };
        if out.len() + add_len > max_chars {
            break;
        }
        if !out.is_empty() {
            out.push_str(", ");
        }
        out.push_str(t);
    }
    out
}

pub fn percent_encode(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for b in input.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push('%');
            out.push(hex_nibble(b >> 4));
            out.push(hex_nibble(b & 0x0F));
        }
    }
    out
}

fn hex_nibble(n: u8) -> char {
    match n {
        0..=9 => (b'0' + n) as char,
        _ => (b'A' + (n - 10)) as char,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hotword_prompt_respects_budget_and_percent_encodes_spaces() {
        let terms = vec![
            "Auth Middleware".to_string(),
            "Frontend UI".to_string(),
            "api-server".to_string(),
        ];
        assert_eq!(
            build_hotword_prompt(&terms, 28),
            "Auth Middleware, Frontend UI"
        );
        assert_eq!(percent_encode("Auth Middleware"), "Auth%20Middleware");
    }
}
