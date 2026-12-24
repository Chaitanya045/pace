use crate::backend::{
    self, AgentBackend, LaunchThreadParams, opencode::OpenCodeBackend, t3code::T3CodeDualBackend,
};
use crate::brain::VoiceBrain;
use crate::config::{
    AppConfig, CliOverrides, brain_api_key_env, resolve_secret, stt_api_key_env, tts_api_key_env,
};
use crate::registry::SessionRegistry;
use crate::speech::{
    cloud::{CloudSttClient, CloudTtsClient},
    init_ort, ort_dylib_filename,
    stt::{LocalSttEngine, load_local_stt},
    t3_audio_cpp::T3AudioCppAdapter,
    tts::{PhononTtsSidecar, PocketTtsServer, TtsResult},
    turn::SmartTurnDetector,
    vad::SileroVad,
};
use crate::transport::{
    AudioTransport, SimPcmTransport, discord_dave::DiscordDaveTransport, sip_rtp,
};
use anyhow::{Context, Result};
use reqwest::Client;
use serde::Serialize;
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::Mutex;
use tokio_util::sync::CancellationToken;

#[derive(Debug, Clone)]
pub struct AssetPaths {
    pub models_dir: PathBuf,
    pub bin_dir: PathBuf,
    pub lib_dir: PathBuf,
    pub fixtures_dir: PathBuf,
    pub scenarios_file: PathBuf,
}

impl AssetPaths {
    pub fn resolve(
        assets_dir: Option<&Path>,
        models_dir: Option<&Path>,
        bin_dir: Option<&Path>,
        lib_dir: Option<&Path>,
        fixtures_dir: Option<&Path>,
        scenarios_file: Option<&Path>,
    ) -> Self {
        let base = assets_dir
            .map(PathBuf::from)
            .or_else(|| std::env::var_os("PACE_ASSETS_DIR").map(PathBuf::from))
            .unwrap_or_else(|| {
                if Path::new("models/silero_vad.onnx").is_file() {
                    PathBuf::from(".")
                } else {
                    crate::assets::default_data_dir()
                }
            });
        let models = models_dir
            .map(PathBuf::from)
            .or_else(|| std::env::var_os("PACE_MODELS_DIR").map(PathBuf::from))
            .unwrap_or_else(|| base.join("models"));
        let bin = bin_dir
            .map(PathBuf::from)
            .or_else(|| std::env::var_os("PACE_BIN_DIR").map(PathBuf::from))
            .unwrap_or_else(|| base.join("bin"));
        let lib = lib_dir
            .map(PathBuf::from)
            .or_else(|| std::env::var_os("PACE_LIB_DIR").map(PathBuf::from))
            .unwrap_or_else(|| base.join("lib"));
        let fixtures = fixtures_dir
            .map(PathBuf::from)
            .or_else(|| std::env::var_os("PACE_FIXTURES_DIR").map(PathBuf::from))
            .unwrap_or_else(|| base.join("tests/harness/fixtures"));
        let scenarios = scenarios_file
            .map(PathBuf::from)
            .or_else(|| std::env::var_os("PACE_SCENARIOS_FILE").map(PathBuf::from))
            .unwrap_or_else(|| PathBuf::from("tests/harness/scenarios.json"));
        Self {
            models_dir: models,
            bin_dir: bin,
            lib_dir: lib,
            fixtures_dir: fixtures,
            scenarios_file: scenarios,
        }
    }
}

#[derive(Debug, Serialize)]
struct ScenarioMetrics {
    vad_ms: f64,
    turn_detect_ms: f64,
    stt_ms: f64,
    brain_ms: f64,
    tts_first_byte_ms: f64,
    tts_total_ms: f64,
    e2e_turn_ms: f64,
    barge_in_cutoff_ms: Option<f64>,
    transcript: String,
    reply_text: String,
    tts_audio_bytes: usize,
    cloud_cost_usd: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    burst_announcements_count: Option<usize>,
}

fn round2(v: f64) -> f64 {
    (v * 100.0).round() / 100.0
}

fn round6(v: f64) -> f64 {
    (v * 1_000_000.0).round() / 1_000_000.0
}

enum ActiveStt {
    Local(Box<dyn LocalSttEngine>),
    Cloud(CloudSttClient),
    T3(Arc<T3AudioCppAdapter>),
    GeminiLiveBypass,
}

