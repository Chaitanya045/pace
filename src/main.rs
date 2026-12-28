mod assets;
mod audio;
mod backend;
mod cli;
mod config;
mod control_plane;
mod pairing;
mod registry;
mod repl;
mod setup;
mod sim;
mod skill;
mod speech;
mod transport;
mod voice_loop;

pub(crate) const PACE_VERSION: &str = match option_env!("PACE_VERSION_OVERRIDE") {
    Some(v) if !v.is_empty() => v,
    _ => env!("CARGO_PKG_VERSION"),
};

use anyhow::{Context, Result, bail};
use assets::{
    default_config_path, default_data_dir, default_secrets_path, missing_assets_for_config,
    resolve_silero_vad_path, write_bytes_0600,
};
use async_trait::async_trait;
use audio::{FRAME_SAMPLES, WavAudio};
use backend::{
    ConversationBackend, build_conversation_backend,
    cli_harness::{default_binary_for_harness, resolve_binary_on_path},
    t3code::probe_ws_handshake,
};
use clap::Parser;
use cli::{Cli, Commands, DevicesAction};
use config::{
    AppConfig, CliOverrides, HostDenoiserMode, ListeningMode, expand_tilde, load_secrets_map,
    resolve_secret, stt_api_key_env, tts_api_key_env,
};
use control_plane::{ActivePipelineHandle, ControlPlane, ControlPlaneInit, PipelineStarter};
use pairing::{DeviceRegistry, HostIdentity, default_devices_path, default_identity_path};
use serde_json::json;
use sim::{AssetPaths, SimRunArgs, run_sim};
use speech::{
    backchannel::BackchannelDetector,
    cloud::{CloudSttClient, CloudTtsClient},
    ddsd::DdsdGate,
    denoise::GtcrnDenoiser,
    init_ort,
    kws::Zipformer2Kws,
    ort_dylib_filename,
    speaker::{
        SpeakerVerifier, VoiceprintProfile, VoiceprintStore, cosine_similarity, evaluate_sv_score,
    },
    stt::load_local_stt,
    t3_audio_cpp::T3AudioCppAdapter,
    tts::{PhononTtsSidecar, PocketTtsServer},
    turn::SmartTurnDetector,
    vad::{IngressAudio, SIREN_PEAK_BIN_CONC_MAX, SileroVad},
};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use tokio::sync::{Mutex, RwLock, broadcast, mpsc, oneshot};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use transport::iroh_app::{
    IrohAppServerConfig, IrohAppSessionChannels, run_app_selftest_with_dispatcher_and_lock,
    spawn_iroh_app_daemon,
};
use voice_loop::{
    LiveStt, LiveTts, OutboundTurn, PipelineControl, PipelineUiEvent, VoicePipelineDeps,
    run_voice_pipeline_with_events,
};

fn round2(v: f64) -> f64 {
    (v * 100.0).round() / 100.0
}

fn run_init(path: &Path, preset: &str, force: bool) -> Result<()> {
    if path.exists() && !force {
        bail!(
            "{} already exists; pass --force to overwrite",
            path.display()
        );
    }
    let body = match preset {
        "local" | "local-pocket" => include_str!("../configs/local-pocket.example.json"),
        "local-phonon" => include_str!("../configs/local-phonon.example.json"),
        "hybrid-openrouter" | "openrouter" => {
            include_str!("../configs/hybrid-openrouter.example.json")
        }
        "hybrid-deepgram" => include_str!("../configs/hybrid-deepgram.example.json"),
        "featherweight-cloud" | "cloud" => {
            include_str!("../configs/featherweight-cloud.example.json")
        }
        "t3-audio-cpp" => include_str!("../configs/t3-audio-cpp.example.json"),
        other => bail!(
            "Unknown preset '{other}': expected local-pocket|local-phonon|hybrid-openrouter|hybrid-deepgram|featherweight-cloud|t3-audio-cpp"
        ),
    };
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(path, body)
        .with_context(|| format!("Failed to write config {}", path.display()))?;
    println!("Wrote {preset} config to {}", path.display());
    Ok(())
}

