use crate::speech::pcm_pipe::{PcmPipeWriter, StreamingWavUnpacker};
use crate::speech::read_process_peak_rss_mb;
use anyhow::{Context, Result, bail};
use futures_util::StreamExt;
use reqwest::{Client, multipart};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};
use tokio::sync::Mutex;
use tokio_util::sync::CancellationToken;

#[allow(dead_code)]
#[derive(Debug, Clone)]
pub struct TtsResult {
    pub audio_bytes: Vec<u8>,
    pub first_byte_ms: f64,
    pub total_ms: f64,
    pub cancelled: bool,
    pub cloud_cost_usd: f64,
}

#[allow(dead_code)]
#[derive(Debug, Clone, Default)]
pub struct TtsStreamStats {
    pub sample_rate: u32,
    pub first_byte_ms: f64,
    pub total_ms: f64,
    pub pcm_bytes_pushed: usize,
    pub cancelled: bool,
    pub cloud_cost_usd: f64,
}

fn is_forbidden_pocket_voice(voice: &str) -> bool {
    let low = voice.to_ascii_lowercase();
    low.contains("cosette") || low.contains("jean")
}

struct ChildState {
    child: Option<Child>,
    port: u16,
    restart_count: u32,
    peak_rss_mb: f64,
    last_used: Instant,
}

impl Drop for ChildState {
    fn drop(&mut self) {
        if let Some(mut c) = self.child.take() {
            let _ = c.kill();
            let _ = c.wait();
        }
    }
}

/// Crash-restarting, idle-reaping supervisor around Kyutai Pocket TTS streaming server.
/// Always launches with `MALLOC_ARENA_MAX=2` to prevent glibc multi-arena RSS growth (~-340 MB).
pub struct PocketTtsServer {
    bin_path: PathBuf,
    hf_home: PathBuf,
    models_dir: PathBuf,
    language: String,
    voice: Option<String>,
    client: Client,
    state: Mutex<ChildState>,
}

impl PocketTtsServer {
    pub async fn start(
        bin_path: &Path,
        hf_home: &Path,
        language: &str,
        voice: Option<&str>,
    ) -> Result<Self> {
        if let Some(v) = voice
            && is_forbidden_pocket_voice(v)
        {
            bail!(
                "Pocket TTS voice '{v}' is CC-BY-NC-4.0 (non-commercial) and blocked; choose michael, eve, jane, anna, or charles."
            );
        }
        let models_dir = hf_home
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_else(|| PathBuf::from("."));
        let client = Client::builder().timeout(Duration::from_secs(60)).build()?;
        let (child, port) =
            spawn_and_wait(&client, bin_path, hf_home, &models_dir, language, voice).await?;
        let rss = read_process_peak_rss_mb(child.id());
        Ok(Self {
            bin_path: bin_path.to_path_buf(),
            hf_home: hf_home.to_path_buf(),
            models_dir,
            language: language.to_string(),
            voice: voice.map(str::to_string),
            client,
            state: Mutex::new(ChildState {
                child: Some(child),
                port,
                restart_count: 0,
                peak_rss_mb: rss,
                last_used: Instant::now(),
            }),
        })
    }

    pub async fn peak_rss_mb(&self) -> f64 {
        let mut st = self.state.lock().await;
        if let Some(c) = &st.child {
            let cur = read_process_peak_rss_mb(c.id());
            if cur > st.peak_rss_mb {
                st.peak_rss_mb = cur;
            }
        }
        st.peak_rss_mb
    }

    pub async fn restart_count(&self) -> u32 {
        self.state.lock().await.restart_count
    }

    /// Reaps the local `pocket-tts` sidecar after `max_idle` to free host RAM between walks.
    pub async fn reap_if_idle(&self, max_idle: Duration) -> bool {
        let mut st = self.state.lock().await;
        if st.child.is_some() && st.last_used.elapsed() >= max_idle {
            if let Some(mut c) = st.child.take() {
                let cur = read_process_peak_rss_mb(c.id());
                if cur > st.peak_rss_mb {
                    st.peak_rss_mb = cur;
                }
                let _ = c.kill();
                let _ = c.wait();
            }
            return true;
        }
        false
    }

