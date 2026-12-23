use crate::audio::{SAMPLE_RATE, encode_wav_pcm16};
use crate::config::{PROD_DEEPGRAM_URL, PROD_FISH_URL, PROD_OPENAI_URL};
use crate::speech::tts::TtsResult;
use anyhow::{Context, Result, bail};
use futures_util::StreamExt;
use reqwest::Client;
use serde_json::{Value, json};
use std::time::{Duration, Instant};
use tokio_util::sync::CancellationToken;

/// Cloud STT client supporting Deepgram Nova production API and `--cloud-base-url` simulator.
pub struct CloudSttClient {
    client: Client,
    provider: String,
    model: String,
    api_key: Option<String>,
    sim_base_url: Option<String>,
}

impl CloudSttClient {
    pub fn new(
        provider: String,
        model: Option<String>,
        api_key: Option<String>,
        sim_base_url: Option<String>,
    ) -> Self {
        Self {
            client: Client::builder()
                .timeout(Duration::from_secs(30))
                .build()
                .unwrap_or_else(|_| Client::new()),
            provider,
            model: model.unwrap_or_else(|| "nova-3".to_string()),
            api_key,
            sim_base_url: sim_base_url.map(|s| s.trim_end_matches('/').to_string()),
        }
    }

    pub async fn transcribe(
        &self,
        pcm16: &[i16],
        sim_transcript_hint: Option<&str>,
    ) -> Result<(String, f64, f64)> {
        let t0 = Instant::now();
        let wav = encode_wav_pcm16(pcm16, SAMPLE_RATE);

        let (url, is_sim) = if let Some(base) = &self.sim_base_url {
            (
                format!("{base}/cloud-sim/deepgram-stt?sample_rate={SAMPLE_RATE}"),
                true,
            )
        } else {
            match self.provider.as_str() {
                "deepgram" => (
                    format!(
                        "{PROD_DEEPGRAM_URL}/listen?model={}&smart_format=true",
                        self.model
                    ),
                    false,
                ),
                other => bail!("Unsupported cloud STT provider '{other}'"),
            }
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
        let audio_sec = body["audio_seconds"]
            .as_f64()
            .unwrap_or_else(|| pcm16.len() as f64 / SAMPLE_RATE as f64);
        let cost_usd = (audio_sec / 60.0) * 0.0043;
        Ok((text, t0.elapsed().as_secs_f64() * 1000.0, cost_usd))
    }
}

/// Cloud TTS client supporting OpenAI TTS, Fish Audio, and `--cloud-base-url` simulator.
pub struct CloudTtsClient {
    client: Client,
    provider: String,
    model: String,
    voice: String,
    api_key: Option<String>,
    sim_base_url: Option<String>,
}

impl CloudTtsClient {
    pub fn new(
        provider: String,
        model: Option<String>,
        voice: Option<String>,
        api_key: Option<String>,
        sim_base_url: Option<String>,
    ) -> Self {
        let default_model = if provider == "fish" {
            "s1".to_string()
        } else {
            "tts-1".to_string()
        };
        Self {
            client: Client::builder()
                .timeout(Duration::from_secs(30))
                .build()
                .unwrap_or_else(|_| Client::new()),
            provider,
            model: model.unwrap_or(default_model),
            voice: voice.unwrap_or_else(|| "alloy".to_string()),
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
            let url = format!("{base}/cloud-sim/openai-tts");
            (
                self.client.post(&url).json(&json!({
                    "model": self.model,
                    "voice": self.voice,
                    "input": text,
                })),
                15.0,
            )
        } else {
            match self.provider.as_str() {
                "fish" => {
                    let key = self
                        .api_key
                        .as_deref()
                        .context("Missing FISH_API_KEY for production Fish Audio TTS")?;
                    let url = format!("{PROD_FISH_URL}/tts");
                    (
                        self.client.post(&url).bearer_auth(key).json(&json!({
                            "text": text,
                            "format": "wav",
                            "reference_id": self.voice,
                        })),
                        15.0,
                    )
                }
                "openai" => {
                    let key = self
                        .api_key
                        .as_deref()
                        .context("Missing OPENAI_API_KEY for production OpenAI TTS")?;
                    let url = format!("{PROD_OPENAI_URL}/audio/speech");
                    (
                        self.client.post(&url).bearer_auth(key).json(&json!({
                            "model": self.model,
                            "voice": self.voice,
                            "input": text,
                            "response_format": "wav",
                        })),
                        15.0,
                    )
                }
                other => bail!("Unsupported cloud TTS provider '{other}'"),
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