async fn run_doctor(
    config: Option<&Path>,
    assets: &AssetPaths,
    t3_url_override: Option<&str>,
    as_json: bool,
) -> Result<()> {
    let effective_cfg = config.map(expand_tilde).or_else(|| {
        let p = default_config_path();
        p.is_file().then_some(p)
    });
    let cfg = AppConfig::load(effective_cfg.as_deref(), CliOverrides::default())?;
    let secrets = cfg.secrets_map()?;

    let ort_ok = assets.lib_dir.join(ort_dylib_filename()).is_file();
    let silero_ok = assets.models_dir.join("silero_vad.onnx").is_file();
    let silero_op15_ok = assets.models_dir.join("silero_vad_16k_op15.onnx").is_file();
    let campplus_ok = assets
        .models_dir
        .join("3dspeaker_speech_campplus_sv_en_voxceleb_16k.onnx")
        .is_file();
    let backchannel_ok = assets.models_dir.join("backchannel-fp32.onnx").is_file();
    let gtcrn_ok = assets.models_dir.join("gtcrn_simple.onnx").is_file();
    let kws_ok = assets.models_dir.join("kws-zh-en-3m/tokens.txt").is_file();
    let turn_ok = assets.models_dir.join("smart-turn-v3.2-cpu.onnx").is_file();
    let moonshine_ok = assets
        .models_dir
        .join("moonshine-tiny-en-int8/encode.int8.onnx")
        .is_file();
    let moonshine_v2_ok = assets
        .models_dir
        .join("moonshine-v2-small/encoder.ort")
        .is_file();
    let parakeet_ok = assets
        .models_dir
        .join("parakeet-tdt-0.6b-v2-int8/encoder-model.int8.onnx")
        .is_file();
    let cohere_ok = assets
        .models_dir
        .join("cohere-transcribe-2.0-nano-int8/encoder-model.int8.onnx")
        .is_file();
    let pocket_ok = assets.bin_dir.join("pocket-tts").is_file();
    let pocket_wer_rl_ok = assets
        .models_dir
        .join("pocket-tts/english_2026-10_wer_rl.yaml")
        .is_file();
    let phonon_ok = assets.bin_dir.join("ptts").is_file()
        && assets
            .models_dir
            .join("phonon-31m-en/model.q8.gguf")
            .is_file();

    let t3_backend_cfg = cfg.backends.iter().find(|b| b.id == "t3code");
    let t3_url = t3_url_override
        .map(String::from)
        .or_else(|| t3_backend_cfg.map(|b| b.url.clone()))
        .unwrap_or_else(|| cfg.speech.t3_voice_url.clone());
    let t3_token = t3_backend_cfg.and_then(|b| {
        resolve_secret(
            b.token_env.as_deref().unwrap_or("PACE_T3_TOKEN"),
            b.token.as_deref(),
            &secrets,
        )
    });

    let t3_ws_probe = if cfg.coordinator.harness == "t3code" || t3_url_override.is_some() {
        match probe_ws_handshake(&t3_url, t3_token.as_deref()).await {
            Ok(()) => json!({ "reachable": true, "url": t3_url }),
            Err(e) => json!({ "reachable": false, "url": t3_url, "error": e.to_string() }),
        }
    } else {
        json!({ "reachable": false, "url": t3_url, "skipped": true })
    };

    let cli_binary = if cfg.coordinator.harness == "t3code" {
        None
    } else {
        let req_bin = cfg
            .coordinator
            .command
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .or_else(|| default_binary_for_harness(&cfg.coordinator.harness));
        req_bin.and_then(resolve_binary_on_path)
    };
    let harness_ready = if cfg.coordinator.harness == "t3code" {
        t3_ws_probe["reachable"].as_bool() == Some(true)
    } else {
        cli_binary.is_some()
    };
    let skill_installed = skill::is_pace_voice_skill_installed();
    let skill_path = skill::canonical_skill_path();

    let t3_voice_url = t3_url_override
        .map(String::from)
        .unwrap_or_else(|| cfg.speech.t3_voice_url.clone());
    let t3_probe = match T3AudioCppAdapter::new(t3_voice_url.clone(), t3_token.clone())
        .probe_status()
        .await
    {
        Ok((status, _)) => json!({ "reachable": true, "url": t3_voice_url, "http_status": status }),
        Err(e) => json!({ "reachable": false, "url": t3_voice_url, "error": e.to_string() }),
    };

    let has_env = |k: &str| resolve_secret(k, None, &secrets).is_some();

    let vp_path = cfg.effective_voiceprint_path();
    let voiceprint_enrolled = VoiceprintStore::load(&vp_path)
        .map(|s| !s.profiles.is_empty())
        .unwrap_or(false);
    let effective_listening_mode =
        if cfg.listening.mode == ListeningMode::VoiceprintSmart && !voiceprint_enrolled {
            if kws_ok {
                ListeningMode::WakeWindow
            } else {
                ListeningMode::OpenFiltered
            }
        } else {
            cfg.listening.mode
        };
    let ddsd_openrouter_ready = cfg.listening.ddsd.enabled && has_env("OPENROUTER_API_KEY");

    let devices_path = cfg
        .app
        .devices_file
        .as_deref()
        .map(expand_tilde)
        .unwrap_or_else(default_devices_path);
    let identity_path = cfg
        .app
        .identity_file
        .as_deref()
        .map(expand_tilde)
        .unwrap_or_else(default_identity_path);
    let paired_devices_count = DeviceRegistry::load(&devices_path)
        .map(|reg| reg.active_devices().len())
        .unwrap_or(0);
    let host_endpoint_id = if identity_path.is_file() {
        HostIdentity::load(&identity_path)
            .ok()
            .map(|id| id.endpoint_id().to_string())
    } else {
        None
    };

    #[cfg(target_arch = "x86_64")]
    let avx2_ok = std::arch::is_x86_feature_detected!("avx2");
    #[cfg(not(target_arch = "x86_64"))]
    let avx2_ok = true;

    let report = json!({
        "project": "pace",
        "version": PACE_VERSION,
        "config_valid": true,
        "cpu_avx2": avx2_ok,
        "speech_mode": cfg.effective_speech_mode(),
        "speech_backend_label": cfg.speech_backend_label(),
        "audio": {
            "host_denoiser": cfg.audio.host_denoiser
        },
        "listening": {
            "mode": cfg.listening.mode.to_string(),
            "effective_mode": effective_listening_mode.to_string(),
            "voiceprint_enrolled": voiceprint_enrolled,
            "voiceprint_path": vp_path,
            "ddsd_enabled": cfg.listening.ddsd.enabled,
            "ddsd_model": cfg.listening.ddsd.model,
            "ddsd_openrouter_ready": ddsd_openrouter_ready
        },
        "coordinator": {
            "harness": cfg.coordinator.harness,
            "workspace_dir": cfg.coordinator.workspace_dir,
            "model": cfg.coordinator.model,
            "title": cfg.coordinator.title,
            "thread_id": cfg.coordinator.thread_id,
            "project_id": cfg.coordinator.project_id,
            "state_file": cfg.effective_coordinator_state_file(),
            "approval_policy": cfg.approval_policy.to_string(),
            "ack_policy": cfg.ack_policy.to_string(),
            "skill_installed": skill_installed,
            "skill_path": skill_path,
            "cli_binary": cli_binary,
            "harness_ready": harness_ready,
            "t3_ws_probe": t3_ws_probe
        },
        "assets": {
            "models_dir": assets.models_dir,
            "bin_dir": assets.bin_dir,
            "lib_dir": assets.lib_dir,
            "ort_dylib": ort_ok,
            "ort_dylib_name": ort_dylib_filename(),
            "silero_vad_onnx": silero_ok,
            "silero_vad_16k_op15_onnx": silero_op15_ok,
            "campplus_sv_onnx": campplus_ok,
            "backchannel_fp32_onnx": backchannel_ok,
            "gtcrn_simple_onnx": gtcrn_ok,
            "kws_zipformer_zh_en": kws_ok,
            "smart_turn_v3_2_onnx": turn_ok,
            "moonshine_tiny_en_int8": moonshine_ok,
            "moonshine_v2_small": moonshine_v2_ok,
            "parakeet_tdt_0_6b_v2_int8": parakeet_ok,
            "cohere_transcribe_2_0_nano_int8": cohere_ok,
            "pocket_tts_bin": pocket_ok,
            "pocket_wer_rl": pocket_wer_rl_ok,
            "phonon_31m": phonon_ok
        },
        "secrets_present": {
            "DEEPGRAM_API_KEY": has_env("DEEPGRAM_API_KEY"),
            "INWORLD_API_KEY": has_env("INWORLD_API_KEY"),
            "OPENROUTER_API_KEY": has_env("OPENROUTER_API_KEY"),
            "OPENCODE_API_KEY": has_env("OPENCODE_API_KEY"),
            "GROQ_API_KEY": has_env("GROQ_API_KEY"),
            "OPENAI_API_KEY": has_env("OPENAI_API_KEY"),
            "FISH_API_KEY": has_env("FISH_API_KEY"),
            "MISTRAL_API_KEY": has_env("MISTRAL_API_KEY"),
            "PACE_T3_TOKEN": has_env("PACE_T3_TOKEN")
        },
        "transports": {
            "sim": true,
            "app": true,
            "app_iroh_ready": true,
            "paired_devices_count": paired_devices_count,
            "host_endpoint_id": host_endpoint_id
        },
        "t3_voice_probe": t3_probe
    });

    if as_json {
        println!("{}", serde_json::to_string_pretty(&report)?);
    } else {
        let denoiser_label = match cfg.audio.host_denoiser {
            HostDenoiserMode::Gtcrn if gtcrn_ok => "gtcrn",
            HostDenoiserMode::Gtcrn => "gtcrn(missing)",
            HostDenoiserMode::Off => "off",
        };
        println!(
            "PACE {} | speech={} | denoiser={} | harness={} (ready={}, skill={}) | approval={} ack={} | local_assets={}/{}/{} | transport={} (paired={})",
            PACE_VERSION,
            cfg.effective_speech_mode(),
            denoiser_label,
            cfg.coordinator.harness,
            harness_ready,
            skill_installed,
            cfg.approval_policy,
            cfg.ack_policy,
            if ort_ok { "ort" } else { "missing-ort" },
            if (silero_ok || silero_op15_ok)
                && turn_ok
                && (moonshine_v2_ok || parakeet_ok || cohere_ok || moonshine_ok)
            {
                "onnx"
            } else {
                "missing-onnx"
            },
            if pocket_ok {
                "pocket-tts"
            } else {
                "missing-pocket"
            },
            cfg.transport.mode,
            paired_devices_count
        );
    }
    Ok(())
}

fn extract_voiced_hpf_from_wav(vad: &mut SileroVad, path: &Path) -> Result<(Vec<i16>, usize)> {
    let wav = WavAudio::load_pcm16(path)?;
    if wav.sample_rate != 16_000 {
        bail!(
            "Expected 16 kHz PCM16 WAV for {}, got {} Hz (convert with `ffmpeg -i {} -ar 16000 -ac 1 out.wav`)",
            path.display(),
            wav.sample_rate,
            path.display()
        );
    }
    vad.reset_all();
    let mut voiced_hpf = Vec::new();
    let mut all_hpf = Vec::new();
    let mut voiced_steps = 0usize;
    for chunk in wav.samples_i16.chunks(FRAME_SAMPLES) {
        let steps = vad.process_ingress(&IngressAudio::live(chunk.to_vec()))?;
        for step in steps {
            all_hpf.extend_from_slice(&step.hpf_pcm16);
            if !step.is_dtx_zero
                && step.voiced_like
                && step.peak_bin_conc <= SIREN_PEAK_BIN_CONC_MAX
            {
                voiced_hpf.extend_from_slice(&step.hpf_pcm16);
                voiced_steps += 1;
            }
        }
    }
    if !voiced_hpf.is_empty() {
        Ok((voiced_hpf, voiced_steps * 32))
    } else if !all_hpf.is_empty() {
        let ms = all_hpf.len() / 16;
        Ok((all_hpf, ms))
    } else {
        bail!("WAV file {} contained no audio samples", path.display())
    }
}

