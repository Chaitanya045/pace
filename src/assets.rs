//! XDG path defaults, atomic `0600` secret writes, pinned asset manifest, and resumable
//! SHA-256-verified downloader for ONNX Runtime, Kyutai Pocket TTS v4.0.1, VAD/Turn, and local STT.

use anyhow::{Context, Result, bail};
use bzip2_rs::DecoderReader;
use directories::BaseDirs;
use flate2::read::GzDecoder;
use futures_util::StreamExt;
use indicatif::{ProgressBar, ProgressStyle};
use reqwest::{Client, StatusCode};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashMap};
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tar::Archive;

#[derive(Debug, Clone)]
pub struct AssetSpec {
    pub id: &'static str,
    pub url: &'static str,
    pub sha256: Option<&'static str>,
    pub dest_rel: &'static str,
    pub archive_member_suffix: Option<&'static str>,
    pub executable: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct ManifestLock {
    pub assets: BTreeMap<String, LockedAsset>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LockedAsset {
    pub url: String,
    pub sha256: String,
    pub bytes: u64,
    pub path: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct DownloadProgressEvent {
    pub asset_id: String,
    pub stage: String,
    pub bytes_done: u64,
    pub bytes_total: Option<u64>,
}

pub type ProgressCallback = Arc<dyn Fn(DownloadProgressEvent) + Send + Sync>;

#[derive(Debug, Clone, Serialize)]
pub struct AssetReadiness {
    pub ort_dylib: bool,
    pub silero_vad: bool,
    pub smart_turn: bool,
    pub campplus: bool,
    pub backchannel: bool,
    pub gtcrn_simple: bool,
    pub kws_zh_en: bool,
    pub moonshine_v2_small: bool,
    pub moonshine_tiny: bool,
    pub parakeet_v2: bool,
    pub cohere_nano: bool,
    pub pocket_tts: bool,
    pub phonon_31m: bool,
}

const KWS_ZH_EN_FILES: [&str; 5] = [
    "encoder-epoch-13-avg-2-chunk-8-left-64.int8.onnx",
    "decoder-epoch-13-avg-2-chunk-8-left-64.onnx",
    "joiner-epoch-13-avg-2-chunk-8-left-64.int8.onnx",
    "tokens.txt",
    "en.phone",
];

pub fn default_config_dir() -> PathBuf {
    if let Ok(xdg) = std::env::var("XDG_CONFIG_HOME")
        && !xdg.is_empty()
    {
        return PathBuf::from(xdg).join("pace");
    }
    if let Some(base) = BaseDirs::new() {
        return base.home_dir().join(".config").join("pace");
    }
    PathBuf::from(".config/pace")
}

pub fn default_data_dir() -> PathBuf {
    if let Ok(xdg) = std::env::var("XDG_DATA_HOME")
        && !xdg.is_empty()
    {
        return PathBuf::from(xdg).join("pace");
    }
    if let Some(base) = BaseDirs::new() {
        return base.home_dir().join(".local").join("share").join("pace");
    }
    PathBuf::from(".local/share/pace")
}

pub fn default_config_path() -> PathBuf {
    default_config_dir().join("pace.json")
}

pub fn default_secrets_path() -> PathBuf {
    default_config_dir().join("secrets.json")
}

pub fn default_voiceprint_path() -> PathBuf {
    default_config_dir().join("voiceprint.json")
}

/// Writes raw bytes atomically with Unix `0600` permissions before writing any payload.
pub fn write_bytes_0600(path: &Path, body: &[u8]) -> Result<()> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent)?;
    }
    let mut tmp_name = path
        .file_name()
        .map(|n| n.to_os_string())
        .unwrap_or_else(|| std::ffi::OsString::from("file"));
    tmp_name.push(format!(".{}.part", uuid::Uuid::new_v4().simple()));
    let tmp = path.with_file_name(tmp_name);

    struct TempCleanup<'a> {
        path: &'a Path,
        armed: bool,
    }
    impl Drop for TempCleanup<'_> {
        fn drop(&mut self) {
            if self.armed {
                let _ = fs::remove_file(self.path);
            }
        }
    }

    let mut cleanup = TempCleanup {
        path: &tmp,
        armed: false,
    };
    {
        let mut opts = OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let mut f = opts
            .open(&tmp)
            .with_context(|| format!("Failed to create 0600 file {}", tmp.display()))?;
        cleanup.armed = true;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            f.set_permissions(fs::Permissions::from_mode(0o600))?;
        }
        f.write_all(body)?;
        f.flush()?;
        f.sync_all()?;
    }
    fs::rename(&tmp, path)
        .with_context(|| format!("Failed to move {} to {}", tmp.display(), path.display()))?;
    cleanup.armed = false;
    Ok(())
}

/// Writes a JSON secret map atomically with Unix `0600` permissions before writing any bytes.
pub fn write_secrets_0600(path: &Path, secrets: &HashMap<String, String>) -> Result<()> {
    let body = serde_json::to_vec_pretty(secrets)?;
    write_bytes_0600(path, &body)
}

/// Resolves the Silero VAD ONNX path, preferring v6.3 opset-15 (`silero_vad_16k_op15.onnx`)
/// with fallback to legacy `silero_vad.onnx`.
pub fn resolve_silero_vad_path(models_dir: &Path) -> PathBuf {
    let op15 = models_dir.join("silero_vad_16k_op15.onnx");
    if op15.is_file() {
        return op15;
    }
    let legacy = models_dir.join("silero_vad.onnx");
    if legacy.is_file() {
        return legacy;
    }
    op15
}

/// Returns the pinned intentional-voice ONNX models (CAM++ speaker verification,
/// backchannel detector, and GTCRN streaming denoiser).
pub fn intentional_voice_assets() -> Vec<AssetSpec> {
    vec![
        AssetSpec {
            id: "campplus-sv-en",
            url: "https://github.com/k2-fsa/sherpa-onnx/releases/download/speaker-recongition-models/3dspeaker_speech_campplus_sv_en_voxceleb_16k.onnx",
            sha256: Some("98daf9bcf1c8abf3db374fec4c27a5eda7c58705bb3f180d057b085a72a88bb5"),
            dest_rel: "models/3dspeaker_speech_campplus_sv_en_voxceleb_16k.onnx",
            archive_member_suffix: None,
            executable: false,
        },
        AssetSpec {
            id: "backchannel-fp32",
            url: "https://huggingface.co/pipecat-ai/backchannel-detector/resolve/4896f4774cdf1a9c5b581b0cd4a0c4000e8bb854/backchannel-fp32.onnx",
            sha256: Some("3e5d47740e5f75211cc78c5df701be9afe7b76c4115144212a18598766909240"),
            dest_rel: "models/backchannel-fp32.onnx",
            archive_member_suffix: None,
            executable: false,
        },
        AssetSpec {
            id: "gtcrn-simple",
            url: "https://github.com/k2-fsa/sherpa-onnx/releases/download/speech-enhancement-models/gtcrn_simple.onnx",
            sha256: Some("e77603ac0c23dac3227dd2d7135b3a585cbee2679048aecfa886657d3ae1b534"),
            dest_rel: "models/gtcrn_simple.onnx",
            archive_member_suffix: None,
            executable: false,
        },
    ]
}

/// Returns the pinned archive spec for the streaming Zipformer zh-en 3M keyword spotter (`chunk-8`).
pub fn kws_zh_en_archive_spec() -> AssetSpec {
    AssetSpec {
        id: "kws-zh-en-3m",
        url: "https://github.com/k2-fsa/sherpa-onnx/releases/download/kws-models/sherpa-onnx-kws-zipformer-zh-en-3M-2025-12-20.tar.bz2",
        sha256: Some("68447f4fbc67e70eee3a93961f36e81e98f47aef73ce7e7ca00885c6cd3616a6"),
        dest_rel: "models/kws-zh-en-3m/encoder-epoch-13-avg-2-chunk-8-left-64.int8.onnx",
        archive_member_suffix: None,
        executable: false,
    }
}