    async fn ensure_alive_port(&self, force_restart: bool) -> Result<u16> {
        let mut st = self.state.lock().await;
        let exited = match st.child.as_mut() {
            Some(c) => c.try_wait().ok().flatten().is_some(),
            None => true,
        };
        if force_restart || exited {
            if let Some(mut c) = st.child.take() {
                let cur_rss = read_process_peak_rss_mb(c.id());
                if cur_rss > st.peak_rss_mb {
                    st.peak_rss_mb = cur_rss;
                }
                let _ = c.kill();
                let _ = c.wait();
            }
            let (child, port) = spawn_and_wait(
                &self.client,
                &self.bin_path,
                &self.hf_home,
                &self.models_dir,
                &self.language,
                self.voice.as_deref(),
            )
            .await?;
            st.child = Some(child);
            st.port = port;
            if !exited || force_restart {
                st.restart_count += 1;
            }
        }
        st.last_used = Instant::now();
        Ok(st.port)
    }

    pub async fn synthesize_streaming(
        &self,
        text: &str,
        cancel: CancellationToken,
    ) -> Result<TtsResult> {
        let mut last_err = None;
        for attempt in 0..2 {
            let port = self.ensure_alive_port(attempt > 0).await?;
            match self.stream_once(port, text, None, cancel.clone()).await {
                Ok((res, _)) => return Ok(res),
                Err(e) => {
                    if cancel.is_cancelled() {
                        return Ok(TtsResult {
                            audio_bytes: Vec::new(),
                            first_byte_ms: 0.0,
                            total_ms: 0.0,
                            cancelled: true,
                            cloud_cost_usd: 0.0,
                        });
                    }
                    last_err = Some(e);
                }
            }
        }
        Err(last_err.unwrap_or_else(|| anyhow::anyhow!("Pocket TTS failed after restart")))
    }

    /// Streams HTTP chunked WAV directly through `StreamingWavUnpacker` into `writer`
    /// with cancel-aware backpressure (zero full-WAV buffering!).
    pub async fn synthesize_into_pipe(
        &self,
        text: &str,
        writer: &PcmPipeWriter,
        cancel: CancellationToken,
    ) -> Result<TtsStreamStats> {
        let mut last_err = None;
        for attempt in 0..2 {
            let port = self.ensure_alive_port(attempt > 0).await?;
            match self
                .stream_once(port, text, Some(writer), cancel.clone())
                .await
            {
                Ok((_, stats)) => return Ok(stats),
                Err(e) => {
                    if cancel.is_cancelled() {
                        return Ok(TtsStreamStats {
                            sample_rate: 24_000,
                            cancelled: true,
                            ..Default::default()
                        });
                    }
                    last_err = Some(e);
                }
            }
        }
        Err(last_err.unwrap_or_else(|| anyhow::anyhow!("Pocket TTS stream failed after restart")))
    }