fn run_enroll(
    profile: Option<String>,
    from_wavs: Vec<PathBuf>,
    test: Option<PathBuf>,
    reset: bool,
    config: Option<&Path>,
    assets: &AssetPaths,
) -> Result<()> {
    let effective_cfg = config.map(expand_tilde).or_else(|| {
        let p = default_config_path();
        p.is_file().then_some(p)
    });
    let cfg = AppConfig::load(effective_cfg.as_deref(), CliOverrides::default())?;
    let vp_path = cfg.effective_voiceprint_path();
    let profile_name = profile
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("default")
        .to_string();

    if reset {
        let mut store = VoiceprintStore::load(&vp_path)?;
        let target_profile = profile.as_deref().map(str::trim).filter(|s| !s.is_empty());
        let removed = store.remove_profile(target_profile) > 0;
        if removed || (store.profiles.is_empty() && vp_path.exists()) {
            store.save_or_remove_0600(&vp_path)?;
        }
        println!(
            "{}",
            serde_json::to_string_pretty(&json!({
                "action": "reset",
                "profile": target_profile.unwrap_or("all"),
                "removed": removed,
                "path": vp_path
            }))?
        );
        return Ok(());
    }

    if !from_wavs.is_empty() {
        if from_wavs.len() < 2 {
            bail!(
                "Voiceprint enrollment requires at least 2 WAV clips (5 recommended) for LOO self-calibration"
            );
        }
        let ort_lib = assets.lib_dir.join(ort_dylib_filename());
        init_ort(&ort_lib, cfg.requested_device())
            .with_context(|| format!("Failed to init ORT from {}", ort_lib.display()))?;
        let mut vad = SileroVad::load(&resolve_silero_vad_path(&assets.models_dir))?;
        let sv_path = assets
            .models_dir
            .join("3dspeaker_speech_campplus_sv_en_voxceleb_16k.onnx");
        let mut sv = SpeakerVerifier::load(&sv_path)?;

        let mut voiced_clips = Vec::with_capacity(from_wavs.len());
        for wav_path in &from_wavs {
            let (clip, _) = extract_voiced_hpf_from_wav(&mut vad, wav_path)?;
            voiced_clips.push(clip);
        }
        let vp = sv.enroll_from_voiced_clips(&profile_name, &voiced_clips)?;
        let mut store = VoiceprintStore::load(&vp_path)?;
        store.upsert_active(vp.clone());
        store.save_0600(&vp_path)?;
        println!(
            "{}",
            serde_json::to_string_pretty(&json!({
                "profile": vp.name,
                "clip_count": vp.clip_count,
                "loo_min": round2(vp.loo_min as f64),
                "loo_mean": round2(vp.loo_mean as f64),
                "loo_max": round2(vp.loo_max as f64),
                "t_base": round2(vp.t_base as f64),
                "t_strict": round2(vp.t_strict as f64),
                "path": vp_path
            }))?
        );
        return Ok(());
    }

    if let Some(test_wav) = test {
        let store = VoiceprintStore::load(&vp_path)?;
        let explicit_profile = profile.as_deref().map(str::trim).filter(|s| !s.is_empty());
        let vp = explicit_profile
            .and_then(|name| store.profiles.get(name))
            .or_else(|| store.active_voiceprint())
            .with_context(|| {
                format!(
                    "No enrolled voiceprint found at {}; run `pace enroll --from-wavs ...` or enroll in the PACE Android app first",
                    vp_path.display()
                )
            })?;
        let ort_lib = assets.lib_dir.join(ort_dylib_filename());
        init_ort(&ort_lib, cfg.requested_device())
            .with_context(|| format!("Failed to init ORT from {}", ort_lib.display()))?;
        let mut vad = SileroVad::load(&resolve_silero_vad_path(&assets.models_dir))?;
        let sv_path = assets
            .models_dir
            .join("3dspeaker_speech_campplus_sv_en_voxceleb_16k.onnx");
        let mut sv = SpeakerVerifier::load(&sv_path)?;

        let (voiced_hpf, voiced_ms) = extract_voiced_hpf_from_wav(&mut vad, &test_wav)?;
        let emb = sv.embed(&voiced_hpf)?;
        let cos = cosine_similarity(&emb, &vp.centroid);
        let verdict_normal = evaluate_sv_score(
            cos,
            voiced_ms,
            false,
            false,
            cfg.listening.speaker_verif.min_score_floor,
            cfg.listening.speaker_verif.strict_floor,
            vp,
        );
        let verdict_active_window = evaluate_sv_score(
            cos,
            voiced_ms,
            true,
            false,
            cfg.listening.speaker_verif.min_score_floor,
            cfg.listening.speaker_verif.strict_floor,
            vp,
        );
        let verdict_strict = evaluate_sv_score(
            cos,
            voiced_ms,
            false,
            true,
            cfg.listening.speaker_verif.min_score_floor,
            cfg.listening.speaker_verif.strict_floor,
            vp,
        );
        println!(
            "{}",
            serde_json::to_string_pretty(&json!({
                "profile": vp.name,
                "wav": test_wav,
                "voiced_ms": voiced_ms,
                "cosine": round2(cos as f64),
                "t_base": round2(vp.t_base as f64),
                "t_strict": round2(vp.t_strict as f64),
                "verdict_normal": verdict_normal,
                "verdict_active_window": verdict_active_window,
                "verdict_strict_security": verdict_strict
            }))?
        );
        return Ok(());
    }

    println!(
        "PACE Speaker Voiceprint Enrollment (3D-Speaker CAM++, stored 0600 at {})",
        vp_path.display()
    );
    println!("  Enroll offline from 2-5 16 kHz PCM16 WAV clips:");
    println!("    pace enroll --from-wavs clip1.wav clip2.wav clip3.wav clip4.wav clip5.wav");
    println!("  Verify a WAV clip against your enrolled voiceprint:");
    println!("    pace enroll --test probe.wav");
    println!("  Remove an enrolled voiceprint:");
    println!("    pace enroll --reset");
    println!("  Live voice enrollment in the PACE Android app:");
    println!("    Connect the PACE Android app and start voiceprint enrollment");
    Ok(())
}

fn load_vad_with_optional_denoiser(
    cfg: &AppConfig,
    assets: &AssetPaths,
) -> Result<(SileroVad, bool)> {
    let vad_path = resolve_silero_vad_path(&assets.models_dir);
    let denoiser = if cfg.audio.host_denoiser == HostDenoiserMode::Gtcrn {
        let gtcrn_path = assets.models_dir.join("gtcrn_simple.onnx");
        if gtcrn_path.is_file() {
            match GtcrnDenoiser::load(&gtcrn_path) {
                Ok(d) => Some(d),
                Err(e) => {
                    eprintln!(
                        "[pace] failed to load GTCRN denoiser from {}: {e}; continuing with raw 80 Hz HPF VAD",
                        gtcrn_path.display()
                    );
                    None
                }
            }
        } else {
            eprintln!(
                "[pace] GTCRN denoiser model not found at {}; continuing with raw 80 Hz HPF VAD",
                gtcrn_path.display()
            );
            None
        }
    } else {
        None
    };
    let has_denoiser = denoiser.is_some();
    let vad = SileroVad::with_denoiser(&vad_path, denoiser)?;
    Ok((vad, has_denoiser))
}

async fn load_speaker_verifier_and_voiceprint(
    cfg: &AppConfig,
    assets: &AssetPaths,
) -> Result<(
    Option<Arc<Mutex<SpeakerVerifier>>>,
    Option<VoiceprintProfile>,
)> {
    let sv_path = assets
        .models_dir
        .join("3dspeaker_speech_campplus_sv_en_voxceleb_16k.onnx");
    let speaker_verifier = if cfg.listening.speaker_verif.enabled && sv_path.is_file() {
        Some(Arc::new(Mutex::new(SpeakerVerifier::load(&sv_path)?)))
    } else {
        None
    };

    let voiceprint_path = cfg.effective_voiceprint_path();
    let voiceprint = if speaker_verifier.is_some() && voiceprint_path.is_file() {
        match VoiceprintStore::load(&voiceprint_path) {
            Ok(store) => {
                let candidate = store.active_voiceprint().cloned();
                match (candidate, &speaker_verifier) {
                    (Some(vp), Some(sv_arc)) => {
                        let expected_sha = sv_arc.lock().await.model_sha256().to_string();
                        if vp.model_sha256.eq_ignore_ascii_case(&expected_sha) {
                            Some(vp)
                        } else {
                            eprintln!(
                                "[pace] voiceprint '{}' at {} has mismatched CAM++ SHA-256; ignoring until re-enrolled",
                                vp.name,
                                voiceprint_path.display()
                            );
                            None
                        }
                    }
                    (vp, _) => vp,
                }
            }
            Err(e) => {
                eprintln!(
                    "[pace] failed to read voiceprint {}: {e}; continuing unenrolled",
                    voiceprint_path.display()
                );
                None
            }
        }
    } else {
        None
    };

    Ok((speaker_verifier, voiceprint))
}

