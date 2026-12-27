use crate::backend::{
    ConversationBackend, ConversationEvent, HydratedApproval, Project, ShellEvent, ThreadInfo,
    TurnOptions,
};
use crate::registry::{
    SessionRegistry, format_burst_announcement, is_voice_approval_eligible, sanitize_spoken,
    validate_id,
};
use anyhow::{Context, Result, anyhow, bail};
use async_trait::async_trait;
use futures_util::{SinkExt, StreamExt};
use reqwest::{Client, StatusCode};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;
use tokio::sync::{Mutex, broadcast, mpsc, oneshot};
use tokio::task::JoinHandle;
use tokio_tungstenite::connect_async_with_config;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::protocol::WebSocketConfig;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

#[cfg(test)]
pub const DEFAULT_COORDINATOR_TITLE: &str = "PACE Voice";
const FALLBACK_APPROVAL_PROMPT: &str = "a pending command (inspect in T3 UI)";

#[derive(Debug, Clone)]
pub struct T3CoordinatorConfig {
    pub server_url: String,
    pub token: Option<String>,
    pub explicit_thread_id: Option<String>,
    pub explicit_project_id: Option<String>,
    pub workspace_dir: Option<PathBuf>,
    pub coordinator_title: String,
    pub state_file: PathBuf,
    pub model_selection: Option<Value>,
    pub coalesce_ms: u64,
    pub verbose: bool,
}

impl T3CoordinatorConfig {
    pub fn default_model_selection() -> Value {
        json!({
            "instanceId": "antigravity",
            "model": "gemini-4-neon",
            "options": { "thought_level": "low" }
        })
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct BindingState {
    pub server_url: String,
    pub project_id: String,
    pub thread_id: String,
    pub title: String,
    pub last_seen_sequence: u64,
    #[serde(default)]
    pub skill_primed: bool,
}

pub fn load_binding_state(path: &Path) -> Option<BindingState> {
    serde_json::from_str(&fs::read_to_string(path).ok()?).ok()
}

pub fn save_binding_state_atomic(path: &Path, state: &BindingState) -> Result<()> {
    if let Some(p) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        fs::create_dir_all(p)?;
    }
    let file_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("coordinator-state.json");
    let tmp = path.with_file_name(format!(".{file_name}.{}.tmp", Uuid::new_v4().simple()));
    fs::write(&tmp, serde_json::to_vec_pretty(state)?)
        .with_context(|| format!("Failed to write {}", tmp.display()))?;
    fs::rename(&tmp, path)
        .with_context(|| format!("Failed to rename {} -> {}", tmp.display(), path.display()))?;
    Ok(())
}

/// Best-effort registers a user-chosen workspace directory with T3 Code via `t3 project add`.
/// Never creates or modifies `AGENTS.md` inside that directory.
pub fn register_t3_project(dir: &Path, title: Option<&str>, cli_path: Option<&Path>) -> Result<()> {
    let bin = resolve_t3_cli_path(cli_path)?;
    let mut cmd = std::process::Command::new(bin);
    cmd.args(["project", "add"]);
    if let Some(t) = title.filter(|t| !t.trim().is_empty()) {
        cmd.args(["--title", t]);
    }
    let dir_str = dir.to_string_lossy();
    cmd.arg(dir_str.as_ref())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    let status = cmd
        .status()
        .with_context(|| format!("Failed to invoke t3 project add for {}", dir.display()))?;
    if !status.success() {
        bail!("t3 project add exited with {status} for {}", dir.display());
    }
    Ok(())
}

/// Resolves the T3 CLI binary matching the running daemon version from
/// `~/.t3/userdata/server-runtime.json`, falling back to `explicit` or `t3` on `PATH`.
pub fn resolve_t3_cli_path(explicit: Option<&Path>) -> Result<PathBuf> {
    if let Some(p) = explicit {
        return Ok(p.to_path_buf());
    }
    if let Ok(home) = std::env::var("HOME") {
        let runtime_json = PathBuf::from(&home).join(".t3/userdata/server-runtime.json");
        if let Ok(raw) = fs::read_to_string(&runtime_json)
            && let Ok(v) = serde_json::from_str::<Value>(&raw)
            && let Some(ver) = v["serverVersion"].as_str()
            && !ver.contains('/')
            && !ver.contains("..")
        {
            let versioned = PathBuf::from(&home)
                .join(".t3/runtime/versions")
                .join(ver)
                .join("t3");
            if versioned.is_file() {
                return Ok(versioned);
            }
        }
    }
    Ok(PathBuf::from("t3"))
}

/// Lightweight read-only WebSocket auth handshake probe used by `pace doctor`.
pub async fn probe_ws_handshake(base_url: &str, token: Option<&str>) -> Result<()> {
    let client = T3WsClient::connect(base_url, token).await?;
    client.shutdown(&[]).await;
    Ok(())
}

pub async fn probe_server_config(base_url: &str, token: Option<&str>) -> Result<Value> {
    let client = T3WsClient::connect(base_url, token).await?;
    let cfg = client.get_server_config().await;
    client.shutdown(&[]).await;
    cfg
}

pub fn is_t3_auth_error(err: &anyhow::Error) -> bool {
    err.chain()
        .any(|cause| cause.to_string().contains("WebSocket auth rejected"))
}

pub fn is_loopback_url(raw: &str) -> bool {
    let trimmed = raw.trim();
    let rest = trimmed
        .strip_prefix("http://")
        .or_else(|| trimmed.strip_prefix("https://"))
        .or_else(|| trimmed.strip_prefix("ws://"))
        .or_else(|| trimmed.strip_prefix("wss://"))
        .unwrap_or(trimmed);
    let authority = rest.split('/').next().unwrap_or("");
    let host_port = authority.rsplit('@').next().unwrap_or("");
    let host = if let Some(bracketed) = host_port.strip_prefix('[') {
        bracketed.split(']').next().unwrap_or("")
    } else {
        host_port.split(':').next().unwrap_or("")
    };
    host.eq_ignore_ascii_case("localhost")
        || host == "::1"
        || host == "127.0.0.1"
        || host.starts_with("127.")
}

pub fn issue_local_t3_token(cli_path: Option<&Path>) -> Result<String> {
    let bin = resolve_t3_cli_path(cli_path)?;
    let output = std::process::Command::new(&bin)
        .args([
            "auth",
            "session",
            "issue",
            "--scope",
            "orchestration:read",
            "--scope",
            "orchestration:operate",
            "--ttl",
            "30d",
            "--label",
            "pace-voice",
            "--token-only",
        ])
        .output()
        .with_context(|| format!("Failed to invoke {} auth session issue", bin.display()))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        bail!(
            "t3 auth session issue exited with {}: {}",
            output.status,
            stderr.trim()
        );
    }
    let token = String::from_utf8(output.stdout)
        .context("t3 auth session issue returned non-UTF-8 output")?
        .trim()
        .to_string();
    if token.is_empty() {
        bail!("t3 auth session issue returned an empty token");
    }
    Ok(token)
}

/// Validates and rejects any session/always approval decisions before they reach the wire.
pub fn validate_approval_decision(decision: &str) -> Result<&'static str> {
    let low = decision.trim().to_ascii_lowercase();
    if matches!(
        low.as_str(),
        "acceptalways" | "accept_always" | "acceptforsession" | "accept_for_session"
    ) {
        bail!("Safety violation: '{decision}' is strictly forbidden in voice mode");
    }
    match decision {
        "accept" => Ok("accept"),
        "decline" => Ok("decline"),
        other => bail!("Invalid approval decision '{other}': must be 'accept' or 'decline'"),
    }
}

pub fn format_turn_text(text: &str, opts: &TurnOptions) -> String {
    let mut prefix = String::new();
    if !opts.recent_notices.is_empty() {
        let joined = opts.recent_notices.join(" | ");
        prefix.push_str(&format!("[Recent voice notices: \"{joined}\"]\n"));
    }
    if let Some(ack) = &opts.already_acknowledged
        && !ack.trim().is_empty()
    {
        prefix.push_str(&format!("[Already told user: \"{}\"]\n", ack.trim()));
    }
    if prefix.is_empty() {
        text.to_string()
    } else {
        format!("{prefix}{text}")
    }
}

/// Hydrates exact `requestId` approval prompt from `orchestration.getThreadProjection`.
/// Never falls back to an unrelated `approval_request` item.
pub fn parse_hydrated_approval_from_projection(
    proj: &Value,
    thread_id: &str,
    thread_title: &str,
    project_title: &str,
    request_id: &str,
) -> HydratedApproval {
    let matched = proj
        .get("turnItems")
        .and_then(Value::as_array)
        .and_then(|items| {
            items.iter().find(|it| {
                it.get("type").and_then(Value::as_str) == Some("approval_request")
                    && it.get("requestId").and_then(Value::as_str) == Some(request_id)
            })
        });

    if let Some(item) = matched
        && let Some(raw_prompt) = item.get("prompt").and_then(Value::as_str)
        && !raw_prompt.trim().is_empty()
    {
        let prompt = raw_prompt.trim().to_string();
        let reason = item
            .get("reason")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|r| !r.is_empty())
            .map(str::to_string);
        let voice_eligible = is_voice_approval_eligible(&prompt);
        return HydratedApproval {
            thread_id: thread_id.to_string(),
            thread_title: thread_title.to_string(),
            project_title: project_title.to_string(),
            request_id: request_id.to_string(),
            prompt,
            reason,
            voice_eligible,
        };
    }

    HydratedApproval {
        thread_id: thread_id.to_string(),
        thread_title: thread_title.to_string(),
        project_title: project_title.to_string(),
        request_id: request_id.to_string(),
        prompt: FALLBACK_APPROVAL_PROMPT.to_string(),
        reason: None,
        voice_eligible: false,
    }
}

pub fn projection_shows_active_work(proj: &Value) -> bool {
    if let Some(t) = proj.get("thread").and_then(Value::as_object) {
        if t.get("status")
            .and_then(Value::as_str)
            .is_some_and(ThreadInfo::is_active_status)
        {
            return true;
        }
        if t.get("activeRunId")
            .and_then(Value::as_str)
            .is_some_and(|s| !s.trim().is_empty())
        {
            return true;
        }
        if t.get("pendingBackgroundTasks")
            .and_then(Value::as_array)
            .is_some_and(|a| !a.is_empty())
        {
            return true;
        }
        if t.get("blockedOnThreadWait").and_then(Value::as_bool) == Some(true)
            || t.get("waitingForInput").and_then(Value::as_bool) == Some(true)
        {
            return true;
        }
        if t.get("pendingRuntimeRequest").is_some_and(|v| !v.is_null()) {
            return true;
        }
    }

    if let Some(runs) = proj.get("runs").and_then(Value::as_array)
        && runs.iter().any(|r| {
            r.get("status")
                .and_then(Value::as_str)
                .is_some_and(ThreadInfo::is_active_status)
        })
    {
        return true;
    }

    if let Some(reqs) = proj.get("runtimeRequests").and_then(Value::as_array)
        && reqs
            .iter()
            .any(|r| match r.get("status").and_then(Value::as_str) {
                None => true,
                Some(s) => matches!(s, "pending" | "open" | "waiting" | "running"),
            })
    {
        return true;
    }

    if let Some(items) = proj.get("turnItems").and_then(Value::as_array)
        && items.iter().any(|it| {
            let kind = it.get("type").and_then(Value::as_str).unwrap_or("");
            // Historical todo_list and plan snapshots stay "running" on completed T3 threads.
            if matches!(kind, "todo_list" | "plan" | "proposed_plan") {
                return false;
            }
            let streaming = it
                .get("streaming")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let active_status = it.get("status").and_then(Value::as_str).is_some_and(|s| {
                matches!(
                    s,
                    "running" | "in_progress" | "pending" | "queued" | "waiting" | "starting"
                )
            });
            streaming || active_status
        })
    {
        return true;
    }

    false
}

type PendingMap = Arc<Mutex<HashMap<String, oneshot::Sender<Result<Value>>>>>;
type StreamMap = Arc<Mutex<HashMap<String, mpsc::UnboundedSender<Value>>>>;

pub fn normalize_model_selection(val: &Value) -> Option<Value> {
    let instance_id = val
        .get("instanceId")
        .or_else(|| val.get("provider"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())?;
    let model = val
        .get("model")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())?;
    let mut obj = serde_json::Map::new();
    obj.insert(
        "instanceId".to_string(),
        Value::String(instance_id.to_string()),
    );
    obj.insert("model".to_string(), Value::String(model.to_string()));
    if let Some(opts) = val.get("options").filter(|o| o.is_object()) {
        obj.insert("options".to_string(), opts.clone());
    }
    Some(Value::Object(obj))
}

pub fn pick_model_selection_from_server_config(cfg_val: &Value) -> Option<Value> {
    if let Some(sel) = cfg_val
        .pointer("/settings/defaultModelSelection")
        .and_then(normalize_model_selection)
    {
        return Some(sel);
    }
    let providers = cfg_val.get("providers").and_then(Value::as_array)?;
    let ready: Vec<&Value> = providers
        .iter()
        .filter(|prov| {
            prov.get("enabled").and_then(Value::as_bool) == Some(true)
                && prov.get("availability").and_then(Value::as_str) != Some("unavailable")
                && !matches!(
                    prov.get("status").and_then(Value::as_str),
                    Some("error" | "unavailable")
                )
                && prov.pointer("/auth/status").and_then(Value::as_str) != Some("unauthenticated")
        })
        .collect();

    // Pass 1: prefer the first ready authenticated provider declaring a default model.
    for prov in &ready {
        let Some(inst_id) = prov
            .get("instanceId")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            continue;
        };
        let Some(models) = prov.get("models").and_then(Value::as_array) else {
            continue;
        };
        if let Some(slug) = models
            .iter()
            .find(|m| {
                m.get("isDefault").and_then(Value::as_bool) == Some(true)
                    && m.get("slug")
                        .and_then(Value::as_str)
                        .is_some_and(|s| !s.trim().is_empty())
            })
            .and_then(|m| m.get("slug"))
            .and_then(Value::as_str)
            .map(str::trim)
        {
            return Some(json!({
                "instanceId": inst_id,
                "model": slug
            }));
        }
    }

    // Pass 2: fall back to the first ready authenticated provider's first model.
    for prov in &ready {
        let Some(inst_id) = prov
            .get("instanceId")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            continue;
        };
        let Some(models) = prov.get("models").and_then(Value::as_array) else {
            continue;
        };
        if let Some(slug) = models
            .iter()
            .find(|m| {
                m.get("slug")
                    .and_then(Value::as_str)
                    .is_some_and(|s| !s.trim().is_empty())
            })
            .and_then(|m| m.get("slug"))
            .and_then(Value::as_str)
            .map(str::trim)
        {
            return Some(json!({
                "instanceId": inst_id,
                "model": slug
            }));
        }
    }
    None
}

fn provider_is_ready(prov: &Value) -> bool {
    prov.get("enabled").and_then(Value::as_bool) == Some(true)
        && prov.get("availability").and_then(Value::as_str) != Some("unavailable")
        && !matches!(
            prov.get("status").and_then(Value::as_str),
            Some("error" | "unavailable" | "disabled")
        )
        && prov.pointer("/auth/status").and_then(Value::as_str) != Some("unauthenticated")
}

fn extract_reasoning_option(model: &Value) -> Option<Value> {
    let descriptors = model
        .pointer("/capabilities/optionDescriptors")
        .and_then(Value::as_array)?;
    let desc = descriptors
        .iter()
        .find(|d| {
            d.get("type").and_then(Value::as_str) == Some("select")
                && d.get("role").and_then(Value::as_str) == Some("reasoning")
        })
        .or_else(|| {
            descriptors.iter().find(|d| {
                d.get("type").and_then(Value::as_str) == Some("select")
                    && matches!(
                        d.get("id").and_then(Value::as_str),
                        Some("thought_level" | "effort" | "reasoningEffort" | "variant")
                    )
            })
        })?;
    let opt_id = desc
        .get("id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())?;
    let opt_label = desc
        .get("label")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("Reasoning");
    let raw_options = desc.get("options").and_then(Value::as_array)?;

    let mut values = Vec::new();
    let mut default_from_flag: Option<String> = None;
    for item in raw_options {
        let Some(vid) = item
            .get("id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            continue;
        };
        let vlabel = item
            .get("label")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(vid);
        if default_from_flag.is_none()
            && item.get("isDefault").and_then(Value::as_bool) == Some(true)
        {
            default_from_flag = Some(vid.to_string());
        }
        values.push(json!({ "id": vid, "label": vlabel }));
    }
    if values.is_empty() {
        return None;
    }

    let current_val = desc
        .get("currentValue")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|v| values.iter().any(|item| item["id"].as_str() == Some(*v)))
        .map(str::to_string);
    let default_value = current_val.or(default_from_flag).or_else(|| {
        values
            .first()
            .and_then(|v| v["id"].as_str())
            .map(str::to_string)
    });

    Some(json!({
        "id": opt_id,
        "label": opt_label,
        "default_value": default_value,
        "values": values,
    }))
}

