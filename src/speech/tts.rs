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

#[derive(Debug, Clone)]
pub struct TtsResult {
    pub audio_bytes: Vec<u8>,
    pub first_byte_ms: f64,
    pub total_ms: f64,
    pub cancelled: bool,
    pub cloud_cost_usd: f64,
}

struct ChildState {
    child: Child,
    port: u16,
    restart_count: u32,
    peak_rss_mb: f64,
}

impl Drop for ChildState {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Crash-restarting supervisor around Kyutai Pocket TTS v4.0.1 streaming server.
pub struct PocketTtsServer {
    bin_path: PathBuf,
    hf_home: PathBuf,
    language: String,
    client: Client,
    state: Mutex<ChildState>,
}

impl PocketTtsServer {
    pub async fn start(bin_path: &Path, hf_home: &Path, language: &str) -> Result<Self> {
        let client = Client::builder().timeout(Duration::from_secs(30)).build()?;
        let (child, port) = spawn_and_wait(&client, bin_path, hf_home, language).await?;
        let rss = read_process_peak_rss_mb(child.id());
        Ok(Self {
            bin_path: bin_path.to_path_buf(),
            hf_home: hf_home.to_path_buf(),
            language: language.to_string(),
            client,
            state: Mutex::new(ChildState {
                child,
                port,
                restart_count: 0,
                peak_rss_mb: rss,
            }),
        })
    }

    pub async fn peak_rss_mb(&self) -> f64 {
        let mut st = self.state.lock().await;
        let cur = read_process_peak_rss_mb(st.child.id());
        if cur > st.peak_rss_mb {
            st.peak_rss_mb = cur;
        }
        st.peak_rss_mb
    }

    pub async fn restart_count(&self) -> u32 {
        self.state.lock().await.restart_count
    }

    async fn ensure_alive_port(&self, force_restart: bool) -> Result<u16> {
        let mut st = self.state.lock().await;
        let exited = st.child.try_wait().ok().flatten().is_some();
        if force_restart || exited {
            let cur_rss = read_process_peak_rss_mb(st.child.id());
            if cur_rss > st.peak_rss_mb {
                st.peak_rss_mb = cur_rss;
            }
            let _ = st.child.kill();
            let _ = st.child.wait();
            let (child, port) =
                spawn_and_wait(&self.client, &self.bin_path, &self.hf_home, &self.language).await?;
            st.child = child;
            st.port = port;
            st.restart_count += 1;
        }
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
            match self.stream_once(port, text, cancel.clone()).await {
                Ok(res) => return Ok(res),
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

    async fn stream_once(
        &self,
        port: u16,
        text: &str,
        cancel: CancellationToken,
    ) -> Result<TtsResult> {
        let t0 = Instant::now();
        let url = format!("http://127.0.0.1:{port}/tts");
        let form = multipart::Form::new().text("text", text.to_string());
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
            r = self.client.post(&url).multipart(form).send() => r?.error_for_status()?
        };

        let mut stream = resp.bytes_stream();
        let mut audio = Vec::with_capacity(65_536);
        let mut first_pcm_ms: Option<f64> = None;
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

async fn spawn_and_wait(
    client: &Client,
    bin_path: &Path,
    hf_home: &Path,
    language: &str,
) -> Result<(Child, u16)> {
    let listener = TcpListener::bind("127.0.0.1:0")?;
    let port = listener.local_addr()?.port();
    drop(listener);

    let mut child = Command::new(bin_path)
        .args([
            "serve",
            "--host",
            "127.0.0.1",
            "--port",
            &port.to_string(),
            "--language",
            language,
            "--quantize",
        ])
        .env("HF_HOME", hf_home)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .with_context(|| format!("Failed to spawn pocket-tts at {}", bin_path.display()))?;

    let health_url = format!("http://127.0.0.1:{port}/health");
    let has_cached_weights = hf_home
        .read_dir()
        .ok()
        .and_then(|mut entries| entries.next())
        .is_some();
    let timeout_secs = if has_cached_weights { 20 } else { 90 };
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
