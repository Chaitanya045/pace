use crate::backend::{AgentBackend, LaunchThreadParams, Project, ShellEvent, ThreadInfo};
use crate::registry::{validate_branch_name, validate_id};
use anyhow::{Context, Result, anyhow, bail};
use async_trait::async_trait;
use futures_util::{SinkExt, StreamExt};
use reqwest::Client;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use tokio::process::Command;
use tokio::sync::{Mutex, broadcast, mpsc, oneshot};
use tokio_tungstenite::connect_async;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;

/// Dual T3 Code backend: WebSocket Effect RPC primary (with one-time `wsTicket`)
/// plus execve `t3` CLI fallback resolving the running daemon version safely.
pub struct T3CodeDualBackend {
    base_url: String,
    token: Option<String>,
    cli_path: Option<PathBuf>,
    ws_tx: Mutex<Option<mpsc::UnboundedSender<String>>>,
    ws_connected: AtomicBool,
    pending: Arc<Mutex<HashMap<String, oneshot::Sender<Value>>>>,
    events_tx: broadcast::Sender<ShellEvent>,
    threads_cache: Arc<Mutex<HashMap<String, ThreadInfo>>>,
    next_id: AtomicU64,
}

impl T3CodeDualBackend {
    pub fn new(base_url: String, token: Option<String>, cli_path: Option<PathBuf>) -> Arc<Self> {
        let (events_tx, _) = broadcast::channel::<ShellEvent>(256);
        Arc::new(Self {
            base_url: base_url.trim_end_matches('/').to_string(),
            token,
            cli_path,
            ws_tx: Mutex::new(None),
            ws_connected: AtomicBool::new(false),
            pending: Arc::new(Mutex::new(HashMap::new())),
            events_tx,
            threads_cache: Arc::new(Mutex::new(HashMap::new())),
            next_id: AtomicU64::new(1),
        })
    }

    pub async fn connect_ws(self: &Arc<Self>) -> Result<()> {
        let http = Client::builder()
            .timeout(std::time::Duration::from_secs(5))
            .build()?;

        let mut ticket: Option<String> = None;
        let mut ticket_req = http.post(format!("{}/api/auth/websocket-ticket/rpc", self.base_url));
        if let Some(tok) = &self.token {
            ticket_req = ticket_req.bearer_auth(tok);
        }
        if let Ok(resp) = ticket_req.send().await
            && resp.status().is_success()
            && let Ok(body) = resp.json::<Value>().await
        {
            ticket = body["ticket"].as_str().map(|s| s.to_string());
        }

        let ws_base = self
            .base_url
            .replace("http://", "ws://")
            .replace("https://", "wss://");
        let ws_url = match &ticket {
            Some(t) => format!("{ws_base}/ws?wsTicket={t}"),
            None => format!("{ws_base}/ws"),
        };

        let mut req = ws_url.as_str().into_client_request()?;
        if let Some(tok) = &self.token {
            req.headers_mut()
                .insert("Authorization", format!("Bearer {tok}").parse()?);
        }

        let ws_redacted = format!("{ws_base}/ws");
        let (ws_stream, _) = connect_async(req)
            .await
            .with_context(|| format!("Failed to connect T3 Code WS at {ws_redacted}"))?;
        let (mut write, mut read) = ws_stream.split();

        let (tx_ws, mut rx_ws) = mpsc::unbounded_channel::<String>();
        *self.ws_tx.lock().await = Some(tx_ws);
        self.ws_connected.store(true, Ordering::SeqCst);

        let self_w = self.clone();
        tokio::spawn(async move {
            while let Some(txt) = rx_ws.recv().await {
                if write.send(Message::Text(txt.into())).await.is_err() {
                    break;
                }
            }
            self_w.ws_connected.store(false, Ordering::SeqCst);
        });

        let pending_r = self.pending.clone();
        let events_r = self.events_tx.clone();
        let threads_r = self.threads_cache.clone();
        let self_r = self.clone();
        tokio::spawn(async move {
            while let Some(Ok(msg)) = read.next().await {
                let Message::Text(text) = msg else {
                    continue;
                };
                let Ok(v) = serde_json::from_str::<Value>(&text) else {
                    continue;
                };
                match v.get("_tag").and_then(|t| t.as_str()) {
                    Some("Exit") => {
                        if let Some(rid) = v.get("requestId").and_then(|r| r.as_str())
                            && let Some(tx) = pending_r.lock().await.remove(rid)
                        {
                            let _ = tx.send(v);
                        }
                    }
                    Some("Chunk") => {
                        if let Some(vals) = v.get("values").and_then(|x| x.as_array()) {
                            for ev in vals {
                                let ev_type = ev.get("type").and_then(|t| t.as_str()).unwrap_or("");
                                match ev_type {
                                    "snapshot" => {
                                        let projects: Vec<Project> = serde_json::from_value(
                                            ev.get("projects").cloned().unwrap_or(json!([])),
                                        )
                                        .unwrap_or_default();
                                        let threads: Vec<ThreadInfo> = serde_json::from_value(
                                            ev.get("threads").cloned().unwrap_or(json!([])),
                                        )
                                        .unwrap_or_default();
                                        {
                                            let mut tc = threads_r.lock().await;
                                            tc.clear();
                                            for t in &threads {
                                                tc.insert(t.id.clone(), t.clone());
                                            }
                                        }
                                        let _ = events_r
                                            .send(ShellEvent::Snapshot { projects, threads });
                                    }
                                    "thread.updated" => {
                                        if let Some(tv) = ev.get("thread")
                                            && let Ok(thr) =
                                                serde_json::from_value::<ThreadInfo>(tv.clone())
                                        {
                                            threads_r
                                                .lock()
                                                .await
                                                .insert(thr.id.clone(), thr.clone());
                                            let _ = events_r.send(ShellEvent::ThreadUpdated {
                                                thread: Box::new(thr),
                                            });
                                        }
                                    }
                                    "thread.snapshot" => {
                                        if let Some(rid) =
                                            v.get("requestId").and_then(|r| r.as_str())
                                            && let Some(tx) = pending_r.lock().await.remove(rid)
                                        {
                                            let _ = tx.send(ev.clone());
                                        }
                                    }
                                    _ => {}
                                }
                            }
                        }
                    }
                    _ => {}
                }
            }
            self_r.ws_connected.store(false, Ordering::SeqCst);
        });

        Ok(())
    }