pub fn extract_catalog_models(server_cfg: &Value, current_selection: Option<&Value>) -> Vec<Value> {
    const COMPACT_PROVIDER_LIMIT: usize = 24;
    const AGGREGATOR_CAP: usize = 8;

    let Some(providers) = server_cfg.get("providers").and_then(Value::as_array) else {
        return Vec::new();
    };
    let current_norm = current_selection.and_then(normalize_model_selection);
    let current_inst = current_norm
        .as_ref()
        .and_then(|v| v.get("instanceId"))
        .and_then(Value::as_str);
    let current_model = current_norm
        .as_ref()
        .and_then(|v| v.get("model"))
        .and_then(Value::as_str);

    let ready: Vec<&Value> = providers.iter().filter(|p| provider_is_ready(p)).collect();
    let mut ordered: Vec<&Value> = Vec::with_capacity(ready.len());
    for prov in &ready {
        let len = prov
            .get("models")
            .and_then(Value::as_array)
            .map(Vec::len)
            .unwrap_or(0);
        if len <= COMPACT_PROVIDER_LIMIT {
            ordered.push(*prov);
        }
    }
    for prov in &ready {
        let len = prov
            .get("models")
            .and_then(Value::as_array)
            .map(Vec::len)
            .unwrap_or(0);
        if len > COMPACT_PROVIDER_LIMIT {
            ordered.push(*prov);
        }
    }

    let mut out = Vec::new();
    for prov in ordered {
        let Some(inst_id) = prov
            .get("instanceId")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            continue;
        };
        let prov_label = prov
            .get("label")
            .or_else(|| prov.get("displayName"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(inst_id);
        let Some(models) = prov.get("models").and_then(Value::as_array) else {
            continue;
        };

        let is_aggregator = models.len() > COMPACT_PROVIDER_LIMIT;
        let mut selected_indices: Vec<usize> = Vec::new();
        if is_aggregator {
            for (idx, m) in models.iter().enumerate() {
                let slug = m.get("slug").and_then(Value::as_str).map(str::trim);
                if current_inst == Some(inst_id) && slug.is_some() && slug == current_model {
                    selected_indices.push(idx);
                }
            }
            for (idx, m) in models.iter().enumerate() {
                if selected_indices.len() >= AGGREGATOR_CAP {
                    break;
                }
                if m.get("isDefault").and_then(Value::as_bool) == Some(true)
                    && !selected_indices.contains(&idx)
                {
                    selected_indices.push(idx);
                }
            }
            for idx in 0..models.len() {
                if selected_indices.len() >= AGGREGATOR_CAP {
                    break;
                }
                if !selected_indices.contains(&idx) {
                    selected_indices.push(idx);
                }
            }
        } else {
            selected_indices.extend(0..models.len());
        }

        for idx in selected_indices {
            let m = &models[idx];
            let Some(slug) = m
                .get("slug")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            else {
                continue;
            };
            let name = m
                .get("name")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or(slug);
            let mut badges = vec![prov_label.to_string()];
            if m.get("isDefault").and_then(Value::as_bool) == Some(true) {
                badges.push("Default".to_string());
            }
            let mut entry = json!({
                "id": slug,
                "label": name,
                "provider_instance_id": inst_id,
                "provider_label": prov_label,
                "badges": badges,
            });
            if let Some(opt) = extract_reasoning_option(m) {
                entry["reasoning_option"] = opt;
            }
            out.push(entry);
        }
    }
    out
}

struct T3WsClient {
    ws_tx: mpsc::UnboundedSender<String>,
    pending: PendingMap,
    streams: StreamMap,
    next_id: AtomicU64,
    io_task: Mutex<Option<JoinHandle<()>>>,
    closed: CancellationToken,
}

impl T3WsClient {
    async fn connect(base_url: &str, token: Option<&str>) -> Result<Self> {
        let base = base_url.trim_end_matches('/');
        let http = Client::builder().timeout(Duration::from_secs(5)).build()?;

        let mut ticket_req = http.post(format!("{base}/api/auth/websocket-ticket/rpc"));
        if let Some(tok) = token {
            ticket_req = ticket_req.bearer_auth(tok);
        }

        let ticket: Option<String> = match ticket_req.send().await {
            Ok(resp) if resp.status().is_success() => {
                let body: Value = resp
                    .json()
                    .await
                    .context("Failed to parse wsTicket response")?;
                let tkt = body
                    .get("ticket")
                    .and_then(Value::as_str)
                    .map(str::to_string)
                    .context("Missing 'ticket' field in websocket-ticket response")?;
                Some(tkt)
            }
            Ok(resp)
                if resp.status() == StatusCode::UNAUTHORIZED
                    || resp.status() == StatusCode::FORBIDDEN =>
            {
                bail!(
                    "T3 Code WebSocket auth rejected ({}) at {base}; check PACE_T3_TOKEN",
                    resp.status()
                );
            }
            Ok(resp)
                if resp.status() == StatusCode::NOT_FOUND
                    || resp.status() == StatusCode::METHOD_NOT_ALLOWED =>
            {
                None
            }
            Ok(resp) => {
                bail!(
                    "T3 Code websocket-ticket endpoint failed with HTTP {} at {base}",
                    resp.status()
                );
            }
            Err(e) => {
                return Err(e).with_context(|| {
                    format!("Failed to reach T3 Code websocket-ticket endpoint at {base}")
                });
            }
        };

        let ws_base = base
            .strip_prefix("https://")
            .map(|r| format!("wss://{r}"))
            .or_else(|| base.strip_prefix("http://").map(|r| format!("ws://{r}")))
            .unwrap_or_else(|| format!("ws://{base}"));
        let ws_url = match &ticket {
            Some(t) => format!("{ws_base}/ws?wsTicket={t}&orchestrationProtocol=2"),
            None => format!("{ws_base}/ws?orchestrationProtocol=2"),
        };

        let mut req = ws_url.as_str().into_client_request()?;
        if ticket.is_none()
            && let Some(tok) = token
        {
            req.headers_mut()
                .insert("Authorization", format!("Bearer {tok}").parse()?);
        }

        let ws_redacted = format!("{ws_base}/ws");
        let ws_cfg = WebSocketConfig::default()
            .max_message_size(Some(128 << 20))
            .max_frame_size(Some(64 << 20));
        let (ws_stream, _) = connect_async_with_config(req, Some(ws_cfg), false)
            .await
            .with_context(|| format!("Failed to connect T3 Code WS at {ws_redacted}"))?;

        let (mut ws_sink, mut ws_read) = ws_stream.split();
        let (ws_tx, mut ws_rx) = mpsc::unbounded_channel::<String>();
        let pending: PendingMap = Arc::new(Mutex::new(HashMap::new()));
        let streams: StreamMap = Arc::new(Mutex::new(HashMap::new()));

        let pending_t = pending.clone();
        let streams_t = streams.clone();
        let closed = CancellationToken::new();
        let closed_t = closed.clone();
        let io_task = tokio::spawn(async move {
            let mut ping_interval = tokio::time::interval(Duration::from_secs(15));
            ping_interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            ping_interval.tick().await;
            loop {
                tokio::select! {
                    biased;
                    maybe_in = ws_read.next() => {
                        let Some(Ok(msg)) = maybe_in else { break };
                        let raw = match msg {
                            Message::Text(raw) => raw,
                            Message::Ping(payload) => {
                                if ws_sink.send(Message::Pong(payload)).await.is_err() {
                                    break;
                                }
                                continue;
                            }
                            Message::Close(_) => break,
                            _ => continue,
                        };
                        let Ok(frame) = serde_json::from_str::<Value>(&raw) else { continue };
                        let req_id = frame.get("requestId").and_then(Value::as_str).unwrap_or("");
                        match frame.get("_tag").and_then(Value::as_str).unwrap_or("") {
                            "Chunk" if !req_id.is_empty() => {
                                // Strict 1-to-1 @effect/rpc Ack strictly AFTER receiving each Chunk.
                                let ack = json!({"_tag": "Ack", "requestId": req_id}).to_string();
                                if ws_sink.send(Message::Text(ack.into())).await.is_err() {
                                    break;
                                }
                                let tx = streams_t.lock().await.get(req_id).cloned();
                                if let (Some(tx), Some(vals)) = (tx, frame.get("values").and_then(Value::as_array)) {
                                    for item in vals {
                                        let _ = tx.send(item.clone());
                                    }
                                }
                            }
                            "Exit" => {
                                if let Some(tx) = pending_t.lock().await.remove(req_id) {
                                    let exit = frame.get("exit").cloned().unwrap_or(Value::Null);
                                    let ok = exit.get("_tag").and_then(Value::as_str) == Some("Success");
                                    let res = if ok {
                                        Ok(exit.get("value").cloned().unwrap_or(Value::Null))
                                    } else {
                                        let cause = exit.get("cause").cloned().unwrap_or(exit);
                                        Err(anyhow!("T3 RPC exit failure: {cause}"))
                                    };
                                    let _ = tx.send(res);
                                }
                            }
                            "Defect" => {
                                let err_msg = format!("T3 RPC defect: {frame}");
                                let mut pending_map = pending_t.lock().await;
                                if !req_id.is_empty() {
                                    if let Some(tx) = pending_map.remove(req_id) {
                                        let _ = tx.send(Err(anyhow!(err_msg)));
                                    }
                                } else {
                                    for (_, tx) in pending_map.drain() {
                                        let _ = tx.send(Err(anyhow!(err_msg.clone())));
                                    }
                                }
                            }
                            _ => {}
                        }
                    }
                    maybe_out = ws_rx.recv() => {
                        let Some(txt) = maybe_out else { break };
                        if ws_sink.send(Message::Text(txt.into())).await.is_err() {
                            break;
                        }
                    }
                    _ = ping_interval.tick() => {
                        let ping = json!({"_tag": "Ping"}).to_string();
                        if ws_sink.send(Message::Text(ping.into())).await.is_err() {
                            break;
                        }
                    }
                }
            }
            pending_t.lock().await.clear();
            streams_t.lock().await.clear();
            let _ = ws_sink.close().await;
            closed_t.cancel();
        });

        Ok(Self {
            ws_tx,
            pending,
            streams,
            next_id: AtomicU64::new(1),
            io_task: Mutex::new(Some(io_task)),
            closed,
        })
    }

    fn is_closed(&self) -> bool {
        self.closed.is_cancelled()
    }

    fn closed_token(&self) -> CancellationToken {
        self.closed.clone()
    }

    fn alloc_id(&self) -> String {
        self.next_id.fetch_add(1, Ordering::Relaxed).to_string()
    }

    fn send_request(&self, id: &str, tag: &str, payload: Value) -> Result<()> {
        let req = json!({
            "_tag": "Request",
            "id": id,
            "tag": tag,
            "payload": payload,
            "headers": []
        });
        self.ws_tx
            .send(req.to_string())
            .map_err(|_| anyhow!("T3 Code WebSocket closed"))
    }

    async fn call_unary(&self, tag: &str, payload: Value, timeout_secs: u64) -> Result<Value> {
        let id = self.alloc_id();
        let (tx, rx) = oneshot::channel();
        self.pending.lock().await.insert(id.clone(), tx);
        self.send_request(&id, tag, payload)?;
        match tokio::time::timeout(Duration::from_secs(timeout_secs), rx).await {
            Ok(Ok(res)) => res,
            Ok(Err(_)) => Err(anyhow!("T3 RPC dropped before Exit: {tag}")),
            Err(_) => {
                self.pending.lock().await.remove(&id);
                Err(anyhow!("T3 RPC timed out ({timeout_secs}s): {tag}"))
            }
        }
    }

    async fn open_stream(
        &self,
        tag: &str,
        payload: Value,
    ) -> Result<(String, mpsc::UnboundedReceiver<Value>)> {
        let id = self.alloc_id();
        let (tx, rx) = mpsc::unbounded_channel();
        self.streams.lock().await.insert(id.clone(), tx);
        self.send_request(&id, tag, payload)?;
        Ok((id, rx))
    }

    async fn interrupt_stream(&self, req_id: &str) {
        self.streams.lock().await.remove(req_id);
        let _ = self
            .ws_tx
            .send(json!({"_tag": "Interrupt", "requestId": req_id}).to_string());
    }

    async fn subscribe_shell(
        &self,
        after_sequence: u64,
    ) -> Result<(String, mpsc::UnboundedReceiver<Value>)> {
        self.open_stream(
            "orchestration.subscribeShell",
            json!({
                "afterSequence": after_sequence,
                "requestCompletionMarker": true
            }),
        )
        .await
    }

    async fn subscribe_thread(
        &self,
        thread_id: &str,
        after_sequence: u64,
    ) -> Result<(String, mpsc::UnboundedReceiver<Value>)> {
        self.open_stream(
            "orchestration.subscribeThread",
            json!({
                "threadId": thread_id,
                "afterSequence": after_sequence,
                "requestCompletionMarker": true,
                "acceptTextDeltas": true
            }),
        )
        .await
    }

    async fn get_server_config(&self) -> Result<Value> {
        self.call_unary("server.getConfig", json!({}), 3).await
    }

    async fn get_thread_projection(&self, thread_id: &str, fields: &[&str]) -> Result<Value> {
        let val = self
            .call_unary(
                "orchestration.getThreadProjection",
                json!({
                    "threadId": thread_id,
                    "fields": fields
                }),
                5,
            )
            .await?;
        Ok(val.get("projection").cloned().unwrap_or(val))
    }

    async fn launch_thread(
        &self,
        project_id: &str,
        title: &str,
        model_selection: Value,
        initial_prompt: Option<&str>,
    ) -> Result<String> {
        let mut payload = json!({
            "commandId": Uuid::new_v4().to_string(),
            "projectId": project_id,
            "title": title,
            "modelSelection": model_selection,
            "runtimeMode": "full-access",
            "interactionMode": "default",
            "workspaceStrategy": { "type": "root" }
        });
        if let Some(prompt) = initial_prompt
            && let Some(map) = payload.as_object_mut()
        {
            map.insert(
                "initialMessage".to_string(),
                json!({ "text": prompt, "attachments": [] }),
            );
        }
        let val = self
            .call_unary("orchestration.launchThread", payload, 10)
            .await?;
        val.get("threadId")
            .and_then(Value::as_str)
            .map(str::to_string)
            .ok_or_else(|| anyhow!("orchestration.launchThread missing threadId: {val}"))
    }

    async fn set_thread_model_selection(
        &self,
        thread_id: &str,
        model_selection: Value,
    ) -> Result<()> {
        let payload = json!({
            "type": "thread.model-selection.set",
            "commandId": Uuid::new_v4().to_string(),
            "threadId": thread_id,
            "modelSelection": model_selection,
        });
        let _ = self
            .call_unary("orchestration.dispatchCommand", payload, 10)
            .await?;
        Ok(())
    }

    async fn shutdown(&self, stream_ids: &[String]) {
        self.closed.cancel();
        for sid in stream_ids {
            self.interrupt_stream(sid).await;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
        if let Some(handle) = self.io_task.lock().await.take() {
            handle.abort();
            let _ = handle.await;
        }
        self.pending.lock().await.clear();
        self.streams.lock().await.clear();
    }
}

#[derive(Debug, Clone)]
struct TrackedItem {
    kind: String, // role for messages, type for turn-items
    phase: String,
    message_id: Option<String>,
    text: String,
    streaming: bool,
    emitted_any_delta: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ThreadFilterEvent {
    None,
    Synchronized,
    SpeakDelta {
        phase: String,
        chunk: String,
        done: bool,
    },
    RunEnded {
        status: String,
        full_text: String,
    },
}

/// Stateful per-thread stream filter implementing:
/// - UTF-16 offset validation (`text.encode_utf16().count() == offset`)
/// - Hard blocking of `plan`, `reasoning`, and `proposed_plan` (including via `mirrorItemId`)
/// - Initial `snapshot` `historical_ids` + persistent `spoken_message_ids` / `last_spoken_message_id` dedup
/// - `min_sequence` + `blocked_ids` barge-in suppression
/// - Local `commentary` suppression when `suppress_commentary` is active
#[derive(Debug, Default)]
pub struct ThreadStreamFilter {
    messages: HashMap<String, TrackedItem>,
    turn_items: HashMap<String, TrackedItem>,
    historical_ids: HashSet<String>,
    spoken_message_ids: HashSet<String>,
    pub last_spoken_message_id: Option<String>,
    blocked_ids: HashSet<String>,
    blocked_run_ids: HashSet<String>,
    pub turn_gen: u64,
    pub min_sequence: u64,
    pub suppressed: bool,
    pub active_run_id: Option<String>,
    current_turn_text: String,
}

impl ThreadStreamFilter {
    pub fn suppress_existing(&mut self) {
        self.turn_gen = self.turn_gen.wrapping_add(1);
        self.suppressed = true;
        self.blocked_ids.extend(self.messages.keys().cloned());
        self.blocked_ids.extend(self.turn_items.keys().cloned());
        self.current_turn_text.clear();
    }

    pub fn begin_turn(&mut self, is_steer: bool, is_restart: bool) -> u64 {
        self.turn_gen = self.turn_gen.wrapping_add(1);
        self.suppressed = false;
        self.current_turn_text.clear();
        if is_steer || is_restart {
            self.blocked_ids.extend(self.messages.keys().cloned());
            self.blocked_ids.extend(self.turn_items.keys().cloned());
            if is_restart && let Some(rid) = &self.active_run_id {
                self.blocked_run_ids.insert(rid.clone());
            }
        } else {
            self.min_sequence = 0;
            self.blocked_run_ids.clear();
        }
        self.turn_gen
    }

    pub fn accept_after(&mut self, sequence: u64) {
        self.min_sequence = sequence;
        self.suppressed = false;
    }

    /// Preserves spoken dedup history across WebSocket reconnects while clearing transient maps.
    pub fn reset_for_reconnect(&mut self) {
        self.messages.clear();
        self.turn_items.clear();
        self.blocked_run_ids.clear();
        self.active_run_id = None;
        self.suppressed = false;
        self.min_sequence = 0;
        self.current_turn_text.clear();
    }

    pub fn apply(&mut self, item: &Value, suppress_commentary: bool) -> ThreadFilterEvent {
        match item.get("kind").and_then(Value::as_str).unwrap_or("") {
            "snapshot" => {
                if let Some(msgs) = item
                    .pointer("/projection/messages")
                    .and_then(Value::as_array)
                {
                    for m in msgs {
                        if let Some(id) = m.get("id").and_then(Value::as_str) {
                            self.historical_ids.insert(id.to_string());
                        }
                    }
                }
                ThreadFilterEvent::None
            }
            "synchronized" => ThreadFilterEvent::Synchronized,
            "event" => {
                let seq = item.get("sequence").and_then(Value::as_u64).unwrap_or(0);
                let Some(ev) = item.get("event") else {
                    return ThreadFilterEvent::None;
                };
                let p = ev.get("payload").unwrap_or(&Value::Null);
                let s = |k: &str| p.get(k).and_then(Value::as_str).unwrap_or("").to_string();
                match ev.get("type").and_then(Value::as_str).unwrap_or("") {
                    "run.created" => {
                        if let Some(rid) = p
                            .get("id")
                            .and_then(Value::as_str)
                            .or_else(|| ev.get("runId").and_then(Value::as_str))
                        {
                            self.active_run_id = Some(rid.to_string());
                        }
                        if !(self.min_sequence > 0 && seq <= self.min_sequence) {
                            self.current_turn_text.clear();
                        }
                        ThreadFilterEvent::None
                    }
                    "message.updated" => {
                        if let Some(id) = p.get("id").and_then(Value::as_str) {
                            if self.min_sequence > 0 && seq <= self.min_sequence {
                                self.blocked_ids.insert(id.to_string());
                            }
                            let role = s("role");
                            let streaming =
                                p.get("streaming").and_then(Value::as_bool).unwrap_or(false);
                            let text = s("text");
                            let explicit_phase = p
                                .get("phase")
                                .and_then(Value::as_str)
                                .filter(|x| !x.is_empty())
                                .map(str::to_string);

                            let was_streaming =
                                self.messages.get(id).map(|m| m.streaming).unwrap_or(false);
                            let prev_emitted = self
                                .messages
                                .get(id)
                                .map(|m| m.emitted_any_delta)
                                .unwrap_or(false);
                            let prev_phase = self
                                .messages
                                .get(id)
                                .map(|m| m.phase.clone())
                                .unwrap_or_else(|| "final_answer".to_string());
                            let phase = explicit_phase.unwrap_or(prev_phase);

                            self.messages.insert(
                                id.to_string(),
                                TrackedItem {
                                    kind: role.clone(),
                                    phase: phase.clone(),
                                    message_id: None,
                                    text: text.clone(),
                                    streaming,
                                    emitted_any_delta: prev_emitted,
                                },
                            );

                            let eligible = !streaming
                                && role == "assistant"
                                && !self.suppressed
                                && !self.historical_ids.contains(id)
                                && !self.spoken_message_ids.contains(id)
                                && !self.blocked_ids.contains(id)
                                && !(self.min_sequence > 0 && seq <= self.min_sequence)
                                && !matches!(phase.as_str(), "reasoning" | "proposed_plan")
                                && !(suppress_commentary && phase == "commentary");

                            if eligible && was_streaming && prev_emitted {
                                self.spoken_message_ids.insert(id.to_string());
                                self.last_spoken_message_id = Some(id.to_string());
                                return ThreadFilterEvent::SpeakDelta {
                                    phase,
                                    chunk: String::new(),
                                    done: true,
                                };
                            }

                            if eligible && !text.is_empty() && !prev_emitted {
                                self.spoken_message_ids.insert(id.to_string());
                                self.last_spoken_message_id = Some(id.to_string());
                                if !self.current_turn_text.is_empty() {
                                    self.current_turn_text.push(' ');
                                }
                                self.current_turn_text.push_str(&text);
                                return ThreadFilterEvent::SpeakDelta {
                                    phase,
                                    chunk: text,
                                    done: true,
                                };
                            }
                        }
                        ThreadFilterEvent::None
                    }
                    "turn-item.updated" => {
                        if let Some(id) = p.get("id").and_then(Value::as_str) {
                            let phase = s("phase");
                            let kind = s("type");
                            let message_id = p
                                .get("messageId")
                                .and_then(Value::as_str)
                                .map(str::to_string);
                            if let (Some(mid), false) = (&message_id, phase.is_empty())
                                && let Some(msg) = self.messages.get_mut(mid)
                            {
                                msg.phase = phase.clone();
                            }
                            let prev_emitted = self
                                .turn_items
                                .get(id)
                                .map(|t| t.emitted_any_delta)
                                .unwrap_or(false);
                            self.turn_items.insert(
                                id.to_string(),
                                TrackedItem {
                                    kind,
                                    phase,
                                    message_id,
                                    text: s("text"),
                                    streaming: p
                                        .get("streaming")
                                        .and_then(Value::as_bool)
                                        .unwrap_or(false),
                                    emitted_any_delta: prev_emitted,
                                },
                            );
                        }
                        ThreadFilterEvent::None
                    }
                    "run.updated" => {
                        let status = s("status");
                        let rid = p
                            .get("id")
                            .and_then(Value::as_str)
                            .or_else(|| ev.get("runId").and_then(Value::as_str));
                        if matches!(
                            status.as_str(),
                            "completed" | "interrupted" | "failed" | "cancelled"
                        ) {
                            if rid.is_none() || self.active_run_id.as_deref() == rid {
                                self.active_run_id = None;
                            }
                            if rid.is_some_and(|r| self.blocked_run_ids.contains(r)) {
                                return ThreadFilterEvent::None;
                            }
                            if self.suppressed
                                || (self.min_sequence > 0 && seq <= self.min_sequence)
                            {
                                return ThreadFilterEvent::None;
                            }
                            let full_text = std::mem::take(&mut self.current_turn_text);
                            ThreadFilterEvent::RunEnded { status, full_text }
                        } else {
                            if let Some(r) = rid {
                                self.active_run_id = Some(r.to_string());
                            }
                            ThreadFilterEvent::None
                        }
                    }
                    _ => ThreadFilterEvent::None,
                }
            }
            "text-delta" => {
                let seq = item.get("sequence").and_then(Value::as_u64).unwrap_or(0);
                let target = item.get("target").and_then(Value::as_str).unwrap_or("");
                let id = item.get("id").and_then(Value::as_str).unwrap_or("");
                let offset = item
                    .get("offset")
                    .and_then(Value::as_u64)
                    .unwrap_or(u64::MAX) as usize;
                let chunk = item.get("chunk").and_then(Value::as_str).unwrap_or("");
                let done = item.get("done").and_then(Value::as_bool).unwrap_or(false);

                if target == "plan"
                    || self.suppressed
                    || self.historical_ids.contains(id)
                    || self.spoken_message_ids.contains(id)
                    || self.blocked_ids.contains(id)
                    || (self.min_sequence > 0 && seq <= self.min_sequence)
                {
                    return ThreadFilterEvent::None;
                }

                if target == "message" {
                    let mirror_item = item
                        .get("mirrorItemId")
                        .and_then(Value::as_str)
                        .and_then(|mid| self.turn_items.get(mid));
                    if let Some(ti) = mirror_item
                        && (matches!(ti.kind.as_str(), "reasoning" | "proposed_plan")
                            || matches!(ti.phase.as_str(), "reasoning" | "proposed_plan"))
                    {
                        return ThreadFilterEvent::None;
                    }
                    let mirror_phase = mirror_item
                        .map(|ti| ti.phase.clone())
                        .filter(|p| !p.is_empty());

                    let Some(msg) = self.messages.get_mut(id) else {
                        return ThreadFilterEvent::None;
                    };
                    // Match JS String.length (UTF-16 code units) in T3 Code's QSt delta applier.
                    if msg.kind != "assistant"
                        || !msg.streaming
                        || msg.text.encode_utf16().count() != offset
                    {
                        return ThreadFilterEvent::None;
                    }
                    msg.text.push_str(chunk);
                    if done {
                        msg.streaming = false;
                        self.spoken_message_ids.insert(id.to_string());
                        self.last_spoken_message_id = Some(id.to_string());
                    }
                    let phase = item
                        .get("phase")
                        .and_then(Value::as_str)
                        .filter(|p| !p.is_empty())
                        .map(str::to_string)
                        .or(mirror_phase)
                        .unwrap_or_else(|| msg.phase.clone());
                    if matches!(phase.as_str(), "reasoning" | "proposed_plan") {
                        return ThreadFilterEvent::None;
                    }
                    if suppress_commentary && phase == "commentary" {
                        return ThreadFilterEvent::None;
                    }
                    msg.emitted_any_delta = true;
                    if phase != "commentary" || !suppress_commentary {
                        if !self.current_turn_text.is_empty()
                            && self.current_turn_text.ends_with(['.', '!', '?'])
                            && !chunk.starts_with(char::is_whitespace)
                        {
                            self.current_turn_text.push(' ');
                        }
                        self.current_turn_text.push_str(chunk);
                    }
                    return ThreadFilterEvent::SpeakDelta {
                        phase,
                        chunk: chunk.to_string(),
                        done,
                    };
                }

                if target == "turn-item" {
                    let Some(ti) = self.turn_items.get_mut(id) else {
                        return ThreadFilterEvent::None;
                    };
                    if !ti.streaming || ti.text.encode_utf16().count() != offset {
                        return ThreadFilterEvent::None;
                    }
                    ti.text.push_str(chunk);
                    if done {
                        ti.streaming = false;
                    }
                    if ti.kind != "assistant_message" || ti.message_id.is_some() {
                        return ThreadFilterEvent::None;
                    }
                    if matches!(ti.phase.as_str(), "reasoning" | "proposed_plan") {
                        return ThreadFilterEvent::None;
                    }
                    if suppress_commentary && ti.phase == "commentary" {
                        return ThreadFilterEvent::None;
                    }
                    ti.emitted_any_delta = true;
                    self.current_turn_text.push_str(chunk);
                    return ThreadFilterEvent::SpeakDelta {
                        phase: ti.phase.clone(),
                        chunk: chunk.to_string(),
                        done,
                    };
                }
                ThreadFilterEvent::None
            }
            _ => ThreadFilterEvent::None,
        }
    }
}

struct ConnectedState {
    client: Arc<T3WsClient>,
    coordinator_thread_id: String,
    shell_stream_id: Arc<Mutex<String>>,
    thread_stream_id: String,
    tasks: Vec<JoinHandle<()>>,
}

struct T3CoordinatorInner {
    cfg: T3CoordinatorConfig,
    events_tx: broadcast::Sender<ConversationEvent>,
    registry: Arc<Mutex<SessionRegistry>>,
    filter: Arc<Mutex<ThreadStreamFilter>>,
    suppress_commentary_for_turn: Arc<AtomicBool>,
    skill_primed: Arc<AtomicBool>,
    binding_state: Arc<Mutex<Option<BindingState>>>,
    connected: Mutex<Option<ConnectedState>>,
    connect_lock: Mutex<()>,
    shell_sequence: Arc<AtomicU64>,
}

/// Single-coordinator-thread T3 Code v2 backend implementing `ConversationBackend`.
pub struct T3CoordinatorBackend {
    inner: Arc<T3CoordinatorInner>,
    supervisor_cancel: Arc<Mutex<Option<CancellationToken>>>,
    supervisor_task: Mutex<Option<JoinHandle<()>>>,
    reconnect_base_delay: Duration,
}

impl Drop for T3CoordinatorBackend {
    fn drop(&mut self) {
        if let Ok(mut g) = self.supervisor_cancel.try_lock()
            && let Some(tok) = g.take()
        {
            tok.cancel();
        }
    }
}

impl T3CoordinatorBackend {
    pub fn new(cfg: T3CoordinatorConfig) -> Arc<Self> {
        Self::new_inner(cfg, Duration::from_secs(1))
    }

    #[cfg(test)]
    pub fn new_with_reconnect_delay(cfg: T3CoordinatorConfig, delay: Duration) -> Arc<Self> {
        Self::new_inner(cfg, delay)
    }

    fn new_inner(cfg: T3CoordinatorConfig, reconnect_base_delay: Duration) -> Arc<Self> {
        let (events_tx, _) = broadcast::channel::<ConversationEvent>(512);
        let registry = Arc::new(Mutex::new(SessionRegistry::new(cfg.coalesce_ms)));
        Arc::new(Self {
            inner: Arc::new(T3CoordinatorInner {
                cfg,
                events_tx,
                registry,
                filter: Arc::new(Mutex::new(ThreadStreamFilter::default())),
                suppress_commentary_for_turn: Arc::new(AtomicBool::new(false)),
                skill_primed: Arc::new(AtomicBool::new(false)),
                binding_state: Arc::new(Mutex::new(None)),
                connected: Mutex::new(None),
                connect_lock: Mutex::new(()),
                shell_sequence: Arc::new(AtomicU64::new(0)),
            }),
            supervisor_cancel: Arc::new(Mutex::new(None)),
            supervisor_task: Mutex::new(None),
            reconnect_base_delay,
        })
    }

    async fn stop_supervisor(&self) {
        if let Some(tok) = self.supervisor_cancel.lock().await.take() {
            tok.cancel();
        }
        if let Some(task) = self.supervisor_task.lock().await.take() {
            task.abort();
            let _ = task.await;
        }
    }

    pub async fn coordinator_thread_id(&self) -> Option<String> {
        self.inner
            .connected
            .lock()
            .await
            .as_ref()
            .map(|c| c.coordinator_thread_id.clone())
    }

    #[allow(dead_code)]
    pub async fn vocabulary_terms(&self, max_terms: usize) -> Vec<String> {
        self.inner.registry.lock().await.vocabulary_terms(max_terms)
    }
}

impl T3CoordinatorInner {
    async fn resolve_and_bind_coordinator(&self, client: &T3WsClient) -> Result<String> {
        let seq = self.shell_sequence.load(Ordering::Relaxed);
        let saved_state = load_binding_state(&self.cfg.state_file);
        enum BindPlan {
            Existing {
                tid: String,
                project_id: String,
                persist: bool,
                skill_primed: bool,
                current_model_selection: Option<Value>,
            },
            Launch {
                project_id: String,
                fallback_model_selection: Option<Value>,
            },
        }

        let plan = {
            let reg = self.registry.lock().await;
            let has_explicit_target =
                self.cfg.explicit_project_id.is_some() || self.cfg.workspace_dir.is_some();
            let target_project_res = self.resolve_target_project_id(&reg);

            // 1. Explicit override (--thread-id / PACE_COORDINATOR_THREAD_ID / config).
            let explicit_tid = self.cfg.explicit_thread_id.clone().or_else(|| {
                std::env::var("PACE_COORDINATOR_THREAD_ID")
                    .ok()
                    .filter(|v| !v.trim().is_empty())
            });

            if let Some(tid) = explicit_tid {
                let Some(thr) = reg.threads.get(&tid).filter(|t| t.is_active()) else {
                    bail!(
                        "Explicit coordinator thread '{tid}' is not active in T3 Code; refusing to spawn an orphan thread"
                    );
                };
                let primed = saved_state.as_ref().is_some_and(|s| {
                    s.server_url == self.cfg.server_url && s.thread_id == tid && s.skill_primed
                });
                BindPlan::Existing {
                    tid,
                    project_id: thr.project_id.clone(),
                    persist: true,
                    skill_primed: primed,
                    current_model_selection: thr.model_selection.clone(),
                }
            } else if let Some(saved) = saved_state.as_ref().filter(|s| {
                let project_ok = !has_explicit_target
                    || target_project_res
                        .as_ref()
                        .ok()
                        .is_some_and(|pid| &s.project_id == pid);
                project_ok
                    && s.server_url == self.cfg.server_url
                    && reg
                        .threads
                        .get(&s.thread_id)
                        .is_some_and(ThreadInfo::is_active)
            }) {
                // 2. Persisted binding verified against server_url, optional target project, and active snapshot.
                let cur_sel = reg
                    .threads
                    .get(&saved.thread_id)
                    .and_then(|t| t.model_selection.clone());
                BindPlan::Existing {
                    tid: saved.thread_id.clone(),
                    project_id: saved.project_id.clone(),
                    persist: false,
                    skill_primed: saved.skill_primed,
                    current_model_selection: cur_sel,
                }
            } else if let Some(found) = reg
                .threads
                .values()
                .filter(|t| {
                    t.is_active()
                        && t.title == self.cfg.coordinator_title
                        && (!has_explicit_target
                            || target_project_res.as_ref().ok() == Some(&t.project_id))
                })
                .max_by(|a, b| {
                    a.updated_at
                        .as_deref()
                        .unwrap_or("")
                        .cmp(b.updated_at.as_deref().unwrap_or(""))
                })
            {
                // 3. Most recently updated active thread titled "PACE Voice" in target project.
                let primed = saved_state.as_ref().is_some_and(|s| {
                    s.server_url == self.cfg.server_url && s.thread_id == found.id && s.skill_primed
                });
                BindPlan::Existing {
                    tid: found.id.clone(),
                    project_id: found.project_id.clone(),
                    persist: true,
                    skill_primed: primed,
                    current_model_selection: found.model_selection.clone(),
                }
            } else {
                let fallback_model_selection = reg
                    .threads
                    .values()
                    .filter(|t| t.is_active() && t.model_selection.is_some())
                    .max_by(|a, b| {
                        a.updated_at
                            .as_deref()
                            .unwrap_or("")
                            .cmp(b.updated_at.as_deref().unwrap_or(""))
                    })
                    .and_then(|t| t.model_selection.as_ref())
                    .and_then(normalize_model_selection);
                BindPlan::Launch {
                    project_id: target_project_res?,
                    fallback_model_selection,
                }
            }
        };

        let (tid, project_id, persist, skill_primed) = match plan {
            BindPlan::Existing {
                tid,
                project_id,
                persist,
                skill_primed,
                current_model_selection,
            } => {
                if let Some(desired) = self
                    .cfg
                    .model_selection
                    .as_ref()
                    .and_then(normalize_model_selection)
                {
                    let existing = current_model_selection
                        .as_ref()
                        .and_then(normalize_model_selection);
                    if existing.as_ref() != Some(&desired) {
                        client.set_thread_model_selection(&tid, desired).await?;
                    }
                }
                (tid, project_id, persist, skill_primed)
            }
            BindPlan::Launch {
                project_id,
                fallback_model_selection,
            } => {
                // 4. Fresh launchThread (omit initialMessage so startup does not trigger an
                // unsolicited LLM turn; turn 1 primes the global pace-voice skill once).
                let model_sel = if let Some(cfg_sel) = &self.cfg.model_selection {
                    cfg_sel.clone()
                } else if let Ok(server_cfg) = client.get_server_config().await
                    && let Some(sel) = pick_model_selection_from_server_config(&server_cfg)
                {
                    sel
                } else if let Some(sel) = fallback_model_selection {
                    sel
                } else {
                    T3CoordinatorConfig::default_model_selection()
                };
                let tid = client
                    .launch_thread(&project_id, &self.cfg.coordinator_title, model_sel, None)
                    .await?;
                (tid, project_id, true, false)
            }
        };

        let state = BindingState {
            server_url: self.cfg.server_url.clone(),
            project_id,
            thread_id: tid.clone(),
            title: self.cfg.coordinator_title.clone(),
            last_seen_sequence: seq,
            skill_primed,
        };
        if persist {
            save_binding_state_atomic(&self.cfg.state_file, &state)?;
        }
        self.skill_primed.store(skill_primed, Ordering::Relaxed);
        *self.binding_state.lock().await = Some(state);

        Ok(tid)
    }

    fn resolve_target_project_id(&self, reg: &SessionRegistry) -> Result<String> {
        if let Some(explicit) = &self.cfg.explicit_project_id {
            if reg.projects.contains_key(explicit) {
                return Ok(explicit.clone());
            }
            let explicit_canon =
                fs::canonicalize(crate::config::expand_tilde(Path::new(explicit))).ok();
            if let Some(p) = reg.projects.values().find(|p| {
                p.title.eq_ignore_ascii_case(explicit)
                    || p.workspace_root.as_deref() == Some(explicit.as_str())
                    || (explicit_canon.is_some()
                        && p.workspace_root
                            .as_deref()
                            .and_then(|r| fs::canonicalize(r).ok())
                            == explicit_canon)
            }) {
                return Ok(p.id.clone());
            }
            return Ok(explicit.clone());
        }
        if let Some(ws) = &self.cfg.workspace_dir {
            let expanded = crate::config::expand_tilde(ws);
            let target_canon = fs::canonicalize(&expanded).unwrap_or_else(|_| expanded.clone());
            if let Some(p) = reg.projects.values().find(|p| {
                p.workspace_root.as_deref().is_some_and(|root| {
                    let root_p = Path::new(root);
                    fs::canonicalize(root_p).unwrap_or_else(|_| root_p.to_path_buf())
                        == target_canon
                })
            }) {
                return Ok(p.id.clone());
            }
            bail!(
                "Workspace '{}' is not registered in T3 Code; run `t3 project add \"{}\"` or re-run `pace setup`",
                expanded.display(),
                expanded.display()
            );
        }
        if let Some(p) = reg
            .projects
            .values()
            .find(|p| p.title == self.cfg.coordinator_title)
        {
            return Ok(p.id.clone());
        }
        let mut sorted: Vec<&Project> = reg.projects.values().collect();
        sorted.sort_by(|a, b| a.id.cmp(&b.id));
        sorted.first().map(|p| p.id.clone()).ok_or_else(|| {
            anyhow!(
                "No projects registered in T3 Code; run `t3 project add <dir>` or pass --project"
            )
        })
    }
}

fn apply_shell_item(
    item: &Value,
    reg: &mut SessionRegistry,
    shell_seq: &AtomicU64,
    coordinator_id: Option<&str>,
) -> ShellItemAction {
    match item.get("kind").and_then(Value::as_str).unwrap_or("") {
        "snapshot" => {
            let Some(snap) = item.get("snapshot") else {
                return ShellItemAction::None;
            };
            if let Some(seq) = snap.get("snapshotSequence").and_then(Value::as_u64) {
                shell_seq.store(seq, Ordering::Relaxed);
            }
            let projects: Vec<Project> = snap
                .get("projects")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(|v| serde_json::from_value::<Project>(v.clone()).ok())
                        .collect()
                })
                .unwrap_or_default();
            let threads: Vec<ThreadInfo> = snap
                .get("threads")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(|v| serde_json::from_value::<ThreadInfo>(v.clone()).ok())
                        .collect()
                })
                .unwrap_or_default();
            let is_partial_repo_update = item.get("resolvedRepositoryIdentityRoots").is_some();
            if is_partial_repo_update {
                for project in projects {
                    reg.apply_event(ShellEvent::ProjectUpdated { project });
                }
                for t in threads {
                    let _ = apply_thread_update(t, reg, coordinator_id);
                }
                return ShellItemAction::None;
            }
            let mut new_approvals = Vec::new();
            for t in &threads {
                if coordinator_id != Some(t.id.as_str())
                    && let Some(pr) = &t.pending_runtime_request
                    && pr.kind != "user_input"
                {
                    new_approvals.push((
                        t.id.clone(),
                        t.title.clone(),
                        t.project_id.clone(),
                        pr.id.clone(),
                    ));
                }
            }
            reg.apply_event(ShellEvent::Snapshot { projects, threads });
            ShellItemAction::Snapshot { new_approvals }
        }
        "synchronized" => {
            if let Some(seq) = item.get("throughSequence").and_then(Value::as_u64) {
                shell_seq.store(seq, Ordering::Relaxed);
            }
            ShellItemAction::Synchronized
        }
        "snapshot-required" => ShellItemAction::SnapshotRequired,
        "thread.updated" => {
            if let Some(seq) = item.get("sequence").and_then(Value::as_u64) {
                shell_seq.store(seq, Ordering::Relaxed);
            }
            let Some(tv) = item.get("thread") else {
                return ShellItemAction::None;
            };
            let Ok(thr) = serde_json::from_value::<ThreadInfo>(tv.clone()) else {
                return ShellItemAction::None;
            };
            apply_thread_update(thr, reg, coordinator_id)
        }
        "thread.patched" => {
            if let Some(seq) = item.get("sequence").and_then(Value::as_u64) {
                shell_seq.store(seq, Ordering::Relaxed);
            }
            let Some(tid) = item.get("threadId").and_then(Value::as_str) else {
                return ShellItemAction::None;
            };
            let Some(mut cur) = reg.threads.get(tid).cloned() else {
                return ShellItemAction::None;
            };
            if let Some(patch) = item.get("patch") {
                if let Some(s) = patch.get("status").and_then(Value::as_str) {
                    cur.status = s.to_string();
                }
                if let Some(t) = patch.get("title").and_then(Value::as_str) {
                    cur.title = t.to_string();
                }
                if let Some(err) = patch.get("lastError") {
                    cur.last_error = err.as_str().map(str::to_string);
                }
                if let Some(pr_val) = patch.get("pendingRuntimeRequest") {
                    cur.pending_runtime_request = if pr_val.is_null() {
                        None
                    } else {
                        serde_json::from_value(pr_val.clone()).ok()
                    };
                }
                if let Some(msg_val) = patch.get("latestVisibleMessage") {
                    cur.latest_visible_message = if msg_val.is_null() {
                        None
                    } else {
                        serde_json::from_value(msg_val.clone()).ok()
                    };
                }
                if let Some(ua) = patch.get("updatedAt").and_then(Value::as_str) {
                    cur.updated_at = Some(ua.to_string());
                }
                if let Some(aa) = patch.get("archivedAt") {
                    cur.archived_at = aa.as_str().map(str::to_string);
                }
                if let Some(da) = patch.get("deletedAt") {
                    cur.deleted_at = da.as_str().map(str::to_string);
                }
                if let Some(ms) = patch.get("modelSelection") {
                    cur.model_selection = if ms.is_null() { None } else { Some(ms.clone()) };
                }
                if let Some(arid) = patch.get("activeRunId") {
                    cur.active_run_id = arid.as_str().map(str::to_string);
                }
                if let Some(tasks) = patch.get("pendingBackgroundTasks") {
                    cur.pending_background_tasks = tasks.as_array().cloned().unwrap_or_default();
                }
                if let Some(b) = patch.get("blockedOnThreadWait").and_then(Value::as_bool) {
                    cur.blocked_on_thread_wait = b;
                }
                if let Some(w) = patch.get("waitingForInput").and_then(Value::as_bool) {
                    cur.waiting_for_input = w;
                }
                if let Some(pid) = patch.get("parentThreadId") {
                    cur.parent_thread_id = pid.as_str().map(str::to_string);
                }
                if let Some(rel) = patch.get("relationshipToParent") {
                    cur.relationship_to_parent = rel.as_str().map(str::to_string);
                }
            }
            apply_thread_update(cur, reg, coordinator_id)
        }
        "project.updated" => {
            if let Some(seq) = item.get("sequence").and_then(Value::as_u64) {
                shell_seq.store(seq, Ordering::Relaxed);
            }
            if let Some(pv) = item.get("project")
                && let Ok(project) = serde_json::from_value::<Project>(pv.clone())
            {
                reg.apply_event(ShellEvent::ProjectUpdated { project });
            }
            ShellItemAction::None
        }
        "project.removed" => {
            if let Some(seq) = item.get("sequence").and_then(Value::as_u64) {
                shell_seq.store(seq, Ordering::Relaxed);
            }
            if let Some(pid) = item.get("projectId").and_then(Value::as_str) {
                reg.apply_event(ShellEvent::ProjectRemoved {
                    project_id: pid.to_string(),
                });
            }
            ShellItemAction::None
        }
        "thread.removed" => {
            if let Some(seq) = item.get("sequence").and_then(Value::as_u64) {
                shell_seq.store(seq, Ordering::Relaxed);
            }
            if let Some(tid) = item.get("threadId").and_then(Value::as_str) {
                let cleared: Vec<String> = reg
                    .approval_queue
                    .iter()
                    .filter(|a| a.thread_id == tid)
                    .map(|a| a.request_id.clone())
                    .collect();
                reg.apply_event(ShellEvent::ThreadRemoved {
                    thread_id: tid.to_string(),
                });
                return ShellItemAction::ThreadDelta {
                    new_approval: None,
                    cleared_approvals: cleared,
                };
            }
            ShellItemAction::None
        }
        _ => ShellItemAction::None,
    }
}

