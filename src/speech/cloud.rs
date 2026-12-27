use crate::audio::{SAMPLE_RATE, encode_wav_pcm16};
use crate::config::{
    PROD_DEEPGRAM_URL, PROD_FISH_URL, PROD_GROQ_URL, PROD_INWORLD_URL, PROD_MISTRAL_URL,
    PROD_OPENAI_URL, PROD_OPENCODE_GO_URL, PROD_OPENROUTER_URL,
};
use crate::speech::pcm_pipe::{PcmPipeWriter, StreamingWavUnpacker};
use crate::speech::tts::{TtsResult, TtsStreamStats};
use anyhow::{Context, Result, anyhow, bail};
use base64::Engine;
use futures_util::{SinkExt, StreamExt};
use reqwest::{Client, multipart};
use serde_json::{Value, json};
use std::collections::HashSet;
use std::time::{Duration, Instant};
use tokio::net::TcpStream;
use tokio_tungstenite::{
    MaybeTlsStream, WebSocketStream, connect_async,
    tungstenite::{Message, client::IntoClientRequest},
};
use tokio_util::sync::CancellationToken;

type WsConn = WebSocketStream<MaybeTlsStream<TcpStream>>;

fn http_to_ws_url(http_url: &str) -> String {
    if let Some(rest) = http_url.strip_prefix("https://") {
        format!("wss://{rest}")
    } else if let Some(rest) = http_url.strip_prefix("http://") {
        format!("ws://{rest}")
    } else {
        http_url.to_string()
    }
}

#[allow(dead_code)]
fn pcm16_slice_to_le_bytes(samples: &[i16]) -> Vec<u8> {
    let mut out = Vec::with_capacity(samples.len() * 2);
    for &s in samples {
        out.extend_from_slice(&s.to_le_bytes());
    }
    out
}

/// Detailed STT transcription result carrying provider confidence, hallucination,
/// and diarization metadata for downstream pre-dispatch DDSD gating.
#[allow(dead_code)]
#[derive(Debug, Clone, Default)]
pub struct SttTranscript {
    pub text: String,
    pub latency_ms: f64,
    pub cost_usd: f64,
    pub confidence: Option<f32>,
    pub min_word_confidence: Option<f32>,
    pub no_speech_prob: Option<f32>,
    pub avg_logprob: Option<f32>,
    pub speaker_count: Option<u8>,
}

#[allow(dead_code)]
impl SttTranscript {
    pub fn simple(text: String, latency_ms: f64, cost_usd: f64) -> Self {
        Self {
            text,
            latency_ms,
            cost_usd,
            ..Default::default()
        }
    }
}

fn extract_words_stats(words: Option<&Vec<Value>>) -> (Option<f32>, Option<u8>) {
    let Some(words) = words else {
        return (None, None);
    };
    let mut min_conf: Option<f32> = None;
    let mut speakers: HashSet<String> = HashSet::new();
    for w in words {
        if let Some(c) = w["confidence"].as_f64() {
            let cf = c as f32;
            min_conf = Some(match min_conf {
                Some(prev) => prev.min(cf),
                None => cf,
            });
        }
        if let Some(sp) = w.get("speaker") {
            if let Some(id) = sp.as_i64() {
                speakers.insert(id.to_string());
            } else if let Some(s) = sp.as_str()
                && !s.is_empty()
            {
                speakers.insert(s.to_string());
            }
        }
    }
    let speaker_count = if speakers.is_empty() {
        None
    } else {
        Some(speakers.len().min(u8::MAX as usize) as u8)
    };
    (min_conf, speaker_count)
}

fn extract_segments_whisper_stats(body: &Value) -> (Option<f32>, Option<f32>) {
    let mut no_speech_sum = 0.0f64;
    let mut no_speech_cnt = 0usize;
    let mut logprob_sum = 0.0f64;
    let mut logprob_cnt = 0usize;

    if let Some(segments) = body["segments"].as_array() {
        for seg in segments {
            if let Some(v) = seg["no_speech_prob"].as_f64() {
                no_speech_sum += v;
                no_speech_cnt += 1;
            }
            if let Some(v) = seg["avg_logprob"].as_f64() {
                logprob_sum += v;
                logprob_cnt += 1;
            }
        }
    }

    let no_speech_prob = if no_speech_cnt > 0 {
        Some((no_speech_sum / no_speech_cnt as f64) as f32)
    } else {
        body["no_speech_prob"].as_f64().map(|v| v as f32)
    };
    let avg_logprob = if logprob_cnt > 0 {
        Some((logprob_sum / logprob_cnt as f64) as f32)
    } else {
        body["avg_logprob"].as_f64().map(|v| v as f32)
    };

    (no_speech_prob, avg_logprob)
}

/// Pure parser for Groq Whisper STT responses (`verbose_json` or plain `{"text": ...}` sim JSON).
/// Returns `(text, mean_no_speech_prob, mean_avg_logprob)`.
pub fn parse_groq_metadata(body: &Value) -> (String, Option<f32>, Option<f32>) {
    let text = body["text"].as_str().unwrap_or("").trim().to_string();
    let (no_speech_prob, avg_logprob) = extract_segments_whisper_stats(body);
    (text, no_speech_prob, avg_logprob)
}

/// Pure parser for OpenRouter `/audio/transcriptions` responses (`verbose_json` or plain JSON).
pub fn parse_openrouter_metadata(body: &Value, latency_ms: f64) -> SttTranscript {
    let text = body["text"].as_str().unwrap_or("").trim().to_string();
    let cost_usd = body["usage"]["cost"].as_f64().unwrap_or(0.0);
    let confidence = body["confidence"]
        .as_f64()
        .or_else(|| {
            body.pointer("/results/channels/0/alternatives/0/confidence")
                .and_then(|v| v.as_f64())
        })
        .map(|v| v as f32);
    let words = body["words"].as_array().or_else(|| {
        body.pointer("/results/channels/0/alternatives/0/words")
            .and_then(|v| v.as_array())
    });
    let (min_word_confidence, speaker_count) = extract_words_stats(words);
    let (no_speech_prob, avg_logprob) = extract_segments_whisper_stats(body);

    SttTranscript {
        text,
        latency_ms,
        cost_usd,
        confidence,
        min_word_confidence,
        no_speech_prob,
        avg_logprob,
        speaker_count,
    }
}

/// Pure parser for Deepgram HTTP `/v1/listen` (`results.channels[0].alternatives[0]`)
/// and WebSocket `Results` (`channel.alternatives[0]`) responses.
/// Returns `(transcript, confidence, min_word_confidence, speaker_count)`.
pub fn parse_deepgram_metadata(body: &Value) -> (String, Option<f32>, Option<f32>, Option<u8>) {
    let alt = if body.pointer("/results/channels/0/alternatives/0").is_some() {
        &body["results"]["channels"][0]["alternatives"][0]
    } else {
        &body["channel"]["alternatives"][0]
    };
    let text = alt["transcript"].as_str().unwrap_or("").trim().to_string();
    let confidence = alt["confidence"].as_f64().map(|v| v as f32);
    let (min_word_confidence, speaker_count) = extract_words_stats(alt["words"].as_array());
    (text, confidence, min_word_confidence, speaker_count)
}

