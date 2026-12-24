use crate::backend::{
    ConversationBackend, ConversationEvent, HydratedApproval, TurnOptions,
    t3code::{T3CoordinatorBackend, T3CoordinatorConfig},
};
use crate::config::{AppConfig, CliOverrides, resolve_secret};
use crate::registry::RecentNotices;
use crate::voice_loop::{
    ApprovalGateOutcome, evaluate_approval_gate, format_approval_announcement,
};
use anyhow::{Context, Result};
use std::collections::VecDeque;
use std::io::{self, BufRead, Write};
use std::path::Path;
use std::sync::Arc;
use tokio::sync::Mutex;

pub struct ReplArgs<'a> {
    pub config_path: Option<&'a Path>,
    pub sim_port: Option<u16>,
    pub cloud_base_url: Option<&'a str>,
    pub thread_id: Option<&'a str>,
    pub project: Option<&'a str>,
    pub approval_policy: Option<&'a str>,
    pub ack_policy: Option<&'a str>,
}

pub async fn run_repl(args: ReplArgs<'_>) -> Result<()> {
    let cfg = AppConfig::load(
        args.config_path,
        CliOverrides {
            cloud_base_url: args.cloud_base_url,
            sim_port: args.sim_port,
            thread_id: args.thread_id,
            project: args.project,
            approval_policy: args.approval_policy,
            ack_policy: args.ack_policy,
            ..Default::default()
        },
    )?;
    let secrets = cfg.secrets_map()?;
    let t3_cfg = cfg
        .backends
        .iter()
        .find(|b| b.id == "t3code")
        .context("Missing t3code backend configuration")?;
    let token = resolve_secret(
        t3_cfg.token_env.as_deref().unwrap_or("PACE_T3_TOKEN"),
        t3_cfg.token.as_deref(),
        &secrets,
    )
    .or_else(|| args.sim_port.map(|_| "test-token".to_string()));

    let state_file = if let Some(port) = args.sim_port {
        std::env::temp_dir().join(format!("pace-repl-state-{port}.json"))
    } else {
        cfg.effective_coordinator_state_file()
    };

    let t3 = T3CoordinatorBackend::new(T3CoordinatorConfig {
        server_url: t3_cfg.url.clone(),
        token,
        explicit_thread_id: cfg.coordinator.thread_id.clone(),
        explicit_project_id: cfg.coordinator.project_id.clone(),
        coordinator_title: cfg.coordinator.title.clone(),
        state_file,
        model_selection: cfg.coordinator.model_selection.clone(),
        coalesce_ms: cfg.effective_coalesce_ms(),
        verbose: false,
    });
    t3.connect().await?;
    let coord_tid = t3.coordinator_thread_id().await.unwrap_or_default();
    let backend: Arc<dyn ConversationBackend> = t3;

    let pending_approvals: Arc<Mutex<VecDeque<HydratedApproval>>> = Arc::new(Mutex::new(
        VecDeque::from(backend.pending_approvals().await),
    ));
    let recent_notices: Arc<Mutex<RecentNotices>> = Arc::new(Mutex::new(RecentNotices::new()));

    let mut bg_rx = backend.subscribe_events();
    let pa_bg = pending_approvals.clone();
    let rn_bg = recent_notices.clone();
    let approval_policy = cfg.approval_policy;
    let bg_task = tokio::spawn(async move {
        while let Ok(ev) = bg_rx.recv().await {
            match ev {
                ConversationEvent::ApprovalPending(appr) => {
                    let mut q = pa_bg.lock().await;
                    if !q.iter().any(|a| a.request_id == appr.request_id) {
                        let alert = format_approval_announcement(&appr, approval_policy);
                        eprintln!("\n[approval] {alert}");
                        q.push_back(appr);
                    }
                }
                ConversationEvent::ApprovalCleared { request_id } => {
                    pa_bg.lock().await.retain(|a| a.request_id != request_id);
                }
                ConversationEvent::ProactiveBurst { summary, .. } => {
                    eprintln!("\n[notice] {summary}");
                    rn_bg.lock().await.record(summary);
                }
                _ => {}
            }
        }
    });

    println!(
        "pace repl ready (coordinator={coord_tid}, approval_policy={approval_policy}, type 'quit' or '/status' or EOF)"
    );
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
        if trimmed == "/status" {
            println!("pace> {}", backend.status_summary().await?);
            stdout.flush()?;
            continue;
        }
        if trimmed == "/interrupt" {
            backend.interrupt("repl interrupt").await?;
            println!("pace> [interrupted]");
            stdout.flush()?;
            continue;
        }

        if let Some(appr) = pending_approvals.lock().await.front().cloned() {
            match evaluate_approval_gate(trimmed, &appr, approval_policy) {
                ApprovalGateOutcome::PassThrough => {}
                ApprovalGateOutcome::NotifyOnlyIntercept { spoken }
                | ApprovalGateOutcome::RejectedFiller { spoken } => {
                    println!("pace> {spoken}");
                    stdout.flush()?;
                    continue;
                }
                ApprovalGateOutcome::Execute { decision, spoken } => {
                    backend
                        .respond_approval(&appr.thread_id, &appr.request_id, decision)
                        .await?;
                    println!("pace> {spoken}");
                    stdout.flush()?;
                    continue;
                }
            }
        }

        let mut ev_rx = backend.subscribe_events();
        let notices = recent_notices.lock().await.take_unacked();
        let expected_gen = backend
            .send_turn(
                trimmed,
                TurnOptions {
                    delivery_intent: "auto".to_string(),
                    already_acknowledged: None,
                    recent_notices: notices,
                },
            )
            .await?;

        print!("pace> ");
        stdout.flush()?;
        let mut printed_any = false;
        loop {
            match ev_rx.recv().await {
                Ok(ConversationEvent::TextDelta {
                    turn_gen, chunk, ..
                }) if turn_gen == expected_gen => {
                    print!("{chunk}");
                    stdout.flush()?;
                    printed_any = true;
                }
                Ok(ConversationEvent::TurnComplete {
                    turn_gen,
                    full_text,
                }) if turn_gen == expected_gen => {
                    if !printed_any && !full_text.is_empty() {
                        print!("{full_text}");
                    }
                    println!();
                    stdout.flush()?;
                    break;
                }
                Ok(_) | Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {}
                Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
            }
        }
    }

    bg_task.abort();
    backend.disconnect().await?;
    Ok(())
}
