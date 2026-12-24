mod assets;
mod audio;
mod backend;
mod cli;
mod config;
mod registry;
mod repl;
mod setup;
mod sim;
mod skill;
mod speech;
mod transport;
mod voice_loop;

use anyhow::{Context, Result, bail};
use assets::resolve_silero_vad_path;
use audio::{FRAME_SAMPLES, WavAudio};
use backend::{
    ConversationBackend, build_conversation_backend,
    cli_harness::{default_binary_for_harness, resolve_binary_on_path},
    t3code::probe_ws_handshake,
};
use clap::Parser;
use cli::{Cli, Commands};
use config::{
    AppConfig, CliOverrides, ListeningMode, resolve_secret, stt_api_key_env, tts_api_key_env,
};
use serde_json::json;
use sim::{AssetPaths, SimRunArgs, run_sim};
use speech::{
    backchannel::BackchannelDetector,
    cloud::{CloudSttClient, CloudTtsClient},
    ddsd::DdsdGate,
    init_ort,
    kws::Zipformer2Kws,
    ort_dylib_filename,
    speaker::{SpeakerVerifier, VoiceprintStore, cosine_similarity, evaluate_sv_score},
    stt::load_local_stt,
    t3_audio_cpp::T3AudioCppAdapter,
    tts::{PhononTtsSidecar, PocketTtsServer},
    turn::SmartTurnDetector,
    vad::{IngressAudio, SIREN_PEAK_BIN_CONC_MAX, SileroVad},
};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tokio::sync::{Mutex, mpsc};
use tokio_util::sync::CancellationToken;
use transport::{discord_dave::DiscordDaveTransport, sip_rtp};
use voice_loop::{
    LiveStt, LiveTts, OutboundTurn, PipelineControl, VoicePipelineDeps, run_voice_pipeline,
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
    let cfg = AppConfig::load(config, CliOverrides::default())?;
    let secrets = cfg.secrets_map()?;

    let ort_ok = assets.lib_dir.join(ort_dylib_filename()).is_file();
    let silero_ok = assets.models_dir.join("silero_vad.onnx").is_file();
    let silero_op15_ok = assets.models_dir.join("silero_vad_16k_op15.onnx").is_file();
    let campplus_ok = assets
        .models_dir
        .join("3dspeaker_speech_campplus_sv_en_voxceleb_16k.onnx")
        .is_file();
    let backchannel_ok = assets.models_dir.join("backchannel-fp32.onnx").is_file();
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
    let discord_tok_ok = resolve_secret(
        &cfg.discord.bot_token_env,
        cfg.discord.bot_token.as_deref(),
        &secrets,
    )
    .is_some();
    let sip_pw_ok =
        resolve_secret(&cfg.sip.password_env, cfg.sip.password.as_deref(), &secrets).is_some();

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

    #[cfg(target_arch = "x86_64")]
    let avx2_ok = std::arch::is_x86_feature_detected!("avx2");
    #[cfg(not(target_arch = "x86_64"))]
    let avx2_ok = true;

    let report = json!({
        "project": "pace",
        "version": env!("CARGO_PKG_VERSION"),
        "config_valid": true,
        "cpu_avx2": avx2_ok,
        "speech_mode": cfg.effective_speech_mode(),
        "speech_backend_label": cfg.speech_backend_label(),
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
            "DISCORD_BOT_TOKEN": discord_tok_ok,
            "PACE_T3_TOKEN": has_env("PACE_T3_TOKEN"),
            "PACE_SIP_PASSWORD": sip_pw_ok
        },
        "transports": {
            "sim": true,
            "sip_bind_addr": cfg.sip.bind_addr,
            "sip_allowed_cidrs": cfg.sip.allowed_cidrs,
            "discord_dave_ready": DiscordDaveTransport::is_ready()
        },
        "t3_voice_probe": t3_probe
    });

    if as_json {
        println!("{}", serde_json::to_string_pretty(&report)?);
    } else {
        println!(
            "PACE {} | speech={} | harness={} (ready={}, skill={}) | approval={} ack={} | local_assets={}/{}/{} | sip_pw={} | discord_dave={}",
            env!("CARGO_PKG_VERSION"),
            cfg.effective_speech_mode(),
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
            sip_pw_ok,
            DiscordDaveTransport::is_ready()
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
    let cfg = AppConfig::load(config, CliOverrides::default())?;
    let vp_path = cfg.effective_voiceprint_path();
    let profile_name = profile
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("default")
        .to_string();

    if reset {
        let mut store = VoiceprintStore::load(&vp_path)?;
        let removed = store.profiles.remove(&profile_name).is_some();
        if store.profiles.is_empty() && vp_path.exists() {
            std::fs::remove_file(&vp_path)
                .with_context(|| format!("Failed to remove {}", vp_path.display()))?;
        } else if removed {
            store.save_0600(&vp_path)?;
        }
        println!(
            "{}",
            serde_json::to_string_pretty(&json!({
                "action": "reset",
                "profile": profile_name,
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
        store.profiles.insert(vp.name.clone(), vp.clone());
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
        let vp = store
            .profiles
            .get(&profile_name)
            .or_else(|| store.profiles.values().next())
            .with_context(|| {
                format!(
                    "No enrolled voiceprint found at {}; run `pace enroll --from-wavs ...` or Discord `/enroll` first",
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
    println!("  Live voice enrollment in Discord:");
    println!("    Join your PACE voice channel and run `/enroll`");
    Ok(())
}

async fn init_voice_pipeline(
    cfg: &AppConfig,
    assets: &AssetPaths,
    secrets: &std::collections::HashMap<String, String>,
    verbose: bool,
) -> Result<(VoicePipelineDeps, Arc<dyn ConversationBackend>, String)> {
    let ort_lib = assets.lib_dir.join(ort_dylib_filename());
    let ort_dev = init_ort(&ort_lib, cfg.requested_device())
        .with_context(|| format!("Failed to init ORT from {}", ort_lib.display()))?;
    let vad = SileroVad::load(&resolve_silero_vad_path(&assets.models_dir))?;
    let turn = SmartTurnDetector::load(
        &assets.models_dir.join("smart-turn-v3.2-cpu.onnx"),
        cfg.speech.turn.probe_ms,
        cfg.speech.turn.fast_commit_ms,
        cfg.speech.turn.walking_hold_ms,
    )?;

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
                let candidate = store
                    .profiles
                    .get("default")
                    .or_else(|| store.profiles.values().next())
                    .cloned();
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

    let bc_path = assets.models_dir.join("backchannel-fp32.onnx");
    let backchannel = if cfg.listening.backchannel.enabled && bc_path.is_file() {
        Some(BackchannelDetector::load(&bc_path)?)
    } else {
        None
    };

    let kws_dir = assets.models_dir.join("kws-zh-en-3m");
    let need_kws = cfg.listening.mode == ListeningMode::WakeWindow
        || (cfg.listening.mode == ListeningMode::VoiceprintSmart && voiceprint.is_none());
    let kws = if need_kws && kws_dir.join("tokens.txt").is_file() {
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
    };

    let ddsd = Arc::new(DdsdGate::new(
        cfg.listening.ddsd.clone(),
        resolve_secret("OPENROUTER_API_KEY", None, secrets),
        None,
    ));

    let (backend, _session_label) = build_conversation_backend(cfg, secrets, None, verbose).await?;

    let t3_token = cfg
        .backends
        .iter()
        .find(|b| b.id == "t3code")
        .and_then(|t3_cfg| {
            resolve_secret(
                t3_cfg.token_env.as_deref().unwrap_or("PACE_T3_TOKEN"),
                t3_cfg.token.as_deref(),
                secrets,
            )
        });

    let shared_t3_audio = if cfg.speech.backend == "t3" {
        Some(Arc::new(T3AudioCppAdapter::new(
            cfg.speech.t3_voice_url.clone(),
            t3_token,
        )))
    } else {
        None
    };

    let stt = if let Some(t3a) = &shared_t3_audio {
        LiveStt::T3(t3a.clone())
    } else if cfg.speech.stt.mode == "local" {
        LiveStt::Local(load_local_stt(
            &cfg.speech.stt.provider,
            &assets.models_dir,
            ort_dev.actual.clone(),
            cfg.speech.stt.language.as_deref(),
        )?)
    } else {
        let env_k = stt_api_key_env(&cfg.speech.stt.provider);
        LiveStt::Cloud(CloudSttClient::new(
            cfg.speech.stt.provider.clone(),
            cfg.speech.stt.model.clone(),
            cfg.speech.stt.language.clone(),
            cfg.speech.stt.endpoint.clone(),
            resolve_secret(env_k, None, secrets),
            cfg.cloud_base_url.clone(),
        ))
    };

    let tts = if let Some(t3a) = &shared_t3_audio {
        LiveTts::T3(t3a.clone())
    } else if cfg.speech.tts.mode == "local" {
        if matches!(cfg.speech.tts.provider.as_str(), "phonon" | "phonon-31m") {
            LiveTts::LocalPhonon(PhononTtsSidecar::new(
                &assets.bin_dir,
                &assets.models_dir,
                cfg.speech.tts.voice.as_deref(),
            )?)
        } else {
            LiveTts::LocalPocket(
                PocketTtsServer::start(
                    &assets.bin_dir.join("pocket-tts"),
                    &assets.models_dir.join("hf-pocket-tts"),
                    &cfg.speech.pocket_language,
                    cfg.speech.tts.voice.as_deref(),
                )
                .await?,
            )
        }
    } else {
        let env_k = tts_api_key_env(&cfg.speech.tts.provider);
        LiveTts::Cloud(CloudTtsClient::new(
            cfg.speech.tts.provider.clone(),
            cfg.speech.tts.model.clone(),
            cfg.speech.tts.voice.clone(),
            cfg.speech.tts.endpoint.clone(),
            resolve_secret(env_k, None, secrets),
            cfg.cloud_base_url.clone(),
        ))
    };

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
        verbose,
        listening: cfg.listening.clone(),
        speaker_verifier,
        voiceprint,
        voiceprint_path,
        backchannel,
        kws,
        ddsd,
    };
    Ok((deps, backend, ort_dev.actual))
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
) -> Result<()> {
    let mut cfg = AppConfig::load(
        config,
        CliOverrides {
            harness,
            workspace,
            model,
            thread_id,
            project,
            approval_policy,
            ack_policy,
            listening_mode,
            ..Default::default()
        },
    )?;
    if let Some(t) = transport_override {
        cfg.transport.mode = t.to_string();
    }
    match cfg.transport.mode.as_str() {
        "sip" => {
            let secrets = cfg.secrets_map()?;
            let password =
                resolve_secret(&cfg.sip.password_env, cfg.sip.password.as_deref(), &secrets)
                    .with_context(|| {
                        format!(
                            "Set {} before starting the SIP/RTP daemon",
                            cfg.sip.password_env
                        )
                    })?;
            let (deps, backend, actual_dev) =
                init_voice_pipeline(&cfg, assets, &secrets, verbose).await?;

            let shutdown = CancellationToken::new();
            let sd_ctrl = shutdown.clone();
            tokio::spawn(async move {
                let _ = tokio::signal::ctrl_c().await;
                sd_ctrl.cancel();
            });

            let (in_tx, in_rx) = mpsc::unbounded_channel::<IngressAudio>();
            let (turn_tx, mut turn_rx) = mpsc::unbounded_channel::<OutboundTurn>();
            let (sip_out_tx, sip_out_rx) =
                mpsc::unbounded_channel::<(Vec<u8>, CancellationToken)>();
            let (call_started_tx, call_started_rx) = mpsc::unbounded_channel::<()>();
            let (_control_tx, control_rx) = mpsc::unbounded_channel::<PipelineControl>();

            let sd_bridge = shutdown.clone();
            let bridge_task = tokio::spawn(async move {
                loop {
                    tokio::select! {
                        biased;
                        _ = sd_bridge.cancelled() => break,
                        maybe_turn = turn_rx.recv() => {
                            let Some(turn) = maybe_turn else { break };
                            let tx = sip_out_tx.clone();
                            tokio::spawn(async move {
                                let cancel = turn.cancel;
                                let sr = turn.sample_rate;
                                let mut reader = turn.pipe_reader;
                                let pcmu = tokio::task::spawn_blocking(move || {
                                    use std::io::Read;
                                    let mut raw_f32 = Vec::new();
                                    let mut buf = [0u8; 4096];
                                    loop {
                                        match reader.read(&mut buf) {
                                            Ok(0) | Err(_) => break,
                                            Ok(n) => raw_f32.extend_from_slice(&buf[..n]),
                                        }
                                    }
                                    let samples_i16: Vec<i16> = raw_f32
                                        .as_chunks::<4>()
                                        .0
                                        .iter()
                                        .map(|&c| {
                                            let f = f32::from_le_bytes(c);
                                            (f * 32_767.0).clamp(-32_768.0, 32_767.0) as i16
                                        })
                                        .collect();
                                    if sr == 24_000 {
                                        sip_rtp::pcm16_24k_to_pcmu_8k(&samples_i16)
                                    } else {
                                        let step = (sr / 8_000).max(1) as usize;
                                        samples_i16
                                            .iter()
                                            .step_by(step)
                                            .map(|&s| sip_rtp::linear_to_ulaw(s))
                                            .collect()
                                    }
                                })
                                .await
                                .unwrap_or_default();
                                if !pcmu.is_empty() && !cancel.is_cancelled() {
                                    let _ = tx.send((pcmu, cancel));
                                }
                            });
                        }
                    }
                }
            });

            let loop_task = tokio::spawn(run_voice_pipeline(
                deps,
                shutdown.clone(),
                in_rx,
                call_started_rx,
                control_rx,
                turn_tx,
            ));

            println!(
                "PACE SIP/RTP daemon listening on {} (rtp={}:{}, codec=PCMU/8000, harness={}, speech={}, approval={}, ack={}, device={})",
                cfg.sip.bind_addr,
                cfg.sip.advertise_ip,
                cfg.sip.rtp_port,
                cfg.coordinator.harness,
                cfg.speech_backend_label(),
                cfg.approval_policy,
                cfg.ack_policy,
                actual_dev
            );
            let res = sip_rtp::serve_sip_daemon(
                cfg.sip,
                password,
                shutdown,
                in_tx,
                sip_out_rx,
                Some(call_started_tx),
                verbose,
            )
            .await;
            bridge_task.abort();
            loop_task.abort();
            drop(_control_tx);
            let _ = backend.disconnect().await;
            res
        }
        "discord" => {
            #[cfg(feature = "discord-dave")]
            {
                let secrets = cfg.secrets_map()?;
                let bot_token = resolve_secret(
                    &cfg.discord.bot_token_env,
                    cfg.discord.bot_token.as_deref(),
                    &secrets,
                )
                .with_context(|| {
                    format!(
                        "Set {} (or run `pace setup`) before starting Discord voice mode",
                        cfg.discord.bot_token_env
                    )
                })?;
                if cfg.discord.allowed_user_ids.is_empty() {
                    bail!(
                        "discord.allowed_user_ids is empty; refusing to start Discord voice daemon without an owner allowlist"
                    );
                }
                let (deps, backend, actual_dev) =
                    init_voice_pipeline(&cfg, assets, &secrets, verbose).await?;

                let shutdown = CancellationToken::new();
                let sd_ctrl = shutdown.clone();
                tokio::spawn(async move {
                    let _ = tokio::signal::ctrl_c().await;
                    sd_ctrl.cancel();
                });

                let (in_tx, in_rx) = mpsc::unbounded_channel::<IngressAudio>();
                let (turn_tx, turn_rx) = mpsc::unbounded_channel::<OutboundTurn>();
                let (call_started_tx, call_started_rx) = mpsc::unbounded_channel::<()>();
                let (control_tx, control_rx) = mpsc::unbounded_channel::<PipelineControl>();

                let loop_task = tokio::spawn(run_voice_pipeline(
                    deps,
                    shutdown.clone(),
                    in_rx,
                    call_started_rx,
                    control_rx,
                    turn_tx,
                ));

                println!(
                    "PACE Discord Voice DAVE daemon starting (harness={}, speech={}, listening={}, approval={}, ack={}, device={}, allowed_users={})",
                    cfg.coordinator.harness,
                    cfg.speech_backend_label(),
                    cfg.listening.mode,
                    cfg.approval_policy,
                    cfg.ack_policy,
                    actual_dev,
                    cfg.discord.allowed_user_ids.len()
                );
                let res = transport::discord_dave::serve_discord_daemon(
                    cfg.discord,
                    bot_token,
                    shutdown,
                    in_tx,
                    turn_rx,
                    call_started_tx,
                    control_tx,
                    cfg.listening.unmute_opens_window,
                    backend.clone(),
                    verbose,
                )
                .await;
                loop_task.abort();
                let _ = backend.disconnect().await;
                res
            }
            #[cfg(not(feature = "discord-dave"))]
            {
                bail!(
                    "Discord DAVE transport is not compiled into this build (discord_dave_ready=false). Rebuild with default features or use --transport sip."
                );
            }
        }
        "sim" => {
            bail!("Use `pace sim --sim-port <port>` to drive the simulator suite.");
        }
        other => bail!("Unsupported transport mode '{other}'"),
    }
}

#[tokio::main]
async fn main() -> Result<()> {
    #[allow(deprecated)]
    let _ = rustls::crypto::ring::default_provider().install_default();
    let cli = Cli::parse();
    match cli.command {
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
            )
            .await
        }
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
        Commands::SipSelftest { json } => {
            let rep = sip_rtp::run_loopback_selftest().await?;
            let payload = json!({
                "sip_selftest_ok": true,
                "disallowed_caller_403": rep.disallowed_caller_403,
                "unauth_ack_rejected_403": rep.unauth_ack_rejected_403,
                "unauth_bye_rejected_481": rep.unauth_bye_rejected_481,
                "options_200_ok": rep.options_200_ok,
                "unauth_challenge_401": rep.unauth_challenge_401,
                "registered": rep.registered,
                "invite_200_ok": rep.invite_200_ok,
                "ack_received": rep.ack_received,
                "rtp_packets_sent": rep.rtp_packets_sent,
                "rtp_packets_received": rep.rtp_packets_received,
                "codec_negotiated": rep.codec_negotiated,
                "no_g722_advertised": rep.no_g722_advertised,
                "bye_200_ok": rep.bye_200_ok,
                "roundtrip_ms": round2(rep.roundtrip_ms),
            });
            if json {
                println!("{}", serde_json::to_string_pretty(&payload)?);
            } else {
                println!(
                    "sip_selftest_ok=true codec={} roundtrip_ms={}",
                    rep.codec_negotiated,
                    round2(rep.roundtrip_ms)
                );
            }
            Ok(())
        }
    }
}