/// Returns the platform-matched pinned asset manifest for the requested speech configuration.
/// Hybrid/Cloud presets skip heavy local STT weights automatically.
pub fn assets_for_mode(stt_mode: &str, stt_provider: &str, tts_mode: &str) -> Vec<AssetSpec> {
    let mut specs = Vec::new();
    // Silero VAD v6.3 + Smart Turn v3.2 run locally on ORT in every mode for zero-cost silence gating.
    if let Some(ort) = ort_asset_for_host() {
        specs.push(ort);
    }
    specs.push(AssetSpec {
        id: "silero-vad-v6.3-op15",
        url: "https://raw.githubusercontent.com/snakers4/silero-vad/v6.3/src/silero_vad/data/silero_vad_16k_op15.onnx",
        sha256: Some("59892301a48e373121ff29ef512598b4e5ff7ebba1a461e05d490fb3c21b354b"),
        dest_rel: "models/silero_vad_16k_op15.onnx",
        archive_member_suffix: None,
        executable: false,
    });
    specs.push(AssetSpec {
        id: "smart-turn-v3.2",
        url: "https://huggingface.co/pipecat-ai/smart-turn-v3/resolve/main/smart-turn-v3.2-cpu.onnx",
        sha256: Some("2bb026316b14a660486a75b1733cd3fbab8c2fd0314dc9af7be49f8cca967e4f"),
        dest_rel: "models/smart-turn-v3.2-cpu.onnx",
        archive_member_suffix: None,
        executable: false,
    });
    specs.extend(intentional_voice_assets());

    if tts_mode == "local"
        && let Some(pocket) = pocket_tts_asset_for_host()
    {
        specs.push(pocket);
        specs.extend([
            AssetSpec {
                id: "pocket-tts-wer-rl-yaml",
                url: "https://raw.githubusercontent.com/kyutai-labs/pocket-tts/main/pocket_tts/config/english_2026-10_wer_rl.yaml",
                sha256: Some("59b3c4d58316dfaf688a4e8279b76b31e4958ac862a7061b02a9ddac3e80b03b"),
                dest_rel: "models/pocket-tts/english_2026-10_wer_rl.yaml",
                archive_member_suffix: None,
                executable: false,
            },
            AssetSpec {
                id: "pocket-tts-voice-michael",
                url: "https://huggingface.co/kyutai/pocket-tts-without-voice-cloning/resolve/0fc18535ef60b43603130f82832a2b6dbbe6b04b/languages/english_2026-10_wer_rl/embeddings/michael.safetensors",
                sha256: Some("20d3b5fc0ed11e35ac5e5bda0bfcf9f0881a2a8f1a16387165acc10494d87612"),
                dest_rel: "models/pocket-tts/voices/michael.safetensors",
                archive_member_suffix: None,
                executable: false,
            },
            AssetSpec {
                id: "pocket-tts-voice-eve",
                url: "https://huggingface.co/kyutai/pocket-tts-without-voice-cloning/resolve/0fc18535ef60b43603130f82832a2b6dbbe6b04b/languages/english_2026-10_wer_rl/embeddings/eve.safetensors",
                sha256: Some("27f7bec5353e802a6530131418d8dd9bbaf4b512bdbee901d75fd2e8d5741e77"),
                dest_rel: "models/pocket-tts/voices/eve.safetensors",
                archive_member_suffix: None,
                executable: false,
            },
        ]);
    }

    if stt_mode == "local" {
        match stt_provider {
            "moonshine-v2" | "moonshine-v2-small" => {
                specs.extend([
                    AssetSpec {
                        id: "moonshine-v2-small-adapter",
                        url: "https://huggingface.co/moonshine-ai/moonshine-voice-assets/resolve/main/model/small-streaming-en/quantized_26_11_07/adapter.ort",
                        sha256: Some("100d4806a3ba19b739fa9ae5c952e4d5267983090eea4a085e08d3e0bfd6875b"),
                        dest_rel: "models/moonshine-v2-small/adapter.ort",
                        archive_member_suffix: None,
                        executable: false,
                    },
                    AssetSpec {
                        id: "moonshine-v2-small-cross-kv",
                        url: "https://huggingface.co/moonshine-ai/moonshine-voice-assets/resolve/main/model/small-streaming-en/quantized_26_11_07/cross_kv.ort",
                        sha256: Some("aa0ed033b7065ef744c36dce00228c708b43f2f2410e8ec782a960105c8595f7"),
                        dest_rel: "models/moonshine-v2-small/cross_kv.ort",
                        archive_member_suffix: None,
                        executable: false,
                    },
                    AssetSpec {
                        id: "moonshine-v2-small-decoder-kv",
                        url: "https://huggingface.co/moonshine-ai/moonshine-voice-assets/resolve/main/model/small-streaming-en/quantized_26_11_07/decoder_kv.ort",
                        sha256: Some("e4fae3869851b861177b5e1619c77ec9262365b2747ec322298d11753e88b38d"),
                        dest_rel: "models/moonshine-v2-small/decoder_kv.ort",
                        archive_member_suffix: None,
                        executable: false,
                    },
                    AssetSpec {
                        id: "moonshine-v2-small-encoder",
                        url: "https://huggingface.co/moonshine-ai/moonshine-voice-assets/resolve/main/model/small-streaming-en/quantized_26_11_07/encoder.ort",
                        sha256: Some("3d8f4b778135111f5c7653a7cc258e5809ef9fa9124bc85c03598c251460d012"),
                        dest_rel: "models/moonshine-v2-small/encoder.ort",
                        archive_member_suffix: None,
                        executable: false,
                    },
                    AssetSpec {
                        id: "moonshine-v2-small-frontend-model",
                        url: "https://huggingface.co/moonshine-ai/moonshine-voice-assets/resolve/main/model/small-streaming-en/quantized_26_11_07/frontend.model.ort",
                        sha256: Some("4a8d5ef7e99a5e3011dbf09ffac4176056587f2aec20f885d606b9f55fbed408"),
                        dest_rel: "models/moonshine-v2-small/frontend.model.ort",
                        archive_member_suffix: None,
                        executable: false,
                    },
                    AssetSpec {
                        id: "moonshine-v2-small-frontend-weights",
                        url: "https://huggingface.co/moonshine-ai/moonshine-voice-assets/resolve/main/model/small-streaming-en/quantized_26_11_07/frontend.weights.ort",
                        sha256: Some("5379f3dfebe849c6cbacf84f0aa7441956f9572efe1720d44aa267e7dff93056"),
                        dest_rel: "models/moonshine-v2-small/frontend.weights.ort",
                        archive_member_suffix: None,
                        executable: false,
                    },
                    AssetSpec {
                        id: "moonshine-v2-small-config",
                        url: "https://huggingface.co/moonshine-ai/moonshine-voice-assets/resolve/main/model/small-streaming-en/quantized_26_11_07/streaming_config.json",
                        sha256: Some("26f02b6afb22d60871a5efd85c3d38e569cc0ddb6c5eb6e93d3260152ae8a47a"),
                        dest_rel: "models/moonshine-v2-small/streaming_config.json",
                        archive_member_suffix: None,
                        executable: false,
                    },
                    AssetSpec {
                        id: "moonshine-v2-small-tokenizer",
                        url: "https://huggingface.co/moonshine-ai/moonshine-voice-assets/resolve/main/model/small-streaming-en/quantized_26_11_07/tokenizer.bin",
                        sha256: Some("6884b35fd6377d4c4d32336a0bc152f36b64d1e45b6503683cdc238250a8472d"),
                        dest_rel: "models/moonshine-v2-small/tokenizer.bin",
                        archive_member_suffix: None,
                        executable: false,
                    },
                ]);
            }
            "parakeet" | "parakeet-v2" => {
                specs.extend([
                    AssetSpec {
                        id: "parakeet-v2-config",
                        url: "https://huggingface.co/istupakov/parakeet-tdt-0.6b-v2-onnx/resolve/13288b3/config.json",
                        sha256: None,
                        dest_rel: "models/parakeet-tdt-0.6b-v2-int8/config.json",
                        archive_member_suffix: None,
                        executable: false,
                    },
                    AssetSpec {
                        id: "parakeet-v2-vocab",
                        url: "https://huggingface.co/istupakov/parakeet-tdt-0.6b-v2-onnx/resolve/13288b3/vocab.txt",
                        sha256: None,
                        dest_rel: "models/parakeet-tdt-0.6b-v2-int8/vocab.txt",
                        archive_member_suffix: None,
                        executable: false,
                    },
                    AssetSpec {
                        id: "parakeet-v2-nemo128",
                        url: "https://huggingface.co/istupakov/parakeet-tdt-0.6b-v2-onnx/resolve/13288b3/nemo128.onnx",
                        sha256: None,
                        dest_rel: "models/parakeet-tdt-0.6b-v2-int8/nemo128.onnx",
                        archive_member_suffix: None,
                        executable: false,
                    },
                    AssetSpec {
                        id: "parakeet-v2-encoder",
                        url: "https://huggingface.co/istupakov/parakeet-tdt-0.6b-v2-onnx/resolve/13288b3/encoder-model.int8.onnx",
                        sha256: None,
                        dest_rel: "models/parakeet-tdt-0.6b-v2-int8/encoder-model.int8.onnx",
                        archive_member_suffix: None,
                        executable: false,
                    },
                    AssetSpec {
                        id: "parakeet-v2-decoder-joint",
                        url: "https://huggingface.co/istupakov/parakeet-tdt-0.6b-v2-onnx/resolve/13288b3/decoder_joint-model.int8.onnx",
                        sha256: None,
                        dest_rel: "models/parakeet-tdt-0.6b-v2-int8/decoder_joint-model.int8.onnx",
                        archive_member_suffix: None,
                        executable: false,
                    },
                ]);
            }
            "cohere" | "cohere-nano" => {
                // Note: Cohere Nano ONNX repo relies on shared nemo128.onnx from parakeet-v2@13288b3.
                specs.extend([
                    AssetSpec {
                        id: "cohere-nano-nemo128",
                        url: "https://huggingface.co/istupakov/parakeet-tdt-0.6b-v2-onnx/resolve/13288b3/nemo128.onnx",
                        sha256: None,
                        dest_rel: "models/cohere-transcribe-2.0-nano-int8/nemo128.onnx",
                        archive_member_suffix: None,
                        executable: false,
                    },
                    AssetSpec {
                        id: "cohere-nano-config",
                        url: "https://huggingface.co/istupakov/cohere-transcribe-2.0-nano-onnx/resolve/f9ea586/config.json",
                        sha256: None,
                        dest_rel: "models/cohere-transcribe-2.0-nano-int8/config.json",
                        archive_member_suffix: None,
                        executable: false,
                    },
                    AssetSpec {
                        id: "cohere-nano-vocab",
                        url: "https://huggingface.co/istupakov/cohere-transcribe-2.0-nano-onnx/resolve/f9ea586/vocab.txt",
                        sha256: None,
                        dest_rel: "models/cohere-transcribe-2.0-nano-int8/vocab.txt",
                        archive_member_suffix: None,
                        executable: false,
                    },
                    AssetSpec {
                        id: "cohere-nano-encoder",
                        url: "https://huggingface.co/istupakov/cohere-transcribe-2.0-nano-onnx/resolve/f9ea586/encoder-model.int8.onnx",
                        sha256: None,
                        dest_rel: "models/cohere-transcribe-2.0-nano-int8/encoder-model.int8.onnx",
                        archive_member_suffix: None,
                        executable: false,
                    },
                    AssetSpec {
                        id: "cohere-nano-decoder",
                        url: "https://huggingface.co/istupakov/cohere-transcribe-2.0-nano-onnx/resolve/f9ea586/decoder-model.int8.onnx",
                        sha256: None,
                        dest_rel: "models/cohere-transcribe-2.0-nano-int8/decoder-model.int8.onnx",
                        archive_member_suffix: None,
                        executable: false,
                    },
                ]);
            }
            _ => {}
        }
    }

    specs
}

