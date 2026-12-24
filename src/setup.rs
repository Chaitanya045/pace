//! Interactive 5-step `pace setup` wizard (MIT `cliclack`) plus `--non-interactive` mode.

use crate::assets::{
    assets_for_mode, default_config_path, default_data_dir, default_secrets_path,
    download_verified_asset, load_manifest_lock, save_manifest_lock, write_secrets_0600,
};
use crate::config::{
    AppConfig, BackendEndpointConfig, brain_api_key_env, stt_api_key_env, tts_api_key_env,
};
use crate::speech::{
    init_ort, ort_dylib_filename, tts::PocketTtsServer, turn::SmartTurnDetector, vad::SileroVad,
};
use crate::transport::discord_dave::build_discord_invite_url;
use anyhow::{Context, Result, bail};
use reqwest::Client;
use serde_json::Value;
use std::collections::HashMap;
use std::io::IsTerminal;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;
use tokio_util::sync::CancellationToken;

pub struct SetupArgs<'a> {
    pub non_interactive: bool,
    pub transport: Option<&'a str>,
    pub preset: Option<&'a str>,
    pub skip_download: bool,
    pub config_path: Option<&'a Path>,
    pub assets_dir: Option<&'a Path>,
}

pub async fn run_setup(args: SetupArgs<'_>) -> Result<()> {
    let interactive = !args.non_interactive && std::io::stdin().is_terminal();
    let cfg_path = args
        .config_path
        .map(PathBuf::from)
        .unwrap_or_else(default_config_path);
    let data_dir = args
        .assets_dir
        .map(PathBuf::from)
        .unwrap_or_else(default_data_dir);
    let secrets_path = cfg_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .map(|p| p.join("secrets.json"))
        .unwrap_or_else(default_secrets_path);

    let mut cfg = AppConfig::default();
    let mut secrets: HashMap<String, String> = HashMap::new();
    let http = Client::builder()
        .timeout(Duration::from_secs(10))
        .build()
        .unwrap_or_else(|_| Client::new());
    let download_http = Client::builder()
        .connect_timeout(Duration::from_secs(15))
        .read_timeout(Duration::from_secs(60))
        .build()
        .unwrap_or_else(|_| Client::new());

    if interactive {
        cliclack::intro(format!("PACE Setup (v{})", env!("CARGO_PKG_VERSION")))?;
        #[cfg(target_arch = "x86_64")]
        let avx2_note = if std::arch::is_x86_feature_detected!("avx2") {
            "AVX2 ok"
        } else {
            "no AVX2 (Pocket TTS may require x86-64-v2 build)"
        };
        #[cfg(not(target_arch = "x86_64"))]
        let avx2_note = "ARM64";
        cliclack::note(
            "Environment detected",
            format!(
                "Arch: {} ({avx2_note})\nConfig: {}\nData: {}",
                std::env::consts::ARCH,
                cfg_path.display(),
                data_dir.display()
            ),
        )?;
    }

    // Step 1: Transport
    let transport = if let Some(t) = args.transport {
        t.to_string()
    } else if interactive {
        cliclack::select("Step 1/5: How will you talk to PACE from your phone?")
            .item(
                "discord",
                "Discord Voice (Recommended)",
                "$0 on iOS + Android, 48 kHz Opus + Krisp, zero Tailscale/UFW",
            )
            .item(
                "sip",
                "SIP / Linphone over Tailscale",
                "100% self-hosted private WireGuard mesh",
            )
            .interact()?
            .to_string()
    } else {
        "discord".to_string()
    };
    cfg.transport.mode = transport.clone();

    // Step 2: Speech + Brain preset
    let preset = if let Some(p) = args.preset {
        p.to_string()
    } else if interactive {
        cliclack::select("Step 2/5: Choose your Speech + Brain stack:")
            .item(
                "featherweight-cloud",
                "Featherweight Cloud (~75 MB RAM)",
                "Deepgram Flux WS + OpenRouter DeepSeek v4.1 Flash + Inworld TTS-2 WS",
            )
            .item(
                "hybrid-openrouter",
                "Hybrid OpenRouter (<120 MB RAM, 1 key)",
                "Deepgram Flux WS or OpenRouter STT + DeepSeek v4.1 Flash + OpenRouter /audio/speech",
            )
            .item(
                "hybrid-opencode-go",
                "Hybrid OpenCode Go (1 subscription key)",
                "Moonshine v2 Small local STT + OpenCode Go deepseek-v4.1-flash-fast + Pocket wer_rl",
            )
            .item(
                "local-phonon",
                "Local Phonon 31M + OpenRouter (~$0.001/walk)",
                "Moonshine v2 Small INT8 + OpenRouter DeepSeek + Phonon 31M Q8 (AVX2+FMA)",
            )
            .item(
                "local-pocket",
                "100% Local Pocket wer_rl ($0 offline)",
                "Moonshine v2 Small INT8 + deterministic router + Pocket 100M wer_rl (michael)",
            )
            .item(
                "gemini-live",
                "Gemini Live 1 Persistent S2S (~81 MB RAM)",
                "1 WebSocket session, VAD-gated uplink, ApprovalEgressHold safety",
            )
            .item(
                "hybrid-groq",
                "Hybrid Groq (free tier)",
                "Groq Whisper Large v3 Turbo + gpt-oss-20b + Local Pocket wer_rl",
            )
            .item(
                "local-smart",
                "100% Local Smart ($0 offline)",
                "Parakeet TDT v2 INT8 + Ollama qwen3:1.7b + Pocket 100M wer_rl",
            )
            .interact()?
            .to_string()
    } else {
        "hybrid-opencode-go".to_string()
    };
    apply_preset(&mut cfg, &preset)?;

    // Step 3: Credentials & transport discovery
    if transport == "discord" {
        if interactive {
            cliclack::note(
                "Discord bot quick steps (no privileged intents needed)",
                "1. Open https://discord.com/developers/applications -> New Application -> PACE\n\
                 2. Bot -> Reset Token -> copy token (optional: turn Public Bot OFF)\n\
                 3. Paste token below; PACE auto-discovers your Application ID and User ID",
            )?;
            let existing = std::env::var("DISCORD_BOT_TOKEN").ok();
            let token_in: String = if let Some(tok) = existing {
                let use_env = cliclack::confirm("Use DISCORD_BOT_TOKEN from environment?")
                    .initial_value(true)
                    .interact()?;
                if use_env {
                    tok
                } else {
                    cliclack::password("Discord Bot Token")
                        .mask('*')
                        .interact()?
                }
            } else {
                cliclack::password("Discord Bot Token")
                    .mask('*')
                    .interact()?
            };
            secrets.insert("DISCORD_BOT_TOKEN".to_string(), token_in.clone());

            if let Ok(app_info) = fetch_discord_app_info(&http, &token_in).await {
                if let Some(app_id) = app_info["id"].as_str().and_then(|s| s.parse::<u64>().ok()) {
                    cliclack::note("Invite URL", build_discord_invite_url(app_id))?;
                }
                if let Some(owner_id) = app_info["owner"]["id"]
                    .as_str()
                    .and_then(|s| s.parse::<u64>().ok())
                {
                    cfg.discord.allowed_user_ids = vec![owner_id];
                    cliclack::log::success(format!("Auto-detected owner User ID: {owner_id}"))?;
                }
            }
            if cfg.discord.allowed_user_ids.is_empty() {
                let uid_str: String =
                    cliclack::input("Allowed Discord User ID (strict owner allowlist)")
                        .interact()?;
                let uid: u64 = uid_str.trim().parse().context("Invalid Discord User ID")?;
                cfg.discord.allowed_user_ids = vec![uid];
            }
            if let Ok(guilds) = fetch_discord_guilds(&http, &token_in).await
                && !guilds.is_empty()
            {
                let mut g_sel = cliclack::select("Select your Discord server:");
                for (id, name) in &guilds {
                    g_sel = g_sel.item(*id, name.as_str(), "");
                }
                let gid = g_sel.interact()?;
                cfg.discord.guild_id = Some(gid);
                if let Ok(chans) = fetch_discord_channels(&http, &token_in, gid).await {
                    let voice_chans: Vec<_> =
                        chans.iter().filter(|(_, _, kind)| *kind == 2).collect();
                    if !voice_chans.is_empty() {
                        let mut vc_sel = cliclack::select("Select voice channel for auto-join:");
                        for (cid, name, _) in voice_chans {
                            vc_sel = vc_sel.item(*cid, name.as_str(), "");
                        }
                        cfg.discord.voice_channel_id = Some(vc_sel.interact()?);
                    }
                    let text_chans: Vec<_> =
                        chans.iter().filter(|(_, _, kind)| *kind == 0).collect();
                    if !text_chans.is_empty() {
                        let mut tc_sel = cliclack::select(
                            "Select companion text channel (status & approval cards):",
                        );
                        tc_sel = tc_sel.item(0u64, "Use voice channel chat", "");
                        for (cid, name, _) in text_chans {
                            tc_sel = tc_sel.item(*cid, name.as_str(), "");
                        }
                        let chosen = tc_sel.interact()?;
                        if chosen != 0 {
                            cfg.discord.companion_text_channel_id = Some(chosen);
                        }
                    }
                }
            }
        }
    } else if transport == "sip" {
        if let Some(ip) = detect_tailscale_ipv4() {
            cfg.sip.advertise_ip = ip.clone();
            cfg.sip.bind_addr = format!("{ip}:5060");
        }
        let pw = format!("pace-{}", uuid::Uuid::new_v4().simple());
        secrets.insert(cfg.sip.password_env.clone(), pw);
        if interactive {
            cliclack::note(
                "Linphone SIP fields",
                format!(
                    "Domain: {}\nUsername: {}\nTransport: UDP\nPassword saved in {} (0600)",
                    cfg.sip.bind_addr,
                    cfg.sip.username,
                    secrets_path.display()
                ),
            )?;
        }
    }

    if interactive {
        let mut needed_keys: Vec<&'static str> = Vec::new();
        if cfg.speech.stt.mode == "cloud" {
            let k = stt_api_key_env(&cfg.speech.stt.provider);
            if !needed_keys.contains(&k) {
                needed_keys.push(k);
            }
        }
        if cfg.brain.mode == "cloud" {
            let k = brain_api_key_env(&cfg.brain.provider);
            if !needed_keys.contains(&k) {
                needed_keys.push(k);
            }
        }
        if cfg.speech.tts.mode == "cloud" {
            let k = tts_api_key_env(&cfg.speech.tts.provider);
            if !needed_keys.contains(&k) {
                needed_keys.push(k);
            }
        }
        for key_name in needed_keys {
            if let Ok(val) = std::env::var(key_name)
                && !val.is_empty()
            {
                secrets.insert(key_name.to_string(), val);
                cliclack::log::success(format!("Detected {key_name} in environment"))?;
                continue;
            }
            let entered: String = cliclack::password(format!("Enter {key_name}"))
                .mask('*')
                .interact()?;
            if !entered.trim().is_empty() {
                secrets.insert(key_name.to_string(), entered.trim().to_string());
            }
        }
    }

    // Step 4: Agent backend auto-detection
    let t3_ok = probe_http_ok(&http, "http://127.0.0.1:3773").await;
    let oc_ok = probe_http_ok(&http, "http://127.0.0.1:4096/api/info").await;
    cfg.backends = vec![
        BackendEndpointConfig {
            id: "t3code".to_string(),
            url: "http://127.0.0.1:3773".to_string(),
            token: None,
            token_env: Some("PACE_T3_TOKEN".to_string()),
            cli_path: None,
        },
        BackendEndpointConfig {
            id: "opencode".to_string(),
            url: "http://127.0.0.1:4096".to_string(),
            token: None,
            token_env: None,
            cli_path: None,
        },
    ];
    if interactive {
        let mut msg = format!(
            "T3 Code (:3773): {}\nOpenCode (:4096): {}",
            if t3_ok { "reachable" } else { "not running" },
            if oc_ok { "reachable" } else { "not running" }
        );
        let has_codex = which_exists("codex");
        let has_claude = which_exists("claude");
        if has_codex || has_claude {
            msg.push_str("\nDetected CLI agents on PATH: ");
            let mut found = Vec::new();
            if has_codex {
                found.push("codex");
            }
            if has_claude {
                found.push("claude");
            }
            msg.push_str(&found.join(", "));
            msg.push_str(" (T3 Code bridges them today; native adapters planned for v0.3)");
        }
        cliclack::note("Step 4/5: Agent backend auto-detection", msg)?;
    }

    if !secrets.is_empty() {
        write_secrets_0600(&secrets_path, &secrets)?;
        cfg.secrets_file = Some(secrets_path.clone());
    }
    if let Some(parent) = cfg_path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(&cfg_path, serde_json::to_vec_pretty(&cfg)?)?;

    // Step 5: Asset download & live smoke checks
    if !args.skip_download {
        let specs = assets_for_mode(
            &cfg.speech.stt.mode,
            &cfg.speech.stt.provider,
            &cfg.speech.tts.mode,
        );
        let mut lock = load_manifest_lock(&data_dir);
        for spec in &specs {
            let _ = download_verified_asset(&download_http, spec, &data_dir, &mut lock).await?;
        }
        save_manifest_lock(&data_dir, &lock)?;
        run_local_smoke_checks(&cfg, &data_dir, interactive).await?;
    }

    if interactive {
        let install_svc =
            cliclack::confirm("Install PACE as a background user service (auto-start on login)?")
                .initial_value(false)
                .interact()?;
        if install_svc {
            match install_user_service(&cfg_path) {
                Ok(unit_path) => {
                    cliclack::log::success(format!("Wrote service unit: {}", unit_path.display()))?;
                }
                Err(e) => {
                    cliclack::log::warning(format!("Service install skipped: {e}"))?;
                }
            }
        }
        cliclack::outro(format!(
            "All set! Config saved to {}. Run `pace start --config {}` to start walking.",
            cfg_path.display(),
            cfg_path.display()
        ))?;
    } else {
        println!(
            "PACE setup complete: config={} transport={} speech={}/{} brain={}/{}",
            cfg_path.display(),
            cfg.transport.mode,
            cfg.speech.stt.mode,
            cfg.speech.stt.provider,
            cfg.brain.mode,
            cfg.brain.provider
        );
    }

    Ok(())
}