/// Cloud STT client supporting Groq Whisper, Deepgram Nova-3 (`en-IN` + `keyterm` + `mip_opt_out`),
/// OpenRouter `/audio/transcriptions`, OpenCode Go (`mimo-v2.6-flash` audio input), Mistral Voxtral,
/// OpenAI `/audio/transcriptions`, and `--cloud-base-url` simulator.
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
            "openrouter" => "openai/whisper-large-v3-turbo",
            "mistral" => "voxtral-mini-transcribe-3.1",
            "openai" => "gpt-4o-mini-transcribe",
            "deepgram-flux" => "flux-general-en",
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

    #[allow(dead_code)]
    pub fn provider(&self) -> &str {
        &self.provider
    }

    #[allow(dead_code)]
    pub fn is_flux_ws(&self) -> bool {
        self.provider == "deepgram-flux"
    }

    #[allow(dead_code)]
    pub fn is_deepgram_ws(&self) -> bool {
        self.provider == "deepgram-ws"
    }

    #[allow(dead_code)]
    pub fn ws_base_and_key(&self) -> (String, Option<&str>) {
        if let Some(base) = &self.sim_base_url {
            (http_to_ws_url(base), None)
        } else {
            let ep = self.endpoint.as_deref().unwrap_or(PROD_DEEPGRAM_URL);
            let root = ep.strip_suffix("/v1").unwrap_or(ep);
            (http_to_ws_url(root), self.api_key.as_deref())
        }
    }

    pub async fn transcribe(
        &self,
        pcm16: &[i16],
        hotwords: &[String],
        sim_transcript_hint: Option<&str>,
    ) -> Result<(String, f64, f64)> {
        let res = self
            .transcribe_detailed(pcm16, hotwords, sim_transcript_hint)
            .await?;
        Ok((res.text, res.latency_ms, res.cost_usd))
    }

    pub async fn transcribe_detailed(
        &self,
        pcm16: &[i16],
        hotwords: &[String],
        sim_transcript_hint: Option<&str>,
    ) -> Result<SttTranscript> {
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
                    .text("response_format", "verbose_json")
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
                let (text, no_speech_prob, avg_logprob) = parse_groq_metadata(&body);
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
                Ok(SttTranscript {
                    text,
                    latency_ms: t0.elapsed().as_secs_f64() * 1000.0,
                    cost_usd,
                    no_speech_prob,
                    avg_logprob,
                    ..Default::default()
                })
            }
            "openrouter" => {
                let (url, is_sim) = if let Some(base) = &self.sim_base_url {
                    (
                        format!("{base}/cloud-sim/openrouter/audio/transcriptions"),
                        true,
                    )
                } else {
                    let ep = self.endpoint.as_deref().unwrap_or(PROD_OPENROUTER_URL);
                    (format!("{ep}/audio/transcriptions"), false)
                };
                let mut form = multipart::Form::new()
                    .part(
                        "file",
                        multipart::Part::bytes(wav)
                            .file_name("turn.wav")
                            .mime_str("audio/wav")?,
                    )
                    .text("model", self.model.clone());
                if !is_sim {
                    form = form.text("response_format", "verbose_json");
                }
                if let Some(lang) = &self.language {
                    form = form.text("language", lang.clone());
                }
                if !prompt_vocab.is_empty() {
                    form = form.text("prompt", prompt_vocab);
                }
                let mut req = self
                    .client
                    .post(&url)
                    .header("HTTP-Referer", "https://github.com/Chaitanya045/pace")
                    .header("X-OpenRouter-Title", "PACE Voice Coordinator")
                    .header("X-OpenRouter-Categories", "cli-agent,personal-agent")
                    .multipart(form);
                if is_sim {
                    if let Some(hint) = sim_transcript_hint {
                        req = req.header("X-Sim-Transcript", hint);
                    }
                } else {
                    let key = self
                        .api_key
                        .as_deref()
                        .context("Missing OPENROUTER_API_KEY for OpenRouter STT")?;
                    req = req.bearer_auth(key);
                }
                let body: Value = req.send().await?.error_for_status()?.json().await?;
                Ok(parse_openrouter_metadata(
                    &body,
                    t0.elapsed().as_secs_f64() * 1000.0,
                ))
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
                Ok(SttTranscript::simple(
                    text,
                    t0.elapsed().as_secs_f64() * 1000.0,
                    0.0,
                ))
            }
            "deepgram" | "deepgram-flux" | "deepgram-ws" => {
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
                let (text, confidence, min_word_confidence, speaker_count) =
                    parse_deepgram_metadata(&body);
                let audio_sec = body["metadata"]["duration"]
                    .as_f64()
                    .or_else(|| body["audio_seconds"].as_f64())
                    .unwrap_or(fallback_sec);
                let rate_per_min = 0.0048 + if has_keyterms { 0.0013 } else { 0.0 };
                let cost_usd = (audio_sec / 60.0) * rate_per_min;
                Ok(SttTranscript {
                    text,
                    latency_ms: t0.elapsed().as_secs_f64() * 1000.0,
                    cost_usd,
                    confidence,
                    min_word_confidence,
                    speaker_count,
                    ..Default::default()
                })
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
                Ok(SttTranscript::simple(
                    text,
                    t0.elapsed().as_secs_f64() * 1000.0,
                    cost_usd,
                ))
            }
            "openai" => {
                let (url, is_sim) = if let Some(base) = &self.sim_base_url {
                    (format!("{base}/cloud-sim/openai/stt"), true)
                } else {
                    let ep = self.endpoint.as_deref().unwrap_or(PROD_OPENAI_URL);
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
                if let Some(lang) = &self.language
                    && !lang.is_empty()
                {
                    form = form.text("language", lang.clone());
                }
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
                        .context("Missing OPENAI_API_KEY for OpenAI STT")?;
                    req = req.bearer_auth(key);
                }
                let body: Value = req.send().await?.error_for_status()?.json().await?;
                let text = body["text"].as_str().unwrap_or("").trim().to_string();
                Ok(SttTranscript::simple(
                    text,
                    t0.elapsed().as_secs_f64() * 1000.0,
                    0.0,
                ))
            }
            other => bail!(
                "Unsupported cloud STT provider '{other}': expected groq|deepgram|deepgram-flux|deepgram-ws|openrouter|opencode-go|mistral|openai"
            ),
        }
    }
}

#[allow(dead_code)]
#[derive(Debug, Clone)]
pub enum FluxEvent {
    Connected,
    ConfigureSuccess {
        eot_threshold: f64,
        eager_enabled: bool,
    },
    StartOfTurn {
        turn_index: u64,
    },
    Update {
        turn_index: u64,
        transcript: String,
    },
    EagerEndOfTurn {
        turn_index: u64,
        transcript: String,
    },
    TurnResumed {
        turn_index: u64,
        transcript: String,
    },
    EndOfTurn {
        turn_index: u64,
        transcript: String,
    },
}