/// Optional Apache-2.0 Gradium Phonon 31M Q8 weights & US voices (`Easton`, `Zoey`).
/// Only offered on x86_64 CPUs reporting AVX2+FMA at runtime (or non-x86 hosts).
#[allow(dead_code)]
pub fn phonon_31m_assets_if_supported() -> Vec<AssetSpec> {
    #[cfg(target_arch = "x86_64")]
    if !(std::arch::is_x86_feature_detected!("avx2") && std::arch::is_x86_feature_detected!("fma"))
    {
        return Vec::new();
    }
    vec![
        AssetSpec {
            id: "phonon-31m-en-q8",
            url: "https://huggingface.co/gradium/phonon-31m-en/resolve/main/model.q8.gguf",
            sha256: None,
            dest_rel: "models/phonon-31m-en/model.q8.gguf",
            archive_member_suffix: None,
            executable: false,
        },
        AssetSpec {
            id: "phonon-voice-easton",
            url: "https://huggingface.co/gradium/phonon-voices/resolve/main/voices/LMDIYE0Oa377Qh6Z.safetensors",
            sha256: None,
            dest_rel: "models/phonon-voices/Easton.safetensors",
            archive_member_suffix: None,
            executable: false,
        },
        AssetSpec {
            id: "phonon-voice-zoey",
            url: "https://huggingface.co/gradium/phonon-voices/resolve/main/voices/NbpkqMVS3CJeq2j8.safetensors",
            sha256: None,
            dest_rel: "models/phonon-voices/Zoey.safetensors",
            archive_member_suffix: None,
            executable: false,
        },
    ]
}

fn ort_asset_for_host() -> Option<AssetSpec> {
    let dest = if cfg!(target_os = "macos") {
        "lib/libonnxruntime.dylib"
    } else if cfg!(target_os = "linux") {
        "lib/libonnxruntime.so"
    } else {
        return None;
    };
    if cfg!(all(target_os = "linux", target_arch = "x86_64")) {
        Some(AssetSpec {
            id: "onnxruntime-1.24.1",
            url: "https://github.com/microsoft/onnxruntime/releases/download/v1.24.1/onnxruntime-linux-x64-1.24.1.tgz",
            sha256: Some("9142552248b735920f9390027e4512a2cacf8946a1ffcbe9071a5c210531026f"),
            dest_rel: dest,
            archive_member_suffix: Some("/lib/libonnxruntime.so.1.24.1"),
            executable: false,
        })
    } else if cfg!(all(target_os = "linux", target_arch = "aarch64")) {
        Some(AssetSpec {
            id: "onnxruntime-1.24.1",
            url: "https://github.com/microsoft/onnxruntime/releases/download/v1.24.1/onnxruntime-linux-aarch64-1.24.1.tgz",
            sha256: Some("0f56edd68f7602df790b68b874a46b115add037e88385c6c842bb763b39b9f89"),
            dest_rel: dest,
            archive_member_suffix: Some("/lib/libonnxruntime.so.1.24.1"),
            executable: false,
        })
    } else if cfg!(all(target_os = "macos", target_arch = "aarch64")) {
        Some(AssetSpec {
            id: "onnxruntime-1.24.1",
            url: "https://github.com/microsoft/onnxruntime/releases/download/v1.24.1/onnxruntime-osx-arm64-1.24.1.tgz",
            sha256: Some("c2969315cd9ce0f5fa04f6b53ff72cb92f87f7dcf38e88cacfa40c8f983fbba9"),
            dest_rel: dest,
            archive_member_suffix: Some("/lib/libonnxruntime.1.24.1.dylib"),
            executable: false,
        })
    } else {
        None
    }
}