fn load_optional_kws(
    cfg: &AppConfig,
    assets: &AssetPaths,
    has_voiceprint: bool,
) -> Option<Zipformer2Kws> {
    let kws_dir = assets.models_dir.join("kws-zh-en-3m");
    let need_kws = cfg.listening.mode == ListeningMode::WakeWindow
        || (cfg.listening.mode == ListeningMode::VoiceprintSmart && !has_voiceprint);
    if need_kws && kws_dir.join("tokens.txt").is_file() {
        match Zipformer2Kws::load(&kws_dir, &cfg.listening.wake_keywords) {
            Ok(engine) => Some(engine),
            Err(e) => {
                eprintln!(
                    "[pace] failed to load Zipformer2 KWS from {}: {e}",
                    kws_dir.display()
                );
                None
            }
        }
    } else {
        None
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct SttEngineFingerprint {
    speech_backend: String,
    t3_voice_url: String,
    t3_token: Option<String>,
    mode: String,
    provider: String,
    model: Option<String>,
    language: Option<String>,
    endpoint: Option<String>,
    cloud_base_url: Option<String>,
    api_key: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct TtsEngineFingerprint {
    speech_backend: String,
    t3_voice_url: String,
    t3_token: Option<String>,
    mode: String,
    provider: String,
    model: Option<String>,
    voice: Option<String>,
    endpoint: Option<String>,
    pocket_language: String,
    cloud_base_url: Option<String>,
    api_key: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct LoadedSpeechSpec {
    stt: SttEngineFingerprint,
    tts: TtsEngineFingerprint,
}

fn resolve_t3_audio_token(cfg: &AppConfig, secrets: &HashMap<String, String>) -> Option<String> {
    cfg.backends
        .iter()
        .find(|b| b.id == "t3code")
        .and_then(|t3_cfg| {
            resolve_secret(
                t3_cfg.token_env.as_deref().unwrap_or("PACE_T3_TOKEN"),
                t3_cfg.token.as_deref(),
                secrets,
            )
        })
}

fn speech_spec_for(cfg: &AppConfig, secrets: &HashMap<String, String>) -> LoadedSpeechSpec {
    let t3_token = if cfg.speech.backend == "t3" {
        resolve_t3_audio_token(cfg, secrets)
    } else {
        None
    };
    let stt_key = if cfg.speech.backend != "t3" && cfg.speech.stt.mode != "local" {
        resolve_secret(stt_api_key_env(&cfg.speech.stt.provider), None, secrets)
    } else {
        None
    };
    let tts_key = if cfg.speech.backend != "t3" && cfg.speech.tts.mode != "local" {
        resolve_secret(tts_api_key_env(&cfg.speech.tts.provider), None, secrets)
    } else {
        None
    };
    LoadedSpeechSpec {
        stt: SttEngineFingerprint {
            speech_backend: cfg.speech.backend.clone(),
            t3_voice_url: cfg.speech.t3_voice_url.clone(),
            t3_token: t3_token.clone(),
            mode: cfg.speech.stt.mode.clone(),
            provider: cfg.speech.stt.provider.clone(),
            model: cfg.speech.stt.model.clone(),
            language: cfg.speech.stt.language.clone(),
            endpoint: cfg.speech.stt.endpoint.clone(),
            cloud_base_url: cfg.cloud_base_url.clone(),
            api_key: stt_key,
        },
        tts: TtsEngineFingerprint {
            speech_backend: cfg.speech.backend.clone(),
            t3_voice_url: cfg.speech.t3_voice_url.clone(),
            t3_token,
            mode: cfg.speech.tts.mode.clone(),
            provider: cfg.speech.tts.provider.clone(),
            model: cfg.speech.tts.model.clone(),
            voice: cfg.speech.tts.voice.clone(),
            endpoint: cfg.speech.tts.endpoint.clone(),
            pocket_language: cfg.speech.pocket_language.clone(),
            cloud_base_url: cfg.cloud_base_url.clone(),
            api_key: tts_key,
        },
    }
}

fn build_live_stt(
    cfg: &AppConfig,
    assets: &AssetPaths,
    secrets: &HashMap<String, String>,
    ort_actual_device: &str,
    shared_t3_audio: Option<&Arc<T3AudioCppAdapter>>,
) -> Result<LiveStt> {
    if let Some(t3a) = shared_t3_audio {
        Ok(LiveStt::T3(t3a.clone()))
    } else if cfg.speech.stt.mode == "local" {
        Ok(LiveStt::Local(load_local_stt(
            &cfg.speech.stt.provider,
            &assets.models_dir,
            ort_actual_device.to_string(),
            cfg.speech.stt.language.as_deref(),
        )?))
    } else {
        let env_k = stt_api_key_env(&cfg.speech.stt.provider);
        Ok(LiveStt::Cloud(CloudSttClient::new(
            cfg.speech.stt.provider.clone(),
            cfg.speech.stt.model.clone(),
            cfg.speech.stt.language.clone(),
            cfg.speech.stt.endpoint.clone(),
            resolve_secret(env_k, None, secrets),
            cfg.cloud_base_url.clone(),
        )))
    }
}

async fn build_live_tts(
    cfg: &AppConfig,
    assets: &AssetPaths,
    secrets: &HashMap<String, String>,
    shared_t3_audio: Option<&Arc<T3AudioCppAdapter>>,
) -> Result<LiveTts> {
    if let Some(t3a) = shared_t3_audio {
        Ok(LiveTts::T3(t3a.clone()))
    } else if cfg.speech.tts.mode == "local" {
        if matches!(cfg.speech.tts.provider.as_str(), "phonon" | "phonon-31m") {
            Ok(LiveTts::LocalPhonon(PhononTtsSidecar::new(
                &assets.bin_dir,
                &assets.models_dir,
                cfg.speech.tts.voice.as_deref(),
            )?))
        } else {
            Ok(LiveTts::LocalPocket(
                PocketTtsServer::start(
                    &assets.bin_dir.join("pocket-tts"),
                    &assets.models_dir.join("hf-pocket-tts"),
                    &cfg.speech.pocket_language,
                    cfg.speech.tts.voice.as_deref(),
                )
                .await?,
            ))
        }
    } else {
        let env_k = tts_api_key_env(&cfg.speech.tts.provider);
        Ok(LiveTts::Cloud(CloudTtsClient::new(
            cfg.speech.tts.provider.clone(),
            cfg.speech.tts.model.clone(),
            cfg.speech.tts.voice.clone(),
            cfg.speech.tts.endpoint.clone(),
            resolve_secret(env_k, None, secrets),
            cfg.cloud_base_url.clone(),
        )))
    }
}

async fn build_live_stt_and_tts(
    cfg: &AppConfig,
    assets: &AssetPaths,
    secrets: &HashMap<String, String>,
    ort_actual_device: &str,
) -> Result<(LiveStt, LiveTts)> {
    let shared_t3_audio = if cfg.speech.backend == "t3" {
        Some(Arc::new(T3AudioCppAdapter::new(
            cfg.speech.t3_voice_url.clone(),
            resolve_t3_audio_token(cfg, secrets),
        )))
    } else {
        None
    };
    let stt = build_live_stt(
        cfg,
        assets,
        secrets,
        ort_actual_device,
        shared_t3_audio.as_ref(),
    )?;
    let tts = build_live_tts(cfg, assets, secrets, shared_t3_audio.as_ref()).await?;
    Ok((stt, tts))
}

async fn init_voice_pipeline(
    cfg: &AppConfig,
    assets: &AssetPaths,
    secrets: &HashMap<String, String>,
    verbose: bool,
) -> Result<(
    VoicePipelineDeps,
    Arc<dyn ConversationBackend>,
    String,
    bool,
)> {
    let ort_lib = assets.lib_dir.join(ort_dylib_filename());
    let ort_dev = init_ort(&ort_lib, cfg.requested_device())
        .with_context(|| format!("Failed to init ORT from {}", ort_lib.display()))?;
    let (vad, has_denoiser) = load_vad_with_optional_denoiser(cfg, assets)?;
    let turn = SmartTurnDetector::load(
        &assets.models_dir.join("smart-turn-v3.2-cpu.onnx"),
        cfg.speech.turn.probe_ms,
        cfg.speech.turn.fast_commit_ms,
        cfg.speech.turn.walking_hold_ms,
    )?;

    let (speaker_verifier, voiceprint) = load_speaker_verifier_and_voiceprint(cfg, assets).await?;

    let bc_path = assets.models_dir.join("backchannel-fp32.onnx");
    let backchannel = if cfg.listening.backchannel.enabled && bc_path.is_file() {
        Some(BackchannelDetector::load(&bc_path)?)
    } else {
        None
    };

    let kws = load_optional_kws(cfg, assets, voiceprint.is_some());

    let ddsd = Arc::new(DdsdGate::new(
        cfg.listening.ddsd.clone(),
        resolve_secret("OPENROUTER_API_KEY", None, secrets),
        None,
    ));

    let (backend, _session_label) = build_conversation_backend(cfg, secrets, None, verbose).await?;
    let (stt, tts) = build_live_stt_and_tts(cfg, assets, secrets, &ort_dev.actual).await?;

    let deps = VoicePipelineDeps {
        backend: backend.clone(),
        vad,
        turn,
        stt: Arc::new(Mutex::new(stt)),
        tts: Arc::new(tts),
        approval_policy: cfg.approval_policy,
        ack_policy: cfg.ack_policy,
        probe_ms: cfg.speech.turn.probe_ms,
        fast_commit_ms: cfg.speech.turn.fast_commit_ms,
        walking_hold_ms: cfg.speech.turn.walking_hold_ms,
        hotwords_enabled: cfg.speech.stt.hotwords_enabled.unwrap_or(true),
        host_denoiser: cfg.audio.host_denoiser,
        verbose,
        listening: cfg.listening.clone(),
        speaker_verifier,
        voiceprint,
        backchannel,
        kws,
        ddsd,
    };
    Ok((deps, backend, ort_dev.actual, has_denoiser))
}

struct InitialPipelineChannels {
    in_rx: mpsc::UnboundedReceiver<IngressAudio>,
    call_started_rx: mpsc::UnboundedReceiver<()>,
}

enum BootOutcome {
    Booted(ActivePipelineHandle),
    AlreadyRunning(ActivePipelineHandle),
}

struct PipelineSupervisor {
    shutdown: CancellationToken,
    turn_tx: mpsc::UnboundedSender<OutboundTurn>,
    ui_event_tx: broadcast::Sender<PipelineUiEvent>,
    boot_lock: Mutex<()>,
    initial_channels: Mutex<Option<InitialPipelineChannels>>,
    active_handle: Arc<RwLock<Option<ActivePipelineHandle>>>,
    last_client_ns_active: Arc<std::sync::Mutex<Option<bool>>>,
    denoiser_loaded: AtomicBool,
    loaded_speech_spec: Mutex<Option<LoadedSpeechSpec>>,
    pipeline_task: Mutex<Option<JoinHandle<()>>>,
    verbose: bool,
}

impl PipelineSupervisor {
    fn new(
        shutdown: CancellationToken,
        in_rx: mpsc::UnboundedReceiver<IngressAudio>,
        call_started_rx: mpsc::UnboundedReceiver<()>,
        turn_tx: mpsc::UnboundedSender<OutboundTurn>,
        ui_event_tx: broadcast::Sender<PipelineUiEvent>,
        verbose: bool,
    ) -> Arc<Self> {
        Arc::new(Self {
            shutdown,
            turn_tx,
            ui_event_tx,
            boot_lock: Mutex::new(()),
            initial_channels: Mutex::new(Some(InitialPipelineChannels {
                in_rx,
                call_started_rx,
            })),
            active_handle: Arc::new(RwLock::new(None)),
            last_client_ns_active: Arc::new(std::sync::Mutex::new(None)),
            denoiser_loaded: AtomicBool::new(false),
            loaded_speech_spec: Mutex::new(None),
            pipeline_task: Mutex::new(None),
            verbose,
        })
    }

    async fn boot_pipeline_or_existing(
        &self,
        cfg: &AppConfig,
        secrets: &HashMap<String, String>,
        assets: &AssetPaths,
    ) -> Result<BootOutcome> {
        let _boot_guard = self.boot_lock.lock().await;
        if let Some(existing) = self.active_handle.read().await.clone() {
            return Ok(BootOutcome::AlreadyRunning(existing));
        }

        let (deps, backend, _ort_actual, has_denoiser) =
            init_voice_pipeline(cfg, assets, secrets, self.verbose).await?;
        if self.shutdown.is_cancelled() {
            let _ = backend.disconnect().await;
            anyhow::bail!("Daemon shutting down before voice pipeline boot completed");
        }

        let initial = self.initial_channels.lock().await.take().ok_or_else(|| {
            anyhow::anyhow!("Voice pipeline channels were already consumed by an active pipeline")
        })?;

        let (pipe_ctrl_tx, pipe_ctrl_rx) = mpsc::unbounded_channel::<PipelineControl>();
        let mut active_guard = self.active_handle.write().await;
        if let Some(ns_active) = *self.last_client_ns_active.lock().unwrap() {
            let _ = pipe_ctrl_tx.send(PipelineControl::SetClientNsActive(ns_active));
        }

        let task = tokio::spawn(run_voice_pipeline_with_events(
            deps,
            self.shutdown.clone(),
            initial.in_rx,
            initial.call_started_rx,
            pipe_ctrl_rx,
            self.turn_tx.clone(),
            Some(self.ui_event_tx.clone()),
        ));

        let handle = ActivePipelineHandle {
            control_tx: pipe_ctrl_tx,
            backend,
        };
        *active_guard = Some(handle.clone());
        drop(active_guard);
        self.denoiser_loaded.store(has_denoiser, Ordering::SeqCst);
        *self.loaded_speech_spec.lock().await = Some(speech_spec_for(cfg, secrets));
        *self.pipeline_task.lock().await = Some(task);
        Ok(BootOutcome::Booted(handle))
    }

    async fn reload_speech_on(
        &self,
        handle: &ActivePipelineHandle,
        cfg: &AppConfig,
        secrets: &HashMap<String, String>,
        assets: &AssetPaths,
    ) -> Result<()> {
        let desired_spec = speech_spec_for(cfg, secrets);
        let prev_spec = self.loaded_speech_spec.lock().await.clone();
        let stt_changed = prev_spec.as_ref().is_none_or(|p| p.stt != desired_spec.stt);
        let tts_changed = prev_spec.as_ref().is_none_or(|p| p.tts != desired_spec.tts);

        let shared_t3_audio = if (stt_changed || tts_changed) && cfg.speech.backend == "t3" {
            Some(Arc::new(T3AudioCppAdapter::new(
                cfg.speech.t3_voice_url.clone(),
                resolve_t3_audio_token(cfg, secrets),
            )))
        } else {
            None
        };

        let new_stt = if stt_changed {
            let ort_lib = assets.lib_dir.join(ort_dylib_filename());
            let ort_dev = init_ort(&ort_lib, cfg.requested_device())
                .with_context(|| format!("Failed to init ORT from {}", ort_lib.display()))?;
            Some(Arc::new(Mutex::new(build_live_stt(
                cfg,
                assets,
                secrets,
                &ort_dev.actual,
                shared_t3_audio.as_ref(),
            )?)))
        } else {
            None
        };
        let new_tts = if tts_changed {
            Some(Arc::new(
                build_live_tts(cfg, assets, secrets, shared_t3_audio.as_ref()).await?,
            ))
        } else {
            None
        };
        let (new_sv, new_vp) = load_speaker_verifier_and_voiceprint(cfg, assets).await?;
        let new_kws = load_optional_kws(cfg, assets, new_vp.is_some());
        let new_ddsd = Arc::new(DdsdGate::new(
            cfg.listening.ddsd.clone(),
            resolve_secret("OPENROUTER_API_KEY", None, secrets),
            None,
        ));
        let (new_vad, loaded_denoiser) = if cfg.audio.host_denoiser == HostDenoiserMode::Gtcrn
            && !self.denoiser_loaded.load(Ordering::SeqCst)
            && assets.models_dir.join("gtcrn_simple.onnx").is_file()
        {
            let (v, has_den) = load_vad_with_optional_denoiser(cfg, assets)?;
            (Some(v), has_den)
        } else {
            (None, self.denoiser_loaded.load(Ordering::SeqCst))
        };

        let (reply_tx, reply_rx) = oneshot::channel();
        handle
            .control_tx
            .send(PipelineControl::ReloadSpeech {
                stt: new_stt,
                tts: new_tts,
                ddsd: new_ddsd,
                kws: new_kws,
                speaker_verifier: new_sv,
                voiceprint: new_vp,
                listening: cfg.listening.clone(),
                ack_policy: cfg.ack_policy,
                hotwords_enabled: cfg.speech.stt.hotwords_enabled.unwrap_or(true),
                host_denoiser: cfg.audio.host_denoiser,
                vad: new_vad,
                reply_tx,
            })
            .map_err(|_| anyhow::anyhow!("Voice pipeline control channel closed"))?;
        reply_rx
            .await
            .context("Voice pipeline dropped ReloadSpeech reply")??;
        self.denoiser_loaded
            .store(loaded_denoiser, Ordering::SeqCst);
        *self.loaded_speech_spec.lock().await = Some(desired_spec);
        Ok(())
    }

    async fn reload_backend_on(
        &self,
        handle: &ActivePipelineHandle,
        cfg: &AppConfig,
        secrets: &HashMap<String, String>,
    ) -> Result<ActivePipelineHandle> {
        let (new_backend, _session_label) =
            build_conversation_backend(cfg, secrets, None, self.verbose).await?;
        let (reply_tx, reply_rx) = oneshot::channel();
        handle
            .control_tx
            .send(PipelineControl::ReloadBackend {
                backend: new_backend.clone(),
                approval_policy: cfg.approval_policy,
                reply_tx,
            })
            .map_err(|_| anyhow::anyhow!("Voice pipeline control channel closed"))?;
        reply_rx
            .await
            .context("Voice pipeline dropped ReloadBackend reply")??;

        let updated = ActivePipelineHandle {
            control_tx: handle.control_tx.clone(),
            backend: new_backend,
        };
        *self.active_handle.write().await = Some(updated.clone());
        Ok(updated)
    }

    async fn shutdown(&self) {
        let task = self.pipeline_task.lock().await.take();
        if let Some(handle) = task {
            handle.abort();
            let _ = handle.await;
        }
        let active = self.active_handle.write().await.take();
        if let Some(handle) = active {
            let _ = handle.backend.disconnect().await;
        }
    }
}

#[async_trait]
impl PipelineStarter for PipelineSupervisor {
    async fn start_or_reload_speech(
        &self,
        cfg: &AppConfig,
        secrets: &HashMap<String, String>,
        assets: &AssetPaths,
        current: Option<&ActivePipelineHandle>,
    ) -> Result<Option<ActivePipelineHandle>> {
        let handle = match current {
            Some(h) => h.clone(),
            None => match self.boot_pipeline_or_existing(cfg, secrets, assets).await? {
                BootOutcome::Booted(booted) => return Ok(Some(booted)),
                BootOutcome::AlreadyRunning(existing) => existing,
            },
        };

        self.reload_speech_on(&handle, cfg, secrets, assets).await?;
        Ok(Some(handle))
    }

    async fn start_or_reload_backend(
        &self,
        cfg: &AppConfig,
        secrets: &HashMap<String, String>,
        assets: &AssetPaths,
        current: Option<&ActivePipelineHandle>,
    ) -> Result<Option<ActivePipelineHandle>> {
        let handle = match current {
            Some(h) => h.clone(),
            None => match self.boot_pipeline_or_existing(cfg, secrets, assets).await? {
                BootOutcome::Booted(booted) => return Ok(Some(booted)),
                BootOutcome::AlreadyRunning(existing) => existing,
            },
        };

        let updated = self.reload_backend_on(&handle, cfg, secrets).await?;
        Ok(Some(updated))
    }
}

fn persist_legacy_transport_migration(path: &Path) {
    if std::fs::symlink_metadata(path)
        .map(|m| m.file_type().is_symlink())
        .unwrap_or(false)
    {
        eprintln!(
            "[pace] skipped rewriting symlinked config {}; update transport.mode to 'app' in its target file",
            path.display()
        );
        return;
    }

    let result: Result<()> = (|| {
        let raw = std::fs::read_to_string(path)?;
        let mut doc: serde_json::Value = serde_json::from_str(&raw)?;
        let obj = doc
            .as_object_mut()
            .context("config root must be a JSON object")?;
        let transport = obj
            .entry("transport".to_string())
            .or_insert_with(|| json!({}));
        let transport_obj = transport
            .as_object_mut()
            .context("config 'transport' field must be a JSON object")?;
        transport_obj.insert("mode".to_string(), json!("app"));
        obj.remove("discord");
        obj.remove("sip");
        let mut out = serde_json::to_string_pretty(&doc)?;
        out.push('\n');
        write_bytes_0600(path, out.as_bytes())
    })();

    match result {
        Ok(()) => eprintln!("[pace] updated {} to transport.mode='app'", path.display()),
        Err(err) => eprintln!(
            "[pace] warning: could not persist transport.mode='app' migration to {}: {err}",
            path.display()
        ),
    }
}

#[allow(clippy::too_many_arguments)]
async fn run_start(
    config: Option<&Path>,
    transport_override: Option<&str>,
    harness: Option<&str>,
    workspace: Option<&Path>,
    model: Option<&str>,
    thread_id: Option<&str>,
    project: Option<&str>,
    approval_policy: Option<&str>,
    ack_policy: Option<&str>,
    listening_mode: Option<&str>,
    assets: &AssetPaths,
    verbose: bool,
    force_pair_mode: bool,
) -> Result<()> {
    let overrides = CliOverrides {
        harness,
        workspace,
        model,
        thread_id,
        project,
        approval_policy,
        ack_policy,
        listening_mode,
        transport: transport_override,
        ..Default::default()
    };

    let default_cfg_path = default_config_path();
    let existing_cfg_path = config
        .map(expand_tilde)
        .or_else(|| default_cfg_path.is_file().then(|| default_cfg_path.clone()));
    let (config_path, cfg) = if let Some(path) = existing_cfg_path {
        let (loaded, migrated) = AppConfig::load_with_migration(Some(&path), overrides)?;
        if migrated {
            persist_legacy_transport_migration(&path);
        }
        (path, loaded)
    } else {
        let mut bootstrapped = AppConfig::load(None, overrides)?;
        if transport_override.is_none() {
            bootstrapped.transport.mode = "app".to_string();
        }
        if bootstrapped.coordinator.workspace_dir.is_none() {
            bootstrapped.coordinator.workspace_dir = std::env::current_dir().ok();
        }
        (default_cfg_path, bootstrapped)
    };

    match cfg.transport.mode.as_str() {
        "app" => {}
        "sim" => {
            bail!("Use `pace sim --sim-port <port>` to drive the simulator suite.");
        }
        other => bail!("Unsupported transport mode '{other}'"),
    }

    let secrets_path = cfg
        .secrets_file
        .as_deref()
        .map(expand_tilde)
        .unwrap_or_else(|| {
            if config.is_some() {
                config_path
                    .parent()
                    .filter(|p| !p.as_os_str().is_empty())
                    .map(|p| p.join("secrets.json"))
                    .unwrap_or_else(default_secrets_path)
            } else {
                default_secrets_path()
            }
        });
    let stored_secrets = if secrets_path.is_file() {
        load_secrets_map(&secrets_path)?
    } else {
        HashMap::new()
    };

    let devices_path = cfg
        .app
        .devices_file
        .as_deref()
        .map(expand_tilde)
        .unwrap_or_else(default_devices_path);
    let identity_path = cfg
        .app
        .identity_file
        .as_deref()
        .map(expand_tilde)
        .unwrap_or_else(default_identity_path);
    let data_dir = assets
        .models_dir
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .map(Path::to_path_buf)
        .unwrap_or_else(default_data_dir);

    let identity = HostIdentity::load_or_create(&identity_path)?;
    let host_endpoint_id = identity.endpoint_id().to_string();
    let registry = DeviceRegistry::load(&devices_path)?;
    let paired_count = registry.active_devices().len();

    let (in_tx, in_rx) = mpsc::unbounded_channel::<IngressAudio>();
    let (turn_tx, turn_rx) = mpsc::unbounded_channel::<OutboundTurn>();
    let (call_started_tx, call_started_rx) = mpsc::unbounded_channel::<()>();
    let (app_ctrl_tx, mut app_ctrl_rx) = mpsc::unbounded_channel::<PipelineControl>();
    let (ui_event_tx, _) = broadcast::channel::<PipelineUiEvent>(128);
    let shutdown = CancellationToken::new();

    let supervisor = PipelineSupervisor::new(
        shutdown.clone(),
        in_rx,
        call_started_rx,
        turn_tx,
        ui_event_tx.clone(),
        verbose,
    );

    let devices_lock = Arc::new(Mutex::new(()));

    // ControlPlane and the Iroh endpoint start before ONNX model loading so QR pairing is immediate.
    let control_plane = ControlPlane::new(ControlPlaneInit {
        host_name: identity.host_name.clone(),
        host_endpoint_id: host_endpoint_id.clone(),
        config_path,
        secrets_path,
        devices_path: devices_path.clone(),
        devices_lock: devices_lock.clone(),
        data_dir: data_dir.clone(),
        cfg: cfg.clone(),
        secrets: stored_secrets.clone(),
        assets_paths: assets.clone(),
        pipeline_handle: None,
        pipeline_starter: supervisor.clone(),
        validation_base_urls: HashMap::new(),
    });

    let mut ui_rx = ui_event_tx.subscribe();
    let ui_cp = control_plane.clone();
    let ui_shutdown = shutdown.clone();
    let ui_forward_task = tokio::spawn(async move {
        loop {
            tokio::select! {
                biased;
                _ = ui_shutdown.cancelled() => break,
                res = ui_rx.recv() => {
                    match res {
                        Ok(ev) => ui_cp.emit_pipeline_event(ev),
                        Err(broadcast::error::RecvError::Lagged(_)) => continue,
                        Err(broadcast::error::RecvError::Closed) => break,
                    }
                }
            }
        }
    });

    // Proxy transport-level PipelineControl messages (e.g. SetClientNsActive) into whichever
    // pipeline handle is currently active, even if the pipeline boots later out of setup_pending.
    let proxy_handle = supervisor.active_handle.clone();
    let proxy_last_ns = supervisor.last_client_ns_active.clone();
    let proxy_shutdown = shutdown.clone();
    let ctrl_proxy_task = tokio::spawn(async move {
        loop {
            tokio::select! {
                biased;
                _ = proxy_shutdown.cancelled() => break,
                maybe_cmd = app_ctrl_rx.recv() => {
                    let Some(cmd) = maybe_cmd else { break };
                    if let PipelineControl::SetClientNsActive(active) = cmd {
                        *proxy_last_ns.lock().unwrap() = Some(active);
                    }
                    if let Some(active) = proxy_handle.read().await.as_ref() {
                        let _ = active.control_tx.send(cmd);
                    }
                }
            }
        }
    });

    let sig_shutdown = shutdown.clone();
    let sig_task = tokio::spawn(async move {
        #[cfg(unix)]
        {
            let mut sigterm =
                tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()).ok();
            tokio::select! {
                _ = tokio::signal::ctrl_c() => {}
                _ = async {
                    if let Some(ref mut s) = sigterm {
                        s.recv().await;
                    } else {
                        std::future::pending::<()>().await;
                    }
                } => {}
            }
        }
        #[cfg(not(unix))]
        {
            let _ = tokio::signal::ctrl_c().await;
        }
        sig_shutdown.cancel();
    });

    eprintln!(
        "[pace] host='{}' endpoint={} paired_devices={} pair_mode={}",
        identity.host_name,
        host_endpoint_id,
        paired_count,
        force_pair_mode || paired_count == 0
    );

    let server_cfg = IrohAppServerConfig {
        identity,
        devices_path,
        devices_lock,
        relay_url: cfg.app.relay_url.clone(),
        force_pair_mode,
        loopback_only: false,
        print_qr: true,
    };
    let channels = IrohAppSessionChannels {
        in_tx,
        turn_rx,
        call_started_tx,
        control_tx: app_ctrl_tx,
    };

    let daemon_start_res = spawn_iroh_app_daemon(
        server_cfg,
        control_plane.clone(),
        channels,
        shutdown.clone(),
        verbose,
    )
    .await;

    let daemon_res = match daemon_start_res {
        Ok(started) => {
            let missing_assets = missing_assets_for_config(&cfg, &data_dir);
            let boot_task = if missing_assets.is_empty() {
                let boot_cp = control_plane.clone();
                let boot_shutdown = shutdown.clone();
                Some(tokio::spawn(async move {
                    match boot_cp.boot_initial_pipeline().await {
                        Ok(Some((speech_mode, harness))) => {
                            if !boot_shutdown.is_cancelled() {
                                eprintln!(
                                    "[pace] voice pipeline ready (speech={speech_mode}, harness={harness})"
                                );
                            }
                        }
                        Ok(None) => {}
                        Err(e) => {
                            if !boot_shutdown.is_cancelled() {
                                eprintln!(
                                    "[pace] voice pipeline deferred (setup_pending): {e}; pair the PACE Android app to finish setup"
                                );
                            }
                        }
                    }
                }))
            } else {
                eprintln!(
                    "[pace] missing {} runtime asset(s); starting in setup_pending mode (pair the PACE Android app to download & configure)",
                    missing_assets.len()
                );
                None
            };

            let res = match started.join_handle.await {
                Ok(inner) => inner,
                Err(e) if e.is_cancelled() => Ok(()),
                Err(e) => Err(anyhow::anyhow!("Iroh app daemon task panicked: {e}")),
            };
            if let Some(bt) = boot_task {
                bt.abort();
                let _ = bt.await;
            }
            res
        }
        Err(e) => Err(e),
    };

    shutdown.cancel();
    sig_task.abort();
    ui_forward_task.abort();
    ctrl_proxy_task.abort();
    let _ = sig_task.await;
    let _ = ui_forward_task.await;
    let _ = ctrl_proxy_task.await;
    supervisor.shutdown().await;

    daemon_res
}

fn run_devices(action: DevicesAction, config: Option<&Path>) -> Result<()> {
    let devices_path = if let Some(p) = config {
        let cfg = AppConfig::load(Some(&expand_tilde(p)), CliOverrides::default())?;
        cfg.app
            .devices_file
            .as_deref()
            .map(expand_tilde)
            .unwrap_or_else(default_devices_path)
    } else {
        let default_cfg = default_config_path();
        if default_cfg.is_file() {
            AppConfig::load(Some(&default_cfg), CliOverrides::default())
                .ok()
                .and_then(|cfg| cfg.app.devices_file)
                .map(|p| expand_tilde(&p))
                .unwrap_or_else(default_devices_path)
        } else {
            default_devices_path()
        }
    };
    let mut reg = DeviceRegistry::load(&devices_path)?;

    match action {
        DevicesAction::List { json } => {
            if json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&json!({
                        "devices_path": devices_path,
                        "active_count": reg.active_devices().len(),
                        "devices": reg.devices,
                    }))?
                );
            } else if reg.devices.is_empty() {
                println!("No paired devices ({})", devices_path.display());
            } else {
                println!(
                    "{:<22} {:<24} {:<10} {:<10} {:<12} {:<12}",
                    "DEVICE_ID", "NAME", "PLATFORM", "STATUS", "PAIRED_AT", "LAST_SEEN"
                );
                for dev in &reg.devices {
                    let status = if dev.revoked_at_unix.is_some() {
                        "revoked"
                    } else {
                        "active"
                    };
                    println!(
                        "{:<22} {:<24} {:<10} {:<10} {:<12} {:<12}",
                        dev.device_id,
                        dev.name,
                        dev.platform,
                        status,
                        dev.paired_at_unix,
                        dev.last_seen_unix
                    );
                }
            }
            Ok(())
        }
        DevicesAction::Revoke { device_id } => {
            if !reg.revoke(&device_id) {
                bail!(
                    "Device '{device_id}' not found or already revoked in {}",
                    devices_path.display()
                );
            }
            reg.save_0600(&devices_path)?;
            println!("Revoked device {device_id}");
            Ok(())
        }
        DevicesAction::RevokeAll => {
            let count = reg.revoke_all();
            if count > 0 || devices_path.exists() {
                reg.save_0600(&devices_path)?;
            }
            println!("Revoked {count} device(s)");
            Ok(())
        }
    }
}

