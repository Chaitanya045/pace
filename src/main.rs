mod audio;
mod backend;
mod brain;
mod cli;
mod config;
mod registry;
mod repl;
mod sim;
mod speech;
mod transport;

use anyhow::{Context, Result, bail};
use audio::{FRAME_MS, FRAME_SAMPLES};
use backend::{ShellEvent, t3code::T3CodeDualBackend};
use brain::VoiceBrain;
use clap::Parser;
use cli::{Cli, Commands};
use config::{
    AppConfig, CliOverrides, brain_api_key_env, resolve_secret, stt_api_key_env, tts_api_key_env,
};
use registry::SessionRegistry;
use serde_json::json;
use sim::{AssetPaths, SimRunArgs, run_sim};
use speech::{
    cloud::{CloudSttClient, CloudTtsClient},
    init_ort, ort_dylib_filename,
    stt::{LocalSttEngine, load_local_stt},
    t3_audio_cpp::T3AudioCppAdapter,
    tts::PocketTtsServer,
    turn::SmartTurnDetector,
    vad::SileroVad,
};
use std::collections::VecDeque;
use std::path::Path;
use std::sync::Arc;
use tokio::sync::{Mutex, mpsc};
use tokio_util::sync::CancellationToken;
use transport::{discord_dave::DiscordDaveTransport, sip_rtp};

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
        "local" => include_str!("../configs/local.example.json"),
        "hybrid" => include_str!("../configs/hybrid.example.json"),
        "cloud" => include_str!("../configs/cloud.example.json"),
        "t3-audio-cpp" => include_str!("../configs/t3-audio-cpp.example.json"),
        other => bail!("Unknown preset '{other}': expected local|hybrid|cloud|t3-audio-cpp"),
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
    let cfg = AppConfig::load(
        config,
        CliOverrides {
            speech_mode: None,
            brain_mode: None,
            speech_backend: None,
            device: None,
            cloud_base_url: None,
            coalesce_ms: None,
            sim_port: None,
        },
    )?;
    let secrets = cfg.secrets_map()?;

    let ort_ok = assets.lib_dir.join(ort_dylib_filename()).is_file();
    let silero_ok = assets.models_dir.join("silero_vad.onnx").is_file();
    let turn_ok = assets.models_dir.join("smart-turn-v3.2-cpu.onnx").is_file();
    let moonshine_ok = assets
        .models_dir
        .join("moonshine-tiny-en-int8/encode.int8.onnx")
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

    let t3_url = t3_url_override
        .map(String::from)
        .unwrap_or_else(|| cfg.speech.t3_voice_url.clone());
    let t3_probe = match T3AudioCppAdapter::new(t3_url.clone(), None)
        .probe_status()
        .await
    {
        Ok((status, _)) => json!({ "reachable": true, "url": t3_url, "http_status": status }),
        Err(e) => json!({ "reachable": false, "url": t3_url, "error": e.to_string() }),
    };

    let has_env = |k: &str| resolve_secret(k, None, &secrets).is_some();
    let sip_pw_ok =
        resolve_secret(&cfg.sip.password_env, cfg.sip.password.as_deref(), &secrets).is_some();

    let report = json!({
        "project": "pace",
        "version": env!("CARGO_PKG_VERSION"),
        "config_valid": true,
        "speech_mode": cfg.effective_speech_mode(),
        "speech_backend_label": cfg.speech_backend_label(),
        "brain_backend_label": cfg.brain_backend_label(),
        "assets": {
            "models_dir": assets.models_dir,
            "bin_dir": assets.bin_dir,
            "lib_dir": assets.lib_dir,
            "ort_dylib": ort_ok,
            "ort_dylib_name": ort_dylib_filename(),
            "silero_vad_onnx": silero_ok,
            "smart_turn_v3_2_onnx": turn_ok,
            "moonshine_tiny_en_int8": moonshine_ok,
            "parakeet_tdt_0_6b_v2_int8": parakeet_ok,
            "cohere_transcribe_2_0_nano_int8": cohere_ok,
            "pocket_tts_bin": pocket_ok
        },
        "secrets_present": {
            "OPENCODE_API_KEY": has_env("OPENCODE_API_KEY"),
            "GROQ_API_KEY": has_env("GROQ_API_KEY"),
            "DEEPGRAM_API_KEY": has_env("DEEPGRAM_API_KEY"),
            "INWORLD_API_KEY": has_env("INWORLD_API_KEY"),
            "OPENAI_API_KEY": has_env("OPENAI_API_KEY"),
            "FISH_API_KEY": has_env("FISH_API_KEY"),
            "GEMINI_API_KEY": has_env("GEMINI_API_KEY"),
            "MISTRAL_API_KEY": has_env("MISTRAL_API_KEY"),
            "DISCORD_BOT_TOKEN": has_env(&cfg.discord.bot_token_env),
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
            "PACE {} | speech={} | brain={} | local_assets={}/{}/{} | sip_pw={} | discord_dave={}",
            env!("CARGO_PKG_VERSION"),
            cfg.effective_speech_mode(),
            cfg.brain_backend_label(),
            if ort_ok { "ort" } else { "missing-ort" },
            if silero_ok && turn_ok && (parakeet_ok || cohere_ok || moonshine_ok) {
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

enum LiveStt {
    Local(Box<dyn LocalSttEngine>),
    Cloud(CloudSttClient),
    T3(Arc<T3AudioCppAdapter>),
    GeminiLiveBypass,
}

impl LiveStt {
    async fn transcribe(&mut self, pcm16: &[i16], hotwords: &[String]) -> Result<String> {
        match self {
            LiveStt::Local(m) => Ok(m.transcribe(pcm16, hotwords)?.0),
            LiveStt::Cloud(c) => Ok(c.transcribe(pcm16, hotwords, None).await?.0),
            LiveStt::T3(t) => Ok(t.transcribe(pcm16, None).await?.0),
            LiveStt::GeminiLiveBypass => Ok(String::new()),
        }
    }
}

enum LiveTts {
    Local(PocketTtsServer),
    Cloud(CloudTtsClient),
    T3(Arc<T3AudioCppAdapter>),
    GeminiLiveBypass,
}

impl LiveTts {
    async fn synthesize_wav(&self, text: &str, cancel: CancellationToken) -> Result<Vec<u8>> {
        let res = match self {
            LiveTts::Local(s) => s.synthesize_streaming(text, cancel).await?,
            LiveTts::Cloud(c) => c.synthesize_streaming(text, cancel).await?,
            LiveTts::T3(t) => t.synthesize_streaming(text, cancel).await?,
            LiveTts::GeminiLiveBypass => return Ok(Vec::new()),
        };
        Ok(res.audio_bytes)
    }
}

async fn run_start(
    config: Option<&Path>,
    transport_override: Option<&str>,
    assets: &AssetPaths,
    verbose: bool,
) -> Result<()> {
    let mut cfg = AppConfig::load(
        config,
        CliOverrides {
            speech_mode: None,
            brain_mode: None,
            speech_backend: None,
            device: None,
            cloud_base_url: None,
            coalesce_ms: None,
            sim_port: None,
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

            let ort_lib = assets.lib_dir.join(ort_dylib_filename());
            let ort_dev = init_ort(&ort_lib, cfg.requested_device())
                .with_context(|| format!("Failed to init ORT from {}", ort_lib.display()))?;
            let mut vad = SileroVad::load(&assets.models_dir.join("silero_vad.onnx"))?;
            let mut turn = SmartTurnDetector::load(
                &assets.models_dir.join("smart-turn-v3.2-cpu.onnx"),
                cfg.speech.turn.probe_ms,
                cfg.speech.turn.fast_commit_ms,
                cfg.speech.turn.walking_hold_ms,
            )?;

            let t3_cfg = cfg
                .backends
                .iter()
                .find(|b| b.id == "t3code")
                .context("Missing t3code backend configuration")?;
            let t3_token = resolve_secret(
                t3_cfg.token_env.as_deref().unwrap_or("PACE_T3_TOKEN"),
                t3_cfg.token.as_deref(),
                &secrets,
            );
            let t3_backend = T3CodeDualBackend::new(
                t3_cfg.url.clone(),
                t3_token.clone(),
                t3_cfg.cli_path.clone(),
            );
            t3_backend.connect_ws().await.with_context(|| {
                format!(
                    "Failed to connect to T3 Code backend at {} (set PACE_T3_TOKEN if required)",
                    t3_cfg.url
                )
            })?;
            // Subscribe before subscribe_shell so updates emitted during model/TTS init are buffered.
            let mut ev_rx = t3_backend.subscribe_events();
            let (projects, threads) = t3_backend.subscribe_shell().await?;
            let registry = Arc::new(Mutex::new(SessionRegistry::new(
                cfg.effective_coalesce_ms(),
            )));
            registry
                .lock()
                .await
                .apply_event(ShellEvent::Snapshot { projects, threads });

            let shared_t3_audio = if cfg.speech.backend == "t3" {
                Some(Arc::new(T3AudioCppAdapter::new(
                    cfg.speech.t3_voice_url.clone(),
                    t3_token.clone(),
                )))
            } else {
                None
            };

            let mut stt = if let Some(t3a) = &shared_t3_audio {
                LiveStt::T3(t3a.clone())
            } else if cfg.uses_gemini_live_audio() {
                LiveStt::GeminiLiveBypass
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
                    resolve_secret(env_k, None, &secrets),
                    cfg.cloud_base_url.clone(),
                ))
            };

            let tts = if let Some(t3a) = &shared_t3_audio {
                LiveTts::T3(t3a.clone())
            } else if cfg.uses_gemini_live_audio() {
                LiveTts::GeminiLiveBypass
            } else if cfg.speech.tts.mode == "local" {
                LiveTts::Local(
                    PocketTtsServer::start(
                        &assets.bin_dir.join("pocket-tts"),
                        &assets.models_dir.join("hf-pocket-tts"),
                        &cfg.speech.pocket_language,
                    )
                    .await?,
                )
            } else {
                let env_k = tts_api_key_env(&cfg.speech.tts.provider);
                LiveTts::Cloud(CloudTtsClient::new(
                    cfg.speech.tts.provider.clone(),
                    cfg.speech.tts.model.clone(),
                    cfg.speech.tts.voice.clone(),
                    cfg.speech.tts.endpoint.clone(),
                    resolve_secret(env_k, None, &secrets),
                    cfg.cloud_base_url.clone(),
                ))
            };

            let brain_key = if cfg.brain.mode == "cloud" {
                resolve_secret(brain_api_key_env(&cfg.brain.provider), None, &secrets)
            } else {
                None
            };
            let brain = VoiceBrain::new(cfg.brain.clone(), cfg.cloud_base_url.clone(), brain_key);

            let shutdown = CancellationToken::new();
            let sd_ctrl = shutdown.clone();
            tokio::spawn(async move {
                let _ = tokio::signal::ctrl_c().await;
                sd_ctrl.cancel();
            });

            let (in_tx, mut in_rx) = mpsc::unbounded_channel::<Vec<i16>>();
            let (out_tx, out_rx) = mpsc::unbounded_channel::<(Vec<u8>, CancellationToken)>();
            let (call_started_tx, mut call_started_rx) = mpsc::unbounded_channel::<()>();

            let reg_ev = registry.clone();
            let ev_task = tokio::spawn(async move {
                while let Ok(ev) = ev_rx.recv().await {
                    reg_ev.lock().await.apply_event(ev);
                }
            });

            let sd_loop = shutdown.clone();
            let probe_ms = cfg.speech.turn.probe_ms;
            let fast_commit_ms = cfg.speech.turn.fast_commit_ms;
            let walking_hold_ms = cfg.speech.turn.walking_hold_ms;
            let min_fast_samples = turn.min_fast_commit_samples;
            let confident_eot = turn.confident_eot_prob;

            let loop_task = tokio::spawn(async move {
                let mut pcm_fifo: VecDeque<i16> = VecDeque::new();
                let mut pre_roll: VecDeque<Vec<i16>> = VecDeque::new();
                let mut captured: Vec<i16> = Vec::new();
                let mut speech_started = false;
                let mut in_speech = false;
                let mut silence_ms = 0usize;
                let mut last_speech_end = 0usize;
                let mut probed = false;
                let mut rechecked = false;
                let mut hold_open = false;
                let mut extra_hold_ms = 0usize;
                let mut active_playback: Option<CancellationToken> = None;
                let mut burst_tick = tokio::time::interval(std::time::Duration::from_millis(250));

                loop {
                    tokio::select! {
                        biased;
                        _ = sd_loop.cancelled() => break,
                        Some(()) = call_started_rx.recv() => {
                            // Clear stale audio/VAD buffers from any previous call.
                            pcm_fifo.clear();
                            pre_roll.clear();
                            captured.clear();
                            speech_started = false;
                            in_speech = false;
                            silence_ms = 0;
                            last_speech_end = 0;
                            probed = false;
                            rechecked = false;
                            hold_open = false;
                            extra_hold_ms = 0;
                            vad.reset();

                            let greeting = "PACE connected. Ready when you are.";
                            if verbose {
                                eprintln!("[pace] call connected; synthesizing greeting");
                            }
                            let tok = sd_loop.child_token();
                            match tts.synthesize_wav(greeting, tok.clone()).await {
                                Ok(wav) => {
                                    if let Ok(pcmu) = sip_rtp::wav_bytes_to_pcmu_8k(&wav) {
                                        if verbose {
                                            eprintln!("[pace] greeting TTS ready ({} bytes PCMU)", pcmu.len());
                                        }
                                        if let Some(prev) = active_playback.replace(tok.clone()) {
                                            prev.cancel();
                                        }
                                        let _ = out_tx.send((pcmu, tok));
                                    }
                                }
                                Err(e) if verbose => {
                                    eprintln!("[pace] greeting TTS error: {e}");
                                }
                                Err(_) => {}
                            }
                        }
                        _ = burst_tick.tick() => {
                            let burst_msg = {
                                let mut reg = registry.lock().await;
                                if reg.burst_ready() {
                                    reg.flush_burst_announcement()
                                } else {
                                    None
                                }
                            };
                            if let Some(text) = burst_msg {
                                if verbose {
                                    eprintln!("[pace] proactive burst: {text}");
                                }
                                let tok = sd_loop.child_token();
                                if let Ok(wav) = tts.synthesize_wav(&text, tok.clone()).await
                                    && let Ok(pcmu) = sip_rtp::wav_bytes_to_pcmu_8k(&wav)
                                {
                                    if let Some(prev) = active_playback.replace(tok.clone()) {
                                        prev.cancel();
                                    }
                                    let _ = out_tx.send((pcmu, tok));
                                }
                            }
                        }
                        chunk = in_rx.recv() => {
                            let Some(samples) = chunk else { break };
                            pcm_fifo.extend(samples);
                            while pcm_fifo.len() >= FRAME_SAMPLES {
                                let mut frame = Vec::with_capacity(FRAME_SAMPLES);
                                for _ in 0..FRAME_SAMPLES {
                                    frame.push(pcm_fifo.pop_front().unwrap_or(0));
                                }
                                let Ok(prob) = vad.process_frame_30ms(&frame) else {
                                    continue;
                                };
                                let is_speech = if in_speech { prob >= 0.30 } else { prob >= 0.45 };
                                if !speech_started {
                                    pre_roll.push_back(frame);
                                    if pre_roll.len() > 7 {
                                        pre_roll.pop_front();
                                    }
                                    if is_speech {
                                        if verbose {
                                            eprintln!("[pace] VAD speech start (prob={prob:.2})");
                                        }
                                        if let Some(prev) = active_playback.take() {
                                            prev.cancel();
                                        }
                                        speech_started = true;
                                        in_speech = true;
                                        for pr in pre_roll.drain(..) {
                                            captured.extend_from_slice(&pr);
                                        }
                                        last_speech_end = captured.len();
                                        silence_ms = 0;
                                        probed = false;
                                        rechecked = false;
                                        hold_open = false;
                                        extra_hold_ms = 0;
                                    }
                                } else {
                                    captured.extend_from_slice(&frame);
                                    if is_speech {
                                        in_speech = true;
                                        last_speech_end = captured.len();
                                        silence_ms = 0;
                                        probed = false;
                                        rechecked = false;
                                        hold_open = false;
                                        extra_hold_ms = 0;
                                    } else {
                                        in_speech = false;
                                        silence_ms += FRAME_MS;
                                        if silence_ms >= probe_ms && !probed {
                                            probed = true;
                                            if let Ok((p, _)) = turn.predict_complete(&captured[..last_speech_end.min(captured.len())]) {
                                                hold_open = !(last_speech_end >= min_fast_samples && p >= confident_eot);
                                            }
                                        }
                                        let limit_ms = if hold_open { walking_hold_ms } else { fast_commit_ms } + extra_hold_ms;
                                        if silence_ms >= limit_ms {
                                            if hold_open && !rechecked {
                                                rechecked = true;
                                                if let Ok((p, _)) = turn.predict_complete(&captured)
                                                    && p < 0.50
                                                {
                                                    extra_hold_ms = 500;
                                                    continue;
                                                }
                                            }
                                            let end = (last_speech_end + 12 * FRAME_SAMPLES).min(captured.len());
                                            let utt_raw = captured[..end].to_vec();
                                            captured.clear();
                                            speech_started = false;
                                            in_speech = false;
                                            vad.reset();
                                            let dur_ms = utt_raw.len() / 16;
                                            let (utt, rms, peak) = audio::normalize_pcm16_for_stt(&utt_raw);
                                            if verbose {
                                                eprintln!(
                                                    "[pace] VAD speech end ({dur_ms} ms audio, rms={rms:.4}, peak={peak})"
                                                );
                                                if Path::new("/tmp/pace-live-test").is_dir() {
                                                    let wav = audio::encode_wav_pcm16(&utt, audio::SAMPLE_RATE);
                                                    let _ = std::fs::write("/tmp/pace-live-test/last_utt.wav", wav);
                                                }
                                            }

                                            let uses_gem = matches!(stt, LiveStt::GeminiLiveBypass);
                                            let hotwords = if cfg.speech.stt.hotwords_enabled.unwrap_or(true) {
                                                registry.lock().await.vocabulary_terms(60)
                                            } else {
                                                Vec::new()
                                            };
                                            let t_stt = std::time::Instant::now();
                                            let transcript_opt = if uses_gem {
                                                Some(String::new())
                                            } else {
                                                match stt.transcribe(&utt, &hotwords).await {
                                                    Ok(t) if !t.trim().is_empty() => {
                                                        if verbose {
                                                            eprintln!("[pace] STT done in {:.1} ms", t_stt.elapsed().as_secs_f64() * 1000.0);
                                                        }
                                                        Some(t)
                                                    }
                                                    Ok(_) => {
                                                        if verbose {
                                                            eprintln!(
                                                                "[pace] STT empty transcript ({:.1} ms, dur={dur_ms} ms, peak={peak})",
                                                                t_stt.elapsed().as_secs_f64() * 1000.0
                                                            );
                                                        }
                                                        if dur_ms >= 800 && peak >= 300 {
                                                            let tok = sd_loop.child_token();
                                                            if let Ok(wav) = tts.synthesize_wav("Sorry, I didn't catch that.", tok.clone()).await
                                                                && let Ok(pcmu) = sip_rtp::wav_bytes_to_pcmu_8k(&wav)
                                                            {
                                                                if let Some(prev) = active_playback.replace(tok.clone()) {
                                                                    prev.cancel();
                                                                }
                                                                let _ = out_tx.send((pcmu, tok));
                                                            }
                                                        }
                                                        None
                                                    }
                                                    Err(e) => {
                                                        if verbose {
                                                            eprintln!("[pace] STT error: {e}");
                                                        }
                                                        None
                                                    }
                                                }
                                            };
                                            if let Some(transcript) = transcript_opt {
                                                if verbose {
                                                    eprintln!("[pace] heard: {transcript:?}");
                                                }
                                                match brain
                                                    .handle_turn(
                                                        &transcript,
                                                        Some(&utt),
                                                        &registry,
                                                        &t3_backend,
                                                    )
                                                    .await
                                                {
                                                    Ok(out) => {
                                                        if verbose {
                                                            eprintln!("[pace] reply: {:?}", out.reply_text);
                                                        }
                                                        let tok = sd_loop.child_token();
                                                        let wav_opt = match out.gemini_audio_wav {
                                                            Some(w) => Some(w),
                                                            None => tts.synthesize_wav(&out.reply_text, tok.clone()).await.ok(),
                                                        };
                                                        if let Some(wav) = wav_opt
                                                            && let Ok(pcmu) = sip_rtp::wav_bytes_to_pcmu_8k(&wav)
                                                        {
                                                            if verbose {
                                                                eprintln!("[pace] TTS ready ({} bytes PCMU)", pcmu.len());
                                                            }
                                                            if let Some(prev) = active_playback.replace(tok.clone()) {
                                                                prev.cancel();
                                                            }
                                                            let _ = out_tx.send((pcmu, tok));
                                                        }
                                                    }
                                                    Err(e) if verbose => {
                                                        eprintln!("[pace] brain error: {e}");
                                                    }
                                                    Err(_) => {}
                                                }
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            });

            println!(
                "PACE SIP/RTP daemon listening on {} (rtp={}:{}, advertise_ip={}, codec=PCMU/8000, speech={}, device={})",
                cfg.sip.bind_addr,
                cfg.sip.advertise_ip,
                cfg.sip.rtp_port,
                cfg.sip.advertise_ip,
                cfg.speech_backend_label(),
                ort_dev.actual
            );
            let res = sip_rtp::serve_sip_daemon(
                cfg.sip,
                password,
                shutdown,
                in_tx,
                out_rx,
                Some(call_started_tx),
                verbose,
            )
            .await;
            ev_task.abort();
            loop_task.abort();
            res
        }
        "discord" => {
            bail!(
                "Discord DAVE transport is not compiled into this build (discord_dave_ready=false). Use --transport sip for Linphone CallKit over Tailscale."
            );
        }
        "sim" => {
            bail!("Use `pace sim --sim-port <port>` to drive the simulator suite.");
        }
        other => bail!("Unsupported transport mode '{other}'"),
    }
}

#[tokio::main]
async fn main() -> Result<()> {
    let cli = Cli::parse();
    match cli.command {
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
            run_start(config.as_deref(), transport.as_deref(), &assets, verbose).await
        }
        Commands::Repl {
            config,
            sim_port,
            cloud_base_url,
        } => repl::run_repl(config.as_deref(), sim_port, cloud_base_url.as_deref()).await,
        Commands::Sim {
            sim_port,
            config,
            speech_mode,
            brain_mode,
            speech_backend,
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
                brain_mode: brain_mode.as_deref(),
                speech_backend: speech_backend.as_deref(),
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