fn pocket_tts_asset_for_host() -> Option<AssetSpec> {
    // Note: inside Kyutai release tag v4.0.1, archives carry 3.3.0 in their filenames.
    if cfg!(all(target_os = "linux", target_arch = "x86_64")) {
        Some(AssetSpec {
            id: "pocket-tts-v4.0.1",
            url: "https://github.com/kyutai-labs/pocket-tts/releases/download/v4.0.1/pocket-tts-3.3.0-x86_64-unknown-linux-gnu.tar.gz",
            sha256: Some("9abff0aa138a804e44052952d8c3bdaae247fb267ca8f4b83fe178897d1a0559"),
            dest_rel: "bin/pocket-tts",
            archive_member_suffix: Some("/pocket-tts"),
            executable: true,
        })
    } else if cfg!(all(target_os = "linux", target_arch = "aarch64")) {
        Some(AssetSpec {
            id: "pocket-tts-v4.0.1",
            url: "https://github.com/kyutai-labs/pocket-tts/releases/download/v4.0.1/pocket-tts-3.3.0-aarch64-unknown-linux-gnu.tar.gz",
            sha256: Some("2b9a727bffd86ea6d73370d675cbd91a7db118f11b7f5a60343c2d5da12b187a"),
            dest_rel: "bin/pocket-tts",
            archive_member_suffix: Some("/pocket-tts"),
            executable: true,
        })
    } else if cfg!(all(target_os = "macos", target_arch = "aarch64")) {
        Some(AssetSpec {
            id: "pocket-tts-v4.0.1",
            url: "https://github.com/kyutai-labs/pocket-tts/releases/download/v4.0.1/pocket-tts-3.3.0-aarch64-apple-darwin.tar.gz",
            sha256: Some("ee9ca6c7c000ee72c5846e3a8ba01d08f56636d94a614d2259c3f12b8fd69afa"),
            dest_rel: "bin/pocket-tts",
            archive_member_suffix: Some("/pocket-tts"),
            executable: true,
        })
    } else if cfg!(all(target_os = "macos", target_arch = "x86_64")) {
        Some(AssetSpec {
            id: "pocket-tts-v4.0.1",
            url: "https://github.com/kyutai-labs/pocket-tts/releases/download/v4.0.1/pocket-tts-3.3.0-x86_64-apple-darwin.tar.gz",
            sha256: Some("f04baa94d4fc47a689cc9f11ca2b0ba869dc002f9e78e15d387c6ecaeb1d654b"),
            dest_rel: "bin/pocket-tts",
            archive_member_suffix: Some("/pocket-tts"),
            executable: true,
        })
    } else {
        None
    }
}

pub fn sha256_file_hex(path: &Path) -> Result<(String, u64)> {
    let mut f = File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    let mut total = 0u64;
    loop {
        let n = f.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
        total += n as u64;
    }
    Ok((hex_lower(&hasher.finalize()), total))
}

fn hex_lower(bytes: &[u8]) -> String {
    let mut s = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        use std::fmt::Write;
        let _ = write!(s, "{b:02x}");
    }
    s
}

pub fn verify_and_extract_targz_member(
    archive_path: &Path,
    member_suffix: &str,
    dest_path: &Path,
    executable: bool,
) -> Result<()> {
    let f = File::open(archive_path)?;
    let dec = GzDecoder::new(f);
    let mut archive = Archive::new(dec);
    let mut found = false;

    if let Some(parent) = dest_path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent)?;
    }

    for entry in archive.entries()? {
        let mut entry = entry?;
        if !entry.header().entry_type().is_file() {
            continue;
        }
        let path_str = entry.path()?.to_string_lossy().to_string();
        if path_str.ends_with(member_suffix) || path_str == member_suffix.trim_start_matches('/') {
            let tmp = dest_path.with_extension("extract.part");
            let mut out = File::create(&tmp)?;
            std::io::copy(&mut entry, &mut out)?;
            out.flush()?;
            drop(out);
            #[cfg(unix)]
            if executable {
                use std::os::unix::fs::PermissionsExt;
                fs::set_permissions(&tmp, fs::Permissions::from_mode(0o755))?;
            }
            fs::rename(&tmp, dest_path)?;
            found = true;
            break;
        }
    }
    let _ = executable;
    if !found {
        bail!(
            "Member matching '{member_suffix}' not found inside {}",
            archive_path.display()
        );
    }
    Ok(())
}

/// Extracts named regular-file members from a `.tar.bz2` archive into caller-supplied destinations.
/// Rejects path traversal / absolute paths, skips non-regular files (symlinks, dirs), writes via
/// atomic `.extract.part` -> rename, and errors if any requested member is missing.
pub fn verify_and_extract_tarbz2_members(
    archive_path: &Path,
    members: &[(&str, PathBuf)],
) -> Result<()> {
    let f = File::open(archive_path)
        .with_context(|| format!("Failed to open archive {}", archive_path.display()))?;
    let dec = DecoderReader::new(f);
    let mut archive = Archive::new(dec);
    let mut found = vec![false; members.len()];

    for entry in archive.entries()? {
        let mut entry = entry?;
        let entry_path = entry.path()?.into_owned();
        if entry_path.is_absolute()
            || entry_path.components().any(|c| {
                matches!(
                    c,
                    Component::ParentDir | Component::RootDir | Component::Prefix(_)
                )
            })
        {
            bail!(
                "Refusing archive entry with unsafe path '{}' inside {}",
                entry_path.display(),
                archive_path.display()
            );
        }
        if !entry.header().entry_type().is_file() {
            continue;
        }
        let path_str = entry_path.to_string_lossy().replace('\\', "/");
        for (idx, (suffix, dest_path)) in members.iter().enumerate() {
            if found[idx] {
                continue;
            }
            let clean_suffix = suffix.trim_start_matches('/');
            if path_str == clean_suffix || path_str.ends_with(&format!("/{clean_suffix}")) {
                if let Some(parent) = dest_path.parent()
                    && !parent.as_os_str().is_empty()
                {
                    fs::create_dir_all(parent)?;
                }
                let mut tmp_name = dest_path
                    .file_name()
                    .map(|n| n.to_os_string())
                    .unwrap_or_else(|| std::ffi::OsString::from("member"));
                tmp_name.push(".extract.part");
                let tmp = dest_path.with_file_name(tmp_name);
                let mut out = File::create(&tmp)?;
                std::io::copy(&mut entry, &mut out)?;
                out.flush()?;
                drop(out);
                fs::rename(&tmp, dest_path)?;
                found[idx] = true;
                break;
            }
        }
    }

    for (idx, (suffix, _)) in members.iter().enumerate() {
        if !found[idx] {
            bail!(
                "Member matching '{suffix}' not found inside {}",
                archive_path.display()
            );
        }
    }
    Ok(())
}

pub fn verify_file_sha256(path: &Path, expected_hex: &str) -> Result<(String, u64)> {
    let (actual, bytes) = sha256_file_hex(path)?;
    if !actual.eq_ignore_ascii_case(expected_hex) {
        let _ = fs::remove_file(path);
        bail!(
            "SHA-256 mismatch for {}: expected {expected_hex}, got {actual}",
            path.display()
        );
    }
    Ok((actual, bytes))
}

