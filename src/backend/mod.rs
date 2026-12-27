pub mod cli_harness;
pub mod t3code;

use crate::config::{AppConfig, expand_tilde, resolve_secret};
use anyhow::{Context, Result, bail};
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fmt;
use std::str::FromStr;
use std::sync::Arc;
use tokio::sync::broadcast;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Project {
    pub id: String,
    pub title: String,
    #[serde(rename = "workspaceRoot", default)]
    pub workspace_root: Option<String>,
}

/// Minimal shell-level `FKe` pending runtime request. Real T3 Code v2 omits
/// `detail`/`prompt`/`options` on shell events; full command text must be hydrated
/// from `orchestration.getThreadProjection`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PendingRuntimeRequest {
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub kind: String,
    #[serde(rename = "createdAt", default)]
    pub created_at: Option<String>,
    #[serde(default)]
    pub blocking: bool,
    #[serde(default)]
    pub detail: Option<String>,
    #[serde(default)]
    pub prompt: Option<String>,
    #[serde(default)]
    pub options: Option<Vec<String>>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VisibleMessage {
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub role: String,
    #[serde(default)]
    pub text: String,
    #[serde(rename = "updatedAt", default)]
    pub updated_at: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ThreadInfo {
    pub id: String,
    #[serde(rename = "projectId", default)]
    pub project_id: String,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub branch: Option<String>,
    #[serde(default)]
    pub status: String,
    #[serde(rename = "lastError", default)]
    pub last_error: Option<String>,
    #[serde(rename = "pendingRuntimeRequest", default)]
    pub pending_runtime_request: Option<PendingRuntimeRequest>,
    #[serde(rename = "latestVisibleMessage", default)]
    pub latest_visible_message: Option<VisibleMessage>,
    #[serde(rename = "modelSelection", default)]
    pub model_selection: Option<serde_json::Value>,
    #[serde(rename = "archivedAt", default)]
    pub archived_at: Option<String>,
    #[serde(rename = "deletedAt", default)]
    pub deleted_at: Option<String>,
    #[serde(rename = "updatedAt", default)]
    pub updated_at: Option<String>,
    #[serde(rename = "activeRunId", default)]
    pub active_run_id: Option<String>,
    #[serde(rename = "pendingBackgroundTasks", default)]
    pub pending_background_tasks: Vec<serde_json::Value>,
    #[serde(rename = "blockedOnThreadWait", default)]
    pub blocked_on_thread_wait: bool,
    #[serde(rename = "waitingForInput", default)]
    pub waiting_for_input: bool,
    #[serde(rename = "parentThreadId", default)]
    pub parent_thread_id: Option<String>,
    #[serde(rename = "relationshipToParent", default)]
    pub relationship_to_parent: Option<String>,
}

impl ThreadInfo {
    pub fn is_active(&self) -> bool {
        self.archived_at.is_none() && self.deleted_at.is_none()
    }

    pub fn is_active_status(status: &str) -> bool {
        matches!(
            status,
            "running" | "starting" | "queued" | "preparing" | "waiting"
        )
    }

    pub fn is_terminal_status(status: &str) -> bool {
        matches!(status, "completed" | "failed")
    }

    pub fn is_subagent(&self) -> bool {
        self.parent_thread_id
            .as_deref()
            .is_some_and(|s| !s.trim().is_empty())
            || self
                .relationship_to_parent
                .as_deref()
                .is_some_and(|s| !s.trim().is_empty())
    }

    pub fn has_pending_activity(&self) -> bool {
        self.active_run_id
            .as_deref()
            .is_some_and(|s| !s.trim().is_empty())
            || !self.pending_background_tasks.is_empty()
            || self.blocked_on_thread_wait
            || self.waiting_for_input
            || self.pending_runtime_request.is_some()
    }
}

#[derive(Debug, Clone)]
pub enum ShellEvent {
    Snapshot {
        projects: Vec<Project>,
        threads: Vec<ThreadInfo>,
    },
    ThreadUpdated {
        thread: Box<ThreadInfo>,
    },
    ThreadRemoved {
        thread_id: String,
    },
    ProjectUpdated {
        project: Project,
    },
    ProjectRemoved {
        project_id: String,
    },
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ApprovalPolicy {
    #[default]
    NotifyOnly,
    VoiceStrict,
}

impl fmt::Display for ApprovalPolicy {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ApprovalPolicy::NotifyOnly => f.write_str("notify-only"),
            ApprovalPolicy::VoiceStrict => f.write_str("voice-strict"),
        }
    }
}

impl FromStr for ApprovalPolicy {
    type Err = anyhow::Error;
    fn from_str(s: &str) -> Result<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "notify-only" | "notify_only" => Ok(Self::NotifyOnly),
            "voice-strict" | "voice_strict" => Ok(Self::VoiceStrict),
            other => bail!("Invalid approval policy '{other}': expected notify-only|voice-strict"),
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum AckPolicy {
    #[default]
    Earcon,
    ReflexAck,
    None,
}

impl fmt::Display for AckPolicy {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            AckPolicy::Earcon => f.write_str("earcon"),
            AckPolicy::ReflexAck => f.write_str("reflex-ack"),
            AckPolicy::None => f.write_str("none"),
        }
    }
}