fn apply_thread_update(
    thr: ThreadInfo,
    reg: &mut SessionRegistry,
    coordinator_id: Option<&str>,
) -> ShellItemAction {
    let prev_req_id = reg
        .threads
        .get(&thr.id)
        .and_then(|t| t.pending_runtime_request.as_ref())
        .map(|r| r.id.clone());
    let next_req = thr.pending_runtime_request.clone();

    let mut cleared_approvals = Vec::new();
    let mut new_approval = None;

    if let Some(prev_id) = &prev_req_id
        && next_req.as_ref().map(|r| r.id.as_str()) != Some(prev_id.as_str())
    {
        cleared_approvals.push(prev_id.clone());
    }

    if coordinator_id != Some(thr.id.as_str())
        && let Some(pr) = &next_req
        && pr.kind != "user_input"
        && prev_req_id.as_deref() != Some(pr.id.as_str())
    {
        new_approval = Some((
            thr.id.clone(),
            thr.title.clone(),
            thr.project_id.clone(),
            pr.id.clone(),
        ));
    }

    reg.apply_event(ShellEvent::ThreadUpdated {
        thread: Box::new(thr),
    });

    ShellItemAction::ThreadDelta {
        new_approval,
        cleared_approvals,
    }
}

enum ShellItemAction {
    None,
    Synchronized,
    SnapshotRequired,
    Snapshot {
        new_approvals: Vec<(String, String, String, String)>,
    },
    ThreadDelta {
        new_approval: Option<(String, String, String, String)>,
        cleared_approvals: Vec<String>,
    },
}