fn emit_progress(
    progress: Option<&ProgressCallback>,
    asset_id: &str,
    stage: &str,
    bytes_done: u64,
    bytes_total: Option<u64>,
) {
    if let Some(cb) = progress {
        cb(DownloadProgressEvent {
            asset_id: asset_id.to_string(),
            stage: stage.to_string(),
            bytes_done,
            bytes_total,
        });
    }
}

/// Captures on-disk readiness for all local PACE runtime libraries, models, and sidecars.
#[allow(dead_code)]
pub fn asset_readiness_snapshot(data_dir: &Path) -> AssetReadiness {
    let lib_dir = data_dir.join("lib");
    let models_dir = data_dir.join("models");
    let bin_dir = data_dir.join("bin");
    let kws_dir = models_dir.join("kws-zh-en-3m");

    AssetReadiness {
        ort_dylib: lib_dir.join(crate::speech::ort_dylib_filename()).is_file(),
        silero_vad: models_dir.join("silero_vad_16k_op15.onnx").is_file()
            || models_dir.join("silero_vad.onnx").is_file(),
        smart_turn: models_dir.join("smart-turn-v3.2-cpu.onnx").is_file(),
        campplus: models_dir
            .join("3dspeaker_speech_campplus_sv_en_voxceleb_16k.onnx")
            .is_file(),
        backchannel: models_dir.join("backchannel-fp32.onnx").is_file(),
        gtcrn_simple: models_dir.join("gtcrn_simple.onnx").is_file(),
        kws_zh_en: KWS_ZH_EN_FILES.iter().all(|f| kws_dir.join(f).is_file()),
        moonshine_v2_small: models_dir.join("moonshine-v2-small/encoder.ort").is_file(),
        moonshine_tiny: models_dir
            .join("moonshine-tiny-en-int8/encode.int8.onnx")
            .is_file(),
        parakeet_v2: models_dir
            .join("parakeet-tdt-0.6b-v2-int8/encoder-model.int8.onnx")
            .is_file(),
        cohere_nano: models_dir
            .join("cohere-transcribe-2.0-nano-int8/encoder-model.int8.onnx")
            .is_file(),
        pocket_tts: bin_dir.join("pocket-tts").is_file(),
        phonon_31m: bin_dir.join("ptts").is_file()
            && models_dir.join("phonon-31m-en/model.q8.gguf").is_file(),
    }
}

/// Returns every required `AssetSpec` for `cfg` whose destination file is missing under `data_dir`.
#[allow(dead_code)]
pub fn missing_assets_for_config(
    cfg: &crate::config::AppConfig,
    data_dir: &Path,
) -> Vec<AssetSpec> {
    let mut specs = assets_for_mode(
        &cfg.speech.stt.mode,
        &cfg.speech.stt.provider,
        &cfg.speech.tts.mode,
    );
    if cfg.audio.host_denoiser != crate::config::HostDenoiserMode::Gtcrn {
        specs.retain(|s| s.id != "gtcrn-simple");
    }

    let mut missing: Vec<AssetSpec> = specs
        .into_iter()
        .filter(|spec| !data_dir.join(spec.dest_rel).is_file())
        .collect();

    if matches!(
        cfg.listening.mode,
        crate::config::ListeningMode::WakeWindow | crate::config::ListeningMode::VoiceprintSmart
    ) {
        let kws_dir = data_dir.join("models/kws-zh-en-3m");
        if !KWS_ZH_EN_FILES.iter().all(|f| kws_dir.join(f).is_file()) {
            missing.push(kws_zh_en_archive_spec());
        }
    }

    missing
}

async fn download_part_with_resume(
    client: &Client,
    url: &str,
    label: &'static str,
    part: &Path,
    progress: Option<&ProgressCallback>,
) -> Result<()> {
    if let Some(parent) = part.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent)?;
    }

    let mut attempt = 0u32;
    loop {
        let existing_len = part.metadata().map(|m| m.len()).unwrap_or(0);
        let mut req = client.get(url);
        if existing_len > 0 {
            req = req.header("Range", format!("bytes={existing_len}-"));
        }
        let resp = match req.send().await {
            Ok(r) => r,
            Err(e) if attempt < 3 => {
                attempt += 1;
                tokio::time::sleep(Duration::from_millis(500 * (1 << attempt))).await;
                let _ = e;
                continue;
            }
            Err(e) => return Err(e.into()),
        };

        let status = resp.status();
        if status == StatusCode::RANGE_NOT_SATISFIABLE && existing_len > 0 && attempt < 3 {
            let _ = fs::remove_file(part);
            attempt += 1;
            continue;
        }
        if (status == StatusCode::TOO_MANY_REQUESTS || status.is_server_error()) && attempt < 3 {
            attempt += 1;
            tokio::time::sleep(Duration::from_millis(500 * (1 << attempt))).await;
            continue;
        }
        let resp = resp.error_for_status()?;

        let (mut file, start_offset) = if status == StatusCode::PARTIAL_CONTENT && existing_len > 0
        {
            (OpenOptions::new().append(true).open(part)?, existing_len)
        } else {
            (File::create(part)?, 0u64)
        };
        let total_opt = resp.content_length().map(|l| l + start_offset);

        let pb = if progress.is_none() {
            let pb = match total_opt {
                Some(total) => ProgressBar::new(total),
                None => ProgressBar::new_spinner(),
            };
            pb.set_style(
                ProgressStyle::with_template(
                    "  {msg} [{bar:24.cyan/blue}] {bytes}/{total_bytes} ({eta})",
                )
                .unwrap_or_else(|_| ProgressStyle::default_bar()),
            );
            pb.set_message(label);
            pb.set_position(start_offset);
            Some(pb)
        } else {
            emit_progress(progress, label, "downloading", start_offset, total_opt);
            None
        };

        let mut bytes_done = start_offset;
        let mut last_emit = Instant::now();
        let mut stream = resp.bytes_stream();
        let mut retry_stream = false;
        while let Some(chunk) = stream.next().await {
            match chunk {
                Ok(bytes) => {
                    file.write_all(&bytes)?;
                    let n = bytes.len() as u64;
                    bytes_done += n;
                    if let Some(pb) = pb.as_ref() {
                        pb.inc(n);
                    } else if last_emit.elapsed() >= Duration::from_millis(100) {
                        emit_progress(progress, label, "downloading", bytes_done, total_opt);
                        last_emit = Instant::now();
                    }
                }
                Err(_) if attempt < 3 => {
                    retry_stream = true;
                    break;
                }
                Err(e) => return Err(e.into()),
            }
        }
        file.flush()?;
        drop(file);
        if let Some(pb) = pb {
            pb.finish_and_clear();
        }
        if retry_stream {
            attempt += 1;
            tokio::time::sleep(Duration::from_millis(500 * (1 << attempt))).await;
            continue;
        }
        emit_progress(
            progress,
            label,
            "downloading",
            bytes_done,
            total_opt.or(Some(bytes_done)),
        );
        break;
    }
    Ok(())
}

pub async fn download_verified_asset(
    client: &Client,
    spec: &AssetSpec,
    data_dir: &Path,
    lock: &mut ManifestLock,
) -> Result<PathBuf> {
    download_verified_asset_with_progress(client, spec, data_dir, lock, None).await
}