    async fn stream_once(
        &self,
        port: u16,
        text: &str,
        pipe: Option<&PcmPipeWriter>,
        cancel: CancellationToken,
    ) -> Result<(TtsResult, TtsStreamStats)> {
        let t0 = Instant::now();
        let url = format!("http://127.0.0.1:{port}/tts");
        let form = multipart::Form::new().text("text", text.to_string());
        let resp = tokio::select! {
            biased;
            _ = cancel.cancelled() => {
                let dt = t0.elapsed().as_secs_f64() * 1000.0;
                return Ok((
                    TtsResult {
                        audio_bytes: Vec::new(),
                        first_byte_ms: dt,
                        total_ms: dt,
                        cancelled: true,
                        cloud_cost_usd: 0.0,
                    },
                    TtsStreamStats {
                        sample_rate: 24_000,
                        first_byte_ms: dt,
                        total_ms: dt,
                        cancelled: true,
                        ..Default::default()
                    },
                ));
            }
            r = self.client.post(&url).multipart(form).send() => r?.error_for_status()?
        };

        let mut stream = resp.bytes_stream();
        let mut unpacker = StreamingWavUnpacker::new(24_000);
        let mut audio = if pipe.is_none() {
            Vec::with_capacity(65_536)
        } else {
            Vec::new()
        };
        let mut first_pcm_ms: Option<f64> = None;
        let mut cancelled = false;
        let mut pcm_bytes_pushed = 0usize;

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
                            if pipe.is_none() {
                                audio.extend_from_slice(&chunk);
                                if first_pcm_ms.is_none() && audio.len() > 44 {
                                    first_pcm_ms = Some(t0.elapsed().as_secs_f64() * 1000.0);
                                }
                            } else if let Some(w) = pipe {
                                let mut pcm_buf = Vec::new();
                                unpacker.feed(&chunk, |pcm| pcm_buf.extend_from_slice(pcm));
                                if !pcm_buf.is_empty() {
                                    if first_pcm_ms.is_none() {
                                        first_pcm_ms = Some(t0.elapsed().as_secs_f64() * 1000.0);
                                    }
                                    pcm_bytes_pushed += pcm_buf.len();
                                    if !w.push_pcm16_le_backpressured(&pcm_buf).await {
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
        let fb = first_pcm_ms.unwrap_or(total_ms);
        Ok((
            TtsResult {
                audio_bytes: audio,
                first_byte_ms: fb,
                total_ms,
                cancelled,
                cloud_cost_usd: 0.0,
            },
            TtsStreamStats {
                sample_rate: unpacker.sample_rate,
                first_byte_ms: fb,
                total_ms,
                pcm_bytes_pushed,
                cancelled,
                cloud_cost_usd: 0.0,
            },
        ))
    }
}

fn resolve_pocket_args(
    models_dir: &Path,
    language: &str,
    voice: Option<&str>,
) -> (Vec<String>, String) {
    let mut args = Vec::new();
    let wanted_voice = voice
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("michael");

    let pocket_dir = models_dir.join("pocket-tts");
    let wer_rl_yaml = pocket_dir.join("english_2026-10_wer_rl.yaml");
    let voice_path = pocket_dir
        .join("voices")
        .join(format!("{wanted_voice}.safetensors"));
    let eve_path = pocket_dir.join("voices").join("eve.safetensors");

    if (language == "english_2026-10_wer_rl" || language.ends_with(".yaml"))
        && wer_rl_yaml.is_file()
    {
        let cfg_path = if language.ends_with(".yaml") && Path::new(language).is_file() {
            PathBuf::from(language)
        } else {
            wer_rl_yaml
        };
        args.push("--config".to_string());
        args.push(cfg_path.to_string_lossy().into_owned());
        if voice_path.is_file() {
            args.push("--default-voice".to_string());
            args.push(voice_path.to_string_lossy().into_owned());
            return (args, wanted_voice.to_string());
        } else if eve_path.is_file() {
            args.push("--default-voice".to_string());
            args.push(eve_path.to_string_lossy().into_owned());
            return (args, "eve".to_string());
        }
        return (args, wanted_voice.to_string());
    }

    let fallback_lang = if language == "english_2026-10_wer_rl" {
        "english"
    } else {
        language
    };
    args.push("--language".to_string());
    args.push(fallback_lang.to_string());
    if voice.is_some() {
        args.push("--default-voice".to_string());
        args.push(wanted_voice.to_string());
    }
    (args, wanted_voice.to_string())
}

async fn spawn_and_wait(
    client: &Client,
    bin_path: &Path,
    hf_home: &Path,
    models_dir: &Path,
    language: &str,
    voice: Option<&str>,
) -> Result<(Child, u16)> {
    let listener = TcpListener::bind("127.0.0.1:0")?;
    let port = listener.local_addr()?.port();
    drop(listener);

    let (mode_args, _resolved_voice) = resolve_pocket_args(models_dir, language, voice);
    let mut cmd = Command::new(bin_path);
    cmd.args(["serve", "--host", "127.0.0.1", "--port", &port.to_string()])
        .args(&mode_args)
        .arg("--quantize")
        .env("HF_HOME", hf_home)
        // Verified Review 1 fix: cuts pocket-tts 10-utterance steady RSS from 737 MB -> 397 MB.
        .env("MALLOC_ARENA_MAX", "2")
        .stdout(Stdio::null())
        .stderr(Stdio::null());

    let mut child = cmd
        .spawn()
        .with_context(|| format!("Failed to spawn pocket-tts at {}", bin_path.display()))?;

    let health_url = format!("http://127.0.0.1:{port}/health");
    let has_cached_weights = hf_home
        .read_dir()
        .ok()
        .and_then(|mut entries| entries.next())
        .is_some();
    let timeout_secs = if has_cached_weights { 25 } else { 90 };
    let deadline = Instant::now() + Duration::from_secs(timeout_secs);
    loop {
        if let Some(status) = child.try_wait()? {
            bail!("pocket-tts exited early with status {status}");
        }
        if let Ok(r) = client.get(&health_url).send().await
            && r.status().is_success()
        {
            return Ok((child, port));
        }
        if Instant::now() > deadline {
            let _ = child.kill();
            let _ = child.wait();
            bail!("Timed out waiting for pocket-tts serve on port {port}");
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// External Apache-2.0 Gradium Phonon 31M Q8 (`ptts`) sidecar client.
/// Never embeds `xn`/`ptts` with `-C target-cpu=native` into the portable `pace` binary;
/// checks AVX2+FMA at runtime before launching the prebuilt `ptts` binary.
pub struct PhononTtsSidecar {
    bin_path: PathBuf,
    model_path: PathBuf,
    voice_path: PathBuf,
}

impl PhononTtsSidecar {
    pub fn new(bin_dir: &Path, models_dir: &Path, voice: Option<&str>) -> Result<Self> {
        #[cfg(target_arch = "x86_64")]
        {
            if !(std::arch::is_x86_feature_detected!("avx2")
                && std::arch::is_x86_feature_detected!("fma"))
            {
                bail!(
                    "Gradium Phonon 31M sidecar requires AVX2 and FMA on x86_64; use Pocket TTS or cloud TTS on this CPU."
                );
            }
        }
        let chosen_voice = voice
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("Easton");
        let bin_path = bin_dir.join("ptts");
        if !bin_path.is_file() {
            bail!(
                "Gradium Phonon sidecar binary missing at {}; install prebuilt x86-64-v3 `ptts` or choose Pocket/cloud TTS.",
                bin_path.display()
            );
        }
        let model_path = models_dir.join("phonon-31m-en").join("model.q8.gguf");
        if model_path
            .to_string_lossy()
            .to_ascii_lowercase()
            .contains("40m")
        {
            bail!("phonon-40m-* models are CC-BY-NC-4.0 and blocked; use phonon-31m-en.");
        }
        if !model_path.is_file() {
            bail!(
                "Phonon 31M Q8 weights missing at {}; run `pace setup --preset local-phonon`.",
                model_path.display()
            );
        }
        let voice_path = models_dir
            .join("phonon-voices")
            .join(format!("{chosen_voice}.safetensors"));
        if !voice_path.is_file() {
            bail!(
                "Phonon voice embedding missing at {}; choose Easton or Zoey after downloading phonon-voices.",
                voice_path.display()
            );
        }
        Ok(Self {
            bin_path,
            model_path,
            voice_path,
        })
    }

    pub async fn synthesize_into_pipe(
        &self,
        text: &str,
        writer: &PcmPipeWriter,
        cancel: CancellationToken,
    ) -> Result<TtsStreamStats> {
        let t0 = Instant::now();
        let out_wav =
            std::env::temp_dir().join(format!("pace-phonon-{}.wav", uuid::Uuid::new_v4()));
        let mut child = tokio::process::Command::new(&self.bin_path)
            .args(["--model"])
            .arg(&self.model_path)
            .args(["--voice"])
            .arg(&self.voice_path)
            .args(["--output"])
            .arg(&out_wav)
            .args(["--lang", "en", text])
            .env("MALLOC_ARENA_MAX", "2")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .with_context(|| format!("Failed to spawn ptts at {}", self.bin_path.display()))?;

        let status = tokio::select! {
            biased;
            _ = cancel.cancelled() => {
                let _ = child.kill().await;
                let _ = std::fs::remove_file(&out_wav);
                return Ok(TtsStreamStats {
                    sample_rate: 24_000,
                    cancelled: true,
                    total_ms: t0.elapsed().as_secs_f64() * 1000.0,
                    ..Default::default()
                });
            }
            s = child.wait() => s?
        };
        if !status.success() {
            let _ = std::fs::remove_file(&out_wav);
            bail!("ptts exited with status {status}");
        }
        let wav_bytes = std::fs::read(&out_wav)?;
        let _ = std::fs::remove_file(&out_wav);
        let mut unpacker = StreamingWavUnpacker::new(24_000);
        let mut pcm = Vec::new();
        unpacker.feed(&wav_bytes, |chunk| pcm.extend_from_slice(chunk));
        let first_byte_ms = t0.elapsed().as_secs_f64() * 1000.0;
        let ok = writer.push_pcm16_le_backpressured(&pcm).await;
        Ok(TtsStreamStats {
            sample_rate: unpacker.sample_rate,
            first_byte_ms,
            total_ms: t0.elapsed().as_secs_f64() * 1000.0,
            pcm_bytes_pushed: pcm.len(),
            cancelled: !ok,
            cloud_cost_usd: 0.0,
        })
    }

    #[allow(dead_code)]
    pub async fn synthesize_streaming(
        &self,
        text: &str,
        cancel: CancellationToken,
    ) -> Result<TtsResult> {
        let t0 = Instant::now();
        let out_wav =
            std::env::temp_dir().join(format!("pace-phonon-{}.wav", uuid::Uuid::new_v4()));
        let mut child = tokio::process::Command::new(&self.bin_path)
            .args(["--model"])
            .arg(&self.model_path)
            .args(["--voice"])
            .arg(&self.voice_path)
            .args(["--output"])
            .arg(&out_wav)
            .args(["--lang", "en", text])
            .env("MALLOC_ARENA_MAX", "2")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .with_context(|| format!("Failed to spawn ptts at {}", self.bin_path.display()))?;

        let status = tokio::select! {
            biased;
            _ = cancel.cancelled() => {
                let _ = child.kill().await;
                let _ = std::fs::remove_file(&out_wav);
                return Ok(TtsResult {
                    audio_bytes: Vec::new(),
                    first_byte_ms: 0.0,
                    total_ms: t0.elapsed().as_secs_f64() * 1000.0,
                    cancelled: true,
                    cloud_cost_usd: 0.0,
                });
            }
            s = child.wait() => s?
        };
        if !status.success() {
            let _ = std::fs::remove_file(&out_wav);
            bail!("ptts exited with status {status}");
        }
        let wav_bytes = std::fs::read(&out_wav)?;
        let _ = std::fs::remove_file(&out_wav);
        let dt = t0.elapsed().as_secs_f64() * 1000.0;
        Ok(TtsResult {
            audio_bytes: wav_bytes,
            first_byte_ms: dt,
            total_ms: dt,
            cancelled: false,
            cloud_cost_usd: 0.0,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn blocks_cc_by_nc_pocket_voices() {
        assert!(is_forbidden_pocket_voice("cosette"));
        assert!(is_forbidden_pocket_voice("Jean"));
        assert!(!is_forbidden_pocket_voice("michael"));
        assert!(!is_forbidden_pocket_voice("eve"));
    }
}