struct ApprovalHydrationTarget {
    thread_id: String,
    thread_title: String,
    project_id: String,
    request_id: String,
}

async fn hydrate_approval(
    client: Arc<T3WsClient>,
    reg: Arc<Mutex<SessionRegistry>>,
    events_tx: broadcast::Sender<ConversationEvent>,
    target: ApprovalHydrationTarget,
    verbose: bool,
) {
    let project_title = reg.lock().await.project_title(&target.project_id);
    let hydrated = match client
        .get_thread_projection(&target.thread_id, &["runtimeRequests", "turnItems"])
        .await
    {
        Ok(proj) => parse_hydrated_approval_from_projection(
            &proj,
            &target.thread_id,
            &target.thread_title,
            &project_title,
            &target.request_id,
        ),
        Err(e) => {
            if verbose {
                eprintln!(
                    "[pace:t3] approval hydration failed for {}: {e}",
                    target.request_id
                );
            }
            HydratedApproval {
                thread_id: target.thread_id,
                thread_title: target.thread_title,
                project_title,
                request_id: target.request_id,
                prompt: FALLBACK_APPROVAL_PROMPT.to_string(),
                reason: None,
                voice_eligible: false,
            }
        }
    };
    if reg.lock().await.push_hydrated_approval(hydrated.clone()) {
        let _ = events_tx.send(ConversationEvent::ApprovalPending(hydrated));
    }
}