pub fn apply_preset(cfg: &mut AppConfig, preset: &str) -> Result<()> {
    cfg.speech.turn.probe_ms = 240;
    cfg.speech.turn.fast_commit_ms = 600;
    cfg.speech.turn.walking_hold_ms = 1450;
    match preset {
        "featherweight-cloud" => {
            cfg.speech.backend = "cloud".to_string();
            cfg.speech.stt.mode = "cloud".to_string();
            cfg.speech.stt.provider = "deepgram".to_string();
            cfg.speech.stt.model = Some("nova-3".to_string());
            cfg.speech.stt.language = Some("en-IN".to_string());
            cfg.speech.tts.mode = "cloud".to_string();
            cfg.speech.tts.provider = "inworld-ws".to_string();
            cfg.speech.tts.model = Some("inworld-tts-2-flash".to_string());
            cfg.speech.tts.voice = Some("Dennis".to_string());
            cfg.brain.mode = "cloud".to_string();
            cfg.brain.provider = "openrouter".to_string();
            cfg.brain.model = Some("deepseek/deepseek-v4.1-flash-1214".to_string());
            cfg.brain.zdr = Some(true);
        }
        "hybrid-openrouter" => {
            cfg.speech.backend = "cloud".to_string();
            cfg.speech.stt.mode = "cloud".to_string();
            cfg.speech.stt.provider = "openrouter".to_string();
            cfg.speech.stt.model = Some("openai/whisper-large-v3-turbo".to_string());
            cfg.speech.stt.language = Some("en".to_string());
            cfg.speech.tts.mode = "cloud".to_string();
            cfg.speech.tts.provider = "openrouter".to_string();
            cfg.speech.tts.model = Some("inworld/inworld-tts-2-flash".to_string());
            cfg.speech.tts.voice = Some("Dennis".to_string());
            cfg.brain.mode = "cloud".to_string();
            cfg.brain.provider = "openrouter".to_string();
            cfg.brain.model = Some("deepseek/deepseek-v4.1-flash-1214".to_string());
            cfg.brain.zdr = Some(true);
        }
        "hybrid-opencode-go" => {
            cfg.speech.backend = "auto".to_string();
            cfg.speech.stt.mode = "local".to_string();
            cfg.speech.stt.provider = "moonshine-v2-small".to_string();
            cfg.speech.stt.model = None;
            cfg.speech.stt.language = Some("en".to_string());
            cfg.speech.tts.mode = "local".to_string();
            cfg.speech.tts.provider = "pocket".to_string();
            cfg.speech.tts.voice = Some("michael".to_string());
            cfg.speech.pocket_language = "english_2026-10_wer_rl".to_string();
            cfg.brain.mode = "cloud".to_string();
            cfg.brain.provider = "opencode-go".to_string();
            cfg.brain.model = Some("deepseek-v4.1-flash-fast".to_string());
        }
        "local-phonon" => {
            cfg.speech.backend = "auto".to_string();
            cfg.speech.stt.mode = "local".to_string();
            cfg.speech.stt.provider = "moonshine-v2-small".to_string();
            cfg.speech.stt.language = Some("en".to_string());
            cfg.speech.tts.mode = "local".to_string();
            cfg.speech.tts.provider = "phonon".to_string();
            cfg.speech.tts.voice = Some("Easton".to_string());
            cfg.brain.mode = "cloud".to_string();
            cfg.brain.provider = "openrouter".to_string();
            cfg.brain.model = Some("deepseek/deepseek-v4.1-flash-1214".to_string());
            cfg.brain.zdr = Some(true);
        }
        "local-pocket" => {
            cfg.speech.backend = "local".to_string();
            cfg.speech.stt.mode = "local".to_string();
            cfg.speech.stt.provider = "moonshine-v2-small".to_string();
            cfg.speech.stt.language = Some("en".to_string());
            cfg.speech.tts.mode = "local".to_string();
            cfg.speech.tts.provider = "pocket".to_string();
            cfg.speech.tts.voice = Some("michael".to_string());
            cfg.speech.pocket_language = "english_2026-10_wer_rl".to_string();
            cfg.brain.mode = "local".to_string();
            cfg.brain.provider = "deterministic-router".to_string();
            cfg.brain.model = None;
        }
        "gemini-live" => {
            cfg.speech.backend = "cloud".to_string();
            cfg.speech.stt.mode = "cloud".to_string();
            cfg.speech.stt.provider = "deepgram".to_string();
            cfg.speech.tts.mode = "cloud".to_string();
            cfg.speech.tts.provider = "deepgram-ws".to_string();
            cfg.brain.mode = "cloud".to_string();
            cfg.brain.provider = "gemini-live".to_string();
            cfg.brain.model = Some("models/gemini-live-1".to_string());
        }
        "hybrid-groq" | "hybrid" => {
            cfg.speech.backend = "auto".to_string();
            cfg.speech.stt.mode = "cloud".to_string();
            cfg.speech.stt.provider = "groq".to_string();
            cfg.speech.stt.model = Some("whisper-large-v3-turbo".to_string());
            cfg.speech.stt.language = Some("en".to_string());
            cfg.speech.tts.mode = "local".to_string();
            cfg.speech.tts.provider = "pocket".to_string();
            cfg.speech.tts.voice = Some("michael".to_string());
            cfg.speech.pocket_language = "english_2026-10_wer_rl".to_string();
            cfg.brain.mode = "cloud".to_string();
            cfg.brain.provider = "groq".to_string();
            cfg.brain.model = Some("openai/gpt-oss-20b".to_string());
        }
        "hybrid-deepgram" => {
            cfg.speech.backend = "auto".to_string();
            cfg.speech.stt.mode = "cloud".to_string();
            cfg.speech.stt.provider = "deepgram".to_string();
            cfg.speech.stt.model = Some("nova-3".to_string());
            cfg.speech.stt.language = Some("en-IN".to_string());
            cfg.speech.tts.mode = "local".to_string();
            cfg.speech.tts.provider = "pocket".to_string();
            cfg.speech.tts.voice = Some("michael".to_string());
            cfg.speech.pocket_language = "english_2026-10_wer_rl".to_string();
            cfg.brain.mode = "cloud".to_string();
            cfg.brain.provider = "groq".to_string();
            cfg.brain.model = Some("openai/gpt-oss-20b".to_string());
        }
        "local-lightweight" | "local" => {
            cfg.speech.backend = "local".to_string();
            cfg.speech.stt.mode = "local".to_string();
            cfg.speech.stt.provider = "parakeet-v2".to_string();
            cfg.speech.tts.mode = "local".to_string();
            cfg.speech.tts.provider = "pocket".to_string();
            cfg.speech.tts.voice = Some("michael".to_string());
            cfg.speech.pocket_language = "english_2026-10_wer_rl".to_string();
            cfg.brain.mode = "local".to_string();
            cfg.brain.provider = "deterministic-router".to_string();
            cfg.brain.model = None;
        }
        "local-smart" => {
            cfg.speech.backend = "local".to_string();
            cfg.speech.stt.mode = "local".to_string();
            cfg.speech.stt.provider = "parakeet-v2".to_string();
            cfg.speech.tts.mode = "local".to_string();
            cfg.speech.tts.provider = "pocket".to_string();
            cfg.speech.tts.voice = Some("michael".to_string());
            cfg.speech.pocket_language = "english_2026-10_wer_rl".to_string();
            cfg.brain.mode = "local".to_string();
            cfg.brain.provider = "ollama".to_string();
            cfg.brain.model = Some("qwen3:1.7b".to_string());
        }
        "cloud" => {
            cfg.speech.backend = "cloud".to_string();
            cfg.speech.stt.mode = "cloud".to_string();
            cfg.speech.stt.provider = "deepgram".to_string();
            cfg.speech.stt.model = Some("nova-3".to_string());
            cfg.speech.stt.language = Some("en-IN".to_string());
            cfg.speech.tts.mode = "cloud".to_string();
            cfg.speech.tts.provider = "deepgram-ws".to_string();
            cfg.speech.tts.model = Some("aura-2-arcas-en".to_string());
            cfg.brain.mode = "cloud".to_string();
            cfg.brain.provider = "openrouter".to_string();
            cfg.brain.model = Some("deepseek/deepseek-v4.1-flash-1214".to_string());
            cfg.brain.zdr = Some(true);
        }
        other => bail!(
            "Unknown preset '{other}': expected featherweight-cloud|hybrid-openrouter|hybrid-opencode-go|local-phonon|local-pocket|gemini-live|hybrid-groq|hybrid-deepgram|local-lightweight|local-smart|cloud"
        ),
    }
    Ok(())
}