async fn run_app_selftest(as_json: bool) -> Result<()> {
    let temp_dir = std::env::temp_dir().join(format!(
        "pace-app-selftest-{}",
        uuid::Uuid::new_v4().simple()
    ));
    std::fs::create_dir_all(&temp_dir)
        .with_context(|| format!("Failed to create temp dir {}", temp_dir.display()))?;
    let devices_path = temp_dir.join("devices.json");
    let cp = ControlPlane::for_selftest(
        &temp_dir,
        "pace-selftest".to_string(),
        "selftest-endpoint".to_string(),
    );
    let res =
        run_app_selftest_with_dispatcher_and_lock(cp.clone(), devices_path, cp.devices_lock())
            .await;
    let _ = std::fs::remove_dir_all(&temp_dir);
    let report = res?;

    let all_ok = report.unauthorized_rejected
        && report.qr_pairing_ok
        && report.token_replay_rejected
        && report.paired_reconnect_and_rpc_ok
        && report.opus_datagram_roundtrip_ok
        && report.revoked_device_rejected;

    if as_json {
        println!("{}", serde_json::to_string_pretty(&report)?);
    } else {
        println!(
            "PACE app-selftest: passed={all_ok} unauthorized_rejected={} qr_pairing_ok={} token_replay_rejected={} paired_reconnect_and_rpc_ok={} opus_datagram_roundtrip_ok={} revoked_device_rejected={} roundtrip_ms={:.2}",
            report.unauthorized_rejected,
            report.qr_pairing_ok,
            report.token_replay_rejected,
            report.paired_reconnect_and_rpc_ok,
            report.opus_datagram_roundtrip_ok,
            report.revoked_device_rejected,
            report.roundtrip_ms
        );
    }

    if !all_ok {
        bail!("PACE app-selftest failed: one or more transport checks returned false");
    }
    Ok(())
}

