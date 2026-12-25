//! Interactive 5-step `pace setup` wizard (MIT `cliclack`) plus `--non-interactive` mode.

use crate::assets::{
    assets_for_mode, default_config_path, default_data_dir, default_secrets_path,
    download_verified_asset, download_verified_kws_zh_en, load_manifest_lock,
    resolve_silero_vad_path, save_manifest_lock, write_secrets_0600,
};
use crate::backend::{
    AckPolicy, ApprovalPolicy,
    cli_harness::{default_binary_for_harness, resolve_binary_on_path},
    t3code::register_t3_project,
};
use crate::config::{
    AppConfig, BackendEndpointConfig, ListeningMode, expand_tilde, load_secrets_map,
    stt_api_key_env, tts_api_key_env,
};
use crate::skill::{canonical_skill_path, install_pace_voice_skill};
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
use std::str::FromStr;
use std::time::Duration;
use tokio_util::sync::CancellationToken;

pub struct SetupArgs<'a> {
    pub non_interactive: bool,
    pub transport: Option<&'a str>,
    pub preset: Option<&'a str>,
    pub harness: Option<&'a str>,
    pub workspace: Option<&'a Path>,
    pub model: Option<&'a str>,
    pub listening_mode: Option<&'a str>,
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
    // Preserve existing secrets when re-running `pace setup`.
    let mut secrets: HashMap<String, String> = if secrets_path.is_file() {
        load_secrets_map(&secrets_path).unwrap_or_default()
    } else {
        HashMap::new()
    };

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

    // Step 1/5: Transport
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

    if transport == "discord" {
        if interactive {
            cliclack::note(
                "Discord bot quick steps (no privileged intents needed)",
                "1. Open https://discord.com/developers/applications -> New Application -> PACE\n\
                 2. Bot -> Reset Token -> copy token (optional: turn Public Bot OFF)\n\
                 3. Paste token below; PACE auto-discovers your Application ID and User ID",
            )?;
            let existing = std::env::var("DISCORD_BOT_TOKEN")
                .ok()
                .filter(|v| !v.is_empty())
                .or_else(|| secrets.get("DISCORD_BOT_TOKEN").cloned());
            let token_in: String = if let Some(tok) = existing {
                let use_existing = cliclack::confirm("Use existing DISCORD_BOT_TOKEN?")
                    .initial_value(true)
                    .interact()?;
                if use_existing {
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
        if !secrets.contains_key(&cfg.sip.password_env) {
            let pw = format!("pace-{}", uuid::Uuid::new_v4().simple());
            secrets.insert(cfg.sip.password_env.clone(), pw);
        }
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

    // Step 2/5: Speech stack (local or cloud including OpenRouter) + ack chime
    let preset = if let Some(p) = args.preset {
        p.to_string()
    } else if interactive {
        cliclack::select("Step 2/5: Choose your Speech stack (local or cloud):")
            .item(
                "local-pocket",
                "100% Local Pocket wer_rl (Recommended, $0 offline)",
                "Moonshine v2 Small INT8 STT + Pocket 100M wer_rl TTS (zero API keys)",
            )
            .item(
                "local-phonon",
                "100% Local Phonon 31M ($0 offline, fast)",
                "Moonshine v2 Small INT8 STT + Phonon 31M Q8 TTS (AVX2+FMA)",
            )
            .item(
                "hybrid-openrouter",
                "Hybrid OpenRouter STT + Local Pocket TTS",
                "OpenRouter Deepgram Nova-3 / Whisper STT + Local Pocket 100M wer_rl TTS",
            )
            .item(
                "hybrid-deepgram",
                "Hybrid Deepgram STT + Local Pocket TTS",
                "Direct Deepgram Nova-3 STT (en-IN) + Local Pocket 100M wer_rl TTS",
            )
            .item(
                "featherweight-cloud",
                "Featherweight Cloud Speech (~75 MB RAM)",
                "Deepgram Nova-3 STT + Inworld TTS-2 Flash WS",
            )
            .item(
                "t3-audio-cpp",
                "T3 Audio.cpp Local Speech",
                "Reuse T3 Code's built-in /api/voice local STT + TTS",
            )
            .interact()?
            .to_string()
    } else {
        "local-pocket".to_string()
    };
    apply_preset(&mut cfg, &preset)?;

    if interactive {
        if cfg.speech.stt.provider == "openrouter" {
            let stt_model = cliclack::select("OpenRouter STT model:")
                .item(
                    "deepgram/nova-3",
                    "deepgram/nova-3 (Recommended)",
                    "Best Indian-English & accent accuracy (~$0.0043/min)",
                )
                .item(
                    "openai/whisper-large-v3-turbo",
                    "openai/whisper-large-v3-turbo",
                    "Ultra low cost (~$0.0002/min)",
                )
                .interact()?;
            cfg.speech.stt.model = Some(stt_model.to_string());

            let stt_lang = cliclack::select("STT language:")
                .item("en-IN", "en-IN (Indian English)", "")
                .item("en", "en (General English)", "")
                .interact()?;
            cfg.speech.stt.language = Some(stt_lang.to_string());
        }

        let mut needed_keys: Vec<&'static str> = Vec::new();
        if cfg.speech.stt.mode == "cloud" {
            let k = stt_api_key_env(&cfg.speech.stt.provider);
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
            prompt_secret_if_missing(key_name, &mut secrets)?;
        }

        let ack_choice = cliclack::select("Acknowledgment sound before agent replies:")
            .item(
                "earcon",
                "Subtle chime (Recommended)",
                "Warm 90 ms earcon if the agent stays quiet for 350 ms",
            )
            .item("none", "None", "Agent narration only (zero chime)")
            .item(
                "reflex-ack",
                "Spoken filler",
                "Immediate local spoken acknowledgment before agent replies",
            )
            .interact()?;
        cfg.ack_policy = match ack_choice {
            "none" => AckPolicy::None,
            "reflex-ack" => AckPolicy::ReflexAck,
            _ => AckPolicy::Earcon,
        };
    }

    // Step 3/5: Coding agent harness, user-chosen workspace, optional model, and skill install
    let t3_ok = probe_http_ok(&http, "http://127.0.0.1:3773").await;
    let harness = if let Some(h) = args.harness {
        h.to_string()
    } else if interactive {
        let t3_desc = if t3_ok {
            "Detected at :3773 (cross-project coordinator + voice approvals)"
        } else {
            "Not running at :3773 (start T3 Code before running pace start)"
        };
        let status_desc = |bin: &str, base: &str| {
            if resolve_binary_on_path(bin).is_some() {
                format!("{base} (detected)")
            } else {
                format!("{base} (not found on PATH)")
            }
        };
        let oc_desc = status_desc("opencode", "OpenRouter, OpenCode Go, Ollama local");
        let cl_desc = status_desc("claude", "Anthropic Claude Code CLI");
        let cx_desc = status_desc("codex", "OpenAI Codex CLI");
        cliclack::select("Step 3/5: Which coding agent harness should PACE talk to?")
            .item("t3code", "T3 Code", t3_desc)
            .item("opencode", "OpenCode CLI", &oc_desc)
            .item("claude", "Claude Code CLI", &cl_desc)
            .item("codex", "Codex CLI", &cx_desc)
            .item(
                "custom-cli",
                "Custom CLI command",
                "Bring any CLI coding agent",
            )
            .interact()?
            .to_string()
    } else {
        "t3code".to_string()
    };
    cfg.coordinator.harness = harness.clone();

    let default_ws = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let workspace_dir = if let Some(ws) = args.workspace {
        expand_tilde(ws)
    } else if interactive {
        let default_str = default_ws.to_string_lossy().into_owned();
        let ws_in: String = cliclack::input("Workspace directory for this agent session:")
            .default_input(&default_str)
            .interact()?;
        expand_tilde(Path::new(ws_in.trim()))
    } else {
        default_ws
    };
    cfg.coordinator.workspace_dir = Some(workspace_dir.clone());

    if let Some(m) = args.model {
        cfg.coordinator.model = Some(m.to_string());
    } else if interactive {
        match harness.as_str() {
            "t3code" => {
                let proj_in: String = cliclack::input(
                    "Optional T3 Code project ID/title (blank to match workspace directory):",
                )
                .required(false)
                .interact()?;
                if !proj_in.trim().is_empty() {
                    cfg.coordinator.project_id = Some(proj_in.trim().to_string());
                }
            }
            "opencode" | "claude" | "codex" => {
                let model_preset = cliclack::select("Agent model preference:")
                    .item(
                        "default",
                        "Harness default (Recommended)",
                        "Use CLI's own configured model",
                    )
                    .item(
                        "openrouter",
                        "OpenRouter cloud model",
                        "openrouter/deepseek/deepseek-v4.1-flash-1214",
                    )
                    .item(
                        "opencode-go",
                        "OpenCode Go model",
                        "opencode-go/deepseek-v4.1-flash-fast",
                    )
                    .item("ollama", "Local Ollama model", "ollama/qwen3:8b")
                    .item(
                        "custom",
                        "Custom model string",
                        "Type any provider/model slug",
                    )
                    .interact()?;
                match model_preset {
                    "openrouter" => {
                        cfg.coordinator.model =
                            Some("openrouter/deepseek/deepseek-v4.1-flash-1214".to_string());
                        prompt_secret_if_missing("OPENROUTER_API_KEY", &mut secrets)?;
                    }
                    "opencode-go" => {
                        cfg.coordinator.model =
                            Some("opencode-go/deepseek-v4.1-flash-fast".to_string());
                        prompt_secret_if_missing("OPENCODE_API_KEY", &mut secrets)?;
                    }
                    "ollama" => {
                        cfg.coordinator.model = Some("ollama/qwen3:8b".to_string());
                    }
                    "custom" => {
                        let m_in: String = cliclack::input("Model slug (provider/model):")
                            .required(false)
                            .interact()?;
                        if !m_in.trim().is_empty() {
                            cfg.coordinator.model = Some(m_in.trim().to_string());
                        }
                    }
                    _ => {}
                }
            }
            "custom-cli" => {
                let cmd_in: String =
                    cliclack::input("Custom CLI executable path or name:").interact()?;
                cfg.coordinator.command = Some(cmd_in.trim().to_string());
                let args_in: String = cliclack::input(
                    "Arguments (optional; supports {prompt}, {workspace}, {session_id}, {model}):",
                )
                .required(false)
                .interact()?;
                cfg.coordinator.args = args_in.split_whitespace().map(str::to_string).collect();
            }
            _ => {}
        }
    }

    // Install portable `pace-voice` skill globally (never writes workspace AGENTS.md).
    let installed_skills = install_pace_voice_skill(Some(&harness), &[]).unwrap_or_default();

    // Register user's chosen workspace directory with T3 Code only when `t3code` is selected.
    if harness == "t3code" {
        let _ = register_t3_project(&workspace_dir, None, None);
    }

    // Step 4/5: Approval policy & intentional-voice listening mode
    let has_openrouter_key = std::env::var("OPENROUTER_API_KEY")
        .ok()
        .is_some_and(|v| !v.is_empty())
        || secrets
            .get("OPENROUTER_API_KEY")
            .is_some_and(|v| !v.is_empty());

    let chosen_listening_mode = if let Some(lm) = args.listening_mode {
        ListeningMode::from_str(lm)?
    } else if interactive {
        let mut sel = cliclack::select("Intentional-voice listening mode:");
        if has_openrouter_key {
            sel = sel
                .item(
                    "voiceprint-smart",
                    "Voiceprint-Smart (Recommended)",
                    "CAM++ speaker verification + OpenRouter ZDR micro-gate (ignores bystanders & side-talk)",
                )
                .item(
                    "wake-window",
                    "Wake-Window (100% local offline)",
                    "Local Zipformer2 'Hey PACE' wake word + 20 s active conversation window",
                )
                .item(
                    "open-filtered",
                    "Open-Filtered",
                    "Stage-1 acoustic DSP + backchannel filter (always-listening)",
                );
        } else {
            sel = sel
                .item(
                    "wake-window",
                    "Wake-Window (Recommended for local-only)",
                    "Local Zipformer2 'Hey PACE' wake word + 20 s active conversation window (zero API keys)",
                )
                .item(
                    "voiceprint-smart",
                    "Voiceprint-Smart",
                    "CAM++ speaker verification + DDSD gate (adds ZDR micro-gate when OPENROUTER_API_KEY is set)",
                )
                .item(
                    "open-filtered",
                    "Open-Filtered",
                    "Stage-1 acoustic DSP + backchannel filter (always-listening)",
                );
        }
        ListeningMode::from_str(sel.interact()?)?
    } else if has_openrouter_key {
        ListeningMode::VoiceprintSmart
    } else {
        ListeningMode::WakeWindow
    };
    cfg.listening.mode = chosen_listening_mode;

    if interactive {
        if harness == "t3code" {
            let appr_choice = cliclack::select("Step 4/5: Command approval policy:")
                .item(
                    "notify-only",
                    "Notify Only (Recommended)",
                    "Speak hydrated command aloud; approve via Discord buttons or T3 UI",
                )
                .item(
                    "voice-strict",
                    "Voice Strict (Hands-free walking)",
                    "Allow explicit 'approve once' / 'decline' for <=160-char hydrated commands",
                )
                .interact()?;
            cfg.approval_policy = if appr_choice == "voice-strict" {
                ApprovalPolicy::VoiceStrict
            } else {
                ApprovalPolicy::NotifyOnly
            };
        } else {
            cfg.approval_policy = ApprovalPolicy::NotifyOnly;
            cliclack::note(
                "Step 4/5: Approval policy",
                format!(
                    "Set to notify-only. Interactive command approvals are managed directly by {harness}."
                ),
            )?;
        }
    }

    cfg.backends = vec![BackendEndpointConfig {
        id: "t3code".to_string(),
        url: "http://127.0.0.1:3773".to_string(),
        token: None,
        token_env: Some("PACE_T3_TOKEN".to_string()),
        cli_path: None,
    }];
    cfg.validate()?;

    if interactive {
        let bin_note = default_binary_for_harness(&harness)
            .map(|b| {
                if resolve_binary_on_path(b).is_some() {
                    format!("{b} detected")
                } else {
                    format!("{b} missing from PATH")
                }
            })
            .unwrap_or_else(|| {
                if harness == "t3code" {
                    if t3_ok {
                        "T3 Code reachable (:3773)".to_string()
                    } else {
                        "T3 Code not running (:3773)".to_string()
                    }
                } else {
                    "custom-cli configured".to_string()
                }
            });
        cliclack::note(
            "Agent Harness Ready",
            format!(
                "Harness: {harness} ({bin_note})\nWorkspace: {}\nSkill: {}\nAck: {} | Approval: {}",
                workspace_dir.display(),
                canonical_skill_path().display(),
                cfg.ack_policy,
                cfg.approval_policy
            ),
        )?;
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

    // Step 5/5: Asset download & live smoke checks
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
        if matches!(
            cfg.listening.mode,
            ListeningMode::WakeWindow | ListeningMode::VoiceprintSmart
        ) {
            let _ = download_verified_kws_zh_en(&download_http, &data_dir, &mut lock).await?;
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
            match install_user_service(&cfg_path, &harness) {
                Ok(unit_path) => {
                    cliclack::log::success(format!("Wrote service unit: {}", unit_path.display()))?;
                }
                Err(e) => {
                    cliclack::log::warning(format!("Service install skipped: {e}"))?;
                }
            }
        }
        cliclack::outro(format!(
            "All set! Config saved to {}. Run `pace start --config {}` to start walking.\nTip: Enroll your voiceprint via `/enroll` in Discord or `pace enroll --from-wavs clip1.wav clip2.wav clip3.wav clip4.wav clip5.wav`.",
            cfg_path.display(),
            cfg_path.display()
        ))?;
    } else {
        let skill_summary = installed_skills
            .first()
            .map(|p| p.display().to_string())
            .unwrap_or_else(|| canonical_skill_path().display().to_string());
        println!(
            "PACE setup complete: config={} transport={} speech={}/{} listening={} harness={} workspace={} approval_policy={} ack_policy={} skill={}",
            cfg_path.display(),
            cfg.transport.mode,
            cfg.speech.stt.mode,
            cfg.speech.stt.provider,
            cfg.listening.mode,
            cfg.coordinator.harness,
            workspace_dir.display(),
            cfg.approval_policy,
            cfg.ack_policy,
            skill_summary
        );
        println!(
            "Tip: Enroll your voiceprint via `/enroll` in Discord or `pace enroll --from-wavs <wavs...>`."
        );
    }

    Ok(())
}

fn prompt_secret_if_missing(key_name: &str, secrets: &mut HashMap<String, String>) -> Result<()> {
    if let Ok(val) = std::env::var(key_name)
        && !val.is_empty()
    {
        secrets.insert(key_name.to_string(), val);
        cliclack::log::success(format!("Detected {key_name} in environment"))?;
        return Ok(());
    }
    if secrets.get(key_name).is_some_and(|v| !v.is_empty()) {
        let keep = cliclack::confirm(format!("Keep existing {key_name} from secrets.json?"))
            .initial_value(true)
            .interact()?;
        if keep {
            return Ok(());
        }
    }
    let entered: String = cliclack::password(format!("Enter {key_name}"))
        .mask('*')
        .interact()?;
    if !entered.trim().is_empty() {
        secrets.insert(key_name.to_string(), entered.trim().to_string());
    }
    Ok(())
}

pub fn apply_preset(cfg: &mut AppConfig, preset: &str) -> Result<()> {
    cfg.speech.turn.probe_ms = 240;
    cfg.speech.turn.fast_commit_ms = 600;
    cfg.speech.turn.walking_hold_ms = 1450;
    match preset {
        "local" | "local-pocket" => {
            cfg.speech.backend = "local".to_string();
            cfg.speech.stt.mode = "local".to_string();
            cfg.speech.stt.provider = "moonshine-v2-small".to_string();
            cfg.speech.stt.model = None;
            cfg.speech.stt.language = Some("en".to_string());
            cfg.speech.tts.mode = "local".to_string();
            cfg.speech.tts.provider = "pocket".to_string();
            cfg.speech.tts.model = None;
            cfg.speech.tts.voice = Some("michael".to_string());
            cfg.speech.pocket_language = "english_2026-10_wer_rl".to_string();
        }
        "local-phonon" => {
            cfg.speech.backend = "local".to_string();
            cfg.speech.stt.mode = "local".to_string();
            cfg.speech.stt.provider = "moonshine-v2-small".to_string();
            cfg.speech.stt.model = None;
            cfg.speech.stt.language = Some("en".to_string());
            cfg.speech.tts.mode = "local".to_string();
            cfg.speech.tts.provider = "phonon".to_string();
            cfg.speech.tts.model = None;
            cfg.speech.tts.voice = Some("Easton".to_string());
        }
        "hybrid-openrouter" | "openrouter" => {
            cfg.speech.backend = "auto".to_string();
            cfg.speech.stt.mode = "cloud".to_string();
            cfg.speech.stt.provider = "openrouter".to_string();
            cfg.speech.stt.model = Some("deepgram/nova-3".to_string());
            cfg.speech.stt.language = Some("en-IN".to_string());
            cfg.speech.stt.hotwords_enabled = Some(true);
            cfg.speech.tts.mode = "local".to_string();
            cfg.speech.tts.provider = "pocket".to_string();
            cfg.speech.tts.model = None;
            cfg.speech.tts.voice = Some("michael".to_string());
            cfg.speech.pocket_language = "english_2026-10_wer_rl".to_string();
        }
        "hybrid-deepgram" => {
            cfg.speech.backend = "auto".to_string();
            cfg.speech.stt.mode = "cloud".to_string();
            cfg.speech.stt.provider = "deepgram".to_string();
            cfg.speech.stt.model = Some("nova-3".to_string());
            cfg.speech.stt.language = Some("en-IN".to_string());
            cfg.speech.tts.mode = "local".to_string();
            cfg.speech.tts.provider = "pocket".to_string();
            cfg.speech.tts.model = None;
            cfg.speech.tts.voice = Some("michael".to_string());
            cfg.speech.pocket_language = "english_2026-10_wer_rl".to_string();
        }
        "featherweight-cloud" | "cloud" => {
            cfg.speech.backend = "cloud".to_string();
            cfg.speech.stt.mode = "cloud".to_string();
            cfg.speech.stt.provider = "deepgram".to_string();
            cfg.speech.stt.model = Some("nova-3".to_string());
            cfg.speech.stt.language = Some("en-IN".to_string());
            cfg.speech.tts.mode = "cloud".to_string();
            cfg.speech.tts.provider = "inworld-ws".to_string();
            cfg.speech.tts.model = Some("inworld-tts-2-flash".to_string());
            cfg.speech.tts.voice = Some("Dennis".to_string());
        }
        "t3-audio-cpp" => {
            cfg.speech.backend = "t3".to_string();
            cfg.speech.stt.mode = "local".to_string();
            cfg.speech.stt.provider = "t3-audio-cpp".to_string();
            cfg.speech.tts.mode = "local".to_string();
            cfg.speech.tts.provider = "t3-audio-cpp".to_string();
        }
        other => bail!(
            "Unknown preset '{other}': expected local-pocket|local-phonon|hybrid-openrouter|hybrid-deepgram|featherweight-cloud|t3-audio-cpp"
        ),
    }
    Ok(())
}

async fn run_local_smoke_checks(cfg: &AppConfig, data_dir: &Path, interactive: bool) -> Result<()> {
    let ort_lib = data_dir.join("lib").join(ort_dylib_filename());
    if ort_lib.is_file() {
        let _ = init_ort(&ort_lib, "cpu")?;
        let _ = SileroVad::load(&resolve_silero_vad_path(&data_dir.join("models")))?;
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
        && !matches!(
            cfg.speech.tts.provider.as_str(),
            "phonon" | "phonon-31m" | "t3-audio-cpp"
        )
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

fn render_systemd_unit(exe_str: &str, cfg_str: &str, harness: &str) -> Result<String> {
    let (after, wants) = if harness == "t3code" {
        (
            "network-online.target t3code.service",
            "network-online.target t3code.service",
        )
    } else {
        ("network-online.target", "network-online.target")
    };
    Ok(format!(
        "[Unit]\n\
         Description=PACE (Pocket Agent Control Engine) Voice Bridge\n\
         After={after}\n\
         Wants={wants}\n\
         StartLimitIntervalSec=0\n\
         \n\
         [Service]\n\
         Type=simple\n\
         WorkingDirectory=%h\n\
         Environment=MALLOC_ARENA_MAX=2\n\
         ExecStart={} start --config {}\n\
         Restart=always\n\
         RestartSec=5\n\
         TimeoutStopSec=15\n\
         KillMode=mixed\n\
         OOMPolicy=continue\n\
         \n\
         [Install]\n\
         WantedBy=default.target\n",
        quote_systemd_arg(exe_str)?,
        quote_systemd_arg(cfg_str)?
    ))
}

fn render_launchd_plist(exe_str: &str, cfg_str: &str) -> String {
    format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
         <!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n\
         <plist version=\"1.0\"><dict>\n\
         <key>Label</key><string>dev.pace.daemon</string>\n\
         <key>ProgramArguments</key><array>\n\
         <string>{}</string><string>start</string><string>--config</string><string>{}</string>\n\
         </array><key>RunAtLoad</key><true/>\n\
         <key>KeepAlive</key><true/>\n\
         <key>ThrottleInterval</key><integer>5</integer>\n\
         </dict></plist>\n",
        xml_escape(exe_str),
        xml_escape(cfg_str)
    )
}

fn install_user_service(cfg_path: &Path, harness: &str) -> Result<PathBuf> {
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
        let body = render_launchd_plist(&exe_str, &cfg_str);
        std::fs::write(&plist, body)?;
        Ok(plist)
    } else {
        let dir = directories::BaseDirs::new()
            .context("Could not resolve home dir")?
            .home_dir()
            .join(".config/systemd/user");
        std::fs::create_dir_all(&dir)?;
        let unit = dir.join("pace.service");
        let body = render_systemd_unit(&exe_str, &cfg_str, harness)?;
        std::fs::write(&unit, body)?;
        Ok(unit)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preset_mapping_covers_all_six_speech_presets() {
        let mut cfg = AppConfig::default();

        apply_preset(&mut cfg, "local-pocket").unwrap();
        assert_eq!(cfg.speech.stt.provider, "moonshine-v2-small");
        assert_eq!(cfg.speech.tts.provider, "pocket");
        assert_eq!(cfg.speech.tts.voice.as_deref(), Some("michael"));

        apply_preset(&mut cfg, "local-phonon").unwrap();
        assert_eq!(cfg.speech.stt.provider, "moonshine-v2-small");
        assert_eq!(cfg.speech.tts.provider, "phonon");
        assert_eq!(cfg.speech.tts.voice.as_deref(), Some("Easton"));

        apply_preset(&mut cfg, "hybrid-openrouter").unwrap();
        assert_eq!(cfg.speech.stt.mode, "cloud");
        assert_eq!(cfg.speech.stt.provider, "openrouter");
        assert_eq!(cfg.speech.stt.model.as_deref(), Some("deepgram/nova-3"));
        assert_eq!(cfg.speech.stt.language.as_deref(), Some("en-IN"));
        assert_eq!(cfg.speech.tts.mode, "local");
        assert_eq!(cfg.speech.tts.provider, "pocket");

        apply_preset(&mut cfg, "hybrid-deepgram").unwrap();
        assert_eq!(cfg.speech.stt.mode, "cloud");
        assert_eq!(cfg.speech.stt.provider, "deepgram");
        assert_eq!(cfg.speech.tts.mode, "local");
        assert_eq!(cfg.speech.tts.provider, "pocket");

        apply_preset(&mut cfg, "featherweight-cloud").unwrap();
        assert_eq!(cfg.speech.stt.provider, "deepgram");
        assert_eq!(cfg.speech.tts.provider, "inworld-ws");
        assert_eq!(cfg.speech.tts.voice.as_deref(), Some("Dennis"));

        apply_preset(&mut cfg, "t3-audio-cpp").unwrap();
        assert_eq!(cfg.speech.backend, "t3");
        assert_eq!(cfg.speech.stt.provider, "t3-audio-cpp");
        assert_eq!(cfg.speech.tts.provider, "t3-audio-cpp");
    }

    #[test]
    fn service_escaping_is_safe() {
        assert_eq!(
            xml_escape("/opt/a&b/<c>\"'"),
            "/opt/a&amp;b/&lt;c&gt;&quot;&apos;"
        );
        assert_eq!(
            quote_systemd_arg(r#"/home/u/my "pace"%dir/bin"#).unwrap(),
            r#""/home/u/my \"pace\"%%dir/bin""#
        );
        assert!(quote_systemd_arg("/tmp/bad\npath").is_err());
    }

    #[test]
    fn service_unit_and_plist_render_crash_resilient_defaults() {
        let t3_unit =
            render_systemd_unit("/usr/local/bin/pace", "/etc/pace.json", "t3code").unwrap();
        assert!(t3_unit.contains("After=network-online.target t3code.service\n"));
        assert!(t3_unit.contains("Wants=network-online.target t3code.service\n"));
        assert!(!t3_unit.contains("BindsTo="));
        assert!(t3_unit.contains("StartLimitIntervalSec=0\n"));
        assert!(t3_unit.contains("Restart=always\n"));
        assert!(t3_unit.contains("RestartSec=5\n"));
        assert!(t3_unit.contains("TimeoutStopSec=15\n"));
        assert!(t3_unit.contains("KillMode=mixed\n"));
        assert!(t3_unit.contains("OOMPolicy=continue\n"));

        let cli_unit =
            render_systemd_unit("/usr/local/bin/pace", "/etc/pace.json", "opencode").unwrap();
        assert!(cli_unit.contains("After=network-online.target\n"));
        assert!(cli_unit.contains("Wants=network-online.target\n"));
        assert!(!cli_unit.contains("t3code.service"));
        assert!(!cli_unit.contains("BindsTo="));

        let plist = render_launchd_plist("/usr/local/bin/pace", "/etc/pace.json");
        assert!(plist.contains("<key>KeepAlive</key><true/>"));
        assert!(plist.contains("<key>ThrottleInterval</key><integer>5</integer>"));
    }
}
