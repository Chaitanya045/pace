pub mod cloud;
pub mod stt;
pub mod t3_audio_cpp;
pub mod tts;
pub mod turn;
pub mod vad;

use anyhow::{Result, anyhow};
use ort::environment::Environment;
use ort::session::{Session, builder::GraphOptimizationLevel};
use serde::Serialize;
use std::path::Path;
use std::sync::OnceLock;

static ORT_ENV: OnceLock<Environment> = OnceLock::new();
static ORT_DEVICE: OnceLock<OrtDeviceInfo> = OnceLock::new();

#[derive(Debug, Clone, Serialize)]
pub struct OrtDeviceInfo {
    pub requested: String,
    pub actual: String,
    pub fallback_reason: Option<String>,
}

pub fn init_ort(dylib_path: &Path, requested_device: &str) -> Result<OrtDeviceInfo> {
    if let Some(info) = ORT_DEVICE.get() {
        return Ok(info.clone());
    }
    let env = ort::init_from(dylib_path)
        .map_err(|e| anyhow!("ort::init_from failed: {e}"))?
        .build()
        .map_err(|e| anyhow!("ort::Environment build failed: {e}"))?;
    let _ = ORT_ENV.set(env);

    // This binary uses load-dynamic CPU execution unless CUDA EP support is compiled and loaded.
    let info = if requested_device.eq_ignore_ascii_case("cpu") {
        OrtDeviceInfo {
            requested: requested_device.to_string(),
            actual: "cpu".to_string(),
            fallback_reason: None,
        }
    } else {
        OrtDeviceInfo {
            requested: requested_device.to_string(),
            actual: "cpu".to_string(),
            fallback_reason: Some(format!(
                "Execution provider '{requested_device}' is not enabled in this build; using CPUExecutionProvider"
            )),
        }
    };
    let _ = ORT_DEVICE.set(info.clone());
    Ok(info)
}

pub fn load_session(model_path: &Path, intra_threads: usize) -> Result<Session> {
    let env = ORT_ENV
        .get()
        .ok_or_else(|| anyhow!("ORT environment not initialized"))?;
    let mut builder = Session::builder(env)
        .map_err(|e| anyhow!("Session::builder failed: {e}"))?
        .with_optimization_level(GraphOptimizationLevel::All)
        .map_err(|e| anyhow!("with_optimization_level failed: {e}"))?
        .with_intra_threads(intra_threads)
        .map_err(|e| anyhow!("with_intra_threads failed: {e}"))?;
    builder
        .commit_from_file(model_path)
        .map_err(|e| anyhow!("Failed to load ONNX model {}: {e}", model_path.display()))
}

pub fn read_process_peak_rss_mb(pid: u32) -> f64 {
    #[cfg(target_os = "linux")]
    {
        let path = format!("/proc/{pid}/status");
        if let Ok(raw) = std::fs::read_to_string(path) {
            for line in raw.lines() {
                if let Some(rest) = line.strip_prefix("VmHWM:") {
                    let kb: f64 = rest
                        .split_whitespace()
                        .next()
                        .and_then(|s| s.parse().ok())
                        .unwrap_or(0.0);
                    return kb / 1024.0;
                }
            }
        }
        0.0
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = pid;
        0.0
    }
}