async fn run_local_smoke_checks(cfg: &AppConfig, data_dir: &Path, interactive: bool) -> Result<()> {
    let ort_lib = data_dir.join("lib").join(ort_dylib_filename());
    if ort_lib.is_file() {
        let _ = init_ort(&ort_lib, "cpu")?;
        let _ = SileroVad::load(&data_dir.join("models/silero_vad.onnx"))?;
        let _ = SmartTurnDetector::load(
            &data_dir.join("models/smart-turn-v3.2-cpu.onnx"),
            240,
            600,
            1450,
        )?;
        if interactive {
            cliclack::log::success("ONNX Runtime, Silero VAD v6.3, and Smart Turn v3.2 loaded ok")?;
        }
    }
    if cfg.speech.tts.mode == "local"
        && !matches!(cfg.speech.tts.provider.as_str(), "phonon" | "phonon-31m")
    {
        let bin = data_dir.join("bin/pocket-tts");
        if bin.is_file() {
            let srv = PocketTtsServer::start(
                &bin,
                &data_dir.join("models/hf-pocket-tts"),
                &cfg.speech.pocket_language,
                cfg.speech.tts.voice.as_deref(),
            )
            .await?;
            let res = srv
                .synthesize_streaming("ready", CancellationToken::new())
                .await?;
            if interactive {
                cliclack::log::success(format!(
                    "Pocket TTS warm-up ok ({:.0} ms TTFA, {} bytes)",
                    res.first_byte_ms,
                    res.audio_bytes.len()
                ))?;
            }
        }
    }
    Ok(())
}