pub async fn download_verified_asset_with_progress(
    client: &Client,
    spec: &AssetSpec,
    data_dir: &Path,
    lock: &mut ManifestLock,
    progress: Option<&ProgressCallback>,
) -> Result<PathBuf> {
    let dest = data_dir.join(spec.dest_rel);
    if dest.is_file() {
        let already_valid = if let Some(expected) = spec.sha256 {
            if spec.archive_member_suffix.is_none() {
                sha256_file_hex(&dest).is_ok_and(|(h, _)| h.eq_ignore_ascii_case(expected))
            } else {
                lock.assets
                    .get(spec.id)
                    .is_some_and(|l| l.sha256.eq_ignore_ascii_case(expected))
            }
        } else {
            lock.assets.contains_key(spec.id) || dest.metadata().is_ok_and(|m| m.len() > 0)
        };
        if already_valid {
            let bytes = dest.metadata().map(|m| m.len()).unwrap_or(0);
            emit_progress(progress, spec.id, "done", bytes, Some(bytes));
            return Ok(dest);
        }
    }

    if let Some(parent) = dest.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent)?;
    }
    let part = if spec.archive_member_suffix.is_some() {
        data_dir.join(format!("cache/{}.tgz.part", spec.id))
    } else {
        dest.with_extension("part")
    };

    download_part_with_resume(client, spec.url, spec.id, &part, progress).await?;

    let part_len = part.metadata().map(|m| m.len()).unwrap_or(0);
    emit_progress(progress, spec.id, "verifying", part_len, Some(part_len));
    let (actual_hash, bytes) = if let Some(expected) = spec.sha256 {
        verify_file_sha256(&part, expected)?
    } else {
        sha256_file_hex(&part)?
    };

    if let Some(suffix) = spec.archive_member_suffix {
        emit_progress(progress, spec.id, "extracting", bytes, Some(bytes));
        verify_and_extract_targz_member(&part, suffix, &dest, spec.executable)?;
        let _ = fs::remove_file(&part);
    } else {
        #[cfg(unix)]
        if spec.executable {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&part, fs::Permissions::from_mode(0o755))?;
        }
        fs::rename(&part, &dest)?;
    }

    lock.assets.insert(
        spec.id.to_string(),
        LockedAsset {
            url: spec.url.to_string(),
            sha256: actual_hash,
            bytes,
            path: spec.dest_rel.to_string(),
        },
    );
    emit_progress(progress, spec.id, "done", bytes, Some(bytes));
    Ok(dest)
}

/// Downloads and verifies the streaming Zipformer zh-en 3M KWS `.tar.bz2` archive and extracts
/// the 5 required chunk-8 files into `data_dir/models/kws-zh-en-3m/`.
pub async fn download_verified_kws_zh_en(
    client: &Client,
    data_dir: &Path,
    lock: &mut ManifestLock,
) -> Result<PathBuf> {
    download_verified_kws_zh_en_with_progress(client, data_dir, lock, None).await
}

pub async fn download_verified_kws_zh_en_with_progress(
    client: &Client,
    data_dir: &Path,
    lock: &mut ManifestLock,
    progress: Option<&ProgressCallback>,
) -> Result<PathBuf> {
    let spec = kws_zh_en_archive_spec();
    let kws_dir = data_dir.join("models/kws-zh-en-3m");
    let members: Vec<(&str, PathBuf)> = KWS_ZH_EN_FILES
        .iter()
        .map(|name| (*name, kws_dir.join(name)))
        .collect();
    if members.iter().all(|(_, dest)| dest.is_file()) {
        let total_bytes: u64 = members
            .iter()
            .map(|(_, dest)| dest.metadata().map(|m| m.len()).unwrap_or(0))
            .sum();
        emit_progress(progress, spec.id, "done", total_bytes, Some(total_bytes));
        return Ok(kws_dir);
    }

    let expected = spec
        .sha256
        .context("kws_zh_en_archive_spec must pin a SHA-256 digest")?;
    let part = data_dir.join(format!("cache/{}.tar.bz2.part", spec.id));
    fs::create_dir_all(&kws_dir)?;

    download_part_with_resume(client, spec.url, spec.id, &part, progress).await?;

    let part_len = part.metadata().map(|m| m.len()).unwrap_or(0);
    emit_progress(progress, spec.id, "verifying", part_len, Some(part_len));
    let (actual_hash, bytes) = verify_file_sha256(&part, expected)?;

    emit_progress(progress, spec.id, "extracting", bytes, Some(bytes));
    verify_and_extract_tarbz2_members(&part, &members)?;
    let _ = fs::remove_file(&part);

    lock.assets.insert(
        spec.id.to_string(),
        LockedAsset {
            url: spec.url.to_string(),
            sha256: actual_hash,
            bytes,
            path: spec.dest_rel.to_string(),
        },
    );
    emit_progress(progress, spec.id, "done", bytes, Some(bytes));
    Ok(kws_dir)
}

pub fn load_manifest_lock(data_dir: &Path) -> ManifestLock {
    let path = data_dir.join("manifest.lock.json");
    fs::read_to_string(path)
        .ok()
        .and_then(|raw| serde_json::from_str(&raw).ok())
        .unwrap_or_default()
}