    pub fn subscribe_events(&self) -> broadcast::Receiver<ShellEvent> {
        self.events_tx.subscribe()
    }

    fn alloc_id(&self) -> String {
        self.next_id.fetch_add(1, Ordering::Relaxed).to_string()
    }

    pub async fn subscribe_shell(&self) -> Result<(Vec<Project>, Vec<ThreadInfo>)> {
        let mut rx = self.events_tx.subscribe();
        let req_id = self.alloc_id();
        self.send_ws(&json!({
            "_tag": "Request",
            "id": req_id,
            "tag": "orchestration.subscribeShell",
            "payload": {}
        }))
        .await?;

        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            let ev = tokio::time::timeout_at(deadline, rx.recv()).await??;
            if let ShellEvent::Snapshot { projects, threads } = ev {
                return Ok((projects, threads));
            }
        }
    }

    pub async fn subscribe_thread(&self, thread_id: &str) -> Result<Value> {
        let safe_id = validate_id("threadId", thread_id)?;
        let req_id = self.alloc_id();
        let (tx, rx) = oneshot::channel();
        self.pending.lock().await.insert(req_id.clone(), tx);
        self.send_ws(&json!({
            "_tag": "Request",
            "id": req_id,
            "tag": "orchestration.subscribeThread",
            "payload": { "threadId": safe_id }
        }))
        .await?;
        Ok(tokio::time::timeout(std::time::Duration::from_secs(5), rx).await??)
    }

    async fn send_ws(&self, msg: &Value) -> Result<()> {
        let guard = self.ws_tx.lock().await;
        let tx = guard.as_ref().context("T3 Code WS is not connected")?;
        tx.send(msg.to_string()).map_err(|_| anyhow!("WS closed"))
    }

    async fn rpc_call(&self, tag: &str, payload: Value) -> Result<Value> {
        let req_id = self.alloc_id();
        let (tx, rx) = oneshot::channel();
        self.pending.lock().await.insert(req_id.clone(), tx);
        self.send_ws(&json!({
            "_tag": "Request",
            "id": req_id,
            "tag": tag,
            "payload": payload
        }))
        .await?;
        Ok(tokio::time::timeout(std::time::Duration::from_secs(5), rx).await??)
    }

    async fn run_cli(&self, args: &[String]) -> Result<Value> {
        let bin = resolve_t3_cli_path(self.cli_path.as_deref())?;
        let out = Command::new(&bin)
            .args(args)
            .env("SIM_URL", &self.base_url)
            .output()
            .await
            .with_context(|| format!("Failed to execute T3 CLI {}", bin.display()))?;
        if !out.status.success() {
            bail!(
                "T3 CLI failed ({}): {}",
                out.status,
                String::from_utf8_lossy(&out.stderr)
            );
        }
        let parsed: Value =
            serde_json::from_slice(&out.stdout).context("T3 CLI returned non-JSON output")?;
        Ok(parsed)
    }
}