async fn fetch_discord_app_info(http: &Client, token: &str) -> Result<Value> {
    Ok(http
        .get("https://discord.com/api/v10/oauth2/applications/@me")
        .header("Authorization", format!("Bot {token}"))
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?)
}

async fn fetch_discord_guilds(http: &Client, token: &str) -> Result<Vec<(u64, String)>> {
    let arr: Vec<Value> = http
        .get("https://discord.com/api/v10/users/@me/guilds")
        .header("Authorization", format!("Bot {token}"))
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    Ok(arr
        .into_iter()
        .filter_map(|g| {
            let id = g["id"].as_str()?.parse::<u64>().ok()?;
            let name = g["name"].as_str()?.to_string();
            Some((id, name))
        })
        .collect())
}

async fn fetch_discord_channels(
    http: &Client,
    token: &str,
    guild_id: u64,
) -> Result<Vec<(u64, String, u64)>> {
    let arr: Vec<Value> = http
        .get(format!(
            "https://discord.com/api/v10/guilds/{guild_id}/channels"
        ))
        .header("Authorization", format!("Bot {token}"))
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    Ok(arr
        .into_iter()
        .filter_map(|c| {
            let id = c["id"].as_str()?.parse::<u64>().ok()?;
            let name = c["name"].as_str()?.to_string();
            let kind = c["type"].as_u64()?;
            Some((id, name, kind))
        })
        .collect())
}