/// Persistent Deepgram Flux `/v2/listen` WebSocket client supporting:
/// - 80 ms PCM16 chunk streaming gated by local Silero VAD
/// - JSON `KeepAlive` during idle silence ($0 idle billing)
/// - Dynamic `Configure` (raises `eot_threshold=0.80` and disables `eager_eot_threshold` on approvals)
/// - `EagerEndOfTurn` / `TurnResumed` / `EndOfTurn` events for safe read-only LLM prefill
#[allow(dead_code)]
pub struct DeepgramFluxClient {
    ws: WsConn,
    pub keepalives_sent: u64,
    pub audio_chunks_sent: u64,
    pub configure_updates_sent: u64,
}

#[allow(dead_code)]
impl DeepgramFluxClient {
    pub async fn connect(
        ws_base: &str,
        api_key: Option<&str>,
        keyterms: &[String],
        eot_threshold: f64,
        eager_eot_threshold: Option<f64>,
        is_sim: bool,
    ) -> Result<Self> {
        let path = if is_sim {
            "/cloud-sim/deepgram/v2/listen"
        } else {
            "/v2/listen"
        };
        let mut url = format!(
            "{}{}?model=flux-general-en&encoding=linear16&sample_rate={SAMPLE_RATE}&eot_threshold={eot_threshold:.2}&eot_timeout_ms=2800&mip_opt_out=true&redact_usage=true",
            ws_base.trim_end_matches('/'),
            path
        );
        if let Some(eager) = eager_eot_threshold {
            url.push_str(&format!("&eager_eot_threshold={eager:.2}"));
        }
        for kt in keyterms.iter().take(40) {
            url.push_str("&keyterm=");
            url.push_str(&percent_encode(kt));
        }
        let mut req = url.clone().into_client_request()?;
        if let Some(key) = api_key {
            req.headers_mut().insert(
                "Authorization",
                reqwest::header::HeaderValue::from_str(&format!("Token {key}"))?,
            );
        }
        let (mut ws, _) = connect_async(req)
            .await
            .with_context(|| format!("Failed to connect Deepgram Flux WS: {url}"))?;
        if let Ok(Some(Ok(Message::Text(txt)))) =
            tokio::time::timeout(Duration::from_secs(3), ws.next()).await
        {
            let _ = serde_json::from_str::<Value>(&txt);
        }
        Ok(Self {
            ws,
            keepalives_sent: 0,
            audio_chunks_sent: 0,
            configure_updates_sent: 0,
        })
    }

    pub async fn configure(
        &mut self,
        pending_approval: bool,
        keyterms: &[String],
    ) -> Result<(f64, bool)> {
        let payload = if pending_approval {
            json!({
                "type": "Configure",
                "eot_threshold": 0.80,
                "eager_eot_threshold": Value::Null,
                "keyterms": keyterms,
            })
        } else {
            json!({
                "type": "Configure",
                "eot_threshold": 0.75,
                "eager_eot_threshold": 0.55,
                "keyterms": keyterms,
            })
        };
        self.ws
            .send(Message::Text(payload.to_string().into()))
            .await?;
        self.configure_updates_sent += 1;
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline {
            if let Ok(Some(FluxEvent::ConfigureSuccess {
                eot_threshold,
                eager_enabled,
            })) = self.try_next_event(Duration::from_millis(200)).await
            {
                return Ok((eot_threshold, eager_enabled));
            }
        }
        Ok((
            if pending_approval { 0.80 } else { 0.75 },
            !pending_approval,
        ))
    }

    pub async fn send_pcm16_chunk(&mut self, samples_i16: &[i16]) -> Result<()> {
        self.ws
            .send(Message::Binary(pcm16_slice_to_le_bytes(samples_i16).into()))
            .await?;
        self.audio_chunks_sent += 1;
        Ok(())
    }