fn spawn_approval_hydration(
    client: Arc<T3WsClient>,
    reg: Arc<Mutex<SessionRegistry>>,
    events_tx: broadcast::Sender<ConversationEvent>,
    target: ApprovalHydrationTarget,
    verbose: bool,
) {
    tokio::spawn(hydrate_approval(client, reg, events_tx, target, verbose));
}

impl T3CoordinatorInner {
    async fn teardown_connection(&self) {
        let Some(st) = self.connected.lock().await.take() else {
            return;
        };
        let shell_sid = st.shell_stream_id.lock().await.clone();
        // Abort stream tasks BEFORE shutting down the WS client so intentional
        // teardown never fires the unexpected-drop TurnComplete unblock path.
        for t in st.tasks {
            t.abort();
            let _ = t.await;
        }
        st.client.shutdown(&[shell_sid, st.thread_stream_id]).await;
    }

    async fn active_client(&self) -> Result<(Arc<T3WsClient>, String)> {
        {
            let guard = self.connected.lock().await;
            if let Some(st) = guard.as_ref()
                && !st.client.is_closed()
            {
                return Ok((st.client.clone(), st.coordinator_thread_id.clone()));
            }
        }
        self.establish_connection(false).await?;
        let guard = self.connected.lock().await;
        let st = guard
            .as_ref()
            .context("T3CoordinatorBackend is not connected")?;
        Ok((st.client.clone(), st.coordinator_thread_id.clone()))
    }

    async fn establish_connection(&self, force: bool) -> Result<CancellationToken> {
        let _conn_guard = self.connect_lock.lock().await;
        if !force {
            let guard = self.connected.lock().await;
            if let Some(st) = guard.as_ref()
                && !st.client.is_closed()
            {
                return Ok(st.client.closed_token());
            }
        }

        // Disconnect any previous session cleanly before reconnecting.
        self.teardown_connection().await;
        self.filter.lock().await.reset_for_reconnect();

        let client =
            Arc::new(T3WsClient::connect(&self.cfg.server_url, self.cfg.token.as_deref()).await?);
        let closed_tok = client.closed_token();

        let (shell_sid, mut shell_rx) = client.subscribe_shell(0).await?;
        let mut initial_approvals = Vec::new();
        tokio::time::timeout(Duration::from_secs(20), async {
            while let Some(item) = shell_rx.recv().await {
                let mut reg = self.registry.lock().await;
                match apply_shell_item(&item, &mut reg, &self.shell_sequence, None) {
                    ShellItemAction::Snapshot { new_approvals } => {
                        initial_approvals.extend(new_approvals);
                    }
                    ShellItemAction::Synchronized => return Ok(()),
                    _ => {}
                }
            }
            Err(anyhow!("T3 shell stream closed before synchronized"))
        })
        .await
        .context("Timed out waiting for T3 subscribeShell synchronized marker")??;

        let coordinator_tid = self.resolve_and_bind_coordinator(&client).await?;
        {
            let mut reg = self.registry.lock().await;
            reg.set_coordinator_thread_id(coordinator_tid.clone());
            let vocab = reg.vocabulary_terms(60);
            let _ = self
                .events_tx
                .send(ConversationEvent::VocabularyUpdated(vocab));
        }

        // Hydrate any pre-existing non-coordinator approvals found in snapshot synchronously
        // (with a 2s budget) so initial callers see pending_approvals() immediately.
        let snapshot_targets: Vec<ApprovalHydrationTarget> = initial_approvals
            .into_iter()
            .filter(|(tid, _, _, _)| tid != &coordinator_tid)
            .map(|(tid, title, pid, rid)| ApprovalHydrationTarget {
                thread_id: tid,
                thread_title: title,
                project_id: pid,
                request_id: rid,
            })
            .collect();
        if !snapshot_targets.is_empty() {
            let _ = tokio::time::timeout(Duration::from_secs(2), async {
                for target in snapshot_targets {
                    hydrate_approval(
                        client.clone(),
                        self.registry.clone(),
                        self.events_tx.clone(),
                        target,
                        self.cfg.verbose,
                    )
                    .await;
                }
            })
            .await;
        }

        let (thread_sid, mut thread_rx) = client.subscribe_thread(&coordinator_tid, 0).await?;
        // Wait for initial thread snapshot + synchronized marker so historical_ids are populated.
        tokio::time::timeout(Duration::from_secs(10), async {
            while let Some(item) = thread_rx.recv().await {
                let mut flt = self.filter.lock().await;
                if matches!(flt.apply(&item, false), ThreadFilterEvent::Synchronized) {
                    return Ok(());
                }
            }
            Err(anyhow!("T3 thread stream closed before synchronized"))
        })
        .await
        .context("Timed out waiting for T3 subscribeThread synchronized marker")??;

        let shell_sid_shared = Arc::new(Mutex::new(shell_sid));

        // Background shell event + snapshot-required + burst coalescer task.
        let shell_task = {
            let client_s = client.clone();
            let reg_s = self.registry.clone();
            let events_s = self.events_tx.clone();
            let seq_s = self.shell_sequence.clone();
            let coord_id_s = coordinator_tid.clone();
            let shell_sid_s = shell_sid_shared.clone();
            let verbose = self.cfg.verbose;
            tokio::spawn(async move {
                let mut rx = shell_rx;
                let mut burst_tick = tokio::time::interval(Duration::from_millis(200));
                loop {
                    tokio::select! {
                        biased;
                        maybe_item = rx.recv() => {
                            let Some(item) = maybe_item else { break };
                            let action = {
                                let mut reg = reg_s.lock().await;
                                apply_shell_item(&item, &mut reg, &seq_s, Some(&coord_id_s))
                            };
                            match action {
                                ShellItemAction::SnapshotRequired => {
                                    let old_sid = shell_sid_s.lock().await.clone();
                                    client_s.interrupt_stream(&old_sid).await;
                                    if let Ok((new_sid, new_rx)) = client_s.subscribe_shell(0).await {
                                        *shell_sid_s.lock().await = new_sid;
                                        rx = new_rx;
                                        if verbose {
                                            eprintln!("[pace:t3] re-subscribed shell after snapshot-required");
                                        }
                                    } else {
                                        break;
                                    }
                                }
                                ShellItemAction::Snapshot { new_approvals } => {
                                    let vocab = reg_s.lock().await.vocabulary_terms(60);
                                    let _ = events_s.send(ConversationEvent::VocabularyUpdated(vocab));
                                    for (tid, title, pid, rid) in new_approvals {
                                        spawn_approval_hydration(
                                            client_s.clone(),
                                            reg_s.clone(),
                                            events_s.clone(),
                                            ApprovalHydrationTarget {
                                                thread_id: tid,
                                                thread_title: title,
                                                project_id: pid,
                                                request_id: rid,
                                            },
                                            verbose,
                                        );
                                    }
                                }
                                ShellItemAction::ThreadDelta { new_approval, cleared_approvals } => {
                                    for rid in cleared_approvals {
                                        reg_s.lock().await.pop_approval(&rid);
                                        let _ = events_s.send(ConversationEvent::ApprovalCleared { request_id: rid });
                                    }
                                    if let Some((tid, title, pid, rid)) = new_approval {
                                        spawn_approval_hydration(
                                            client_s.clone(),
                                            reg_s.clone(),
                                            events_s.clone(),
                                            ApprovalHydrationTarget {
                                                thread_id: tid,
                                                thread_title: title,
                                                project_id: pid,
                                                request_id: rid,
                                            },
                                            verbose,
                                        );
                                    }
                                    let vocab = reg_s.lock().await.vocabulary_terms(60);
                                    let _ = events_s.send(ConversationEvent::VocabularyUpdated(vocab));
                                }
                                ShellItemAction::None | ShellItemAction::Synchronized => {}
                            }
                        }
                        _ = burst_tick.tick() => {
                            let candidates = reg_s.lock().await.take_ready_burst_items();
                            if !candidates.is_empty() {
                                let client_v = client_s.clone();
                                let reg_v = reg_s.clone();
                                let events_v = events_s.clone();
                                tokio::spawn(async move {
                                    let mut verified = Vec::with_capacity(candidates.len());
                                    for item in candidates {
                                        if client_v.is_closed() {
                                            return;
                                        }
                                        if let Ok(Ok(proj)) = tokio::time::timeout(
                                            Duration::from_secs(2),
                                            client_v.get_thread_projection(
                                                &item.thread_id,
                                                &["turnItems", "runtimeRequests", "runs"],
                                            ),
                                        )
                                        .await
                                            && projection_shows_active_work(&proj)
                                        {
                                            if verbose {
                                                eprintln!(
                                                    "[pace:t3] burst suppressed thread={} reason=projection_active_work",
                                                    item.thread_id
                                                );
                                            }
                                            continue;
                                        }
                                        let still_terminal = reg_v
                                            .lock()
                                            .await
                                            .has_still_terminal_thread(std::slice::from_ref(
                                                &item.thread_id,
                                            ));
                                        if !still_terminal {
                                            if verbose {
                                                eprintln!(
                                                    "[pace:t3] burst suppressed thread={} reason=resumed_during_verify",
                                                    item.thread_id
                                                );
                                            }
                                            continue;
                                        }
                                        verified.push(item);
                                    }
                                    if client_v.is_closed() {
                                        return;
                                    }
                                    if let Some((summary, count)) = format_burst_announcement(&verified) {
                                        let thread_ids: Vec<String> =
                                            verified.iter().map(|i| i.thread_id.clone()).collect();
                                        if verbose {
                                            eprintln!(
                                                "[pace:t3] burst flushed threads={:?} count={}",
                                                thread_ids, count
                                            );
                                        }
                                        let _ = events_v.send(ConversationEvent::ProactiveBurst {
                                            summary,
                                            count,
                                            thread_ids,
                                        });
                                    }
                                });
                            }
                        }
                    }
                }
            })
        };

        // Background coordinator thread stream task.
        let thread_task = {
            let filter_t = self.filter.clone();
            let suppress_t = self.suppress_commentary_for_turn.clone();
            let events_t = self.events_tx.clone();
            tokio::spawn(async move {
                while let Some(item) = thread_rx.recv().await {
                    let suppress_comm = suppress_t.load(Ordering::Relaxed);
                    let (ev, turn_gen) = {
                        let mut flt = filter_t.lock().await;
                        (flt.apply(&item, suppress_comm), flt.turn_gen)
                    };
                    match ev {
                        ThreadFilterEvent::SpeakDelta { phase, chunk, done } => {
                            let _ = events_t.send(ConversationEvent::TextDelta {
                                turn_gen,
                                phase,
                                chunk,
                                done,
                            });
                        }
                        ThreadFilterEvent::RunEnded { full_text, .. } => {
                            suppress_t.store(false, Ordering::Relaxed);
                            let _ = events_t.send(ConversationEvent::TurnComplete {
                                turn_gen,
                                full_text: sanitize_spoken(&full_text),
                            });
                        }
                        ThreadFilterEvent::None | ThreadFilterEvent::Synchronized => {}
                    }
                }
                // Unexpected WS drop: unblock any in-flight voice_loop turn worker.
                let mut flt = filter_t.lock().await;
                if flt.active_run_id.take().is_some() {
                    suppress_t.store(false, Ordering::Relaxed);
                    let _ = events_t.send(ConversationEvent::TurnComplete {
                        turn_gen: flt.turn_gen,
                        full_text: String::new(),
                    });
                }
            })
        };

        *self.connected.lock().await = Some(ConnectedState {
            client,
            coordinator_thread_id: coordinator_tid,
            shell_stream_id: shell_sid_shared,
            thread_stream_id: thread_sid,
            tasks: vec![shell_task, thread_task],
        });

        Ok(closed_tok)
    }
}

#[async_trait]
impl ConversationBackend for T3CoordinatorBackend {
    async fn connect(&self) -> Result<()> {
        self.stop_supervisor().await;
        let mut closed_tok = self.inner.establish_connection(true).await?;
        let sup_cancel = CancellationToken::new();
        *self.supervisor_cancel.lock().await = Some(sup_cancel.clone());
        let inner = self.inner.clone();
        let base_delay = self.reconnect_base_delay;
        let sup = tokio::spawn(async move {
            loop {
                tokio::select! {
                    biased;
                    _ = sup_cancel.cancelled() => break,
                    _ = closed_tok.cancelled() => {}
                }
                if sup_cancel.is_cancelled() {
                    break;
                }
                if inner.cfg.verbose {
                    eprintln!(
                        "[pace:t3] WebSocket closed at {}; starting auto-reconnect",
                        inner.cfg.server_url
                    );
                }
                let mut delay = base_delay;
                let max_delay = Duration::from_secs(10);
                loop {
                    tokio::select! {
                        biased;
                        _ = sup_cancel.cancelled() => return,
                        _ = tokio::time::sleep(delay) => {}
                    }
                    match inner.establish_connection(false).await {
                        Ok(next_tok) => {
                            if inner.cfg.verbose {
                                eprintln!(
                                    "[pace:t3] reconnected to T3 Code at {}",
                                    inner.cfg.server_url
                                );
                            }
                            closed_tok = next_tok;
                            break;
                        }
                        Err(e) => {
                            if inner.cfg.verbose {
                                eprintln!(
                                    "[pace:t3] reconnect failed ({e}); retrying in {} ms",
                                    delay.as_millis()
                                );
                            }
                            delay = (delay * 2).min(max_delay);
                        }
                    }
                }
            }
        });
        *self.supervisor_task.lock().await = Some(sup);
        Ok(())
    }

    fn subscribe_events(&self) -> broadcast::Receiver<ConversationEvent> {
        self.inner.events_tx.subscribe()
    }

    async fn send_turn(&self, text: &str, opts: TurnOptions) -> Result<u64> {
        let (client, tid) = self.inner.active_client().await?;

        let is_steer = opts.delivery_intent == "steer";
        let is_restart = opts.delivery_intent == "restart";
        let is_steer_or_restart = is_steer || is_restart;
        let (turn_gen, active_run_id) = {
            let mut flt = self.inner.filter.lock().await;
            let next_gen = flt.begin_turn(is_steer, is_restart);
            (next_gen, flt.active_run_id.clone())
        };

        self.inner
            .suppress_commentary_for_turn
            .store(opts.already_acknowledged.is_some(), Ordering::Relaxed);

        let formatted_body = format_turn_text(text, &opts);
        let should_prime_skill = !self.inner.skill_primed.load(Ordering::Relaxed);
        let formatted_text = if should_prime_skill {
            format!(
                "{}\n{formatted_body}",
                crate::skill::first_turn_skill_directive()
            )
        } else {
            formatted_body
        };
        let dispatch_mode = match (opts.delivery_intent.as_str(), active_run_id.as_deref()) {
            ("steer", Some(rid)) => json!({ "type": "steer_active", "targetRunId": rid }),
            ("restart", Some(rid)) => json!({ "type": "restart_active", "targetRunId": rid }),
            _ => json!({ "type": "start_immediately" }),
        };

        let val = client
            .call_unary(
                "orchestration.dispatchCommand",
                json!({
                    "type": "message.dispatch",
                    "commandId": Uuid::new_v4().to_string(),
                    "threadId": tid,
                    "messageId": Uuid::new_v4().to_string(),
                    "text": formatted_text,
                    "attachments": [],
                    "createdBy": "user",
                    "creationSource": "mcp",
                    "deliveryIntent": opts.delivery_intent,
                    "dispatchMode": dispatch_mode,
                }),
                10,
            )
            .await?;

        if should_prime_skill && !self.inner.skill_primed.swap(true, Ordering::Relaxed) {
            let mut guard = self.inner.binding_state.lock().await;
            if let Some(st) = guard.as_mut() {
                st.skill_primed = true;
                let _ = save_binding_state_atomic(&self.inner.cfg.state_file, st);
            }
        }

        if is_steer_or_restart {
            let seq = val.get("sequence").and_then(Value::as_u64).unwrap_or(0);
            self.inner.filter.lock().await.accept_after(seq);
        }

        Ok(turn_gen)
    }

