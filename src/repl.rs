use crate::backend::{self, t3code::T3CodeDualBackend};
use crate::brain::VoiceBrain;
use crate::config::{AppConfig, CliOverrides, resolve_secret};
use crate::registry::SessionRegistry;
use anyhow::Result;
use std::io::{self, BufRead, Write};
use std::path::Path;
use std::sync::Arc;
use tokio::sync::Mutex;

pub async fn run_repl(
    config_path: Option<&Path>,
    sim_port: Option<u16>,
    cloud_base_url: Option<&str>,
) -> Result<()> {
    let cfg = AppConfig::load(
        config_path,
        CliOverrides {
            speech_mode: None,
            brain_mode: None,
            speech_backend: None,
            device: None,
            cloud_base_url,
            coalesce_ms: None,
            sim_port,
        },
    )?;
    let secrets = cfg.secrets_map()?;
    let t3_cfg = cfg
        .backends
        .iter()
        .find(|b| b.id == "t3code")
        .expect("default t3code backend present");
    let token = resolve_secret(
        t3_cfg.token_env.as_deref().unwrap_or("PACE_T3_TOKEN"),
        t3_cfg.token.as_deref(),
        &secrets,
    )
    .or_else(|| sim_port.map(|_| "test-token".to_string()));

    let backend = T3CodeDualBackend::new(t3_cfg.url.clone(), token, t3_cfg.cli_path.clone());
    backend.connect_ws().await?;
    let registry = Arc::new(Mutex::new(SessionRegistry::new(
        cfg.effective_coalesce_ms(),
    )));
    let (projects, threads) = backend.subscribe_shell().await?;
    registry
        .lock()
        .await
        .apply_event(backend::ShellEvent::Snapshot { projects, threads });

    let mut ev_rx = backend.subscribe_events();
    let reg_bg = registry.clone();
    let ev_task = tokio::spawn(async move {
        while let Ok(ev) = ev_rx.recv().await {
            reg_bg.lock().await.apply_event(ev);
        }
    });

    let brain_key = if cfg.brain.provider == "gemini-live" {
        resolve_secret("GEMINI_API_KEY", None, &secrets)
    } else {
        resolve_secret("GROQ_API_KEY", None, &secrets)
    };
    let brain = VoiceBrain::new(cfg.brain.clone(), cfg.cloud_base_url.clone(), brain_key);

    println!("pace repl ready (type 'quit' or EOF to exit)");
    let stdin = io::stdin();
    let mut stdout = io::stdout();
    for line in stdin.lock().lines() {
        let line = line?;
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if matches!(trimmed, "quit" | "exit") {
            break;
        }
        let out = brain
            .handle_turn(trimmed, None, &registry, &backend)
            .await?;
        println!("pace> {}", out.reply_text);
        stdout.flush()?;
    }
    ev_task.abort();
    Ok(())
}