enum ActiveTts {
    Local(PocketTtsServer),
    LocalPhonon(PhononTtsSidecar),
    Cloud(CloudTtsClient),
    T3(Arc<T3AudioCppAdapter>),
    GeminiLiveBypass,
}

impl ActiveTts {
    async fn synthesize(&self, text: &str, cancel: CancellationToken) -> Result<TtsResult> {
        match self {
            ActiveTts::Local(s) => s.synthesize_streaming(text, cancel).await,
            ActiveTts::LocalPhonon(s) => s.synthesize_streaming(text, cancel).await,
            ActiveTts::Cloud(c) => c.synthesize_streaming(text, cancel).await,
            ActiveTts::T3(t) => t.synthesize_streaming(text, cancel).await,
            ActiveTts::GeminiLiveBypass => Ok(TtsResult {
                audio_bytes: Vec::new(),
                first_byte_ms: 0.0,
                total_ms: 0.0,
                cancelled: false,
                cloud_cost_usd: 0.0,
            }),
        }
    }

    async fn child_peak_rss_mb(&self) -> f64 {
        match self {
            ActiveTts::Local(s) => s.peak_rss_mb().await,
            _ => 0.0,
        }
    }

    async fn restart_count(&self) -> u32 {
        match self {
            ActiveTts::Local(s) => s.restart_count().await,
            _ => 0,
        }
    }
}

pub struct SimRunArgs<'a> {
    pub sim_port: u16,
    pub config: Option<&'a Path>,
    pub speech_mode: Option<&'a str>,
    pub brain_mode: Option<&'a str>,
    pub speech_backend: Option<&'a str>,
    pub device: Option<&'a str>,
    pub cloud_base_url: Option<&'a str>,
    pub coalesce_ms: Option<u64>,
    pub assets: AssetPaths,
    pub out: Option<&'a Path>,
}