    pub async fn send_keepalive(&mut self) -> Result<()> {
        self.ws
            .send(Message::Text(r#"{"type":"KeepAlive"}"#.into()))
            .await?;
        self.keepalives_sent += 1;
        Ok(())
    }

    #[allow(dead_code)]
    pub async fn force_end_turn(&mut self) -> Result<()> {
        self.ws
            .send(Message::Text(r#"{"type":"ForceEndTurn"}"#.into()))
            .await?;
        Ok(())
    }

    pub async fn try_next_event(&mut self, timeout: Duration) -> Result<Option<FluxEvent>> {
        match tokio::time::timeout(timeout, self.ws.next()).await {
            Err(_) => Ok(None),
            Ok(None) => Ok(None),
            Ok(Some(Err(e))) => Err(anyhow!("Flux WS read error: {e}")),
            Ok(Some(Ok(Message::Text(txt)))) => Ok(parse_flux_event(&txt)),
            Ok(Some(Ok(_))) => Ok(None),
        }
    }

    #[allow(dead_code)]
    pub async fn close(mut self) {
        let _ = self.ws.close(None).await;
    }
}

#[allow(dead_code)]
fn parse_flux_event(txt: &str) -> Option<FluxEvent> {
    let v: Value = serde_json::from_str(txt).ok()?;
    match v["type"].as_str().unwrap_or("") {
        "Connected" => Some(FluxEvent::Connected),
        "ConfigureSuccess" => Some(FluxEvent::ConfigureSuccess {
            eot_threshold: v["eot_threshold"].as_f64().unwrap_or(0.75),
            eager_enabled: v["eager_enabled"].as_bool().unwrap_or(true),
        }),
        "TurnInfo" => {
            let turn_index = v["turn_index"].as_u64().unwrap_or(0);
            let transcript = v["transcript"].as_str().unwrap_or("").to_string();
            match v["event"].as_str().unwrap_or("") {
                "StartOfTurn" => Some(FluxEvent::StartOfTurn { turn_index }),
                "Update" => Some(FluxEvent::Update {
                    turn_index,
                    transcript,
                }),
                "EagerEndOfTurn" => Some(FluxEvent::EagerEndOfTurn {
                    turn_index,
                    transcript,
                }),
                "TurnResumed" => Some(FluxEvent::TurnResumed {
                    turn_index,
                    transcript,
                }),
                "EndOfTurn" => Some(FluxEvent::EndOfTurn {
                    turn_index,
                    transcript,
                }),
                _ => None,
            }
        }
        _ => None,
    }
}

/// Deepgram Nova-3 `en-IN` WebSocket STT fallback (`mip_opt_out=true` enforced for ZDR).
#[allow(dead_code)]
pub struct DeepgramNova3WsClient {
    ws: WsConn,
    pub keepalives_sent: u64,
}

#[allow(dead_code)]
impl DeepgramNova3WsClient {
    pub async fn connect(
        ws_base: &str,
        api_key: Option<&str>,
        language: Option<&str>,
        keyterms: &[String],
        is_sim: bool,
    ) -> Result<Self> {
        let path = if is_sim {
            "/cloud-sim/deepgram/v1/listen"
        } else {
            "/v1/listen"
        };
        let lang = language.unwrap_or("en-IN");
        let mut url = format!(
            "{}{}?model=nova-3&language={}&encoding=linear16&sample_rate={SAMPLE_RATE}&smart_format=true&interim_results=true&endpointing=300&mip_opt_out=true&redact_usage=true",
            ws_base.trim_end_matches('/'),
            path,
            percent_encode(lang)
        );
        for kt in keyterms.iter().take(40) {
            url.push_str("&keyterm=");
            url.push_str(&percent_encode(kt));
        }
        let mut req = url.clone().into_client_request()?;
        if let Some(key) = api_key {
            req.headers_mut().insert(
                "Authorization",
                reqwest::header::HeaderValue::from_str(&format!("Token {key}"))?,
            );
        }
        let (ws, _) = connect_async(req)
            .await
            .with_context(|| format!("Failed to connect Deepgram Nova-3 WS: {url}"))?;
        Ok(Self {
            ws,
            keepalives_sent: 0,
        })
    }

    #[allow(dead_code)]
    pub async fn send_keepalive(&mut self) -> Result<()> {
        self.ws
            .send(Message::Text(r#"{"type":"KeepAlive"}"#.into()))
            .await?;
        self.keepalives_sent += 1;
        Ok(())
    }

    pub async fn transcribe_streamed(&mut self, speech_pcm16: &[i16]) -> Result<(String, f64)> {
        for chunk in speech_pcm16.chunks(1_280) {
            self.ws
                .send(Message::Binary(pcm16_slice_to_le_bytes(chunk).into()))
                .await?;
        }
        let t_eos = Instant::now();
        self.ws
            .send(Message::Text(r#"{"type":"Finalize"}"#.into()))
            .await?;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        while let Ok(Some(msg)) = tokio::time::timeout_at(deadline, self.ws.next()).await {
            if let Ok(Message::Text(txt)) = msg
                && let Ok(v) = serde_json::from_str::<Value>(&txt)
                && v["type"].as_str() == Some("Results")
            {
                let (tx, _, _, _) = parse_deepgram_metadata(&v);
                return Ok((tx, t_eos.elapsed().as_secs_f64() * 1000.0));
            }
        }
        bail!("Deepgram Nova-3 WS closed before Results")
    }

    #[allow(dead_code)]
    pub async fn close(mut self) {
        let _ = self
            .ws
            .send(Message::Text(r#"{"type":"CloseStream"}"#.into()))
            .await;
        let _ = self.ws.close(None).await;
    }
}

/// Cloud TTS client supporting Deepgram Aura-2 (native **48 kHz** WS zero-resample for Opus!),
/// Inworld (`inworld-tts-2-flash` WS/HTTP 24 kHz), OpenRouter (`/audio/speech` chunked 24 kHz PCM),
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
            "inworld" | "inworld-ws" => "inworld-tts-2-flash",
            "openrouter" => "inworld/inworld-tts-2-flash",
            "deepgram" | "deepgram-ws" => "aura-2-arcas-en",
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

    pub fn sample_rate(&self) -> u32 {
        match self.provider.as_str() {
            // Native 48 kHz -> zero resampling on 48 kHz Opus!
            "deepgram" | "deepgram-ws" => 48_000,
            _ => 24_000,
        }
    }

    /// Streams TTS PCM directly into `writer` as bytes arrive (zero full-WAV buffering).
    pub async fn synthesize_into_pipe(
        &self,
        text: &str,
        writer: &PcmPipeWriter,
        cancel: CancellationToken,
    ) -> Result<TtsStreamStats> {
        match self.provider.as_str() {
            "deepgram-ws" => return self.stream_aura2_ws(text, writer, cancel).await,
            "inworld-ws" => return self.stream_inworld_ws(text, writer, cancel).await,
            _ => {}
        }

        let t0 = Instant::now();
        let target_sr = self.sample_rate();
        let (req, cost_per_m_chars, is_raw_pcm) = self.build_http_req(text, true, target_sr)?;
        let cost_usd = (text.len() as f64 / 1_000_000.0) * cost_per_m_chars;

        let resp = tokio::select! {
            biased;
            _ = cancel.cancelled() => {
                let dt = t0.elapsed().as_secs_f64() * 1000.0;
                return Ok(TtsStreamStats {
                    sample_rate: target_sr,
                    first_byte_ms: dt,
                    total_ms: dt,
                    cancelled: true,
                    cloud_cost_usd: cost_usd,
                    ..Default::default()
                });
            }
            r = req.send() => r?.error_for_status()?
        };

        let mut stream = resp.bytes_stream();
        let mut unpacker = StreamingWavUnpacker::new(target_sr);
        let mut first_pcm_ms: Option<f64> = None;
        let mut pcm_bytes_pushed = 0usize;
        let mut cancelled = false;
        let mut odd_byte: Option<u8> = None;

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
                            if is_raw_pcm {
                                let mut pcm = Vec::with_capacity(chunk.len() + 1);
                                let mut data = &chunk[..];
                                if let Some(b) = odd_byte.take() {
                                    if let Some((&first, rest)) = data.split_first() {
                                        pcm.extend_from_slice(&[b, first]);
                                        data = rest;
                                    } else {
                                        odd_byte = Some(b);
                                        continue;
                                    }
                                }
                                let even = data.len() & !1;
                                pcm.extend_from_slice(&data[..even]);
                                if data.len() > even {
                                    odd_byte = Some(data[even]);
                                }
                                if !pcm.is_empty() {
                                    if first_pcm_ms.is_none() {
                                        first_pcm_ms = Some(t0.elapsed().as_secs_f64() * 1000.0);
                                    }
                                    pcm_bytes_pushed += pcm.len();
                                    if !writer.push_pcm16_le_backpressured(&pcm).await {
                                        cancelled = true;
                                        break;
                                    }
                                }
                            } else {
                                let mut pcm = Vec::new();
                                unpacker.feed(&chunk, |p| pcm.extend_from_slice(p));
                                if !pcm.is_empty() {
                                    if first_pcm_ms.is_none() {
                                        first_pcm_ms = Some(t0.elapsed().as_secs_f64() * 1000.0);
                                    }
                                    pcm_bytes_pushed += pcm.len();
                                    if !writer.push_pcm16_le_backpressured(&pcm).await {
                                        cancelled = true;
                                        break;
                                    }
                                }
                            }
                        }
                        Some(Err(e)) => return Err(e.into()),
                        None => break,
                    }
                }
            }
        }

        let total_ms = t0.elapsed().as_secs_f64() * 1000.0;
        Ok(TtsStreamStats {
            sample_rate: if is_raw_pcm {
                target_sr
            } else {
                unpacker.sample_rate
            },
            first_byte_ms: first_pcm_ms.unwrap_or(total_ms),
            total_ms,
            pcm_bytes_pushed,
            cancelled,
            cloud_cost_usd: cost_usd,
        })
    }

    async fn stream_aura2_ws(
        &self,
        text: &str,
        writer: &PcmPipeWriter,
        cancel: CancellationToken,
    ) -> Result<TtsStreamStats> {
        let t0 = Instant::now();
        let sr = 48_000u32;
        let voice_model = self.voice.as_deref().unwrap_or(&self.model);
        let url = if let Some(base) = &self.sim_base_url {
            format!(
                "{}/cloud-sim/deepgram/v1/speak?model={}&encoding=linear16&sample_rate={sr}",
                http_to_ws_url(base),
                percent_encode(voice_model)
            )
        } else {
            let ep = self.endpoint.as_deref().unwrap_or(PROD_DEEPGRAM_URL);
            let root = ep.strip_suffix("/v1").unwrap_or(ep);
            format!(
                "{}/v1/speak?model={}&encoding=linear16&sample_rate={sr}&mip_opt_out=true",
                http_to_ws_url(root),
                percent_encode(voice_model)
            )
        };
        let mut req = url.clone().into_client_request()?;
        if self.sim_base_url.is_none() {
            let key = self
                .api_key
                .as_deref()
                .context("Missing DEEPGRAM_API_KEY for Deepgram Aura-2 WS TTS")?;
            req.headers_mut().insert(
                "Authorization",
                reqwest::header::HeaderValue::from_str(&format!("Token {key}"))?,
            );
        }
        let (mut ws, _) = connect_async(req)
            .await
            .with_context(|| format!("Deepgram Aura-2 WS connect failed: {url}"))?;

        ws.send(Message::Text(
            json!({"type": "Speak", "text": text}).to_string().into(),
        ))
        .await?;
        ws.send(Message::Text(json!({"type": "Flush"}).to_string().into()))
            .await?;

        let mut first_pcm_ms: Option<f64> = None;
        let mut pcm_bytes_pushed = 0usize;
        let mut cancelled = false;
        loop {
            let msg = tokio::select! {
                biased;
                _ = cancel.cancelled() => {
                    cancelled = true;
                    let _ = ws.send(Message::Text(json!({"type": "Clear"}).to_string().into())).await;
                    break;
                }
                m = ws.next() => m
            };
            match msg {
                Some(Ok(Message::Binary(bin))) => {
                    if first_pcm_ms.is_none() && !bin.is_empty() {
                        first_pcm_ms = Some(t0.elapsed().as_secs_f64() * 1000.0);
                    }
                    pcm_bytes_pushed += bin.len();
                    if !writer.push_pcm16_le_backpressured(&bin).await {
                        cancelled = true;
                        break;
                    }
                }
                Some(Ok(Message::Text(txt))) => {
                    if let Ok(v) = serde_json::from_str::<Value>(&txt)
                        && v["type"].as_str() == Some("Flushed")
                    {
                        break;
                    }
                }
                Some(Ok(Message::Close(_))) | None => break,
                Some(Err(e)) => return Err(anyhow!("Aura-2 WS error: {e}")),
                _ => {}
            }
        }
        let _ = ws
            .send(Message::Text(json!({"type": "Close"}).to_string().into()))
            .await;
        let _ = ws.close(None).await;
        let total_ms = t0.elapsed().as_secs_f64() * 1000.0;
        let cost_usd = (text.len() as f64 / 1_000_000.0) * 30.0;
        Ok(TtsStreamStats {
            sample_rate: sr,
            first_byte_ms: first_pcm_ms.unwrap_or(total_ms),
            total_ms,
            pcm_bytes_pushed,
            cancelled,
            cloud_cost_usd: cost_usd,
        })
    }

    async fn stream_inworld_ws(
        &self,
        text: &str,
        writer: &PcmPipeWriter,
        cancel: CancellationToken,
    ) -> Result<TtsStreamStats> {
        let t0 = Instant::now();
        let voice = self.voice.as_deref().unwrap_or("Dennis");
        let url = if let Some(base) = &self.sim_base_url {
            format!(
                "{}/cloud-sim/inworld/tts/ws?model={}&voice={}",
                http_to_ws_url(base),
                percent_encode(&self.model),
                percent_encode(voice)
            )
        } else {
            let ep = self.endpoint.as_deref().unwrap_or(PROD_INWORLD_URL);
            format!("{}/tts/ws", http_to_ws_url(ep))
        };
        let mut req = url.clone().into_client_request()?;
        if self.sim_base_url.is_none() {
            let key = self
                .api_key
                .as_deref()
                .context("Missing INWORLD_API_KEY for Inworld WS TTS")?;
            req.headers_mut().insert(
                "Authorization",
                reqwest::header::HeaderValue::from_str(&format!("Bearer {key}"))?,
            );
        }
        let (mut ws, _) = connect_async(req)
            .await
            .with_context(|| format!("Inworld WS connect failed: {url}"))?;

        ws.send(Message::Text(
            json!({
                "type": "speak",
                "model": self.model,
                "voice": voice,
                "text": text,
                "flush": true
            })
            .to_string()
            .into(),
        ))
        .await?;

        let mut first_pcm_ms: Option<f64> = None;
        let mut pcm_bytes_pushed = 0usize;
        let mut cancelled = false;
        loop {
            let msg = tokio::select! {
                biased;
                _ = cancel.cancelled() => {
                    cancelled = true;
                    break;
                }
                m = ws.next() => m
            };
            match msg {
                Some(Ok(Message::Binary(bin))) => {
                    if first_pcm_ms.is_none() && !bin.is_empty() {
                        first_pcm_ms = Some(t0.elapsed().as_secs_f64() * 1000.0);
                    }
                    pcm_bytes_pushed += bin.len();
                    if !writer.push_pcm16_le_backpressured(&bin).await {
                        cancelled = true;
                        break;
                    }
                }
                Some(Ok(Message::Text(txt))) => {
                    if let Ok(v) = serde_json::from_str::<Value>(&txt)
                        && (v["done"].as_bool() == Some(true)
                            || v["type"].as_str() == Some("flushed"))
                    {
                        break;
                    }
                }
                Some(Ok(Message::Close(_))) | None => break,
                Some(Err(e)) => return Err(anyhow!("Inworld WS error: {e}")),
                _ => {}
            }
        }
        let _ = ws.close(None).await;
        let total_ms = t0.elapsed().as_secs_f64() * 1000.0;
        let cost_usd = (text.len() as f64 / 1_000_000.0) * 15.0;
        Ok(TtsStreamStats {
            sample_rate: 24_000,
            first_byte_ms: first_pcm_ms.unwrap_or(total_ms),
            total_ms,
            pcm_bytes_pushed,
            cancelled,
            cloud_cost_usd: cost_usd,
        })
    }

    fn build_http_req(
        &self,
        text: &str,
        prefer_raw_pcm: bool,
        sample_rate: u32,
    ) -> Result<(reqwest::RequestBuilder, f64, bool)> {
        if let Some(base) = &self.sim_base_url {
            return match self.provider.as_str() {
                "deepgram" | "deepgram-ws" => {
                    let url = format!("{base}/cloud-sim/deepgram-tts?model={}", self.model);
                    Ok((
                        self.client.post(&url).json(&json!({ "text": text })),
                        30.0,
                        false,
                    ))
                }
                "openrouter" => {
                    let url = format!("{base}/cloud-sim/openrouter/audio/speech");
                    Ok((
                        self.client.post(&url).json(&json!({
                            "model": self.model,
                            "voice": self.voice.as_deref().unwrap_or("Dennis"),
                            "input": text,
                            "response_format": if prefer_raw_pcm { "pcm" } else { "wav" },
                        })),
                        15.0,
                        prefer_raw_pcm,
                    ))
                }
                _ => {
                    let url = format!("{base}/cloud-sim/openai-tts");
                    Ok((
                        self.client.post(&url).json(&json!({
                            "model": self.model,
                            "voice": self.voice.as_deref().unwrap_or("Dennis"),
                            "input": text,
                        })),
                        15.0,
                        false,
                    ))
                }
            };
        }

        match self.provider.as_str() {
            "deepgram" | "deepgram-ws" => {
                let key = self
                    .api_key
                    .as_deref()
                    .context("Missing DEEPGRAM_API_KEY for Deepgram Aura-2 TTS")?;
                let ep = self.endpoint.as_deref().unwrap_or(PROD_DEEPGRAM_URL);
                let voice_model = self.voice.as_deref().unwrap_or(&self.model);
                let (container, is_raw) = if prefer_raw_pcm {
                    ("none", true)
                } else {
                    ("wav", false)
                };
                let url = format!(
                    "{ep}/speak?model={}&encoding=linear16&container={container}&sample_rate={sample_rate}&mip_opt_out=true",
                    percent_encode(voice_model)
                );
                Ok((
                    self.client
                        .post(&url)
                        .header("Authorization", format!("Token {key}"))
                        .json(&json!({ "text": text })),
                    30.0,
                    is_raw,
                ))
            }
            "openrouter" => {
                let key = self
                    .api_key
                    .as_deref()
                    .context("Missing OPENROUTER_API_KEY for OpenRouter /audio/speech TTS")?;
                let ep = self.endpoint.as_deref().unwrap_or(PROD_OPENROUTER_URL);
                let url = format!("{ep}/audio/speech");
                Ok((
                    self.client
                        .post(&url)
                        .bearer_auth(key)
                        .header("HTTP-Referer", "https://github.com/Chaitanya045/pace")
                        .header("X-OpenRouter-Title", "PACE Voice Coordinator")
                        .header("X-OpenRouter-Categories", "cli-agent,personal-agent")
                        .json(&json!({
                            "model": self.model,
                            "voice": self.voice.as_deref().unwrap_or("Dennis"),
                            "input": text,
                            "response_format": if prefer_raw_pcm { "pcm" } else { "wav" },
                        })),
                    15.0,
                    prefer_raw_pcm,
                ))
            }
            "inworld" | "inworld-ws" => {
                let key = self
                    .api_key
                    .as_deref()
                    .context("Missing INWORLD_API_KEY for Inworld TTS")?;
                let ep = self.endpoint.as_deref().unwrap_or(PROD_INWORLD_URL);
                let url = format!("{ep}/audio/speech");
                Ok((
                    self.client.post(&url).bearer_auth(key).json(&json!({
                        "model": self.model,
                        "voice": self.voice.as_deref().unwrap_or("Dennis"),
                        "input": text,
                        "response_format": if prefer_raw_pcm { "pcm" } else { "wav" },
                    })),
                    15.0,
                    prefer_raw_pcm,
                ))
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
                    "format": if prefer_raw_pcm { "pcm" } else { "wav" },
                    "latency": "low",
                    "sample_rate": 24000,
                });
                if let Some(ref_id) = self.voice.as_deref()
                    && !ref_id.is_empty()
                    && ref_id != "alloy"
                {
                    payload["reference_id"] = json!(ref_id);
                }
                Ok((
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
                    prefer_raw_pcm,
                ))
            }
            "openai" => {
                let key = self
                    .api_key
                    .as_deref()
                    .context("Missing OPENAI_API_KEY for production OpenAI TTS")?;
                let ep = self.endpoint.as_deref().unwrap_or(PROD_OPENAI_URL);
                let url = format!("{ep}/audio/speech");
                Ok((
                    self.client.post(&url).bearer_auth(key).json(&json!({
                        "model": self.model,
                        "voice": self.voice.as_deref().unwrap_or("alloy"),
                        "input": text,
                        "response_format": if prefer_raw_pcm { "pcm" } else { "wav" },
                    })),
                    15.0,
                    prefer_raw_pcm,
                ))
            }
            other => bail!(
                "Unsupported cloud TTS provider '{other}': expected deepgram|deepgram-ws|inworld|inworld-ws|openrouter|fish|openai"
            ),
        }
    }

    #[allow(dead_code)]
    pub async fn synthesize_streaming(
        &self,
        text: &str,
        cancel: CancellationToken,
    ) -> Result<TtsResult> {
        let t0 = Instant::now();
        let (req, cost_per_m_chars, _) = self.build_http_req(text, false, 24_000)?;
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

    #[test]
    fn flux_event_parser_handles_configure_and_turn_events() {
        let ev = parse_flux_event(
            r#"{"type":"ConfigureSuccess","eot_threshold":0.8,"eager_enabled":false}"#,
        )
        .unwrap();
        assert!(matches!(
            ev,
            FluxEvent::ConfigureSuccess {
                eot_threshold,
                eager_enabled: false
            } if (eot_threshold - 0.8).abs() < 1e-6
        ));
        let eager = parse_flux_event(
            r#"{"type":"TurnInfo","event":"EagerEndOfTurn","turn_index":3,"transcript":"Check auth"}"#,
        )
        .unwrap();
        assert!(matches!(
            eager,
            FluxEvent::EagerEndOfTurn { turn_index: 3, .. }
        ));
    }

    #[tokio::test]
    async fn deepgram_flux_and_nova3_ws_clients_roundtrip_on_loopback() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            // 1. Flux WS session
            let (sock, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(sock).await.unwrap();
            ws.send(Message::Text(r#"{"type":"Connected"}"#.into()))
                .await
                .unwrap();
            // Receive Configure
            let _ = ws.next().await;
            ws.send(Message::Text(
                r#"{"type":"ConfigureSuccess","eot_threshold":0.8,"eager_enabled":false}"#.into(),
            ))
            .await
            .unwrap();
            // Receive PCM16 chunk + KeepAlive
            let _ = ws.next().await;
            let _ = ws.next().await;
            ws.send(Message::Text(
                r#"{"type":"TurnInfo","event":"EndOfTurn","turn_index":1,"transcript":"Approve once"}"#
                    .into(),
            ))
            .await
            .unwrap();
            // 2. Nova-3 WS session
            let (sock2, _) = listener.accept().await.unwrap();
            let mut ws2 = tokio_tungstenite::accept_async(sock2).await.unwrap();
            let _ = ws2.next().await; // binary audio
            let _ = ws2.next().await; // Finalize
            ws2.send(Message::Text(
                r#"{"type":"Results","channel":{"alternatives":[{"transcript":"Check auth"}]}}"#
                    .into(),
            ))
            .await
            .unwrap();
        });

        let ws_base = format!("ws://{addr}");
        let mut flux = DeepgramFluxClient::connect(
            &ws_base,
            None,
            &["Auth Middleware".to_string()],
            0.75,
            Some(0.55),
            true,
        )
        .await
        .unwrap();
        let (eot, eager) = flux.configure(true, &[]).await.unwrap();
        assert!((eot - 0.8).abs() < 1e-6);
        assert!(!eager);
        flux.send_pcm16_chunk(&[0i16; 1_280]).await.unwrap();
        flux.send_keepalive().await.unwrap();
        assert_eq!(flux.audio_chunks_sent, 1);
        assert_eq!(flux.keepalives_sent, 1);
        let ev = flux
            .try_next_event(Duration::from_secs(2))
            .await
            .unwrap()
            .unwrap();
        assert!(matches!(ev, FluxEvent::EndOfTurn { turn_index: 1, .. }));
        flux.close().await;

        let mut nova = DeepgramNova3WsClient::connect(
            &ws_base,
            None,
            Some("en-IN"),
            &["Auth Middleware".to_string()],
            true,
        )
        .await
        .unwrap();
        let (tx, _ms) = nova.transcribe_streamed(&[0i16; 480]).await.unwrap();
        assert_eq!(tx, "Check auth");
        nova.close().await;
        server.await.unwrap();
    }

    #[test]
    fn groq_verbose_json_and_plain_sim_metadata_extraction() {
        let verbose = json!({
            "text": "  Check the auth thread  ",
            "duration": 2.4,
            "segments": [
                {"id": 0, "no_speech_prob": 0.10, "avg_logprob": -0.20},
                {"id": 1, "no_speech_prob": 0.30, "avg_logprob": -0.40}
            ]
        });
        let (text, nsp, lp) = parse_groq_metadata(&verbose);
        assert_eq!(text, "Check the auth thread");
        assert!((nsp.unwrap() - 0.20).abs() < 1e-5);
        assert!((lp.unwrap() - (-0.30)).abs() < 1e-5);

        let plain_sim = json!({ "text": "Approve once" });
        let (sim_text, sim_nsp, sim_lp) = parse_groq_metadata(&plain_sim);
        assert_eq!(sim_text, "Approve once");
        assert!(sim_nsp.is_none());
        assert!(sim_lp.is_none());
    }

    #[test]
    fn openrouter_verbose_json_and_plain_sim_metadata_extraction() {
        let verbose = json!({
            "text": "Run the CI build",
            "confidence": 0.94,
            "usage": { "cost": 0.00018 },
            "words": [
                {"word": "Run", "confidence": 0.97, "speaker": 0},
                {"word": "the", "confidence": 0.92, "speaker": 0},
                {"word": "CI", "confidence": 0.81, "speaker": 1},
                {"word": "build", "confidence": 0.95, "speaker": 0}
            ]
        });
        let parsed = parse_openrouter_metadata(&verbose, 145.0);
        assert_eq!(parsed.text, "Run the CI build");
        assert!((parsed.latency_ms - 145.0).abs() < 1e-6);
        assert!((parsed.cost_usd - 0.00018).abs() < 1e-8);
        assert!((parsed.confidence.unwrap() - 0.94).abs() < 1e-5);
        assert!((parsed.min_word_confidence.unwrap() - 0.81).abs() < 1e-5);
        assert_eq!(parsed.speaker_count, Some(2));
        assert!(parsed.no_speech_prob.is_none());
        assert!(parsed.avg_logprob.is_none());

        let plain_sim = json!({ "text": "List threads" });
        let sim = parse_openrouter_metadata(&plain_sim, 12.0);
        assert_eq!(sim.text, "List threads");
        assert_eq!(sim.cost_usd, 0.0);
        assert!(sim.confidence.is_none());
        assert!(sim.min_word_confidence.is_none());
        assert!(sim.speaker_count.is_none());
    }

    #[test]
    fn direct_deepgram_http_and_ws_metadata_extraction() {
        let http_body = json!({
            "metadata": { "duration": 1.8 },
            "results": {
                "channels": [{
                    "alternatives": [{
                        "transcript": "Check the frontend build",
                        "confidence": 0.96,
                        "words": [
                            {"word": "check", "confidence": 0.99, "speaker": 0},
                            {"word": "the", "confidence": 0.88, "speaker": 0},
                            {"word": "frontend", "confidence": 0.77, "speaker": 1},
                            {"word": "build", "confidence": 0.93, "speaker": 2}
                        ]
                    }]
                }]
            }
        });
        let (text, conf, min_wc, spk) = parse_deepgram_metadata(&http_body);
        assert_eq!(text, "Check the frontend build");
        assert!((conf.unwrap() - 0.96).abs() < 1e-5);
        assert!((min_wc.unwrap() - 0.77).abs() < 1e-5);
        assert_eq!(spk, Some(3));

        let ws_body = json!({
            "type": "Results",
            "channel": {
                "alternatives": [{
                    "transcript": "Approve once",
                    "confidence": 0.91,
                    "words": [
                        {"word": "approve", "confidence": 0.95},
                        {"word": "once", "confidence": 0.87}
                    ]
                }]
            }
        });
        let (ws_text, ws_conf, ws_min, ws_spk) = parse_deepgram_metadata(&ws_body);
        assert_eq!(ws_text, "Approve once");
        assert!((ws_conf.unwrap() - 0.91).abs() < 1e-5);
        assert!((ws_min.unwrap() - 0.87).abs() < 1e-5);
        assert!(ws_spk.is_none());

        let minimal = json!({
            "results": {
                "channels": [{
                    "alternatives": [{ "transcript": "Hello" }]
                }]
            }
        });
        let (min_text, min_conf, min_w, min_s) = parse_deepgram_metadata(&minimal);
        assert_eq!(min_text, "Hello");
        assert!(min_conf.is_none());
        assert!(min_w.is_none());
        assert!(min_s.is_none());
    }

    #[tokio::test]
    async fn openai_stt_roundtrip_on_loopback() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        async fn read_full_http_request(sock: &mut tokio::net::TcpStream) -> Vec<u8> {
            let mut buf = Vec::new();
            let mut tmp = [0u8; 4096];
            let mut header_end = None;
            let mut content_len = 0usize;
            loop {
                let n = sock.read(&mut tmp).await.unwrap();
                if n == 0 {
                    break;
                }
                buf.extend_from_slice(&tmp[..n]);
                if header_end.is_none()
                    && let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n")
                {
                    let end = pos + 4;
                    header_end = Some(end);
                    let hdr_str = String::from_utf8_lossy(&buf[..pos]);
                    for line in hdr_str.lines() {
                        if let Some((k, v)) = line.split_once(':')
                            && k.trim().eq_ignore_ascii_case("content-length")
                        {
                            content_len = v.trim().parse().unwrap_or(0);
                        }
                    }
                }
                if let Some(end) = header_end
                    && buf.len() >= end + content_len
                {
                    break;
                }
            }
            buf
        }

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            // 1. Production-style /audio/transcriptions request
            let (mut sock1, _) = listener.accept().await.unwrap();
            let raw1 = read_full_http_request(&mut sock1).await;
            let req1 = String::from_utf8_lossy(&raw1);
            assert!(
                req1.starts_with("POST /v1/audio/transcriptions HTTP/1.1\r\n"),
                "unexpected request line: {req1}"
            );
            assert!(
                req1.to_ascii_lowercase()
                    .contains("authorization: bearer sk-test-openai\r\n"),
                "missing bearer auth header"
            );
            assert!(req1.contains("name=\"file\"; filename=\"audio.wav\""));
            assert!(req1.contains("Content-Type: audio/wav"));
            assert!(req1.contains("RIFF"));
            assert!(req1.contains("name=\"model\"\r\n\r\ngpt-4o-mini-transcribe"));
            assert!(req1.contains("name=\"language\"\r\n\r\nen"));
            assert!(req1.contains("name=\"prompt\"\r\n\r\nAuth Middleware, deploy"));

            let body1 = r#"{"text":"  Check the deploy pipeline  "}"#;
            let resp1 = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body1.len(),
                body1
            );
            sock1.write_all(resp1.as_bytes()).await.unwrap();

            // 2. Simulator-mode /cloud-sim/openai/stt request with X-Sim-Transcript header
            let (mut sock2, _) = listener.accept().await.unwrap();
            let raw2 = read_full_http_request(&mut sock2).await;
            let req2 = String::from_utf8_lossy(&raw2);
            assert!(
                req2.starts_with("POST /cloud-sim/openai/stt HTTP/1.1\r\n"),
                "unexpected sim request line: {req2}"
            );
            assert!(
                req2.to_ascii_lowercase()
                    .contains("x-sim-transcript: approve once\r\n"),
                "missing X-Sim-Transcript header"
            );
            let body2 = r#"{"text":"Approve once"}"#;
            let resp2 = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body2.len(),
                body2
            );
            sock2.write_all(resp2.as_bytes()).await.unwrap();
        });

        let pcm = vec![120i16; 1600];
        let hotwords = vec!["Auth Middleware".to_string(), "deploy".to_string()];

        let prod_client = CloudSttClient::new(
            "openai".to_string(),
            None,
            Some("en".to_string()),
            Some(format!("http://{addr}/v1")),
            Some("sk-test-openai".to_string()),
            None,
        );
        let tr = prod_client
            .transcribe_detailed(&pcm, &hotwords, None)
            .await
            .unwrap();
        assert_eq!(tr.text, "Check the deploy pipeline");
        assert_eq!(tr.cost_usd, 0.0);

        let sim_client = CloudSttClient::new(
            "openai".to_string(),
            None,
            None,
            None,
            None,
            Some(format!("http://{addr}")),
        );
        let sim_tr = sim_client
            .transcribe_detailed(&pcm, &[], Some("Approve once"))
            .await
            .unwrap();
        assert_eq!(sim_tr.text, "Approve once");
        assert_eq!(sim_tr.cost_usd, 0.0);

        let missing_key_client = CloudSttClient::new(
            "openai".to_string(),
            None,
            None,
            Some(format!("http://{addr}/v1")),
            None,
            None,
        );
        let err = missing_key_client
            .transcribe_detailed(&pcm, &[], None)
            .await
            .unwrap_err();
        assert!(
            err.to_string().contains("Missing OPENAI_API_KEY"),
            "unexpected error: {err}"
        );

        server.await.unwrap();
    }

    async fn read_http_request(sock: &mut tokio::net::TcpStream) -> Vec<u8> {
        use tokio::io::AsyncReadExt;

        let mut buf = Vec::new();
        let mut tmp = [0u8; 4096];
        let mut header_end = None;
        let mut content_len = 0usize;
        loop {
            let n = sock.read(&mut tmp).await.unwrap();
            if n == 0 {
                break;
            }
            buf.extend_from_slice(&tmp[..n]);
            if header_end.is_none()
                && let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n")
            {
                let end = pos + 4;
                header_end = Some(end);
                let hdr_str = String::from_utf8_lossy(&buf[..pos]);
                for line in hdr_str.lines() {
                    if let Some((k, v)) = line.split_once(':')
                        && k.trim().eq_ignore_ascii_case("content-length")
                    {
                        content_len = v.trim().parse().unwrap_or(0);
                    }
                }
            }
            if let Some(end) = header_end
                && buf.len() >= end + content_len
            {
                break;
            }
        }
        buf
    }

    #[tokio::test]
    async fn groq_and_openai_normalize_bcp47_language_to_iso639() {
        use tokio::io::AsyncWriteExt;

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let mut captured = Vec::new();
            for _ in 0..4 {
                let (mut sock, _) = listener.accept().await.unwrap();
                let raw = read_http_request(&mut sock).await;
                captured.push(String::from_utf8_lossy(&raw).into_owned());
                let body = r#"{"text":"ok","duration":1.0}"#;
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                sock.write_all(resp.as_bytes()).await.unwrap();
            }
            captured
        });

        let pcm = vec![120i16; 1600];
        let cases = [
            ("groq", Some("en-IN"), "sk-groq"),
            ("groq", Some("multi"), "sk-groq"),
            ("openai", Some("en-IN"), "sk-openai"),
            ("openai", Some("auto"), "sk-openai"),
        ];
        for (provider, lang, key) in cases {
            let client = CloudSttClient::new(
                provider.to_string(),
                None,
                lang.map(str::to_string),
                Some(format!("http://{addr}/v1")),
                Some(key.to_string()),
                None,
            );
            let tr = client.transcribe_detailed(&pcm, &[], None).await.unwrap();
            assert_eq!(tr.text, "ok");
        }

        let captured = server.await.unwrap();
        assert!(
            captured[0].contains("name=\"language\"\r\n\r\nen\r\n"),
            "Groq must normalize en-IN to ISO-639-1 'en', got:\n{}",
            captured[0]
        );
        assert!(
            !captured[0].contains("en-IN"),
            "Groq request must not contain raw BCP-47 region tag 'en-IN'"
        );
        assert!(
            !captured[1].contains("name=\"language\""),
            "Groq must omit language for 'multi', got:\n{}",
            captured[1]
        );
        assert!(
            captured[2].contains("name=\"language\"\r\n\r\nen\r\n"),
            "OpenAI must normalize en-IN to ISO-639-1 'en', got:\n{}",
            captured[2]
        );
        assert!(
            !captured[3].contains("name=\"language\""),
            "OpenAI must omit language for 'auto', got:\n{}",
            captured[3]
        );
    }

    #[tokio::test]
    async fn cloud_stt_preserves_http_error_body_in_error() {
        use tokio::io::AsyncWriteExt;

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let _ = read_http_request(&mut sock).await;
            let body = r#"{"error":{"message":"unsupported language: en-IN","code":"invalid_language"}}"#;
            let resp = format!(
                "HTTP/1.1 400 Bad Request\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            sock.write_all(resp.as_bytes()).await.unwrap();
        });

        let pcm = vec![120i16; 1600];
        let client = CloudSttClient::new(
            "groq".to_string(),
            None,
            Some("en".to_string()),
            Some(format!("http://{addr}/v1")),
            Some("sk-groq".to_string()),
            None,
        );
        let err = client
            .transcribe_detailed(&pcm, &[], None)
            .await
            .unwrap_err()
            .to_string();
        server.await.unwrap();

        assert!(err.contains("400"), "expected status 400 in error: {err}");
        assert!(
            err.contains("unsupported language: en-IN"),
            "expected response body in error: {err}"
        );
    }
}