pub fn save_manifest_lock(data_dir: &Path, lock: &ManifestLock) -> Result<()> {
    fs::create_dir_all(data_dir)?;
    let path = data_dir.join("manifest.lock.json");
    fs::write(path, serde_json::to_vec_pretty(lock)?)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use flate2::{Compression, write::GzEncoder};
    use tar::Builder;

    #[test]
    fn hybrid_manifest_skips_local_stt_weights_and_local_includes_them() {
        let hybrid = assets_for_mode("cloud", "groq", "local");
        assert!(hybrid.iter().all(|a| !a.id.starts_with("parakeet")));
        assert!(hybrid.iter().all(|a| !a.id.starts_with("cohere")));
        assert!(hybrid.iter().any(|a| a.id == "silero-vad-v6.3-op15"));
        assert!(hybrid.iter().any(|a| a.id == "campplus-sv-en"));
        assert!(hybrid.iter().any(|a| a.id == "backchannel-fp32"));
        assert!(hybrid.iter().any(|a| a.id == "gtcrn-simple"));

        let local = assets_for_mode("local", "parakeet-v2", "local");
        assert!(local.iter().any(|a| a.id == "parakeet-v2-encoder"));
        assert!(local.iter().any(|a| a.id == "campplus-sv-en"));
        assert!(local.iter().any(|a| a.id == "backchannel-fp32"));

        let cohere = assets_for_mode("local", "cohere-nano", "local");
        assert!(cohere.iter().any(|a| a.id == "cohere-nano-encoder"));
        assert!(cohere.iter().any(|a| a.id == "cohere-nano-nemo128"));

        let kws = kws_zh_en_archive_spec();
        assert_eq!(kws.id, "kws-zh-en-3m");
        assert_eq!(
            kws.sha256,
            Some("68447f4fbc67e70eee3a93961f36e81e98f47aef73ce7e7ca00885c6cd3616a6")
        );
    }

    #[test]
    fn resolve_silero_vad_prefers_op15_and_falls_back_to_legacy() {
        let dir = std::env::temp_dir().join(format!("pace-silero-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();
        let op15 = dir.join("silero_vad_16k_op15.onnx");
        let legacy = dir.join("silero_vad.onnx");

        // Neither exists -> canonical op15 path
        assert_eq!(resolve_silero_vad_path(&dir), op15);

        // Only legacy exists -> legacy fallback
        fs::write(&legacy, b"legacy").unwrap();
        assert_eq!(resolve_silero_vad_path(&dir), legacy);

        // Both exist -> prefers op15
        fs::write(&op15, b"op15").unwrap();
        assert_eq!(resolve_silero_vad_path(&dir), op15);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn tarbz2_extractor_writes_regular_files_skips_symlinks_and_rejects_traversal() {
        use std::process::{Command, Stdio};

        let compress_bz2 = |raw_tar: &[u8]| -> Option<Vec<u8>> {
            let mut child = Command::new("bzip2")
                .arg("-c")
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .spawn()
                .ok()?;
            child.stdin.as_mut()?.write_all(raw_tar).ok()?;
            let out = child.wait_with_output().ok()?;
            if out.status.success() {
                Some(out.stdout)
            } else {
                None
            }
        };

        let dir = std::env::temp_dir().join(format!("pace-tbz2-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();

        // Build valid tar archive in memory
        let mut tar_buf = Vec::new();
        {
            let mut b = Builder::new(&mut tar_buf);
            let mut link_hdr = tar::Header::new_gnu();
            link_hdr.set_entry_type(tar::EntryType::Symlink);
            link_hdr.set_size(0);
            link_hdr.set_cksum();
            b.append_link(&mut link_hdr, "pkg/tokens.txt", "/etc/passwd")
                .unwrap();

            let data1 = b"tok-data";
            let mut hdr1 = tar::Header::new_gnu();
            hdr1.set_size(data1.len() as u64);
            hdr1.set_mode(0o644);
            hdr1.set_cksum();
            b.append_data(&mut hdr1, "pkg/sub/tokens.txt", &data1[..])
                .unwrap();

            let data2 = b"phone-data";
            let mut hdr2 = tar::Header::new_gnu();
            hdr2.set_size(data2.len() as u64);
            hdr2.set_mode(0o644);
            hdr2.set_cksum();
            b.append_data(&mut hdr2, "pkg/sub/en.phone", &data2[..])
                .unwrap();
            b.finish().unwrap();
        }

        if let Some(bz2_bytes) = compress_bz2(&tar_buf) {
            let tbz2 = dir.join("kws.tar.bz2");
            fs::write(&tbz2, &bz2_bytes).unwrap();
            let out_tok = dir.join("out/tokens.txt");
            let out_phone = dir.join("out/en.phone");
            verify_and_extract_tarbz2_members(
                &tbz2,
                &[
                    ("tokens.txt", out_tok.clone()),
                    ("en.phone", out_phone.clone()),
                ],
            )
            .unwrap();
            assert_eq!(fs::read(&out_tok).unwrap(), b"tok-data");
            assert_eq!(fs::read(&out_phone).unwrap(), b"phone-data");

            // Missing member must error
            let missing = verify_and_extract_tarbz2_members(
                &tbz2,
                &[("missing.onnx", dir.join("out/missing.onnx"))],
            );
            assert!(missing.is_err());

            // Path traversal entry must be rejected
            let mut evil_tar = Vec::new();
            {
                let mut b = Builder::new(&mut evil_tar);
                let data = b"evil";
                let mut hdr = tar::Header::new_gnu();
                hdr.set_size(data.len() as u64);
                hdr.set_mode(0o644);
                hdr.set_path("../escape.txt").unwrap_or_else(|_| {
                    let raw = hdr.as_gnu_mut().unwrap();
                    let name = b"../escape.txt";
                    raw.name[..name.len()].copy_from_slice(name);
                });
                hdr.set_cksum();
                b.append(&hdr, &data[..]).unwrap();
                b.finish().unwrap();
            }
            if let Some(evil_bz2) = compress_bz2(&evil_tar) {
                let evil_path = dir.join("evil.tar.bz2");
                fs::write(&evil_path, &evil_bz2).unwrap();
                let res = verify_and_extract_tarbz2_members(
                    &evil_path,
                    &[("escape.txt", dir.join("out/escape.txt"))],
                );
                assert!(res.is_err());
            }
        } else {
            // Fallback when `bzip2` CLI is unavailable: invalid bz2 must error cleanly.
            let bad = dir.join("bad.tar.bz2");
            fs::write(&bad, b"not-a-bzip2-stream").unwrap();
            assert!(
                verify_and_extract_tarbz2_members(&bad, &[("tokens.txt", dir.join("tokens.txt"))])
                    .is_err()
            );
        }

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn sha256_verify_deletes_corrupted_file() {
        let dir = std::env::temp_dir().join(format!("pace-sha-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();
        let file = dir.join("blob.part");
        fs::write(&file, b"hello").unwrap();
        let good = "2cf24dba5fb0a30e26e83b2ac5b9e29e1b161e5c1fa7425e73043362938b9824";
        assert!(verify_file_sha256(&file, good).is_ok());
        assert!(verify_file_sha256(&file, "0000").is_err());
        assert!(!file.exists());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn targz_extractor_writes_regular_file_and_skips_symlinks() {
        let dir = std::env::temp_dir().join(format!("pace-tar-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();
        let tgz = dir.join("test.tgz");
        {
            let f = File::create(&tgz).unwrap();
            let enc = GzEncoder::new(f, Compression::default());
            let mut b = Builder::new(enc);
            let mut link_hdr = tar::Header::new_gnu();
            link_hdr.set_entry_type(tar::EntryType::Symlink);
            link_hdr.set_size(0);
            link_hdr.set_cksum();
            b.append_link(&mut link_hdr, "pkg/lib/libonnxruntime.so", "target")
                .unwrap();

            let data = b"fake-so-bytes";
            let mut hdr = tar::Header::new_gnu();
            hdr.set_size(data.len() as u64);
            hdr.set_mode(0o644);
            hdr.set_cksum();
            b.append_data(&mut hdr, "pkg/lib/libonnxruntime.so.1.24.1", &data[..])
                .unwrap();
            b.into_inner().unwrap().finish().unwrap();
        }
        let dest = dir.join("out/libonnxruntime.so");
        verify_and_extract_targz_member(&tgz, "/lib/libonnxruntime.so.1.24.1", &dest, false)
            .unwrap();
        assert_eq!(fs::read(&dest).unwrap(), b"fake-so-bytes");
        let _ = fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn write_bytes_and_secrets_create_0600_files_atomically() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("pace-wsec-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();

        let vp = dir.join("voiceprint.json");
        write_bytes_0600(&vp, br#"{"version":1}"#).unwrap();
        let vp_mode = fs::metadata(&vp).unwrap().permissions().mode() & 0o777;
        assert_eq!(vp_mode, 0o600);
        assert_eq!(fs::read(&vp).unwrap(), br#"{"version":1}"#);

        let path = dir.join("secrets.json");
        let mut map = HashMap::new();
        map.insert("OPENCODE_API_KEY".to_string(), "sk-test".to_string());
        write_secrets_0600(&path, &map).unwrap();
        let mode = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn write_bytes_0600_concurrent_writes_leave_intact_content_and_no_temp_files() {
        use std::collections::HashSet;
        use std::sync::Barrier;

        let dir = std::env::temp_dir().join(format!("pace-wconc-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();
        let target = dir.join("devices.json");

        let workers = 8usize;
        let iters = 16usize;
        let barrier = Barrier::new(workers);
        let mut valid_payloads = HashSet::with_capacity(workers * iters);
        for w in 0..workers {
            for i in 0..iters {
                valid_payloads.insert(format!(
                    r#"{{"worker":{w},"iter":{i},"pad":"{}"}}"#,
                    "a".repeat(256)
                ));
            }
        }

        std::thread::scope(|s| {
            for w in 0..workers {
                let target_ref = &target;
                let barrier_ref = &barrier;
                s.spawn(move || {
                    barrier_ref.wait();
                    for i in 0..iters {
                        let body =
                            format!(r#"{{"worker":{w},"iter":{i},"pad":"{}"}}"#, "a".repeat(256));
                        write_bytes_0600(target_ref, body.as_bytes()).unwrap();
                    }
                });
            }
        });

        let final_body = fs::read_to_string(&target).unwrap();
        assert!(
            valid_payloads.contains(&final_body),
            "final file content was corrupted or truncated: {final_body}"
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&target).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }

        // Verify zero leftover `.part` temp files after concurrent writes.
        let leftover_parts: Vec<_> = fs::read_dir(&dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().ends_with(".part"))
            .collect();
        assert!(
            leftover_parts.is_empty(),
            "unexpected leftover .part temp files: {leftover_parts:?}"
        );

        // Verify rename failure also cleans up its unique `.part` temp file.
        let existing_dir = dir.join("cannot-replace-dir");
        fs::create_dir_all(&existing_dir).unwrap();
        assert!(write_bytes_0600(&existing_dir, b"secret").is_err());
        let leftover_after_err: Vec<_> = fs::read_dir(&dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().ends_with(".part"))
            .collect();
        assert!(
            leftover_after_err.is_empty(),
            "temp file leaked after rename failure: {leftover_after_err:?}"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn pocket_voice_assets_match_wer_rl_checkpoint() {
        let assets = assets_for_mode("cloud", "openrouter", "local");
        for id in ["pocket-tts-voice-michael", "pocket-tts-voice-eve"] {
            let spec = assets
                .iter()
                .find(|a| a.id == id)
                .unwrap_or_else(|| panic!("missing asset {id}"));
            assert!(
                spec.url
                    .contains("/languages/english_2026-10_wer_rl/embeddings/"),
                "{id} must point to english_2026-10_wer_rl embeddings, got {}",
                spec.url
            );
            assert!(
                !spec.url.contains("/embeddings_v3/"),
                "{id} must not point to embeddings_v3, got {}",
                spec.url
            );
            assert!(
                spec.sha256.is_some_and(|h| h.len() == 64),
                "{id} must pin a SHA-256 checksum"
            );
        }
    }

    #[test]
    fn asset_readiness_and_missing_assets_reflect_disk_state() {
        let dir = std::env::temp_dir().join(format!("pace-ready-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();

        let empty = asset_readiness_snapshot(&dir);
        assert!(!empty.ort_dylib);
        assert!(!empty.silero_vad);
        assert!(!empty.smart_turn);
        assert!(!empty.campplus);
        assert!(!empty.backchannel);
        assert!(!empty.gtcrn_simple);
        assert!(!empty.kws_zh_en);
        assert!(!empty.moonshine_v2_small);
        assert!(!empty.moonshine_tiny);
        assert!(!empty.parakeet_v2);
        assert!(!empty.cohere_nano);
        assert!(!empty.pocket_tts);
        assert!(!empty.phonon_31m);

        let mut cfg = crate::config::AppConfig::default();
        cfg.speech.stt.mode = "cloud".to_string();
        cfg.speech.tts.mode = "cloud".to_string();
        cfg.listening.mode = crate::config::ListeningMode::VoiceprintSmart;
        cfg.audio.host_denoiser = crate::config::HostDenoiserMode::Gtcrn;

        let missing_default = missing_assets_for_config(&cfg, &dir);
        assert!(missing_default.iter().any(|a| a.id == "gtcrn-simple"));
        assert!(missing_default.iter().any(|a| a.id == "kws-zh-en-3m"));
        assert!(
            missing_default
                .iter()
                .any(|a| a.id == "silero-vad-v6.3-op15")
        );

        // Turning host_denoiser Off drops gtcrn-simple from missing assets; OpenFiltered drops KWS.
        cfg.audio.host_denoiser = crate::config::HostDenoiserMode::Off;
        cfg.listening.mode = crate::config::ListeningMode::OpenFiltered;
        let missing_off = missing_assets_for_config(&cfg, &dir);
        assert!(missing_off.iter().all(|a| a.id != "gtcrn-simple"));
        assert!(missing_off.iter().all(|a| a.id != "kws-zh-en-3m"));

        // Populate every tracked asset on disk and re-check snapshot.
        let touch = |rel: &str| {
            let p = dir.join(rel);
            fs::create_dir_all(p.parent().unwrap()).unwrap();
            fs::write(p, b"ok").unwrap();
        };
        touch(&format!("lib/{}", crate::speech::ort_dylib_filename()));
        touch("models/silero_vad_16k_op15.onnx");
        touch("models/smart-turn-v3.2-cpu.onnx");
        touch("models/3dspeaker_speech_campplus_sv_en_voxceleb_16k.onnx");
        touch("models/backchannel-fp32.onnx");
        touch("models/gtcrn_simple.onnx");
        for f in KWS_ZH_EN_FILES {
            touch(&format!("models/kws-zh-en-3m/{f}"));
        }
        touch("models/moonshine-v2-small/encoder.ort");
        touch("models/moonshine-tiny-en-int8/encode.int8.onnx");
        touch("models/parakeet-tdt-0.6b-v2-int8/encoder-model.int8.onnx");
        touch("models/cohere-transcribe-2.0-nano-int8/encoder-model.int8.onnx");
        touch("bin/pocket-tts");
        touch("bin/ptts");
        touch("models/phonon-31m-en/model.q8.gguf");

        let ready = asset_readiness_snapshot(&dir);
        assert!(ready.ort_dylib);
        assert!(ready.silero_vad);
        assert!(ready.smart_turn);
        assert!(ready.campplus);
        assert!(ready.backchannel);
        assert!(ready.gtcrn_simple);
        assert!(ready.kws_zh_en);
        assert!(ready.moonshine_v2_small);
        assert!(ready.moonshine_tiny);
        assert!(ready.parakeet_v2);
        assert!(ready.cohere_nano);
        assert!(ready.pocket_tts);
        assert!(ready.phonon_31m);

        cfg.audio.host_denoiser = crate::config::HostDenoiserMode::Gtcrn;
        cfg.listening.mode = crate::config::ListeningMode::WakeWindow;
        assert!(
            missing_assets_for_config(&cfg, &dir).is_empty(),
            "all required cloud+intentional-voice assets are now on disk"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn download_with_progress_emits_events_from_loopback_http() {
        use std::sync::Mutex;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let payload: Vec<u8> = (0..16_384).map(|i| (i % 251) as u8).collect();
        let expected_sha = hex_lower(&Sha256::digest(&payload));

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server_payload = payload.clone();
        let server = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut req_buf = [0u8; 1024];
            let _ = sock.read(&mut req_buf).await;
            let header = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                server_payload.len()
            );
            sock.write_all(header.as_bytes()).await.unwrap();
            sock.write_all(&server_payload).await.unwrap();
            sock.shutdown().await.unwrap();
        });

        let dir = std::env::temp_dir().join(format!("pace-dl-prog-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();

        let url: &'static str = Box::leak(format!("http://{addr}/test.bin").into_boxed_str());
        let sha: &'static str = Box::leak(expected_sha.clone().into_boxed_str());
        let spec = AssetSpec {
            id: "test-loopback-asset",
            url,
            sha256: Some(sha),
            dest_rel: "models/test.bin",
            archive_member_suffix: None,
            executable: false,
        };

        let events = Arc::new(Mutex::new(Vec::<DownloadProgressEvent>::new()));
        let events_clone = Arc::clone(&events);
        let cb: ProgressCallback = Arc::new(move |ev| {
            events_clone.lock().unwrap().push(ev);
        });

        let client = Client::new();
        let mut lock = ManifestLock::default();
        let dest =
            download_verified_asset_with_progress(&client, &spec, &dir, &mut lock, Some(&cb))
                .await
                .unwrap();
        server.await.unwrap();

        assert_eq!(fs::read(&dest).unwrap(), payload);
        assert_eq!(
            lock.assets.get("test-loopback-asset").unwrap().sha256,
            expected_sha
        );

        let recorded = events.lock().unwrap();
        assert!(
            recorded.iter().all(|e| e.asset_id == "test-loopback-asset"),
            "all events must carry asset_id"
        );
        let stages: Vec<&str> = recorded.iter().map(|e| e.stage.as_str()).collect();
        assert!(stages.contains(&"downloading"), "stages={stages:?}");
        assert!(stages.contains(&"verifying"), "stages={stages:?}");
        assert_eq!(stages.last().copied(), Some("done"), "stages={stages:?}");
        let last = recorded.last().unwrap();
        assert_eq!(last.bytes_done, payload.len() as u64);
        assert_eq!(last.bytes_total, Some(payload.len() as u64));

        let _ = fs::remove_dir_all(&dir);
    }
}