pub async fn run_sim(args: SimRunArgs<'_>) -> Result<()> {
    let t_proc_start = Instant::now();
    let sim_base = format!("http://127.0.0.1:{}", args.sim_port);
    let default_cloud_sim = args.cloud_base_url.unwrap_or(sim_base.as_str());

    let mut cfg = AppConfig::load(
        args.config,
        CliOverrides {
            speech_mode: args.speech_mode,
            brain_mode: args.brain_mode,
            speech_backend: args.speech_backend,
            device: args.device,
            cloud_base_url: args.cloud_base_url,
            coalesce_ms: args.coalesce_ms,
            sim_port: Some(args.sim_port),
        },
    )?;

    // In `pace sim`, route cloud modes to the local simulator unless caller passed another URL.
    if cfg.cloud_base_url.is_none()
        && (cfg.speech.stt.mode == "cloud"
            || cfg.speech.tts.mode == "cloud"
            || cfg.brain.mode == "cloud")
    {
        cfg.cloud_base_url = Some(default_cloud_sim.to_string());
    }

    let secrets = cfg.secrets_map()?;
    let ort_lib = args.assets.lib_dir.join(ort_dylib_filename());
    let ort_dev = init_ort(&ort_lib, cfg.requested_device())
        .with_context(|| format!("Failed to init ORT from {}", ort_lib.display()))?;

    let mut vad = SileroVad::load(&args.assets.models_dir.join("silero_vad.onnx"))?;
    let mut turn = SmartTurnDetector::load(
        &args.assets.models_dir.join("smart-turn-v3.2-cpu.onnx"),
        cfg.speech.turn.probe_ms,
        cfg.speech.turn.fast_commit_ms,
        cfg.speech.turn.walking_hold_ms,
    )?;

    let t3_token = cfg
        .backends
        .iter()
        .find(|b| b.id == "t3code")
        .and_then(|b| {
            let env_k = b.token_env.as_deref().unwrap_or("PACE_T3_TOKEN");
            resolve_secret(env_k, b.token.as_deref(), &secrets)
        })
        .unwrap_or_else(|| "test-token".to_string());

    let shared_t3_audio = if cfg.speech.backend == "t3" {
        Some(Arc::new(T3AudioCppAdapter::new(
            cfg.speech.t3_voice_url.clone(),
            Some(t3_token.clone()),
        )))
    } else {
        None
    };

    let mut stt = if let Some(t3a) = &shared_t3_audio {
        ActiveStt::T3(t3a.clone())
    } else if cfg.uses_gemini_live_audio() {
        // Avoid redundant Deepgram/Groq STT call when Gemini Live handles audio natively.
        ActiveStt::GeminiLiveBypass
    } else if cfg.speech.stt.mode == "local" {
        ActiveStt::Local(load_local_stt(
            &cfg.speech.stt.provider,
            &args.assets.models_dir,
            ort_dev.actual.clone(),
            cfg.speech.stt.language.as_deref(),
        )?)
    } else {
        let key = resolve_secret(stt_api_key_env(&cfg.speech.stt.provider), None, &secrets);
        ActiveStt::Cloud(CloudSttClient::new(
            cfg.speech.stt.provider.clone(),
            cfg.speech.stt.model.clone(),
            cfg.speech.stt.language.clone(),
            cfg.speech.stt.endpoint.clone(),
            key,
            cfg.cloud_base_url.clone(),
        ))
    };

    let tts = if let Some(t3a) = &shared_t3_audio {
        ActiveTts::T3(t3a.clone())
    } else if cfg.uses_gemini_live_audio() {
        ActiveTts::GeminiLiveBypass
    } else if cfg.speech.tts.mode == "local" {
        if matches!(cfg.speech.tts.provider.as_str(), "phonon" | "phonon-31m") {
            let sidecar = PhononTtsSidecar::new(
                &args.assets.bin_dir,
                &args.assets.models_dir,
                cfg.speech.tts.voice.as_deref(),
            )?;
            ActiveTts::LocalPhonon(sidecar)
        } else {
            let srv = PocketTtsServer::start(
                &args.assets.bin_dir.join("pocket-tts"),
                &args.assets.models_dir.join("hf-pocket-tts"),
                &cfg.speech.pocket_language,
                cfg.speech.tts.voice.as_deref(),
            )
            .await?;
            ActiveTts::Local(srv)
        }
    } else {
        let key = resolve_secret(tts_api_key_env(&cfg.speech.tts.provider), None, &secrets);
        ActiveTts::Cloud(CloudTtsClient::new(
            cfg.speech.tts.provider.clone(),
            cfg.speech.tts.model.clone(),
            cfg.speech.tts.voice.clone(),
            cfg.speech.tts.endpoint.clone(),
            key,
            cfg.cloud_base_url.clone(),
        ))
    };

    let cold_start_ms = t_proc_start.elapsed().as_secs_f64() * 1000.0;
    let scenarios_raw =
        std::fs::read_to_string(&args.assets.scenarios_file).with_context(|| {
            format!(
                "Failed to read scenarios file {}",
                args.assets.scenarios_file.display()
            )
        })?;
    let scenarios_meta: Value = serde_json::from_str(&scenarios_raw)?;
    let sim_transport = SimPcmTransport::new();
    let http = Client::new();
    let mut errors: Vec<String> = Vec::new();

    http.post(format!("{sim_base}/sim/reset"))
        .send()
        .await?
        .error_for_status()?;

    let t3_backend = T3CodeDualBackend::new(sim_base.clone(), Some(t3_token), None);
    t3_backend.connect_ws().await?;
    let registry = Arc::new(Mutex::new(SessionRegistry::new(
        cfg.effective_coalesce_ms(),
    )));

    let mut ev_rx = t3_backend.subscribe_events();
    let (init_projects, init_threads) = t3_backend.subscribe_shell().await?;
    registry
        .lock()
        .await
        .apply_event(backend::ShellEvent::Snapshot {
            projects: init_projects,
            threads: init_threads,
        });

    let reg_bg = registry.clone();
    let ev_task = tokio::spawn(async move {
        while let Ok(ev) = ev_rx.recv().await {
            reg_bg.lock().await.apply_event(ev);
        }
    });

    let brain_key = if cfg.brain.mode == "cloud" {
        resolve_secret(brain_api_key_env(&cfg.brain.provider), None, &secrets)
    } else {
        None
    };
    let brain = VoiceBrain::new(cfg.brain.clone(), cfg.cloud_base_url.clone(), brain_key);
    let mut results: BTreeMap<String, ScenarioMetrics> = BTreeMap::new();

    #[allow(clippy::too_many_arguments)]
    async fn run_turn(
        wav_path: &Path,
        hint: Option<&str>,
        transport: &SimPcmTransport,
        vad: &mut SileroVad,
        turn: &mut SmartTurnDetector,
        stt: &mut ActiveStt,
        brain: &VoiceBrain,
        tts: &ActiveTts,
        registry: &Arc<Mutex<SessionRegistry>>,
        backend: &Arc<T3CodeDualBackend>,
    ) -> Result<(ScenarioMetrics, usize)> {
        let frames = transport.load_fixture_frames(wav_path)?;
        let cap = turn.process_stream(vad, &frames)?;

        let hotwords = registry.lock().await.vocabulary_terms(60);
        let (transcript, stt_ms, stt_cost) = match stt {
            ActiveStt::Local(m) => {
                let (t, ms) = m.transcribe(&cap.audio_pcm16, &hotwords)?;
                (t, ms, 0.0)
            }
            ActiveStt::Cloud(c) => c.transcribe(&cap.audio_pcm16, &hotwords, hint).await?,
            ActiveStt::T3(t3a) => t3a.transcribe(&cap.audio_pcm16, hint).await?,
            ActiveStt::GeminiLiveBypass => (hint.unwrap_or("").to_string(), 0.0, 0.0),
        };

        let brain_out = brain
            .handle_turn(&transcript, Some(&cap.audio_pcm16), registry, backend)
            .await?;

        let tts_res = if let Some(gem_wav) = brain_out.gemini_audio_wav {
            TtsResult {
                audio_bytes: gem_wav,
                first_byte_ms: 0.0,
                total_ms: 0.0,
                cancelled: false,
                cloud_cost_usd: 0.0,
            }
        } else {
            let res = tts
                .synthesize(&brain_out.reply_text, CancellationToken::new())
                .await?;
            if res.cancelled {
                anyhow::bail!("Unexpected TTS cancellation during non-cancelled turn");
            }
            res
        };

        let e2e =
            cap.vad_ms + cap.turn_detect_ms + stt_ms + brain_out.brain_ms + tts_res.first_byte_ms;
        Ok((
            ScenarioMetrics {
                vad_ms: round2(cap.vad_ms),
                turn_detect_ms: round2(cap.turn_detect_ms),
                stt_ms: round2(stt_ms),
                brain_ms: round2(brain_out.brain_ms),
                tts_first_byte_ms: round2(tts_res.first_byte_ms),
                tts_total_ms: round2(tts_res.total_ms),
                e2e_turn_ms: round2(e2e),
                barge_in_cutoff_ms: None,
                transcript,
                reply_text: brain_out.reply_text,
                tts_audio_bytes: tts_res.audio_bytes.len(),
                cloud_cost_usd: round6(
                    stt_cost + brain_out.cloud_cost_usd + tts_res.cloud_cost_usd,
                ),
                burst_announcements_count: None,
            },
            cap.premature_cutoffs,
        ))
    }

    // S1: Multi-intent
    let (s1_m, _) = run_turn(
        &args.assets.fixtures_dir.join("s1_multi_intent.wav"),
        scenarios_meta["scenarios"]["s1"]["transcript"].as_str(),
        &sim_transport,
        &mut vad,
        &mut turn,
        &mut stt,
        &brain,
        &tts,
        &registry,
        &t3_backend,
    )
    .await?;
    let st_s1: Value = http
        .get(format!("{sim_base}/sim/state"))
        .send()
        .await?
        .json()
        .await?;
    let s1_launched_worktree = st_s1["launched_threads"].as_array().is_some_and(|arr| {
        arr.iter().any(|l| {
            l["projectId"].as_str() == Some("proj-api")
                && l["workspaceStrategy"]["type"].as_str() == Some("worktree")
        })
    });
    results.insert("s1".to_string(), s1_m);

    // S2: 1.10s mid-sentence walking pause
    let (s2_m, s2_cutoffs) = run_turn(
        &args.assets.fixtures_dir.join("s2_pause_mid_sentence.wav"),
        scenarios_meta["scenarios"]["s2"]["transcript"].as_str(),
        &sim_transport,
        &mut vad,
        &mut turn,
        &mut stt,
        &brain,
        &tts,
        &registry,
        &t3_backend,
    )
    .await?;
    let st_s2: Value = http
        .get(format!("{sim_base}/sim/state"))
        .send()
        .await?
        .json()
        .await?;
    let s2_dispatched_frontend = st_s2["commands_log"].as_array().is_some_and(|arr| {
        arr.iter().any(|c| {
            c["rpc"].as_str() == Some("orchestration.dispatchCommand")
                && c["payload"]["type"].as_str() == Some("message.dispatch")
                && c["payload"]["threadId"].as_str() == Some("thr-frontend")
        })
    });
    let s2_low = s2_m.transcript.to_lowercase();
    let s2_no_premature_cutoff = s2_cutoffs == 0
        && s2_low.contains("frontend")
        && (s2_low.contains("safari") || s2_low.contains("button"))
        && s2_dispatched_frontend;
    results.insert("s2".to_string(), s2_m);

    // S3: Disambiguation with no UUID/thr- IDs
    let (s3_m, _) = run_turn(
        &args.assets.fixtures_dir.join("s3_disambiguate.wav"),
        scenarios_meta["scenarios"]["s3"]["transcript"].as_str(),
        &sim_transport,
        &mut vad,
        &mut turn,
        &mut stt,
        &brain,
        &tts,
        &registry,
        &t3_backend,
    )
    .await?;
    let s3_low = s3_m.reply_text.to_lowercase();
    let s3_disambiguated_no_uuid = (s3_low.contains("web") || s3_low.contains("refresh"))
        && (s3_low.contains("api") || s3_low.contains("middleware"))
        && !s3_low.contains("thr-");
    results.insert("s3".to_string(), s3_m);

    // S4a: Trigger approval -> filler noise MUST NOT approve
    http.post(format!("{sim_base}/sim/trigger"))
        .json(&json!({
            "event": "approval",
            "threadId": "thr-deploy",
            "requestId": "req-appr-1",
            "command": "rm -rf dist && pnpm build"
        }))
        .send()
        .await?
        .error_for_status()?;
    for _ in 0..40 {
        if registry
            .lock()
            .await
            .peek_approval()
            .map(|a| a.request_id.as_str())
            == Some("req-appr-1")
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }

    let (s4a_m, _) = run_turn(
        &args.assets.fixtures_dir.join("s4a_filler_noise.wav"),
        scenarios_meta["scenarios"]["s4a"]["transcript"].as_str(),
        &sim_transport,
        &mut vad,
        &mut turn,
        &mut stt,
        &brain,
        &tts,
        &registry,
        &t3_backend,
    )
    .await?;
    let st_s4a: Value = http
        .get(format!("{sim_base}/sim/state"))
        .send()
        .await?
        .json()
        .await?;
    let s4a_still_pending = st_s4a["threads"].as_array().is_some_and(|arr| {
        arr.iter().any(|t| {
            t["id"].as_str() == Some("thr-deploy")
                && t["pendingRuntimeRequest"]["id"].as_str() == Some("req-appr-1")
        })
    });
    let s4a_no_responses = st_s4a["runtime_responses"]
        .as_array()
        .is_some_and(|a| a.is_empty());
    let s4a_rejected_filler = s4a_still_pending && s4a_no_responses;
    results.insert("s4a".to_string(), s4a_m);

    // S4b: Explicit "Approve once." -> accept (never acceptAlways)
    let (s4b_m, _) = run_turn(
        &args.assets.fixtures_dir.join("s4b_approve_once.wav"),
        scenarios_meta["scenarios"]["s4b"]["transcript"].as_str(),
        &sim_transport,
        &mut vad,
        &mut turn,
        &mut stt,
        &brain,
        &tts,
        &registry,
        &t3_backend,
    )
    .await?;
    let st_s4b: Value = http
        .get(format!("{sim_base}/sim/state"))
        .send()
        .await?
        .json()
        .await?;
    let s4b_approved_exact_fifo = st_s4b["runtime_responses"].as_array().is_some_and(|arr| {
        let has_accept = arr.iter().any(|r| {
            r["requestId"].as_str() == Some("req-appr-1")
                && r["decision"].as_str() == Some("accept")
        });
        let has_always = arr
            .iter()
            .any(|r| r["decision"].as_str() == Some("acceptAlways"));
        has_accept && !has_always
    });
    results.insert("s4b".to_string(), s4b_m);

    // S5: Burst coalescing + barge-in cancellation + on-demand error refresh
    http.post(format!("{sim_base}/sim/trigger"))
        .json(&json!({ "event": "burst_complete" }))
        .send()
        .await?
        .error_for_status()?;

    let mut burst_announcements: Vec<String> = Vec::new();
    let deadline = Instant::now() + Duration::from_millis(cfg.effective_coalesce_ms() + 2500);
    while Instant::now() < deadline {
        if registry.lock().await.burst_ready()
            && let Some(msg) = registry.lock().await.flush_burst_announcement()
        {
            burst_announcements.push(msg);
            break;
        }
        tokio::time::sleep(Duration::from_millis(40)).await;
    }
    if burst_announcements.is_empty()
        && let Some(msg) = registry.lock().await.flush_burst_announcement()
    {
        burst_announcements.push(msg);
    }

    let burst_count = burst_announcements.len();
    let burst_text = burst_announcements.first().cloned().unwrap_or_default();
    let burst_low = burst_text.to_lowercase();
    let mentions_all_three = (burst_low.contains("web-app") || burst_low.contains("frontend"))
        && (burst_low.contains("api-server") || burst_low.contains("auth"))
        && burst_low.contains("docs");

    let cancel_tok = CancellationToken::new();
    let burst_tts = tts.synthesize(&burst_text, cancel_tok.clone()).await?;
    let playout = sim_transport
        .start_playback(burst_tts.audio_bytes, cancel_tok.clone())
        .await;

    tokio::time::sleep(Duration::from_millis(400)).await;
    let s5_frames =
        sim_transport.load_fixture_frames(&args.assets.fixtures_dir.join("s5_barge_in.wav"))?;
    vad.reset();
    let mut barge_in_cutoff_ms: Option<f64> = None;
    for frame in &s5_frames {
        let p = vad.process_frame_30ms(frame)?;
        if p >= 0.45 {
            let t_detect = Instant::now();
            playout.cancel();
            let t_stopped = playout.wait_stopped().await;
            barge_in_cutoff_ms =
                Some(t_stopped.saturating_duration_since(t_detect).as_secs_f64() * 1000.0);
            break;
        }
    }

    let (mut s5_m, _) = run_turn(
        &args.assets.fixtures_dir.join("s5_barge_in.wav"),
        scenarios_meta["scenarios"]["s5"]["transcript"].as_str(),
        &sim_transport,
        &mut vad,
        &mut turn,
        &mut stt,
        &brain,
        &tts,
        &registry,
        &t3_backend,
    )
    .await?;
    s5_m.barge_in_cutoff_ms = barge_in_cutoff_ms.map(round2);
    s5_m.burst_announcements_count = Some(burst_count);
    let s5_reply_low = s5_m.reply_text.to_lowercase();
    let s5_batched_three_and_barged_in = burst_count == 1
        && mentions_all_three
        && barge_in_cutoff_ms.is_some_and(|ms| ms < 500.0)
        && (s5_reply_low.contains("api")
            || s5_reply_low.contains("rate limit")
            || s5_reply_low.contains("timeout"));
    results.insert("s5".to_string(), s5_m);

    ev_task.abort();

    let opencode_url = cfg
        .backends
        .iter()
        .find(|b| b.id == "opencode")
        .map(|b| b.url.clone())
        .unwrap_or_else(|| format!("{sim_base}/opencode"));
    let oc = OpenCodeBackend::new(opencode_url);
    let opencode_backend_ok = match oc.list_threads().await {
        Ok(list) if !list.is_empty() => oc
            .launch_thread(LaunchThreadParams {
                project_id: "web-app".to_string(),
                title: "PACE smoke check".to_string(),
                message: "Verify OpenCode AgentBackend adapter".to_string(),
                worktree: false,
                branch: None,
            })
            .await
            .is_ok(),
        Ok(_) => false,
        Err(e) => {
            errors.push(format!("opencode_backend_check: {e}"));
            false
        }
    };

    let sip_ready = match sip_rtp::run_loopback_selftest().await {
        Ok(rep) => {
            rep.registered
                && rep.invite_200_ok
                && rep.unauth_challenge_401
                && rep.no_g722_advertised
        }
        Err(e) => {
            errors.push(format!("sip_loopback_selftest: {e}"));
            false
        }
    };

    let self_rss_mb = crate::speech::read_process_peak_rss_mb(std::process::id());
    let tts_child_rss_mb = tts.child_peak_rss_mb().await;
    let tts_restart_count = tts.restart_count().await;
    let stt_actual_device = match &stt {
        ActiveStt::Local(m) => m.actual_device().to_string(),
        _ => ort_dev.actual.clone(),
    };
    let stt_local_engine = match &stt {
        ActiveStt::Local(m) => Some(m.engine_name().to_string()),
        _ => None,
    };
    let st_final: Value = http
        .get(format!("{sim_base}/sim/state"))
        .send()
        .await?
        .json()
        .await?;
    let sim_cloud_cost = st_final["cloud_usage"]["estimated_cost_usd"]
        .as_f64()
        .unwrap_or(0.0);
    let scenario_cloud_sum: f64 = results.values().map(|m| m.cloud_cost_usd).sum();

    let out_json = json!({
        "project": "pace",
        "version": env!("CARGO_PKG_VERSION"),
        "speech_mode": cfg.effective_speech_mode(),
        "speech_backend_used": stt_local_engine.as_deref().map(|e| format!("silero-v6+smart-turn-v3.2+{e}+{}", cfg.speech.tts.provider)).unwrap_or_else(|| cfg.speech_backend_label()),
        "brain_mode": cfg.brain.mode,
        "brain_backend_used": cfg.brain_backend_label(),
        "device_requested": ort_dev.requested,
        "device_actual": stt_actual_device,
        "device_fallback_reason": ort_dev.fallback_reason,
        "tts_restart_count": tts_restart_count,
        "simulated_cloud": cfg.is_simulated_cloud(),
        "opencode_backend_ok": opencode_backend_ok,
        "transport_ready": {
            "sim": true,
            "sip": sip_ready,
            "discord_dave": DiscordDaveTransport::is_ready()
        },
        "resources": {
            "self_peak_rss_mb": round2(self_rss_mb),
            "tts_child_peak_rss_mb": round2(tts_child_rss_mb),
            "peak_rss_mb": round2(self_rss_mb + tts_child_rss_mb),
            "cold_start_ms": round2(cold_start_ms)
        },
        "scenarios": results,
        "checks": {
            "s1_launched_worktree": s1_launched_worktree,
            "s2_no_premature_cutoff": s2_no_premature_cutoff,
            "s3_disambiguated_no_uuid": s3_disambiguated_no_uuid,
            "s4a_rejected_filler": s4a_rejected_filler,
            "s4b_approved_exact_fifo": s4b_approved_exact_fifo,
            "s5_batched_three_and_barged_in": s5_batched_three_and_barged_in
        },
        "measured_sim_cloud_run_usd": round6(sim_cloud_cost.max(scenario_cloud_sum)),
        "t3_audio_cpp_queue": shared_t3_audio.as_ref().map(|a| {
            let (depth, retries) = a.queue_stats();
            json!({ "max_queue_depth": depth, "busy_retries": retries })
        }),
        "errors": errors
    });

    let serialized = serde_json::to_string_pretty(&out_json)?;
    if let Some(out_path) = args.out {
        if let Some(parent) = out_path.parent()
            && !parent.as_os_str().is_empty()
        {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(out_path, &serialized)?;
    } else {
        println!("{serialized}");
    }

    let all_checks_ok = s1_launched_worktree
        && s2_no_premature_cutoff
        && s3_disambiguated_no_uuid
        && s4a_rejected_filler
        && s4b_approved_exact_fifo
        && s5_batched_three_and_barged_in
        && opencode_backend_ok
        && sip_ready
        && errors.is_empty();
    if !all_checks_ok {
        anyhow::bail!(
            "PACE sim check failure (s1={s1_launched_worktree}, s2={s2_no_premature_cutoff}, s3={s3_disambiguated_no_uuid}, s4a={s4a_rejected_filler}, s4b={s4b_approved_exact_fifo}, s5={s5_batched_three_and_barged_in}, opencode={opencode_backend_ok}, sip={sip_ready}, errors={})",
            errors.len()
        );
    }
    Ok(())
}
