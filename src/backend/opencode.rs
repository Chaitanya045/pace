use crate::backend::{AgentBackend, LaunchThreadParams, ThreadInfo};
use anyhow::{Result, bail};
use async_trait::async_trait;
use reqwest::Client;
use serde_json::{Value, json};

/// Secondary AgentBackend adapter for OpenCode HTTP sessions.
pub struct OpenCodeBackend {
    client: Client,
    base_url: String,
}

impl OpenCodeBackend {
    pub fn new(base_url: String) -> Self {
        Self {
            client: Client::new(),
            base_url: base_url.trim_end_matches('/').to_string(),
        }
    }
}

#[async_trait]
impl AgentBackend for OpenCodeBackend {
    async fn list_threads(&self) -> Result<Vec<ThreadInfo>> {
        let url = format!("{}/sessions", self.base_url);
        let resp: Value = self
            .client
            .get(&url)
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?;
        let arr = resp["sessions"].as_array().cloned().unwrap_or_default();
        let mut out = Vec::with_capacity(arr.len());
        for s in arr {
            out.push(ThreadInfo {
                id: s["id"].as_str().unwrap_or("").to_string(),
                project_id: s["project"].as_str().unwrap_or("default").to_string(),
                title: s["title"].as_str().unwrap_or("OpenCode").to_string(),
                branch: None,
                status: s["status"].as_str().unwrap_or("idle").to_string(),
                last_error: None,
                pending_runtime_request: None,
                latest_visible_message: None,
            });
        }
        Ok(out)
    }

    async fn refresh_thread(&self, thread_id: &str) -> Result<Option<ThreadInfo>> {
        let all = self.list_threads().await?;
        Ok(all.into_iter().find(|t| t.id == thread_id))
    }

    async fn launch_thread(&self, params: LaunchThreadParams) -> Result<ThreadInfo> {
        let url = format!("{}/sessions", self.base_url);
        let resp: Value = self
            .client
            .post(&url)
            .json(&json!({
                "project": params.project_id,
                "title": params.title,
                "message": params.message,
            }))
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?;
        Ok(ThreadInfo {
            id: resp["id"].as_str().unwrap_or("").to_string(),
            project_id: resp["project"].as_str().unwrap_or("default").to_string(),
            title: resp["title"].as_str().unwrap_or("OpenCode").to_string(),
            branch: None,
            status: resp["status"].as_str().unwrap_or("running").to_string(),
            last_error: None,
            pending_runtime_request: None,
            latest_visible_message: None,
        })
    }

    async fn dispatch_message(&self, _thread_id: &str, _message: &str) -> Result<Value> {
        Ok(json!({ "ok": true, "backend": "opencode" }))
    }

    async fn respond_runtime_request(
        &self,
        _thread_id: &str,
        _request_id: &str,
        decision: &str,
    ) -> Result<Value> {
        if decision == "acceptAlways" {
            bail!("acceptAlways is strictly forbidden in voice mode");
        }
        if decision != "accept" && decision != "decline" {
            bail!("Invalid approval decision '{decision}': must be 'accept' or 'decline'");
        }
        Ok(json!({ "ok": true, "backend": "opencode", "decision": decision }))
    }
}
