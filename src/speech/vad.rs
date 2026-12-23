use crate::speech::load_session;
use anyhow::Result;
use ort::session::Session;
use ort::value::Tensor;
use std::collections::VecDeque;
use std::path::Path;

const SILERO_CHUNK: usize = 512;
const SILERO_CTX: usize = 64;

/// In-process Silero VAD v6 over 16 kHz PCM16 frames using a strict 512-sample FIFO buffer
/// (zero overlap double-feeding across 480-sample 30 ms frames).
pub struct SileroVad {
    session: Session,
    state: Vec<f32>,
    context: [f32; SILERO_CTX],
    fifo: VecDeque<f32>,
    last_prob: f32,
}

impl SileroVad {
    pub fn load(model_path: &Path) -> Result<Self> {
        let session = load_session(model_path, 2)?;
        Ok(Self {
            session,
            state: vec![0.0f32; 2 * 128],
            context: [0.0f32; SILERO_CTX],
            fifo: VecDeque::with_capacity(SILERO_CHUNK * 2),
            last_prob: 0.0,
        })
    }

    pub fn reset(&mut self) {
        self.state.fill(0.0);
        self.context.fill(0.0);
        self.fifo.clear();
        self.last_prob = 0.0;
    }

    pub fn process_frame_30ms(&mut self, frame_i16: &[i16]) -> Result<f32> {
        for &s in frame_i16 {
            self.fifo.push_back(s as f32 / 32768.0);
        }

        let mut ran = false;
        let mut max_prob = 0.0f32;
        while self.fifo.len() >= SILERO_CHUNK {
            ran = true;
            let mut window = [0.0f32; SILERO_CHUNK];
            for slot in &mut window {
                *slot = self.fifo.pop_front().unwrap_or(0.0);
            }

            let mut input_576 = Vec::with_capacity(SILERO_CTX + SILERO_CHUNK);
            input_576.extend_from_slice(&self.context);
            input_576.extend_from_slice(&window);
            self.context
                .copy_from_slice(&window[SILERO_CHUNK - SILERO_CTX..]);

            let inp_tensor = Tensor::<f32>::from_array(([1usize, 576], input_576))?;
            let state_tensor = Tensor::<f32>::from_array(([2usize, 1, 128], self.state.clone()))?;
            let sr_tensor = Tensor::<i64>::from_array(([] as [usize; 0], vec![16_000i64]))?;

            let outputs = self.session.run(ort::inputs![
                "input" => inp_tensor,
                "state" => state_tensor,
                "sr" => sr_tensor,
            ])?;

            let (_, out_slice) = outputs["output"].try_extract_tensor::<f32>()?;
            let p = out_slice.first().copied().unwrap_or(0.0);
            if p > max_prob {
                max_prob = p;
            }

            let (_, new_state) = outputs["stateN"].try_extract_tensor::<f32>()?;
            if new_state.len() == self.state.len() {
                self.state.copy_from_slice(new_state);
            }
        }

        if ran {
            self.last_prob = max_prob;
        }
        Ok(self.last_prob)
    }
}
