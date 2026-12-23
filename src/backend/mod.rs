pub mod opencode;
pub mod t3code;

use anyhow::Result;
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Project {
    pub id: String,
    pub title: String,
    #[serde(rename = "workspaceRoot", default)]
    pub workspace_root: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PendingRuntimeRequest {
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
    pub id: String,
    pub role: String,
    pub text: String,
    #[serde(rename = "updatedAt", default)]
    pub updated_at: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ThreadInfo {
    pub id: String,
    #[serde(rename = "projectId", default)]
    pub project_id: String,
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
}

#[derive(Debug, Clone)]
pub struct LaunchThreadParams {
    pub project_id: String,
    pub title: String,
    pub message: String,
    pub worktree: bool,
    pub branch: Option<String>,
}

#[async_trait]
pub trait AgentBackend: Send + Sync {
    async fn list_threads(&self) -> Result<Vec<ThreadInfo>>;
    async fn refresh_thread(&self, thread_id: &str) -> Result<Option<ThreadInfo>>;
    async fn launch_thread(&self, params: LaunchThreadParams) -> Result<ThreadInfo>;
    async fn dispatch_message(&self, thread_id: &str, message: &str) -> Result<Value>;
    async fn respond_runtime_request(
        &self,
        thread_id: &str,
        request_id: &str,
        decision: &str,
    ) -> Result<Value>;
}
