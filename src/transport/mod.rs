pub mod discord_dave;
pub mod sip_rtp;

use crate::audio::WavAudio;
use anyhow::Result;
use async_trait::async_trait;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};
use tokio::sync::oneshot;
use tokio_util::sync::CancellationToken;

/// Handle representing an active streaming audio playback that supports instant barge-in.
pub struct PlaybackHandle {
    cancel: CancellationToken,
    aborted: Arc<AtomicBool>,
    done_rx: oneshot::Receiver<Instant>,
}

impl PlaybackHandle {
    pub fn cancel(&self) {
        self.aborted.store(true, Ordering::SeqCst);
        self.cancel.cancel();
    }

    pub async fn wait_stopped(self) -> Instant {
        self.done_rx.await.unwrap_or_else(|_| Instant::now())
    }
}

/// Unified AudioTransport trait implemented by simulator, SIP/RTP, and future Discord transports.
#[async_trait]
pub trait AudioTransport: Send + Sync {
    async fn start_playback(
        &self,
        audio_bytes: Vec<u8>,
        cancel: CancellationToken,
    ) -> PlaybackHandle;
}

pub struct SimPcmTransport;

impl SimPcmTransport {
    pub fn new() -> Self {
        Self
    }

    pub fn load_fixture_frames(&self, path: &Path) -> Result<Vec<Vec<i16>>> {
        let wav = WavAudio::load_pcm16(path)?;
        if wav.sample_rate != crate::audio::SAMPLE_RATE {
            anyhow::bail!(
                "Expected {} Hz WAV fixture, got {} Hz ({})",
                crate::audio::SAMPLE_RATE,
                wav.sample_rate,
                path.display()
            );
        }
        Ok(wav.frames_30ms())
    }
}

#[async_trait]
impl AudioTransport for SimPcmTransport {
    async fn start_playback(
        &self,
        audio_bytes: Vec<u8>,
        cancel: CancellationToken,
    ) -> PlaybackHandle {
        let aborted = Arc::new(AtomicBool::new(false));
        let aborted_bg = aborted.clone();
        let cancel_bg = cancel.clone();
        let (done_tx, done_rx) = oneshot::channel();
        let total = audio_bytes.len().max(48_000);

        tokio::spawn(async move {
            let chunk_interval = Duration::from_millis(20);
            let mut played = 0usize;
            while played < total {
                tokio::select! {
                    biased;
                    _ = cancel_bg.cancelled() => {
                        aborted_bg.store(true, Ordering::SeqCst);
                        let _ = done_tx.send(Instant::now());
                        return;
                    }
                    _ = tokio::time::sleep(chunk_interval) => {
                        played += 960;
                    }
                }
            }
            let _ = done_tx.send(Instant::now());
        });

        PlaybackHandle {
            cancel,
            aborted,
            done_rx,
        }
    }
}