    async fn suppress_active_output(&self) {
        self.inner.filter.lock().await.suppress_existing();
    }

    async fn initial_vocabulary(&self) -> Vec<String> {
        self.inner.registry.lock().await.vocabulary_terms(60)
    }

    async fn pending_approvals(&self) -> Vec<HydratedApproval> {
        self.inner
            .registry
            .lock()
            .await
            .approval_queue
            .iter()
            .cloned()
            .collect()
    }

    async fn has_still_terminal_thread(&self, thread_ids: &[String]) -> bool {
        self.inner
            .registry
            .lock()
            .await
            .has_still_terminal_thread(thread_ids)
    }

    async fn interrupt(&self, reason: &str) -> Result<()> {
        let (client, tid) = self.inner.active_client().await?;

        let active_run_id = {
            let mut flt = self.inner.filter.lock().await;
            flt.suppress_existing();
            flt.active_run_id.clone()
        };

        if let Some(rid) = active_run_id {
            let res = client
                .call_unary(
                    "orchestration.dispatchCommand",
                    json!({
                        "type": "run.interrupt",
                        "commandId": Uuid::new_v4().to_string(),
                        "threadId": tid,
                        "runId": rid,
                        "reason": reason,
                        "holdQueue": true,
                    }),
                    5,
                )
                .await;
            if res.is_ok() {
                return Ok(());
            }
        }

        client
            .call_unary(
                "orchestration.dispatchCommand",
                json!({
                    "type": "thread.stop",
                    "commandId": Uuid::new_v4().to_string(),
                    "threadId": tid,
                    "reason": reason,
                }),
                5,
            )
            .await?;
        Ok(())
    }

    async fn respond_approval(
        &self,
        thread_id: &str,
        request_id: &str,
        decision: &str,
    ) -> Result<()> {
        let safe_decision = validate_approval_decision(decision)?;
        let safe_tid = validate_id("threadId", thread_id)?;
        let safe_rid = validate_id("requestId", request_id)?;

        let (client, _) = self.inner.active_client().await?;

        client
            .call_unary(
                "orchestration.dispatchCommand",
                json!({
                    "type": "runtime-request.respond",
                    "commandId": Uuid::new_v4().to_string(),
                    "threadId": safe_tid,
                    "requestId": safe_rid,
                    "decision": safe_decision,
                }),
                5,
            )
            .await?;

        self.inner.registry.lock().await.pop_approval(&safe_rid);
        let _ = self
            .inner
            .events_tx
            .send(ConversationEvent::ApprovalCleared {
                request_id: safe_rid,
            });
        Ok(())
    }

    async fn status_summary(&self) -> Result<String> {
        Ok(self.inner.registry.lock().await.list_threads_summary())
    }