async fn probe_http_ok(http: &Client, url: &str) -> bool {
    http.get(url)
        .timeout(Duration::from_millis(500))
        .send()
        .await
        .is_ok()
}

fn detect_tailscale_ipv4() -> Option<String> {
    let out = Command::new("tailscale").args(["ip", "-4"]).output().ok()?;
    if !out.status.success() {
        return None;
    }
    let ip = String::from_utf8_lossy(&out.stdout)
        .lines()
        .next()?
        .trim()
        .to_string();
    if ip.is_empty() { None } else { Some(ip) }
}

fn which_exists(bin: &str) -> bool {
    let Some(path_env) = std::env::var_os("PATH") else {
        return false;
    };
    for dir in std::env::split_paths(&path_env) {
        let cand = dir.join(bin);
        if !cand.is_file() {
            continue;
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            if cand
                .metadata()
                .is_ok_and(|m| m.permissions().mode() & 0o111 != 0)
            {
                return true;
            }
        }
        #[cfg(not(unix))]
        return true;
    }
    false
}

fn xml_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            _ => out.push(ch),
        }
    }
    out
}

fn quote_systemd_arg(s: &str) -> Result<String> {
    if s.contains('\n') || s.contains('\r') {
        bail!("Service path must not contain newlines: {s:?}");
    }
    let escaped = s
        .replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace('%', "%%");
    Ok(format!("\"{escaped}\""))
}

