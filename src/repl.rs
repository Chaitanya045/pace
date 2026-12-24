use crate::backend::{
    ConversationEvent, HydratedApproval, TurnOptions, build_conversation_backend,
};
use crate::config::{AppConfig, CliOverrides};
use crate::registry::RecentNotices;
use crate::voice_loop::{
    ApprovalGateOutcome, evaluate_approval_gate, format_approval_announcement,
};
use anyhow::Result;
use std::collections::VecDeque;
use std::io::{self, BufRead, Write};
use std::path::Path;
use std::sync::Arc;
use tokio::sync::Mutex;

pub struct ReplArgs<'a> {
    pub config_path: Option<&'a Path>,
    pub sim_port: Option<u16>,
    pub cloud_base_url: Option<&'a str>,
    pub harness: Option<&'a str>,
    pub workspace: Option<&'a Path>,
    pub model: Option<&'a str>,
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
            harness: args.harness,
            workspace: args.workspace,
            model: args.model,
            thread_id: args.thread_id,
            project: args.project,
            approval_policy: args.approval_policy,
            ack_policy: args.ack_policy,
            ..Default::default()
        },
    )?;
    let secrets = cfg.secrets_map()?;
    let (backend, coord_tid) =
        build_conversation_backend(&cfg, &secrets, args.sim_port, false).await?;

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