impl FromStr for AckPolicy {
    type Err = anyhow::Error;
    fn from_str(s: &str) -> Result<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "earcon" => Ok(Self::Earcon),
            "reflex-ack" | "reflex_ack" => Ok(Self::ReflexAck),
            "none" => Ok(Self::None),
            other => bail!("Invalid ack policy '{other}': expected earcon|reflex-ack|none"),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HydratedApproval {
    pub thread_id: String,
    pub thread_title: String,
    pub project_title: String,
    pub request_id: String,
    pub prompt: String,
    pub reason: Option<String>,
    pub voice_eligible: bool,
}

#[derive(Debug, Clone)]
pub struct TurnOptions {
    pub delivery_intent: String,
    pub already_acknowledged: Option<String>,
    pub recent_notices: Vec<String>,
}

impl Default for TurnOptions {
    fn default() -> Self {
        Self {
            delivery_intent: "auto".to_string(),
            already_acknowledged: None,
            recent_notices: Vec::new(),
        }
    }
}

#[derive(Debug, Clone)]
pub enum ConversationEvent {
    TextDelta {
        turn_gen: u64,
        phase: String,
        chunk: String,
        done: bool,
    },
    TurnComplete {
        turn_gen: u64,
        full_text: String,
    },
    ApprovalPending(HydratedApproval),
    ApprovalCleared {
        request_id: String,
    },
    ProactiveBurst {
        summary: String,
        count: usize,
        thread_ids: Vec<String>,
    },
    VocabularyUpdated(Vec<String>),
}

/// Builds and connects the configured `ConversationBackend` (`t3code`, `claude`, `codex`,
/// `opencode`, or `custom-cli`), returning the backend handle and a human-readable session label.
pub async fn build_conversation_backend(
    cfg: &AppConfig,
    secrets: &HashMap<String, String>,
    sim_port: Option<u16>,
    verbose: bool,
) -> Result<(Arc<dyn ConversationBackend>, String)> {
    let state_file = if let Some(port) = sim_port {
        std::env::temp_dir().join(format!("pace-repl-state-{port}.json"))
    } else {
        cfg.effective_coordinator_state_file()
    };

    match cfg.coordinator.harness.as_str() {
        "t3code" => {
            let t3_cfg = cfg
                .backends
                .iter()
                .find(|b| b.id == "t3code")
                .context("Missing t3code backend configuration")?;
            let token = resolve_secret(
                t3_cfg.token_env.as_deref().unwrap_or("PACE_T3_TOKEN"),
                t3_cfg.token.as_deref(),
                secrets,
            )
            .or_else(|| sim_port.map(|_| "test-token".to_string()));
            let backend = t3code::T3CoordinatorBackend::new(t3code::T3CoordinatorConfig {
                server_url: t3_cfg.url.clone(),
                token,
                explicit_thread_id: cfg.coordinator.thread_id.clone(),
                explicit_project_id: cfg.coordinator.project_id.clone(),
                workspace_dir: cfg.coordinator.workspace_dir.clone(),
                coordinator_title: cfg.coordinator.title.clone(),
                state_file,
                model_selection: cfg.coordinator.model_selection.clone(),
                coalesce_ms: cfg.effective_coalesce_ms(),
                verbose,
            });
            backend.connect().await.with_context(|| {
                format!(
                    "Failed to connect to T3 Code backend at {} (set PACE_T3_TOKEN if required)",
                    t3_cfg.url
                )
            })?;
            let label = backend.coordinator_thread_id().await.unwrap_or_default();
            Ok((backend, label))
        }
        "claude" | "codex" | "opencode" | "custom-cli" => {
            let workspace_dir = cfg
                .coordinator
                .workspace_dir
                .as_deref()
                .map(expand_tilde)
                .or_else(|| std::env::current_dir().ok())
                .unwrap_or_else(|| std::path::PathBuf::from("."));
            let backend = cli_harness::CliAgentBackend::new(cli_harness::CliHarnessConfig {
                harness: cfg.coordinator.harness.clone(),
                workspace_dir: workspace_dir.clone(),
                title: cfg.coordinator.title.clone(),
                state_file,
                model: cfg.coordinator.model.clone(),
                command: cfg.coordinator.command.clone(),
                args: cfg.coordinator.args.clone(),
                secrets: secrets.clone(),
                verbose,
            });
            backend.connect().await?;
            let label = format!("{}:{}", cfg.coordinator.harness, workspace_dir.display());
            Ok((backend, label))
        }
        other => bail!("Unsupported coordinator.harness '{other}'"),
    }
}

/// Minimal single-session conversation backend boundary (T3 Code v2 or CLI coding agent).
#[async_trait]
pub trait ConversationBackend: Send + Sync {
    async fn connect(&self) -> Result<()>;
    fn subscribe_events(&self) -> broadcast::Receiver<ConversationEvent>;
    async fn send_turn(&self, text: &str, opts: TurnOptions) -> Result<u64>;
    async fn suppress_active_output(&self) {}
    async fn initial_vocabulary(&self) -> Vec<String> {
        Vec::new()
    }
    async fn pending_approvals(&self) -> Vec<HydratedApproval> {
        Vec::new()
    }
    async fn has_still_terminal_thread(&self, thread_ids: &[String]) -> bool {
        let _ = thread_ids;
        true
    }
    async fn interrupt(&self, reason: &str) -> Result<()>;
    async fn respond_approval(
        &self,
        thread_id: &str,
        request_id: &str,
        decision: &str,
    ) -> Result<()>;
    async fn status_summary(&self) -> Result<String>;
    async fn disconnect(&self) -> Result<()>;
}