    async fn disconnect(&self) -> Result<()> {
        self.stop_supervisor().await;
        self.inner.teardown_connection().await;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn thread_filter_validates_utf16_offsets_including_emoji() {
        let mut f = ThreadStreamFilter::default();
        f.apply(
            &json!({
                "kind": "event",
                "sequence": 1,
                "event": {
                    "type": "message.updated",
                    "payload": { "id": "m1", "role": "assistant", "text": "", "streaming": true }
                }
            }),
            false,
        );
        // "🚀 " is 2 UTF-16 code units for 🚀 + 1 for space = 3 UTF-16 code units (only 2 chars!).
        assert_eq!(
            f.apply(
                &json!({
                    "kind": "text-delta",
                    "sequence": 2,
                    "target": "message",
                    "id": "m1",
                    "phase": "final_answer",
                    "offset": 0,
                    "chunk": "🚀 "
                }),
                false
            ),
            ThreadFilterEvent::SpeakDelta {
                phase: "final_answer".into(),
                chunk: "🚀 ".into(),
                done: false
            }
        );
        // Offset 2 (char count) MUST be rejected; offset 3 (UTF-16 code unit count) MUST succeed!
        assert_eq!(
            f.apply(
                &json!({
                    "kind": "text-delta",
                    "sequence": 3,
                    "target": "message",
                    "id": "m1",
                    "phase": "final_answer",
                    "offset": 2,
                    "chunk": "bad"
                }),
                false
            ),
            ThreadFilterEvent::None
        );
        assert_eq!(
            f.apply(
                &json!({
                    "kind": "text-delta",
                    "sequence": 4,
                    "target": "message",
                    "id": "m1",
                    "phase": "final_answer",
                    "offset": 3,
                    "chunk": "Done.",
                    "done": true
                }),
                false
            ),
            ThreadFilterEvent::SpeakDelta {
                phase: "final_answer".into(),
                chunk: "Done.".into(),
                done: true
            }
        );
    }

    #[test]
    fn thread_filter_blocks_reasoning_proposed_plan_mirror_item_and_suppressed_commentary() {
        let mut f = ThreadStreamFilter::default();
        f.apply(
            &json!({
                "kind": "event",
                "sequence": 1,
                "event": {
                    "type": "turn-item.updated",
                    "payload": { "id": "ti-reason", "type": "reasoning", "text": "", "streaming": true }
                }
            }),
            false,
        );
        f.apply(
            &json!({
                "kind": "event",
                "sequence": 2,
                "event": {
                    "type": "turn-item.updated",
                    "payload": { "id": "ti-plan", "type": "proposed_plan", "text": "", "streaming": true }
                }
            }),
            false,
        );
        f.apply(
            &json!({
                "kind": "event",
                "sequence": 3,
                "event": {
                    "type": "message.updated",
                    "payload": { "id": "m-r", "role": "assistant", "text": "", "streaming": true }
                }
            }),
            false,
        );
        // Message delta mirrored from a reasoning item must be dropped.
        assert_eq!(
            f.apply(
                &json!({
                    "kind": "text-delta",
                    "sequence": 4,
                    "target": "message",
                    "id": "m-r",
                    "mirrorItemId": "ti-reason",
                    "offset": 0,
                    "chunk": "secret reasoning"
                }),
                false
            ),
            ThreadFilterEvent::None
        );
        // Message delta mirrored from proposed_plan must be dropped.
        assert_eq!(
            f.apply(
                &json!({
                    "kind": "text-delta",
                    "sequence": 5,
                    "target": "message",
                    "id": "m-r",
                    "mirrorItemId": "ti-plan",
                    "offset": 0,
                    "chunk": "# Plan"
                }),
                false
            ),
            ThreadFilterEvent::None
        );
        // Plan target must always be dropped.
        assert_eq!(
            f.apply(
                &json!({
                    "kind": "text-delta",
                    "sequence": 6,
                    "target": "plan",
                    "id": "p1",
                    "offset": 0,
                    "chunk": "step 1"
                }),
                false
            ),
            ThreadFilterEvent::None
        );
        // Commentary is suppressed when suppress_commentary == true.
        assert_eq!(
            f.apply(
                &json!({
                    "kind": "text-delta",
                    "sequence": 7,
                    "target": "message",
                    "id": "m-r",
                    "phase": "commentary",
                    "offset": 0,
                    "chunk": "Checking now."
                }),
                true
            ),
            ThreadFilterEvent::None
        );
    }

    #[test]
    fn thread_filter_enforces_steer_min_sequence_blocked_ids_and_reconnect_dedup() {
        let mut f = ThreadStreamFilter::default();
        // Initial snapshot populates historical_ids.
        f.apply(
            &json!({
                "kind": "snapshot",
                "snapshotSequence": 5,
                "projection": { "messages": [{ "id": "m-hist" }] }
            }),
            false,
        );
        f.apply(
            &json!({
                "kind": "event",
                "sequence": 6,
                "event": { "type": "message.updated", "payload": { "id": "m-old", "role": "assistant", "text": "", "streaming": true } }
            }),
            false,
        );
        // Steer suppresses existing IDs and sets min_sequence = 10.
        f.suppress_existing();
        f.accept_after(10);
        // Old message delta after steer is blocked even at seq > 10.
        assert_eq!(
            f.apply(
                &json!({
                    "kind": "text-delta",
                    "sequence": 11,
                    "target": "message",
                    "id": "m-old",
                    "offset": 0,
                    "chunk": "stale"
                }),
                false
            ),
            ThreadFilterEvent::None
        );
        // New message created at seq 12 streams cleanly and records last_spoken_message_id.
        f.apply(
            &json!({
                "kind": "event",
                "sequence": 12,
                "event": { "type": "message.updated", "payload": { "id": "m-new", "role": "assistant", "text": "", "streaming": true } }
            }),
            false,
        );
        assert_eq!(
            f.apply(
                &json!({
                    "kind": "text-delta",
                    "sequence": 13,
                    "target": "message",
                    "id": "m-new",
                    "phase": "final_answer",
                    "offset": 0,
                    "chunk": "Fresh answer.",
                    "done": true
                }),
                false
            ),
            ThreadFilterEvent::SpeakDelta {
                phase: "final_answer".into(),
                chunk: "Fresh answer.".into(),
                done: true
            }
        );
        assert_eq!(f.last_spoken_message_id.as_deref(), Some("m-new"));

        // After reconnect, replaying m-new must be deduped.
        f.reset_for_reconnect();
        f.apply(
            &json!({
                "kind": "event",
                "sequence": 14,
                "event": { "type": "message.updated", "payload": { "id": "m-new", "role": "assistant", "text": "Fresh answer.", "streaming": false } }
            }),
            false,
        );
        assert_eq!(
            f.apply(
                &json!({
                    "kind": "text-delta",
                    "sequence": 15,
                    "target": "message",
                    "id": "m-new",
                    "phase": "final_answer",
                    "offset": 0,
                    "chunk": "Fresh answer.",
                    "done": true
                }),
                false
            ),
            ThreadFilterEvent::None
        );
    }

    #[test]
    fn atomic_binding_state_roundtrip_and_server_url_mismatch() {
        let dir = std::env::temp_dir().join(format!("pace-bind-test-{}", Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("coordinator-state.json");
        let st = BindingState {
            server_url: "http://127.0.0.1:18825".into(),
            project_id: "proj-pace".into(),
            thread_id: "thr-pace-voice-proj-pace".into(),
            title: DEFAULT_COORDINATOR_TITLE.into(),
            last_seen_sequence: 42,
            skill_primed: false,
        };
        save_binding_state_atomic(&path, &st).unwrap();
        let loaded = load_binding_state(&path).unwrap();
        assert_eq!(loaded, st);
        assert_ne!(loaded.server_url, "http://127.0.0.1:3773");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn resolve_target_project_matches_canonical_workspace_dir_and_rejects_unregistered() {
        let dir = std::env::temp_dir().join(format!("pace-ws-test-{}", Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();
        let canon = fs::canonicalize(&dir).unwrap();

        let mut reg = SessionRegistry::new(0);
        reg.apply_event(ShellEvent::Snapshot {
            projects: vec![Project {
                id: "proj-user".into(),
                title: "My App".into(),
                workspace_root: Some(canon.to_string_lossy().into_owned()),
            }],
            threads: vec![],
        });

        let backend = T3CoordinatorBackend::new(T3CoordinatorConfig {
            server_url: "http://127.0.0.1:18825".into(),
            token: None,
            explicit_thread_id: None,
            explicit_project_id: None,
            workspace_dir: Some(dir.clone()),
            coordinator_title: DEFAULT_COORDINATOR_TITLE.into(),
            state_file: dir.join("state.json"),
            model_selection: None,
            coalesce_ms: 0,
            verbose: false,
        });
        assert_eq!(
            backend.inner.resolve_target_project_id(&reg).unwrap(),
            "proj-user"
        );

        let miss = T3CoordinatorBackend::new(T3CoordinatorConfig {
            server_url: "http://127.0.0.1:18825".into(),
            token: None,
            explicit_thread_id: None,
            explicit_project_id: None,
            workspace_dir: Some(dir.join("missing-project")),
            coordinator_title: DEFAULT_COORDINATOR_TITLE.into(),
            state_file: dir.join("state.json"),
            model_selection: None,
            coalesce_ms: 0,
            verbose: false,
        });
        let err = miss
            .inner
            .resolve_target_project_id(&reg)
            .unwrap_err()
            .to_string();
        assert!(err.contains("t3 project add"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn exact_request_id_hydration_never_falls_back_and_enforces_160_char_cap() {
        let proj = json!({
            "turnItems": [
                {
                    "id": "ti-1",
                    "type": "approval_request",
                    "requestId": "req-safe",
                    "prompt": "ls -la",
                    "reason": "Inspect workspace"
                },
                {
                    "id": "ti-2",
                    "type": "approval_request",
                    "requestId": "req-long",
                    "prompt": "x".repeat(161)
                }
            ]
        });

        // Exact match succeeds and is voice-eligible.
        let ok = parse_hydrated_approval_from_projection(
            &proj,
            "thr-1",
            "Deploy Script",
            "web-app",
            "req-safe",
        );
        assert_eq!(ok.prompt, "ls -la");
        assert_eq!(ok.reason.as_deref(), Some("Inspect workspace"));
        assert!(ok.voice_eligible);

        // Mismatched requestId MUST NOT pick "req-safe" (first item) — falls back safely with voice_eligible=false.
        let miss = parse_hydrated_approval_from_projection(
            &proj,
            "thr-1",
            "Deploy Script",
            "web-app",
            "req-missing",
        );
        assert_ne!(miss.prompt, "ls -la");
        assert!(!miss.voice_eligible);

        // >160-char command keeps full prompt for UI card but sets voice_eligible=false.
        let long = parse_hydrated_approval_from_projection(
            &proj,
            "thr-1",
            "Deploy Script",
            "web-app",
            "req-long",
        );
        assert_eq!(long.prompt.len(), 161);
        assert!(!long.voice_eligible);
    }

    #[test]
    fn approval_wire_boundary_hard_bans_always_and_session_decisions() {
        assert_eq!(validate_approval_decision("accept").unwrap(), "accept");
        assert_eq!(validate_approval_decision("decline").unwrap(), "decline");
        assert!(validate_approval_decision("acceptAlways").is_err());
        assert!(validate_approval_decision("accept_always").is_err());
        assert!(validate_approval_decision("ACCEPTALWAYS").is_err());
        assert!(validate_approval_decision("acceptForSession").is_err());
        assert!(validate_approval_decision("accept_for_session").is_err());
        assert!(validate_approval_decision("ACCEPTFORSESSION").is_err());
    }

    #[test]
    fn pick_model_selection_prefers_default_and_skips_disabled_or_unavailable() {
        let with_default = json!({
            "settings": {
                "defaultModelSelection": {
                    "provider": "claude",
                    "model": "claude-sonnet-4",
                    "options": { "thinking": "low" }
                }
            },
            "providers": []
        });
        assert_eq!(
            pick_model_selection_from_server_config(&with_default).unwrap(),
            json!({
                "instanceId": "claude",
                "model": "claude-sonnet-4",
                "options": { "thinking": "low" }
            })
        );

        let providers_only = json!({
            "settings": {},
            "providers": [
                {
                    "instanceId": "disabled-one",
                    "enabled": false,
                    "availability": "available",
                    "models": [{ "slug": "bad-model", "isDefault": true }]
                },
                {
                    "instanceId": "unavail-one",
                    "enabled": true,
                    "availability": "unavailable",
                    "models": [{ "slug": "bad-model-2", "isDefault": true }]
                },
                {
                    "instanceId": "claudeAgent",
                    "enabled": true,
                    "status": "error",
                    "auth": { "status": "unauthenticated" },
                    "models": [{ "slug": "claude-opus-5-6", "isDefault": true }]
                },
                {
                    "instanceId": "opencode",
                    "enabled": true,
                    "status": "ready",
                    "auth": { "status": "authenticated" },
                    "models": [{ "slug": "opencode/big-pickle" }]
                },
                {
                    "instanceId": "antigravity",
                    "enabled": true,
                    "status": "ready",
                    "auth": { "status": "authenticated" },
                    "models": [
                        { "slug": "gemini-4-carbon" },
                        { "slug": "gemini-4-neon", "isDefault": true }
                    ]
                }
            ]
        });
        assert_eq!(
            pick_model_selection_from_server_config(&providers_only).unwrap(),
            json!({ "instanceId": "antigravity", "model": "gemini-4-neon" })
        );
    }

    #[test]
    fn partial_repo_identity_snapshot_never_clears_existing_threads() {
        let mut reg = SessionRegistry::new(0);
        let seq = AtomicU64::new(0);
        let full = json!({
            "kind": "snapshot",
            "snapshot": {
                "snapshotSequence": 10,
                "projects": [{ "id": "p1", "title": "Main" }],
                "threads": [
                    { "id": "t1", "projectId": "p1", "title": "Keep Me", "status": "idle" }
                ]
            }
        });
        assert!(matches!(
            apply_shell_item(&full, &mut reg, &seq, None),
            ShellItemAction::Snapshot { .. }
        ));
        assert_eq!(reg.threads.len(), 1);
        assert_eq!(reg.projects.len(), 1);

        let partial = json!({
            "kind": "snapshot",
            "resolvedRepositoryIdentityRoots": ["/tmp/repo"],
            "snapshot": {
                "snapshotSequence": 10,
                "projects": [{ "id": "p1", "title": "Main Updated" }],
                "threads": []
            }
        });
        assert!(matches!(
            apply_shell_item(&partial, &mut reg, &seq, None),
            ShellItemAction::None
        ));
        assert_eq!(reg.threads.len(), 1);
        assert_eq!(reg.projects["p1"].title, "Main Updated");
    }

    #[test]
    fn begin_turn_steer_accepts_delta_zero_before_accept_after_and_blocks_old_ids() {
        let mut f = ThreadStreamFilter::default();
        f.apply(
            &json!({
                "kind": "event",
                "sequence": 1,
                "event": { "type": "message.updated", "payload": { "id": "m-old", "role": "assistant", "text": "", "streaming": true } }
            }),
            false,
        );
        let gen1 = f.begin_turn(false, false);
        let gen2 = f.begin_turn(true, false);
        assert!(gen2 > gen1);
        assert!(!f.suppressed);

        // Old message delta is blocked immediately even before accept_after.
        assert_eq!(
            f.apply(
                &json!({
                    "kind": "text-delta",
                    "sequence": 2,
                    "target": "message",
                    "id": "m-old",
                    "offset": 0,
                    "chunk": "old"
                }),
                false
            ),
            ThreadFilterEvent::None
        );

        // New steered message offset-0 delta arriving BEFORE dispatchCommand Exit must be accepted.
        f.apply(
            &json!({
                "kind": "event",
                "sequence": 3,
                "event": { "type": "message.updated", "payload": { "id": "m-steer", "role": "assistant", "text": "", "streaming": true } }
            }),
            false,
        );
        assert_eq!(
            f.apply(
                &json!({
                    "kind": "text-delta",
                    "sequence": 4,
                    "target": "message",
                    "id": "m-steer",
                    "phase": "final_answer",
                    "offset": 0,
                    "chunk": "Fast "
                }),
                false
            ),
            ThreadFilterEvent::SpeakDelta {
                phase: "final_answer".into(),
                chunk: "Fast ".into(),
                done: false
            }
        );
        // accept_after(2) must not clear accumulated current_turn_text.
        f.accept_after(2);
        assert_eq!(
            f.apply(
                &json!({
                    "kind": "text-delta",
                    "sequence": 5,
                    "target": "message",
                    "id": "m-steer",
                    "phase": "final_answer",
                    "offset": 5,
                    "chunk": "reply.",
                    "done": true
                }),
                false
            ),
            ThreadFilterEvent::SpeakDelta {
                phase: "final_answer".into(),
                chunk: "reply.".into(),
                done: true
            }
        );
        assert_eq!(
            f.apply(
                &json!({
                    "kind": "event",
                    "sequence": 6,
                    "event": { "type": "run.updated", "payload": { "id": "run-1", "status": "completed" } }
                }),
                false
            ),
            ThreadFilterEvent::RunEnded {
                status: "completed".into(),
                full_text: "Fast reply.".into()
            }
        );
    }

    #[test]
    fn unwrapped_projection_parses_approval_directly() {
        let raw_exit_value = json!({
            "turnItems": [
                {
                    "id": "ti-1",
                    "type": "approval_request",
                    "requestId": "req-direct",
                    "prompt": "cargo test"
                }
            ]
        });
        let proj = raw_exit_value
            .get("projection")
            .cloned()
            .unwrap_or(raw_exit_value);
        let appr =
            parse_hydrated_approval_from_projection(&proj, "thr-1", "Build", "pace", "req-direct");
        assert_eq!(appr.prompt, "cargo test");
        assert!(appr.voice_eligible);
    }

    #[test]
    fn message_updated_finalizes_streamed_pre_tool_message_with_done_delta() {
        let mut f = ThreadStreamFilter::default();
        f.apply(
            &json!({
                "kind": "event",
                "sequence": 1,
                "event": {
                    "type": "message.updated",
                    "payload": { "id": "m-prog", "role": "assistant", "text": "", "streaming": true }
                }
            }),
            false,
        );
        assert_eq!(
            f.apply(
                &json!({
                    "kind": "text-delta",
                    "sequence": 2,
                    "target": "message",
                    "id": "m-prog",
                    "offset": 0,
                    "chunk": "Checking your Skydive thread now.",
                    "done": false
                }),
                false
            ),
            ThreadFilterEvent::SpeakDelta {
                phase: "final_answer".into(),
                chunk: "Checking your Skydive thread now.".into(),
                done: false
            }
        );
        assert_eq!(
            f.apply(
                &json!({
                    "kind": "event",
                    "sequence": 3,
                    "event": {
                        "type": "message.updated",
                        "payload": {
                            "id": "m-prog",
                            "role": "assistant",
                            "text": "Checking your Skydive thread now.",
                            "streaming": false
                        }
                    }
                }),
                false
            ),
            ThreadFilterEvent::SpeakDelta {
                phase: "final_answer".into(),
                chunk: String::new(),
                done: true
            }
        );
        // Repeated finalization must be deduped.
        assert_eq!(
            f.apply(
                &json!({
                    "kind": "event",
                    "sequence": 4,
                    "event": {
                        "type": "message.updated",
                        "payload": {
                            "id": "m-prog",
                            "role": "assistant",
                            "text": "Checking your Skydive thread now.",
                            "streaming": false
                        }
                    }
                }),
                false
            ),
            ThreadFilterEvent::None
        );
    }

    #[tokio::test]
    async fn t3_backend_auto_reconnects_after_server_restart_without_orphans() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let ws_conn_count = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let launch_count = Arc::new(std::sync::atomic::AtomicUsize::new(0));

        let ws_c = ws_conn_count.clone();
        let launch_c = launch_count.clone();
        let server = tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                let mut peek = [0u8; 4];
                if stream.peek(&mut peek).await.unwrap_or(0) < 4 {
                    continue;
                }
                if &peek == b"POST" {
                    let mut buf = [0u8; 1024];
                    let _ = stream.read(&mut buf).await;
                    let _ = stream
                        .write_all(
                            b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                        )
                        .await;
                    continue;
                }
                let conn_idx = ws_c.fetch_add(1, Ordering::SeqCst) + 1;
                let launch_t = launch_c.clone();
                tokio::spawn(async move {
                    let Ok(mut ws) = tokio_tungstenite::accept_async(stream).await else {
                        return;
                    };
                    let mut thread_req_id = String::new();
                    let mut subscribed_thread = false;
                    while let Some(Ok(msg)) = ws.next().await {
                        let Message::Text(txt) = msg else { continue };
                        let Ok(req) = serde_json::from_str::<Value>(&txt) else {
                            continue;
                        };
                        if req.get("_tag").and_then(Value::as_str) != Some("Request") {
                            continue;
                        }
                        let rid = req["id"].as_str().unwrap_or("").to_string();
                        match req["tag"].as_str().unwrap_or("") {
                            "orchestration.subscribeShell" => {
                                let chunk = json!({
                                    "_tag": "Chunk",
                                    "requestId": rid,
                                    "values": [
                                        {
                                            "kind": "snapshot",
                                            "snapshot": {
                                                "snapshotSequence": 1,
                                                "projects": [{ "id": "proj-1", "title": "No project" }],
                                                "threads": [{
                                                    "id": "thr-coord-1",
                                                    "projectId": "proj-1",
                                                    "title": "PACE Voice",
                                                    "status": "idle",
                                                    "updatedAt": "2026-12-25T00:00:00Z"
                                                }]
                                            }
                                        },
                                        { "kind": "synchronized" }
                                    ]
                                });
                                let _ = ws.send(Message::Text(chunk.to_string().into())).await;
                            }
                            "orchestration.subscribeThread" => {
                                thread_req_id = rid.clone();
                                let chunk = json!({
                                    "_tag": "Chunk",
                                    "requestId": rid,
                                    "values": [
                                        {
                                            "kind": "snapshot",
                                            "snapshotSequence": 1,
                                            "projection": { "messages": [] }
                                        },
                                        { "kind": "synchronized" }
                                    ]
                                });
                                let _ = ws.send(Message::Text(chunk.to_string().into())).await;
                                subscribed_thread = true;
                                if conn_idx == 1 {
                                    // Simulate abrupt T3 Code restart/crash right after sync.
                                    tokio::time::sleep(Duration::from_millis(50)).await;
                                    let _ = ws.close(None).await;
                                    break;
                                }
                            }
                            "orchestration.launchThread" => {
                                launch_t.fetch_add(1, Ordering::SeqCst);
                            }
                            "orchestration.dispatchCommand" if subscribed_thread => {
                                let exit = json!({
                                    "_tag": "Exit",
                                    "requestId": rid,
                                    "exit": { "_tag": "Success", "value": { "sequence": 10 } }
                                });
                                let _ = ws.send(Message::Text(exit.to_string().into())).await;
                                let chunk = json!({
                                    "_tag": "Chunk",
                                    "requestId": thread_req_id,
                                    "values": [
                                        {
                                            "kind": "event",
                                            "sequence": 11,
                                            "event": {
                                                "type": "message.updated",
                                                "payload": { "id": "m-re", "role": "assistant", "text": "", "streaming": true }
                                            }
                                        },
                                        {
                                            "kind": "text-delta",
                                            "sequence": 12,
                                            "target": "message",
                                            "id": "m-re",
                                            "phase": "final_answer",
                                            "offset": 0,
                                            "chunk": "Reconnected and ready.",
                                            "done": true
                                        },
                                        {
                                            "kind": "event",
                                            "sequence": 13,
                                            "event": {
                                                "type": "run.updated",
                                                "payload": { "id": "run-re", "status": "completed" }
                                            }
                                        }
                                    ]
                                });
                                let _ = ws.send(Message::Text(chunk.to_string().into())).await;
                            }
                            _ => {}
                        }
                    }
                });
            }
        });

        let state_file =
            std::env::temp_dir().join(format!("pace-t3-reconnect-{}.json", Uuid::new_v4()));
        let backend = T3CoordinatorBackend::new_with_reconnect_delay(
            T3CoordinatorConfig {
                server_url: format!("http://{addr}"),
                token: None,
                explicit_thread_id: None,
                explicit_project_id: None,
                workspace_dir: None,
                coordinator_title: DEFAULT_COORDINATOR_TITLE.to_string(),
                state_file: state_file.clone(),
                model_selection: None,
                coalesce_ms: 200,
                verbose: false,
            },
            Duration::from_millis(50),
        );

        let mut ev_rx = backend.subscribe_events();
        backend.connect().await.unwrap();
        assert_eq!(
            backend.coordinator_thread_id().await.as_deref(),
            Some("thr-coord-1")
        );

        // Wait for automatic reconnect (connection #2) without calling connect() again.
        tokio::time::timeout(Duration::from_secs(3), async {
            while ws_conn_count.load(Ordering::SeqCst) < 2 {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("expected T3CoordinatorBackend to auto-reconnect");

        let expected_gen = backend
            .send_turn("ping", TurnOptions::default())
            .await
            .unwrap();
        let mut got_text = String::new();
        let mut got_complete = false;
        tokio::time::timeout(Duration::from_secs(3), async {
            while let Ok(ev) = ev_rx.recv().await {
                match ev {
                    ConversationEvent::TextDelta {
                        turn_gen, chunk, ..
                    } if turn_gen == expected_gen => got_text.push_str(&chunk),
                    ConversationEvent::TurnComplete { turn_gen, .. }
                        if turn_gen == expected_gen =>
                    {
                        got_complete = true;
                        break;
                    }
                    _ => {}
                }
            }
        })
        .await
        .expect("timed out waiting for reply after reconnect");

        assert_eq!(got_text, "Reconnected and ready.");
        assert!(got_complete);
        assert_eq!(
            backend.coordinator_thread_id().await.as_deref(),
            Some("thr-coord-1")
        );
        assert_eq!(launch_count.load(Ordering::SeqCst), 0);

        backend.disconnect().await.unwrap();
        tokio::time::sleep(Duration::from_millis(150)).await;
        assert_eq!(ws_conn_count.load(Ordering::SeqCst), 2);
        server.abort();
        let _ = fs::remove_file(&state_file);
    }

    #[tokio::test]
    async fn t3_backend_suppresses_proactive_burst_while_background_work_runs_or_thread_resumes() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (push_tx, push_rx) = mpsc::unbounded_channel::<Value>();
        let push_rx = Arc::new(Mutex::new(Some(push_rx)));

        let push_rx_s = push_rx.clone();
        let server = tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                let mut peek = [0u8; 4];
                if stream.peek(&mut peek).await.unwrap_or(0) < 4 {
                    continue;
                }
                if &peek == b"POST" {
                    let mut buf = [0u8; 1024];
                    let _ = stream.read(&mut buf).await;
                    let _ = stream
                        .write_all(
                            b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                        )
                        .await;
                    continue;
                }
                let push_rx_conn = push_rx_s.lock().await.take();
                tokio::spawn(async move {
                    let Ok(mut ws) = tokio_tungstenite::accept_async(stream).await else {
                        return;
                    };
                    let mut shell_req_id = String::new();
                    let mut push_rx = push_rx_conn;
                    loop {
                        tokio::select! {
                            maybe_msg = ws.next() => {
                                let Some(Ok(msg)) = maybe_msg else { break };
                                let Message::Text(txt) = msg else { continue };
                                let Ok(req) = serde_json::from_str::<Value>(&txt) else {
                                    continue;
                                };
                                if req.get("_tag").and_then(Value::as_str) != Some("Request") {
                                    continue;
                                }
                                let rid = req["id"].as_str().unwrap_or("").to_string();
                                match req["tag"].as_str().unwrap_or("") {
                                    "orchestration.subscribeShell" => {
                                        shell_req_id = rid.clone();
                                        let chunk = json!({
                                            "_tag": "Chunk",
                                            "requestId": rid,
                                            "values": [
                                                {
                                                    "kind": "snapshot",
                                                    "snapshot": {
                                                        "snapshotSequence": 1,
                                                        "projects": [{ "id": "proj-1", "title": "web-app" }],
                                                        "threads": [
                                                            {
                                                                "id": "thr-coord",
                                                                "projectId": "proj-1",
                                                                "title": "PACE Voice",
                                                                "status": "idle",
                                                                "updatedAt": "2026-12-27T00:00:00Z"
                                                            },
                                                            {
                                                                "id": "thr-bg",
                                                                "projectId": "proj-1",
                                                                "title": "Background Worker",
                                                                "status": "running",
                                                                "updatedAt": "2026-12-27T00:00:01Z"
                                                            },
                                                            {
                                                                "id": "thr-done",
                                                                "projectId": "proj-1",
                                                                "title": "Done Worker",
                                                                "status": "running",
                                                                "updatedAt": "2026-12-27T00:00:02Z"
                                                            },
                                                            {
                                                                "id": "thr-resume",
                                                                "projectId": "proj-1",
                                                                "title": "Resume Worker",
                                                                "status": "running",
                                                                "updatedAt": "2026-12-27T00:00:03Z"
                                                            },
                                                            {
                                                                "id": "thr-sub",
                                                                "projectId": "proj-1",
                                                                "title": "Subagent Worker",
                                                                "status": "running",
                                                                "parentThreadId": "thr-done",
                                                                "relationshipToParent": "subagent",
                                                                "updatedAt": "2026-12-27T00:00:04Z"
                                                            }
                                                        ]
                                                    }
                                                },
                                                { "kind": "synchronized" }
                                            ]
                                        });
                                        let _ = ws.send(Message::Text(chunk.to_string().into())).await;
                                    }
                                    "orchestration.subscribeThread" => {
                                        let chunk = json!({
                                            "_tag": "Chunk",
                                            "requestId": rid,
                                            "values": [
                                                {
                                                    "kind": "snapshot",
                                                    "snapshotSequence": 1,
                                                    "projection": { "messages": [] }
                                                },
                                                { "kind": "synchronized" }
                                            ]
                                        });
                                        let _ = ws.send(Message::Text(chunk.to_string().into())).await;
                                    }
                                    "orchestration.getThreadProjection" => {
                                        let tid = req["payload"]["threadId"].as_str().unwrap_or("");
                                        let turn_items = match tid {
                                            "thr-bg" => json!([
                                                {
                                                    "id": "ti-cmd-bg",
                                                    "type": "command_execution",
                                                    "status": "running"
                                                },
                                                {
                                                    "id": "ti-todo-bg",
                                                    "type": "todo_list",
                                                    "status": "running"
                                                }
                                            ]),
                                            "thr-done" => json!([
                                                {
                                                    "id": "ti-cmd-done",
                                                    "type": "command_execution",
                                                    "status": "completed"
                                                },
                                                {
                                                    "id": "ti-todo-done",
                                                    "type": "todo_list",
                                                    "status": "running"
                                                }
                                            ]),
                                            _ => json!([]),
                                        };
                                        let exit = json!({
                                            "_tag": "Exit",
                                            "requestId": rid,
                                            "exit": {
                                                "_tag": "Success",
                                                "value": {
                                                    "projection": {
                                                        "turnItems": turn_items
                                                    }
                                                }
                                            }
                                        });
                                        let _ = ws.send(Message::Text(exit.to_string().into())).await;
                                    }
                                    _ => {}
                                }
                            }
                            maybe_ev = async {
                                match push_rx.as_mut() {
                                    Some(rx) => rx.recv().await,
                                    None => std::future::pending().await,
                                }
                            }, if !shell_req_id.is_empty() => {
                                let Some(ev) = maybe_ev else {
                                    push_rx = None;
                                    continue;
                                };
                                let chunk = json!({
                                    "_tag": "Chunk",
                                    "requestId": shell_req_id,
                                    "values": [ev]
                                });
                                let _ = ws.send(Message::Text(chunk.to_string().into())).await;
                            }
                        }
                    }
                });
            }
        });

        let state_file =
            std::env::temp_dir().join(format!("pace-t3-burst-suppress-{}.json", Uuid::new_v4()));
        let backend = T3CoordinatorBackend::new_with_reconnect_delay(
            T3CoordinatorConfig {
                server_url: format!("http://{addr}"),
                token: None,
                explicit_thread_id: None,
                explicit_project_id: None,
                workspace_dir: None,
                coordinator_title: DEFAULT_COORDINATOR_TITLE.to_string(),
                state_file: state_file.clone(),
                model_selection: None,
                coalesce_ms: 150,
                verbose: false,
            },
            Duration::from_millis(50),
        );

        let mut ev_rx = backend.subscribe_events();
        backend.connect().await.unwrap();
        assert_eq!(
            backend.coordinator_thread_id().await.as_deref(),
            Some("thr-coord")
        );

        // Case 1: thr-bg (active command_execution in projection), thr-sub (subagent),
        // and thr-resume (brief completed then back to running 30 ms later) must all be suppressed.
        push_tx
            .send(json!({
                "kind": "thread.updated",
                "sequence": 2,
                "thread": {
                    "id": "thr-bg",
                    "projectId": "proj-1",
                    "title": "Background Worker",
                    "status": "completed"
                }
            }))
            .unwrap();
        push_tx
            .send(json!({
                "kind": "thread.updated",
                "sequence": 3,
                "thread": {
                    "id": "thr-sub",
                    "projectId": "proj-1",
                    "title": "Subagent Worker",
                    "status": "completed",
                    "parentThreadId": "thr-done",
                    "relationshipToParent": "subagent"
                }
            }))
            .unwrap();
        push_tx
            .send(json!({
                "kind": "thread.updated",
                "sequence": 4,
                "thread": {
                    "id": "thr-resume",
                    "projectId": "proj-1",
                    "title": "Resume Worker",
                    "status": "completed"
                }
            }))
            .unwrap();
        tokio::time::sleep(Duration::from_millis(30)).await;
        push_tx
            .send(json!({
                "kind": "thread.updated",
                "sequence": 5,
                "thread": {
                    "id": "thr-resume",
                    "projectId": "proj-1",
                    "title": "Resume Worker",
                    "status": "running"
                }
            }))
            .unwrap();

        let unexpected_burst = tokio::time::timeout(Duration::from_millis(400), async {
            while let Ok(ev) = ev_rx.recv().await {
                if let ConversationEvent::ProactiveBurst { summary, count, .. } = ev {
                    return Some((summary, count));
                }
            }
            None
        })
        .await;
        assert!(
            unexpected_burst.is_err(),
            "expected no ProactiveBurst in Case 1, got: {:?}",
            unexpected_burst.ok()
        );

        // Case 2: thr-done completes cleanly (only a historical running todo_list in projection).
        push_tx
            .send(json!({
                "kind": "thread.updated",
                "sequence": 6,
                "thread": {
                    "id": "thr-done",
                    "projectId": "proj-1",
                    "title": "Done Worker",
                    "status": "completed"
                }
            }))
            .unwrap();

        let burst = tokio::time::timeout(Duration::from_secs(3), async {
            while let Ok(ev) = ev_rx.recv().await {
                if let ConversationEvent::ProactiveBurst { summary, count, .. } = ev {
                    return Some((summary, count));
                }
            }
            None
        })
        .await
        .expect("timed out waiting for Done Worker ProactiveBurst")
        .expect("event channel closed before Done Worker ProactiveBurst");

        assert_eq!(burst.1, 1);
        assert!(
            burst.0.contains("Done Worker"),
            "expected burst summary to mention Done Worker, got: {}",
            burst.0
        );

        backend.disconnect().await.unwrap();
        server.abort();
        let _ = fs::remove_file(&state_file);
    }

    #[test]
    fn projection_shows_active_work_detects_live_work_and_ignores_historical_todos() {
        assert!(projection_shows_active_work(&json!({
            "turnItems": [
                { "id": "ti-1", "type": "command_execution", "status": "running" }
            ]
        })));

        assert!(!projection_shows_active_work(&json!({
            "thread": { "status": "completed", "pendingBackgroundTasks": [] },
            "runs": [{ "id": "r1", "status": "completed" }],
            "runtimeRequests": [{ "id": "req-1", "status": "resolved" }],
            "turnItems": [
                { "id": "ti-1", "type": "command_execution", "status": "completed" },
                { "id": "ti-2", "type": "todo_list", "status": "running" },
                { "id": "ti-3", "type": "plan", "status": "in_progress" },
                { "id": "ti-4", "type": "proposed_plan", "streaming": true }
            ]
        })));

        assert!(projection_shows_active_work(&json!({
            "runtimeRequests": [{ "id": "req-open", "status": "pending" }]
        })));
        assert!(projection_shows_active_work(&json!({
            "runtimeRequests": [{ "id": "req-nostatus" }]
        })));

        assert!(projection_shows_active_work(&json!({
            "runs": [{ "id": "r-active", "status": "running" }]
        })));

        assert!(projection_shows_active_work(&json!({
            "thread": {
                "status": "completed",
                "pendingBackgroundTasks": [{ "id": "bg-1" }]
            }
        })));
    }

    #[test]
    fn thread_patched_updates_pending_background_tasks_and_active_run_id() {
        let mut reg = SessionRegistry::new(0);
        let seq = AtomicU64::new(0);
        apply_shell_item(
            &json!({
                "kind": "snapshot",
                "snapshot": {
                    "snapshotSequence": 1,
                    "projects": [{ "id": "p1", "title": "web-app" }],
                    "threads": [{
                        "id": "t1",
                        "projectId": "p1",
                        "title": "Build",
                        "status": "running",
                        "activeRunId": "run-1",
                        "pendingBackgroundTasks": [{ "id": "task-1" }]
                    }]
                }
            }),
            &mut reg,
            &seq,
            None,
        );
        assert!(reg.threads["t1"].has_pending_activity());

        apply_shell_item(
            &json!({
                "kind": "thread.patched",
                "sequence": 2,
                "threadId": "t1",
                "patch": {
                    "status": "completed",
                    "activeRunId": null
                }
            }),
            &mut reg,
            &seq,
            None,
        );
        assert_eq!(reg.threads["t1"].active_run_id, None);
        assert_eq!(reg.threads["t1"].pending_background_tasks.len(), 1);
        assert!(reg.threads["t1"].has_pending_activity());
        assert!(reg.flush_burst_announcement().is_none());

        apply_shell_item(
            &json!({
                "kind": "thread.patched",
                "sequence": 3,
                "threadId": "t1",
                "patch": {
                    "pendingBackgroundTasks": [],
                    "activeRunId": "run-2"
                }
            }),
            &mut reg,
            &seq,
            None,
        );
        assert_eq!(reg.threads["t1"].active_run_id.as_deref(), Some("run-2"));
        assert!(reg.threads["t1"].pending_background_tasks.is_empty());
        assert!(reg.threads["t1"].has_pending_activity());
        assert!(reg.flush_burst_announcement().is_none());
    }

    #[tokio::test]
    async fn t3_backend_connect_updates_existing_thread_model_selection() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let received_selection: Arc<Mutex<Option<Value>>> = Arc::new(Mutex::new(None));
        let received_sel_c = received_selection.clone();

        let server = tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                let mut peek = [0u8; 4];
                if stream.peek(&mut peek).await.unwrap_or(0) < 4 {
                    continue;
                }
                if &peek == b"POST" {
                    let mut buf = [0u8; 1024];
                    let _ = stream.read(&mut buf).await;
                    let _ = stream
                        .write_all(
                            b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                        )
                        .await;
                    continue;
                }
                let rec = received_sel_c.clone();
                tokio::spawn(async move {
                    let Ok(mut ws) = tokio_tungstenite::accept_async(stream).await else {
                        return;
                    };
                    while let Some(Ok(msg)) = ws.next().await {
                        let Message::Text(txt) = msg else { continue };
                        let Ok(req) = serde_json::from_str::<Value>(&txt) else {
                            continue;
                        };
                        if req.get("_tag").and_then(Value::as_str) != Some("Request") {
                            continue;
                        }
                        let rid = req["id"].as_str().unwrap_or("").to_string();
                        match req["tag"].as_str().unwrap_or("") {
                            "orchestration.subscribeShell" => {
                                let chunk = json!({
                                    "_tag": "Chunk",
                                    "requestId": rid,
                                    "values": [
                                        {
                                            "kind": "snapshot",
                                            "snapshot": {
                                                "snapshotSequence": 1,
                                                "projects": [{ "id": "proj-1", "title": "pace" }],
                                                "threads": [{
                                                    "id": "thr-existing",
                                                    "projectId": "proj-1",
                                                    "title": "PACE Voice",
                                                    "status": "idle",
                                                    "updatedAt": "2026-12-27T00:00:00Z",
                                                    "modelSelection": {
                                                        "instanceId": "antigravity",
                                                        "model": "gemini-4-neon",
                                                        "options": { "thought_level": "low" }
                                                    }
                                                }]
                                            }
                                        },
                                        { "kind": "synchronized" }
                                    ]
                                });
                                let _ = ws.send(Message::Text(chunk.to_string().into())).await;
                            }
                            "orchestration.subscribeThread" => {
                                let chunk = json!({
                                    "_tag": "Chunk",
                                    "requestId": rid,
                                    "values": [
                                        {
                                            "kind": "snapshot",
                                            "snapshotSequence": 1,
                                            "projection": { "messages": [] }
                                        },
                                        { "kind": "synchronized" }
                                    ]
                                });
                                let _ = ws.send(Message::Text(chunk.to_string().into())).await;
                            }
                            "orchestration.dispatchCommand" => {
                                if req["payload"]["type"].as_str()
                                    == Some("thread.model-selection.set")
                                {
                                    *rec.lock().await =
                                        req["payload"].get("modelSelection").cloned();
                                }
                                let exit = json!({
                                    "_tag": "Exit",
                                    "requestId": rid,
                                    "exit": { "_tag": "Success", "value": { "sequence": 2 } }
                                });
                                let _ = ws.send(Message::Text(exit.to_string().into())).await;
                            }
                            _ => {}
                        }
                    }
                });
            }
        });

        let state_file = std::env::temp_dir().join(format!(
            "pace-t3-model-sel-test-{}.json",
            Uuid::new_v4().simple()
        ));
        let desired = json!({
            "instanceId": "antigravity",
            "model": "gemini-4-neon",
            "options": { "thought_level": "high" }
        });
        let backend = T3CoordinatorBackend::new(T3CoordinatorConfig {
            server_url: format!("http://{addr}"),
            token: None,
            explicit_thread_id: None,
            explicit_project_id: Some("proj-1".to_string()),
            workspace_dir: None,
            coordinator_title: DEFAULT_COORDINATOR_TITLE.to_string(),
            state_file: state_file.clone(),
            model_selection: Some(desired.clone()),
            coalesce_ms: 50,
            verbose: false,
        });

        backend.connect().await.unwrap();
        let got = received_selection.lock().await.clone();
        assert_eq!(
            got,
            Some(desired),
            "reconnecting existing thread must dispatch thread.model-selection.set with requested thought_level"
        );

        let _ = backend.disconnect().await;
        server.abort();
        let _ = fs::remove_file(state_file);
    }

