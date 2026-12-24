pub mod t3code;

use anyhow::{Result, bail};
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use std::fmt;
use std::str::FromStr;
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

#[derive(Debug, Clone, Serialize, Deserialize)]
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
}

impl ThreadInfo {
    pub fn is_active(&self) -> bool {
        self.archived_at.is_none() && self.deleted_at.is_none()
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
    Earcon,
    ReflexAck,
    #[default]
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
    },
    VocabularyUpdated(Vec<String>),
}

/// Minimal single-session conversation backend boundary (T3 Code v2 coordinator thread today).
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