fn install_user_service(cfg_path: &Path) -> Result<PathBuf> {
    let exe = std::env::current_exe().context("Could not resolve current pace binary path")?;
    let cfg_abs = std::fs::canonicalize(cfg_path).unwrap_or_else(|_| cfg_path.to_path_buf());
    let exe_str = exe.to_string_lossy();
    let cfg_str = cfg_abs.to_string_lossy();
    if cfg!(target_os = "macos") {
        let dir = directories::BaseDirs::new()
            .context("Could not resolve home dir")?
            .home_dir()
            .join("Library/LaunchAgents");
        std::fs::create_dir_all(&dir)?;
        let plist = dir.join("dev.pace.daemon.plist");
        let body = format!(
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
             <!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n\
             <plist version=\"1.0\"><dict>\n\
             <key>Label</key><string>dev.pace.daemon</string>\n\
             <key>ProgramArguments</key><array>\n\
             <string>{}</string><string>start</string><string>--config</string><string>{}</string>\n\
             </array><key>RunAtLoad</key><true/>\n\
             <key>KeepAlive</key><dict><key>SuccessfulExit</key><false/></dict>\n\
             </dict></plist>\n",
            xml_escape(&exe_str),
            xml_escape(&cfg_str)
        );
        std::fs::write(&plist, body)?;
        Ok(plist)
    } else {
        let dir = directories::BaseDirs::new()
            .context("Could not resolve home dir")?
            .home_dir()
            .join(".config/systemd/user");
        std::fs::create_dir_all(&dir)?;
        let unit = dir.join("pace.service");
        let body = format!(
            "[Unit]\nDescription=PACE (Pocket Agent Control Engine) Voice Coordinator\nAfter=network-online.target\nWants=network-online.target\n\n[Service]\nType=simple\nEnvironment=MALLOC_ARENA_MAX=2\nExecStart={} start --config {}\nRestart=on-failure\nRestartSec=3\n\n[Install]\nWantedBy=default.target\n",
            quote_systemd_arg(&exe_str)?,
            quote_systemd_arg(&cfg_str)?
        );
        std::fs::write(&unit, body)?;
        Ok(unit)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preset_mapping_covers_opencode_go_groq_and_local() {
        let mut cfg = AppConfig::default();
        apply_preset(&mut cfg, "hybrid-opencode-go").unwrap();
        assert_eq!(cfg.speech.stt.provider, "moonshine-v2-small");
        assert_eq!(cfg.brain.provider, "opencode-go");
        assert_eq!(cfg.brain.model.as_deref(), Some("deepseek-v4.1-flash-fast"));
        assert_eq!(cfg.speech.tts.mode, "local");
        assert_eq!(cfg.speech.tts.voice.as_deref(), Some("michael"));

        apply_preset(&mut cfg, "featherweight-cloud").unwrap();
        assert_eq!(cfg.brain.provider, "openrouter");
        assert_eq!(cfg.speech.tts.provider, "inworld-ws");

        apply_preset(&mut cfg, "hybrid-openrouter").unwrap();
        assert_eq!(cfg.speech.stt.provider, "openrouter");
        assert_eq!(cfg.speech.tts.provider, "openrouter");

        apply_preset(&mut cfg, "local-phonon").unwrap();
        assert_eq!(cfg.speech.tts.provider, "phonon");

        apply_preset(&mut cfg, "local-pocket").unwrap();
        assert_eq!(cfg.speech.stt.provider, "moonshine-v2-small");
        assert_eq!(cfg.brain.provider, "deterministic-router");

        apply_preset(&mut cfg, "gemini-live").unwrap();
        assert_eq!(cfg.brain.provider, "gemini-live");

        apply_preset(&mut cfg, "hybrid-groq").unwrap();
        assert_eq!(cfg.speech.stt.provider, "groq");
        assert_eq!(cfg.brain.provider, "groq");
        assert_eq!(cfg.speech.tts.mode, "local");

        apply_preset(&mut cfg, "local-lightweight").unwrap();
        assert_eq!(cfg.speech.stt.provider, "parakeet-v2");
        assert_eq!(cfg.brain.provider, "deterministic-router");

        apply_preset(&mut cfg, "local-smart").unwrap();
        assert_eq!(cfg.brain.provider, "ollama");
        assert_eq!(cfg.brain.model.as_deref(), Some("qwen3:1.7b"));

        apply_preset(&mut cfg, "cloud").unwrap();
        assert_eq!(cfg.speech.tts.provider, "deepgram-ws");
    }

    #[test]
    fn service_escaping_and_path_lookup_are_safe() {
        assert_eq!(
            xml_escape("/opt/a&b/<c>\"'"),
            "/opt/a&amp;b/&lt;c&gt;&quot;&apos;"
        );
        assert_eq!(
            quote_systemd_arg(r#"/home/u/my "pace"%dir/bin"#).unwrap(),
            r#""/home/u/my \"pace\"%%dir/bin""#
        );
        assert!(quote_systemd_arg("/tmp/bad\npath").is_err());
        assert!(!which_exists("pace_definitely_nonexistent_bin_9x7z"));
    }
}