#[tokio::main]
async fn main() -> Result<()> {
    #[allow(deprecated)]
    let _ = rustls::crypto::ring::default_provider().install_default();
    let cli = Cli::parse();
    let command = cli.command.unwrap_or(Commands::Start {
        config: None,
        transport: None,
        harness: None,
        workspace: None,
        model: None,
        thread_id: None,
        project: None,
        approval_policy: None,
        ack_policy: None,
        listening_mode: None,
        assets_dir: None,
        models_dir: None,
        bin_dir: None,
        lib_dir: None,
        verbose: false,
    });
    match command {
        Commands::Setup {
            non_interactive,
            transport,
            preset,
            harness,
            workspace,
            model,
            skip_download,
            config,
            assets_dir,
            listening_mode,
        } => {
            setup::run_setup(setup::SetupArgs {
                non_interactive,
                transport: transport.as_deref(),
                preset: preset.as_deref(),
                harness: harness.as_deref(),
                workspace: workspace.as_deref(),
                model: model.as_deref(),
                listening_mode: listening_mode.as_deref(),
                skip_download,
                config_path: config.as_deref(),
                assets_dir: assets_dir.as_deref(),
            })
            .await
        }
        Commands::Enroll {
            profile,
            from_wavs,
            test,
            reset,
            config,
            assets_dir,
            models_dir,
            lib_dir,
        } => {
            let assets = AssetPaths::resolve(
                assets_dir.as_deref(),
                models_dir.as_deref(),
                None,
                lib_dir.as_deref(),
                None,
                None,
            );
            run_enroll(profile, from_wavs, test, reset, config.as_deref(), &assets)
        }
        Commands::InstallSkill { harness, dir } => {
            let extra = dir.into_iter().collect::<Vec<_>>();
            let installed = skill::install_pace_voice_skill(harness.as_deref(), &extra)?;
            for p in &installed {
                println!("Installed pace-voice skill: {}", p.display());
            }
            Ok(())
        }
        Commands::Init {
            path,
            preset,
            force,
        } => run_init(&path, &preset, force),
        Commands::Doctor {
            config,
            assets_dir,
            models_dir,
            bin_dir,
            lib_dir,
            t3_url,
            json,
        } => {
            let assets = AssetPaths::resolve(
                assets_dir.as_deref(),
                models_dir.as_deref(),
                bin_dir.as_deref(),
                lib_dir.as_deref(),
                None,
                None,
            );
            run_doctor(config.as_deref(), &assets, t3_url.as_deref(), json).await
        }
        Commands::Start {
            config,
            transport,
            harness,
            workspace,
            model,
            thread_id,
            project,
            approval_policy,
            ack_policy,
            listening_mode,
            assets_dir,
            models_dir,
            bin_dir,
            lib_dir,
            verbose,
        } => {
            let assets = AssetPaths::resolve(
                assets_dir.as_deref(),
                models_dir.as_deref(),
                bin_dir.as_deref(),
                lib_dir.as_deref(),
                None,
                None,
            );
            run_start(
                config.as_deref(),
                transport.as_deref(),
                harness.as_deref(),
                workspace.as_deref(),
                model.as_deref(),
                thread_id.as_deref(),
                project.as_deref(),
                approval_policy.as_deref(),
                ack_policy.as_deref(),
                listening_mode.as_deref(),
                &assets,
                verbose,
                false,
            )
            .await
        }
        Commands::Pair {
            config,
            assets_dir,
            models_dir,
            bin_dir,
            lib_dir,
            verbose,
        } => {
            let assets = AssetPaths::resolve(
                assets_dir.as_deref(),
                models_dir.as_deref(),
                bin_dir.as_deref(),
                lib_dir.as_deref(),
                None,
                None,
            );
            run_start(
                config.as_deref(),
                Some("app"),
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                &assets,
                verbose,
                true,
            )
            .await
        }
        Commands::Devices { action, config } => run_devices(action, config.as_deref()),
        Commands::AppSelftest { json } => run_app_selftest(json).await,
        Commands::Repl {
            config,
            sim_port,
            cloud_base_url,
            harness,
            workspace,
            model,
            thread_id,
            project,
            approval_policy,
            ack_policy,
        } => {
            repl::run_repl(repl::ReplArgs {
                config_path: config.as_deref(),
                sim_port,
                cloud_base_url: cloud_base_url.as_deref(),
                harness: harness.as_deref(),
                workspace: workspace.as_deref(),
                model: model.as_deref(),
                thread_id: thread_id.as_deref(),
                project: project.as_deref(),
                approval_policy: approval_policy.as_deref(),
                ack_policy: ack_policy.as_deref(),
            })
            .await
        }
        Commands::Sim {
            sim_port,
            config,
            speech_mode,
            speech_backend,
            approval_policy,
            ack_policy,
            listening_mode,
            device,
            cloud_base_url,
            coalesce_ms,
            assets_dir,
            models_dir,
            bin_dir,
            lib_dir,
            fixtures_dir,
            scenarios_file,
            out,
        } => {
            let assets = AssetPaths::resolve(
                assets_dir.as_deref(),
                models_dir.as_deref(),
                bin_dir.as_deref(),
                lib_dir.as_deref(),
                fixtures_dir.as_deref(),
                scenarios_file.as_deref(),
            );
            run_sim(SimRunArgs {
                sim_port,
                config: config.as_deref(),
                speech_mode: speech_mode.as_deref(),
                speech_backend: speech_backend.as_deref(),
                approval_policy: approval_policy.as_deref(),
                ack_policy: ack_policy.as_deref(),
                listening_mode: listening_mode.as_deref(),
                device: device.as_deref(),
                cloud_base_url: cloud_base_url.as_deref(),
                coalesce_ms,
                assets,
                out: out.as_deref(),
            })
            .await
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::CommandFactory;

    #[test]
    fn pace_version_matches_override_or_cargo_pkg_version() {
        let expected = match option_env!("PACE_VERSION_OVERRIDE") {
            Some(v) if !v.is_empty() => v,
            _ => env!("CARGO_PKG_VERSION"),
        };
        assert_eq!(PACE_VERSION, expected);
        assert_eq!(Cli::command().get_version(), Some(PACE_VERSION));
    }
}
