use crate::audio::{SAMPLE_RATE, pcm16_to_le_bytes};
use crate::speech::tts::TtsResult;
use anyhow::{Context, Result, bail};
use futures_util::StreamExt;
use reqwest::Client;
use serde_json::{Value, json};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};
use tokio::sync::Mutex;
use tokio_util::sync::CancellationToken;

/// Adapter for T3 Code's native audio.cpp HTTP endpoints using 30-bit LE header framing
/// and a single-slot busy lock queue.
pub struct T3AudioCppAdapter {
    base_url: String,
    token: Option<String>,
    client: Client,
    busy_lock: Mutex<()>,
    waiting: AtomicUsize,
    max_queue_depth: AtomicUsize,
    busy_retries: AtomicUsize,
}

impl T3AudioCppAdapter {
    pub fn new(base_url: String, token: Option<String>) -> Self {
        Self {
            base_url: base_url.trim_end_matches('/').to_string(),
            token,
            client: Client::builder()
                .timeout(Duration::from_secs(30))
                .build()
                .unwrap_or_else(|_| Client::new()),
            busy_lock: Mutex::new(()),
            waiting: AtomicUsize::new(0),
            max_queue_depth: AtomicUsize::new(0),
            busy_retries: AtomicUsize::new(0),
        }
    }

    pub fn encode_transcribe_payload(opts: &Value, pcm16_bytes: &[u8]) -> Result<Vec<u8>> {
        let json_bytes = serde_json::to_vec(opts)?;
        if json_bytes.len() > 0x3FFF_FFFF {
            bail!("audio.cpp JSON options exceed 30-bit length prefix");
        }
        let len_prefix = ((json_bytes.len() as u32) & 0x3FFF_FFFF).to_le_bytes();
        let mut out = Vec::with_capacity(4 + json_bytes.len() + pcm16_bytes.len());
        out.extend_from_slice(&len_prefix);
        out.extend_from_slice(&json_bytes);
        out.extend_from_slice(pcm16_bytes);
        Ok(out)
    }

    pub fn queue_stats(&self) -> (usize, usize) {
        (
            self.max_queue_depth.load(Ordering::Relaxed),
            self.busy_retries.load(Ordering::Relaxed),
        )
    }

    pub async fn probe_status(&self) -> Result<(u16, Value)> {
        let mut req = self
            .client
            .get(format!("{}/api/voice/status", self.base_url));
        if let Some(tok) = &self.token {
            req = req.bearer_auth(tok);
        }
        let resp = req.send().await?;
        let status = resp.status().as_u16();
        let body = resp.json::<Value>().await.unwrap_or(json!({}));
        Ok((status, body))
    }

    pub async fn transcribe(
        &self,
        pcm16: &[i16],
        sim_hint: Option<&str>,
    ) -> Result<(String, f64, f64)> {
        let t0 = Instant::now();
        let cur = self.waiting.fetch_add(1, Ordering::Relaxed) + 1;
        self.max_queue_depth.fetch_max(cur, Ordering::Relaxed);
        let _guard = self.busy_lock.lock().await;
        let res = self.transcribe_locked(t0, pcm16, sim_hint).await;
        self.waiting.fetch_sub(1, Ordering::Relaxed);
        res
    }

    async fn transcribe_locked(
        &self,
        t0: Instant,
        pcm16: &[i16],
        sim_hint: Option<&str>,
    ) -> Result<(String, f64, f64)> {
        let mut opts = json!({
            "sampleRate": SAMPLE_RATE,
            "channels": 1,
            "format": "pcm_s16le",
        });
        if let Some(hint) = sim_hint {
            opts["mockText"] = json!(hint);
        }
        let body = Self::encode_transcribe_payload(&opts, &pcm16_to_le_bytes(pcm16))?;

        for attempt in 0..4u64 {
            let mut req = self
                .client
                .post(format!("{}/api/voice/transcribe", self.base_url))
                .header("Content-Type", "application/octet-stream")
                .body(body.clone());
            if let Some(tok) = &self.token {
                req = req.bearer_auth(tok);
            }
            let resp = req.send().await?;
            if matches!(resp.status().as_u16(), 409 | 429 | 503) {
                self.busy_retries.fetch_add(1, Ordering::Relaxed);
                tokio::time::sleep(Duration::from_millis(50 * (attempt + 1))).await;
                continue;
            }
            let data: Value = resp.error_for_status()?.json().await?;
            let text = data["text"].as_str().unwrap_or("").to_string();
            return Ok((text, t0.elapsed().as_secs_f64() * 1000.0, 0.0));
        }
        bail!("T3 audio.cpp transcribe stayed busy after retries")
    }

    pub async fn synthesize_streaming(
        &self,
        text: &str,
        cancel: CancellationToken,
    ) -> Result<TtsResult> {
        let t0 = Instant::now();
        let cur = self.waiting.fetch_add(1, Ordering::Relaxed) + 1;
        self.max_queue_depth.fetch_max(cur, Ordering::Relaxed);
        let _guard = self.busy_lock.lock().await;
        let res = self.synthesize_locked(t0, text, cancel).await;
        self.waiting.fetch_sub(1, Ordering::Relaxed);
        res
    }

    async fn synthesize_locked(
        &self,
        t0: Instant,
        text: &str,
        cancel: CancellationToken,
    ) -> Result<TtsResult> {
        let mut token = String::new();
        for attempt in 0..4u64 {
            let mut req = self
                .client
                .post(format!(
                    "{}/api/voice/synthesis/local/stream",
                    self.base_url
                ))
                .json(&json!({ "text": text }));
            if let Some(tok) = &self.token {
                req = req.bearer_auth(tok);
            }
            let resp = req.send().await?;
            if matches!(resp.status().as_u16(), 409 | 429 | 503) {
                self.busy_retries.fetch_add(1, Ordering::Relaxed);
                tokio::time::sleep(Duration::from_millis(50 * (attempt + 1))).await;
                continue;
            }
            let data: Value = resp.error_for_status()?.json().await?;
            token = data["token"]
                .as_str()
                .context("Missing token in T3 audio.cpp synthesis response")?
                .to_string();
            break;
        }
        if token.is_empty() {
            bail!("T3 audio.cpp synthesis stayed busy after retries");
        }

        let mut req = self
            .client
            .get(format!("{}/api/voice/synthesis/audio", self.base_url))
            .query(&[("token", token.as_str())]);
        if let Some(tok) = &self.token {
            req = req.bearer_auth(tok);
        }

        let resp = tokio::select! {
            biased;
            _ = cancel.cancelled() => {
                let dt = t0.elapsed().as_secs_f64() * 1000.0;
                return Ok(TtsResult {
                    audio_bytes: Vec::new(),
                    first_byte_ms: dt,
                    total_ms: dt,
                    cancelled: true,
                    cloud_cost_usd: 0.0,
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
            cloud_cost_usd: 0.0,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encode_transcribe_payload_writes_30bit_le_prefix() {
        let payload =
            T3AudioCppAdapter::encode_transcribe_payload(&json!({"a": 1}), &[1, 2, 3, 4]).unwrap();
        let len = u32::from_le_bytes([payload[0], payload[1], payload[2], payload[3]]) as usize;
        assert_eq!(len, r#"{"a":1}"#.len());
        assert_eq!(&payload[4..4 + len], br#"{"a":1}"#);
        assert_eq!(&payload[4 + len..], &[1, 2, 3, 4]);
    }
}
