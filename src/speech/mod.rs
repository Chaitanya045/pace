pub mod backchannel;
pub mod chunker;
pub mod cloud;
pub mod ddsd;
pub mod kws;
pub mod moonshine_v2;
pub mod normalizer;
pub mod pcm_pipe;
pub mod speaker;
pub mod stt;
pub mod t3_audio_cpp;
pub mod tts;
pub mod turn;
pub mod vad;

/// Speaker verification verdict shared between local voiceprint verification (`speaker`)
/// and pre-dispatch intentionality gating (`ddsd`).
#[allow(dead_code)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SpeakerVerdict {
    VerifiedOwner,
    Uncertain,
    RejectedBystander,
    Unenrolled,
}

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

pub fn ort_dylib_filename() -> &'static str {
    if cfg!(target_os = "macos") {
        "libonnxruntime.dylib"
    } else if cfg!(target_os = "windows") {
        "onnxruntime.dll"
    } else {
        "libonnxruntime.so"
    }
}

pub fn init_ort(dylib_path: &Path, requested_device: &str) -> Result<OrtDeviceInfo> {
    if let Some(info) = ORT_DEVICE.get() {
        return Ok(info.clone());
    }
    if let Some(minor) = ort::util::probe(dylib_path) {
        if minor < 21 {
            return Err(anyhow!(
                "ONNX Runtime at {} reports version 1.{minor}, but PACE requires >= 1.21 (api-21)",
                dylib_path.display()
            ));
        }
    } else if !dylib_path.is_file() {
        return Err(anyhow!(
            "ONNX Runtime library not found at {}; run `pace setup` to download it",
            dylib_path.display()
        ));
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

pub fn load_ort_flatbuffer_session(model_path: &Path, intra_threads: usize) -> Result<Session> {
    let env = ORT_ENV
        .get()
        .ok_or_else(|| anyhow!("ORT environment not initialized"))?;
    let mut builder = Session::builder(env)
        .map_err(|e| anyhow!("Session::builder failed: {e}"))?
        .with_optimization_level(GraphOptimizationLevel::Level2)
        .map_err(|e| anyhow!("with_optimization_level failed: {e}"))?
        .with_intra_threads(intra_threads)
        .map_err(|e| anyhow!("with_intra_threads failed: {e}"))?
        .with_memory_pattern(false)
        .map_err(|e| anyhow!("with_memory_pattern failed: {e}"))?
        .with_config_entry("session.load_model_format", "ORT")
        .map_err(|e| anyhow!("session.load_model_format failed: {e}"))?
        .with_config_entry("session.disable_prepacking", "1")
        .map_err(|e| anyhow!("session.disable_prepacking failed: {e}"))?;
    builder
        .commit_from_file(model_path)
        .map_err(|e| anyhow!("Failed to load ORT model {}: {e}", model_path.display()))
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
