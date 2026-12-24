pub mod discord_dave;
pub mod sip_rtp;

use crate::audio::WavAudio;
use anyhow::Result;
use std::path::Path;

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