/// Resolves the T3 CLI binary matching the running daemon version from
/// `~/.t3/userdata/server-runtime.json`, falling back to `explicit` or `t3` on `PATH`.
pub fn resolve_t3_cli_path(explicit: Option<&std::path::Path>) -> Result<PathBuf> {
    if let Some(p) = explicit {
        return Ok(p.to_path_buf());
    }
    if let Ok(home) = std::env::var("HOME") {
        let runtime_json = PathBuf::from(&home).join(".t3/userdata/server-runtime.json");
        if let Ok(raw) = std::fs::read_to_string(&runtime_json)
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

#[async_trait]
impl AgentBackend for T3CodeDualBackend {
    async fn list_threads(&self) -> Result<Vec<ThreadInfo>> {
        if self.ws_connected.load(Ordering::SeqCst) {
            return Ok(self.threads_cache.lock().await.values().cloned().collect());
        }
        let v = self
            .run_cli(&["thread".to_string(), "list".to_string()])
            .await?;
        let arr = v["threads"].as_array().cloned().unwrap_or_default();
        let mut out = Vec::with_capacity(arr.len());
        for item in arr {
            if let Ok(t) = serde_json::from_value::<ThreadInfo>(item) {
                out.push(t);
            }
        }
        Ok(out)
    }

    async fn refresh_thread(&self, thread_id: &str) -> Result<Option<ThreadInfo>> {
        let safe_id = validate_id("threadId", thread_id)?;
        if self.ws_connected.load(Ordering::SeqCst)
            && let Ok(snap) = self.subscribe_thread(&safe_id).await
            && let Ok(thr) = serde_json::from_value::<ThreadInfo>(snap["thread"].clone())
        {
            self.threads_cache
                .lock()
                .await
                .insert(thr.id.clone(), thr.clone());
            return Ok(Some(thr));
        }
        if self.cli_path.is_some() || !self.ws_connected.load(Ordering::SeqCst) {
            let v = self
                .run_cli(&["thread".to_string(), "show".to_string(), safe_id])
                .await?;
            if v.get("id").is_some()
                && let Ok(thr) = serde_json::from_value::<ThreadInfo>(v)
            {
                self.threads_cache
                    .lock()
                    .await
                    .insert(thr.id.clone(), thr.clone());
                return Ok(Some(thr));
            }
        }
        Ok(None)
    }

    async fn launch_thread(&self, params: LaunchThreadParams) -> Result<ThreadInfo> {
        let safe_proj = validate_id("projectId", &params.project_id)?;
        let safe_branch = match &params.branch {
            Some(b) => Some(validate_branch_name(b)?),
            None => None,
        };

        if self.ws_connected.load(Ordering::SeqCst) {
            let ws_strat = if params.worktree {
                let mut obj = json!({ "type": "worktree" });
                if let Some(b) = &safe_branch {
                    obj["branch"] = json!(b);
                }
                obj
            } else {
                json!({ "type": "root" })
            };
            let resp = self
                .rpc_call(
                    "orchestration.launchThread",
                    json!({
                        "projectId": safe_proj,
                        "title": params.title,
                        "message": params.message,
                        "workspaceStrategy": ws_strat,
                    }),
                )
                .await?;
            let thr_val = resp
                .pointer("/value/value/thread")
                .cloned()
                .context("Missing thread in launchThread response")?;
            let thr: ThreadInfo = serde_json::from_value(thr_val)?;
            self.threads_cache
                .lock()
                .await
                .insert(thr.id.clone(), thr.clone());
            return Ok(thr);
        }

        let mut args = vec!["thread".to_string(), "start".to_string()];
        if params.worktree {
            args.push("--worktree".to_string());
        }
        if let Some(b) = safe_branch {
            args.push("--branch".to_string());
            args.push(b);
        }
        args.push("--".to_string());
        args.push(safe_proj);
        args.push(params.message);
        let resp = self.run_cli(&args).await?;
        let thr_val = resp.get("thread").cloned().unwrap_or(resp);
        Ok(serde_json::from_value(thr_val)?)
    }

    async fn dispatch_message(&self, thread_id: &str, message: &str) -> Result<Value> {
        let safe_id = validate_id("threadId", thread_id)?;
        if self.ws_connected.load(Ordering::SeqCst) {
            return self
                .rpc_call(
                    "orchestration.dispatchCommand",
                    json!({
                        "type": "message.dispatch",
                        "threadId": safe_id,
                        "message": message,
                        "mode": "queue",
                    }),
                )
                .await;
        }
        self.run_cli(&[
            "thread".to_string(),
            "send".to_string(),
            "--".to_string(),
            safe_id,
            message.to_string(),
        ])
        .await
    }

    async fn respond_runtime_request(
        &self,
        thread_id: &str,
        request_id: &str,
        decision: &str,
    ) -> Result<Value> {
        if decision == "acceptAlways" {
            bail!("Safety violation: acceptAlways is strictly forbidden in voice mode");
        }
        if decision != "accept" && decision != "decline" {
            bail!("Invalid approval decision '{decision}': must be 'accept' or 'decline'");
        }
        let safe_tid = validate_id("threadId", thread_id)?;
        let safe_rid = validate_id("requestId", request_id)?;
        self.rpc_call(
            "orchestration.dispatchCommand",
            json!({
                "type": "runtime-request.respond",
                "threadId": safe_tid,
                "requestId": safe_rid,
                "decision": decision,
            }),
        )
        .await
    }
}