    #[test]
    fn is_loopback_url_distinguishes_local_and_remote_hosts() {
        assert!(is_loopback_url("http://127.0.0.1:3773"));
        assert!(is_loopback_url("http://localhost:3773"));
        assert!(is_loopback_url("https://[::1]:3773/api"));
        assert!(!is_loopback_url("http://100.101.114.9:3773"));
        assert!(!is_loopback_url("https://t3.example.com"));
    }

    #[test]
    fn extract_catalog_models_orders_compact_providers_first_and_caps_aggregators() {
        let mut big_models = Vec::new();
        for i in 0..30 {
            big_models.push(json!({
                "slug": format!("opencode/model-{i}"),
                "name": format!("Model {i}"),
                "isDefault": i == 25,
                "capabilities": {
                    "optionDescriptors": [{
                        "id": "variant",
                        "label": "Reasoning",
                        "type": "select",
                        "options": [
                            { "id": "low", "label": "Low" },
                            { "id": "high", "label": "High", "isDefault": true }
                        ]
                    }]
                }
            }));
        }
        let server_cfg = json!({
            "providers": [
                {
                    "instanceId": "opencode",
                    "label": "OpenCode",
                    "enabled": true,
                    "status": "ready",
                    "auth": { "status": "authenticated" },
                    "models": big_models
                },
                {
                    "instanceId": "antigravity",
                    "label": "Antigravity",
                    "enabled": true,
                    "status": "ready",
                    "auth": { "status": "authenticated" },
                    "models": [{
                        "slug": "gemini-4-neon",
                        "name": "Gemini Neon",
                        "isDefault": true,
                        "capabilities": {
                            "optionDescriptors": [{
                                "id": "thought_level",
                                "label": "Thinking Level",
                                "type": "select",
                                "currentValue": "high",
                                "role": "reasoning",
                                "options": [
                                    { "id": "low", "label": "Low" },
                                    { "id": "medium", "label": "Medium" },
                                    { "id": "high", "label": "High" },
                                    { "id": "xhigh", "label": "Extra" }
                                ]
                            }]
                        }
                    }]
                }
            ]
        });

        let selected = json!({ "instanceId": "opencode", "model": "opencode/model-29" });
        let models = extract_catalog_models(&server_cfg, Some(&selected));
        assert_eq!(models[0]["provider_instance_id"], "antigravity");
        assert_eq!(models[0]["id"], "gemini-4-neon");
        assert_eq!(models[0]["reasoning_option"]["id"], "thought_level");
        assert_eq!(models[0]["reasoning_option"]["default_value"], "high");

        let opencode_models: Vec<&Value> = models
            .iter()
            .filter(|m| m["provider_instance_id"] == "opencode")
            .collect();
        assert_eq!(opencode_models.len(), 8);
        assert!(
            opencode_models
                .iter()
                .any(|m| m["id"] == "opencode/model-29")
        );
        assert!(
            opencode_models
                .iter()
                .any(|m| m["id"] == "opencode/model-25")
        );
    }
}
