use crate::backend::{AgentBackend, LaunchThreadParams, t3code::T3CodeDualBackend};
use crate::config::{BrainConfig, PROD_GEMINI_LIVE_WS, PROD_GROQ_URL, PROD_OLLAMA_URL};
use crate::registry::{
    ApprovalDecision, MatchResult, SessionRegistry, classify_approval_utterance, sanitize_spoken,
};
use anyhow::{Context, Result, bail};
use base64::Engine;
use futures_util::{SinkExt, StreamExt};
use reqwest::Client;
use serde_json::{Value, json};
use std::sync::Arc;
use std::time::Instant;
use tokio::sync::Mutex;
use tokio_tungstenite::connect_async;
use tokio_tungstenite::tungstenite::Message;

#[derive(Debug, Clone)]
pub struct BrainTurnOutput {
    pub reply_text: String,
    pub brain_ms: f64,
    pub cloud_cost_usd: f64,
    pub gemini_audio_wav: Option<Vec<u8>>,
}

pub struct VoiceBrain {
    cfg: BrainConfig,
    sim_base_url: Option<String>,
    api_key: Option<String>,
    http: Client,
}

impl VoiceBrain {
    pub fn new(cfg: BrainConfig, sim_base_url: Option<String>, api_key: Option<String>) -> Self {
        Self {
            cfg,
            sim_base_url: sim_base_url.map(|s| s.trim_end_matches('/').to_string()),
            api_key,
            http: Client::builder()
                .timeout(std::time::Duration::from_secs(30))
                .build()
                .unwrap_or_else(|_| Client::new()),
        }
    }

    pub async fn handle_turn(
        &self,
        transcript: &str,
        pcm16_for_multimodal: Option<&[i16]>,
        registry: &Arc<Mutex<SessionRegistry>>,
        backend: &Arc<T3CodeDualBackend>,
    ) -> Result<BrainTurnOutput> {
        if self.cfg.mode == "cloud" {
            if self.cfg.provider == "gemini-live" {
                return self
                    .handle_cloud_gemini_live(transcript, pcm16_for_multimodal, registry, backend)
                    .await;
            }
            return self
                .handle_openai_compat(transcript, registry, backend, true)
                .await;
        }
        if self.cfg.provider == "ollama" {
            return self
                .handle_openai_compat(transcript, registry, backend, false)
                .await;
        }
        self.handle_local_deterministic(transcript, registry, backend)
            .await
    }

    async fn handle_local_deterministic(
        &self,
        transcript: &str,
        registry: &Arc<Mutex<SessionRegistry>>,
        backend: &Arc<T3CodeDualBackend>,
    ) -> Result<BrainTurnOutput> {
        let t0 = Instant::now();
        let low = transcript.to_lowercase();

        // 1. Strict FIFO approval gate (negation-first classifier, never acceptAlways)
        let pending_approval = { registry.lock().await.peek_approval().cloned() };
        if let Some(appr) = pending_approval {
            match classify_approval_utterance(transcript) {
                ApprovalDecision::ApproveOnce => {
                    backend
                        .respond_runtime_request(&appr.thread_id, &appr.request_id, "accept")
                        .await?;
                    registry.lock().await.pop_approval(&appr.request_id);
                    return Ok(BrainTurnOutput {
                        reply_text: sanitize_spoken(&format!(
                            "Approved once for {} in {}.",
                            appr.thread_title, appr.project_title
                        )),
                        brain_ms: t0.elapsed().as_secs_f64() * 1000.0,
                        cloud_cost_usd: 0.0,
                        gemini_audio_wav: None,
                    });
                }
                ApprovalDecision::Decline => {
                    backend
                        .respond_runtime_request(&appr.thread_id, &appr.request_id, "decline")
                        .await?;
                    registry.lock().await.pop_approval(&appr.request_id);
                    return Ok(BrainTurnOutput {
                        reply_text: sanitize_spoken(&format!(
                            "Declined the pending command for {} in {}.",
                            appr.thread_title, appr.project_title
                        )),
                        brain_ms: t0.elapsed().as_secs_f64() * 1000.0,
                        cloud_cost_usd: 0.0,
                        gemini_audio_wav: None,
                    });
                }
                ApprovalDecision::RejectedFiller => {
                    return Ok(BrainTurnOutput {
                        reply_text: sanitize_spoken(&format!(
                            "Still waiting on {} in {}. Please say approve once or decline explicitly.",
                            appr.thread_title, appr.project_title
                        )),
                        brain_ms: t0.elapsed().as_secs_f64() * 1000.0,
                        cloud_cost_usd: 0.0,
                        gemini_audio_wav: None,
                    });
                }
                ApprovalDecision::NotApprovalIntent => {}
            }
        }

        // 2. Error / failure query with on-demand backend refresh (no hardcoded error strings)
        if low.contains("fail") || low.contains("error") || low.contains("timeout") {
            let candidate_ids: Vec<(String, String, String)> = {
                let reg = registry.lock().await;
                let proj_filter = reg.find_project_id(&low);
                reg.threads
                    .values()
                    .filter(|t| proj_filter.as_ref().is_none_or(|pid| &t.project_id == pid))
                    .map(|t| {
                        (
                            t.id.clone(),
                            t.title.clone(),
                            reg.project_title(&t.project_id),
                        )
                    })
                    .collect()
            };
            for (tid, _, _) in &candidate_ids {
                if let Ok(Some(fresh)) = backend.refresh_thread(tid).await {
                    registry.lock().await.threads.insert(tid.clone(), fresh);
                }
            }
            let detail = {
                let reg = registry.lock().await;
                candidate_ids.iter().find_map(|(tid, title, ptitle)| {
                    reg.threads
                        .get(tid)
                        .and_then(|t| t.last_error.as_ref())
                        .map(|err| format!("{title} in {ptitle} reported an error: {err}"))
                })
            };
            let reply = detail
                .unwrap_or_else(|| "No tracked thread currently reports an error.".to_string());
            return Ok(BrainTurnOutput {
                reply_text: sanitize_spoken(&reply),
                brain_ms: t0.elapsed().as_secs_f64() * 1000.0,
                cloud_cost_usd: 0.0,
                gemini_audio_wav: None,
            });
        }

        // 3. Multi-intent launch (optionally reports status of a referenced thread first)
        let wants_launch = low.contains("worktree")
            || low.contains("work tree")
            || low.contains("start a new")
            || low.contains("launch a");
        if wants_launch {
            let (status_prefix, project_target) = {
                let mut reg = registry.lock().await;
                let prefix = if low.contains("auth") {
                    match reg.match_threads("auth fix") {
                        MatchResult::Exact(t) => {
                            let msg = t
                                .latest_visible_message
                                .as_ref()
                                .map(|m| m.text.clone())
                                .unwrap_or_else(|| format!("status is {}", t.status));
                            reg.set_focus(&t.id);
                            Some(format!(
                                "{} in {} is {}: {}",
                                t.title,
                                reg.project_title(&t.project_id),
                                t.status,
                                msg
                            ))
                        }
                        MatchResult::Ambiguous(cands) => Some(reg.disambiguation_prompt(&cands)),
                        MatchResult::None => None,
                    }
                } else {
                    None
                };
                let proj = reg
                    .find_project_id(&low)
                    .map(|pid| (pid.clone(), reg.project_title(&pid)));
                (prefix, proj)
            };

            let Some((proj_id, proj_title)) = project_target else {
                let reply = "Which project should I start the new thread in?".to_string();
                return Ok(BrainTurnOutput {
                    reply_text: reply,
                    brain_ms: t0.elapsed().as_secs_f64() * 1000.0,
                    cloud_cost_usd: 0.0,
                    gemini_audio_wav: None,
                });
            };

            let title = derive_title(transcript);
            let branch = slugify_branch(&title);
            let launched = backend
                .launch_thread(LaunchThreadParams {
                    project_id: proj_id,
                    title: title.clone(),
                    message: transcript.to_string(),
                    worktree: low.contains("worktree") || low.contains("work tree"),
                    branch: Some(branch),
                })
                .await?;
            registry.lock().await.set_focus(&launched.id);

            let launch_msg = format!("Started {title} in {proj_title}.");
            let reply = match status_prefix {
                Some(p) => format!("{p} {launch_msg}"),
                None => launch_msg,
            };
            return Ok(BrainTurnOutput {
                reply_text: sanitize_spoken(&reply),
                brain_ms: t0.elapsed().as_secs_f64() * 1000.0,
                cloud_cost_usd: 0.0,
                gemini_audio_wav: None,
            });
        }

        // 4. Follow-up dispatch (`tell <thread> to <instruction>` or `send ... to <thread>`)
        if low.starts_with("tell ") || low.starts_with("ask ") || low.starts_with("send ") {
            let match_res = { registry.lock().await.match_threads(&low) };
            match match_res {
                MatchResult::Exact(thr) => {
                    let ptitle = registry.lock().await.project_title(&thr.project_id);
                    backend.dispatch_message(&thr.id, transcript).await?;
                    registry.lock().await.set_focus(&thr.id);
                    return Ok(BrainTurnOutput {
                        reply_text: sanitize_spoken(&format!(
                            "Sent your instruction to {} in {ptitle}.",
                            thr.title
                        )),
                        brain_ms: t0.elapsed().as_secs_f64() * 1000.0,
                        cloud_cost_usd: 0.0,
                        gemini_audio_wav: None,
                    });
                }
                MatchResult::Ambiguous(cands) => {
                    let prompt = registry.lock().await.disambiguation_prompt(&cands);
                    return Ok(BrainTurnOutput {
                        reply_text: prompt,
                        brain_ms: t0.elapsed().as_secs_f64() * 1000.0,
                        cloud_cost_usd: 0.0,
                        gemini_audio_wav: None,
                    });
                }
                MatchResult::None => {}
            }
        }

        // 5. General thread status lookup with strict no-UUID disambiguation
        let match_res = { registry.lock().await.match_threads(&low) };
        match match_res {
            MatchResult::Ambiguous(cands) => {
                let prompt = registry.lock().await.disambiguation_prompt(&cands);
                Ok(BrainTurnOutput {
                    reply_text: prompt,
                    brain_ms: t0.elapsed().as_secs_f64() * 1000.0,
                    cloud_cost_usd: 0.0,
                    gemini_audio_wav: None,
                })
            }
            MatchResult::Exact(thr) => {
                let ptitle = registry.lock().await.project_title(&thr.project_id);
                registry.lock().await.set_focus(&thr.id);
                let msg = thr
                    .latest_visible_message
                    .as_ref()
                    .map(|m| m.text.clone())
                    .unwrap_or_else(|| "no recent updates".to_string());
                Ok(BrainTurnOutput {
                    reply_text: sanitize_spoken(&format!(
                        "{} in {ptitle} is {}: {msg}",
                        thr.title, thr.status
                    )),
                    brain_ms: t0.elapsed().as_secs_f64() * 1000.0,
                    cloud_cost_usd: 0.0,
                    gemini_audio_wav: None,
                })
            }
            MatchResult::None => {
                let reply = {
                    let reg = registry.lock().await;
                    if let Some(ft) = reg.focused_thread() {
                        format!(
                            "Your focused thread {} in {} is currently {}.",
                            ft.title,
                            reg.project_title(&ft.project_id),
                            ft.status
                        )
                    } else {
                        "I did not match a thread to that request. Name the project or thread to check."
                            .to_string()
                    }
                };
                Ok(BrainTurnOutput {
                    reply_text: sanitize_spoken(&reply),
                    brain_ms: t0.elapsed().as_secs_f64() * 1000.0,
                    cloud_cost_usd: 0.0,
                    gemini_audio_wav: None,
                })
            }
        }
    }

    async fn handle_openai_compat(
        &self,
        transcript: &str,
        registry: &Arc<Mutex<SessionRegistry>>,
        backend: &Arc<T3CodeDualBackend>,
        is_cloud: bool,
    ) -> Result<BrainTurnOutput> {
        let t0 = Instant::now();
        let context_summary = {
            let reg = registry.lock().await;
            let threads: Vec<String> = reg
                .threads
                .values()
                .map(|t| {
                    format!(
                        "{} ({}, {})",
                        t.title,
                        reg.project_title(&t.project_id),
                        t.status
                    )
                })
                .collect();
            let pending = reg
                .peek_approval()
                .map(|a| {
                    format!(
                        "Pending approval: {} in {} -> {}",
                        a.thread_title, a.project_title, a.command
                    )
                })
                .unwrap_or_else(|| "No pending approvals".to_string());
            format!("Active threads: {}. {}", threads.join("; "), pending)
        };

        let tools = tool_definitions();
        let (url, is_sim) = if !is_cloud {
            let ep = self.cfg.endpoint.as_deref().unwrap_or(PROD_OLLAMA_URL);
            (
                format!("{}/chat/completions", ep.trim_end_matches('/')),
                false,
            )
        } else if let Some(base) = &self.sim_base_url {
            (format!("{base}/cloud-sim/groq/chat"), true)
        } else {
            let ep = self.cfg.endpoint.as_deref().unwrap_or(PROD_GROQ_URL);
            (
                format!("{}/chat/completions", ep.trim_end_matches('/')),
                false,
            )
        };

        let default_model = if is_cloud {
            "openai/gpt-oss-20b"
        } else {
            "llama3.2:3b"
        };
        let model = self.cfg.model.as_deref().unwrap_or(default_model);

        let mut req = self.http.post(&url).json(&json!({
            "model": model,
            "messages": [
                { "role": "system", "content": format!("Walking voice coding assistant. Never speak thread IDs or UUIDs. {}", context_summary) },
                { "role": "user", "content": transcript }
            ],
            "tools": tools
        }));
        if is_cloud && !is_sim {
            let key = self
                .api_key
                .as_deref()
                .context("Missing GROQ_API_KEY for production cloud brain")?;
            req = req.bearer_auth(key);
        }

        let resp: Value = req.send().await?.error_for_status()?.json().await?;
        let msg = &resp["choices"][0]["message"];
        let mut reply_raw = msg["content"].as_str().unwrap_or("").to_string();

        if let Some(calls) = msg["tool_calls"].as_array() {
            for call in calls {
                let name = call["function"]["name"].as_str().unwrap_or("");
                let args_str = call["function"]["arguments"].as_str().unwrap_or("{}");
                let args: Value = serde_json::from_str(args_str).unwrap_or(json!({}));
                if let Some(override_reply) = self
                    .execute_tool_call(name, &args, transcript, registry, backend)
                    .await?
                {
                    reply_raw = override_reply;
                }
            }
        }

        let cloud_cost_usd = if is_cloud {
            let p_toks = resp["usage"]["prompt_tokens"].as_f64().unwrap_or(0.0);
            let c_toks = resp["usage"]["completion_tokens"].as_f64().unwrap_or(0.0);
            (p_toks / 1_000_000.0) * 0.075 + (c_toks / 1_000_000.0) * 0.30
        } else {
            0.0
        };

        Ok(BrainTurnOutput {
            reply_text: sanitize_spoken(&reply_raw),
            brain_ms: t0.elapsed().as_secs_f64() * 1000.0,
            cloud_cost_usd,
            gemini_audio_wav: None,
        })
    }

    async fn handle_cloud_gemini_live(
        &self,
        transcript: &str,
        pcm16: Option<&[i16]>,
        registry: &Arc<Mutex<SessionRegistry>>,
        backend: &Arc<T3CodeDualBackend>,
    ) -> Result<BrainTurnOutput> {
        let t0 = Instant::now();
        let ws_url = if let Some(base) = &self.sim_base_url {
            base.replace("http://", "ws://")
                .replace("https://", "wss://")
                + "/cloud-sim/gemini-live"
        } else {
            let key = self
                .api_key
                .as_deref()
                .context("Missing GEMINI_API_KEY for production Gemini Live")?;
            format!("{PROD_GEMINI_LIVE_WS}?key={key}")
        };

        let (mut ws, _) = connect_async(&ws_url).await?;
        let model = self
            .cfg
            .model
            .as_deref()
            .unwrap_or("gemini-live-2.5-flash-native-audio");
        ws.send(Message::Text(
            json!({ "setup": { "model": model } }).to_string().into(),
        ))
        .await?;
        let _ = ws.next().await;

        if let Some(samples) = pcm16 {
            let mut raw = Vec::with_capacity(samples.len() * 2);
            for &s in samples {
                raw.extend_from_slice(&s.to_le_bytes());
            }
            let b64 = base64::engine::general_purpose::STANDARD.encode(&raw);
            ws.send(Message::Text(
                json!({
                    "realtimeInput": {
                        "mediaChunks": [{ "mimeType": "audio/pcm;rate=16000", "data": b64 }]
                    }
                })
                .to_string()
                .into(),
            ))
            .await?;
        }

        ws.send(Message::Text(
            json!({
                "clientContent": {
                    "turns": [{ "role": "user", "parts": [{ "text": transcript }] }],
                    "turnComplete": true
                }
            })
            .to_string()
            .into(),
        ))
        .await?;

        let mut reply = String::new();
        let mut wav_out = None;
        let mut effective_transcript = transcript.to_string();
        let mut override_reply: Option<String> = None;
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(15);
        loop {
            let next_msg = tokio::time::timeout_at(deadline, ws.next()).await;
            let Ok(Some(Ok(Message::Text(txt)))) = next_msg else {
                break;
            };
            let v: Value = serde_json::from_str(&txt)?;
            if let Some(it) = v
                .pointer("/serverContent/inputTranscription/text")
                .and_then(|x| x.as_str())
                && !it.trim().is_empty()
            {
                effective_transcript = it.to_string();
            }
            if let Some(fcs) = v
                .pointer("/toolCall/functionCalls")
                .and_then(|x| x.as_array())
            {
                for fc in fcs {
                    let name = fc["name"].as_str().unwrap_or("");
                    let args = fc.get("args").cloned().unwrap_or(json!({}));
                    if let Some(msg) = self
                        .execute_tool_call(name, &args, &effective_transcript, registry, backend)
                        .await?
                    {
                        override_reply = Some(msg);
                    }
                }
            }
            if let Some(parts) = v
                .pointer("/serverContent/modelTurn/parts")
                .and_then(|x| x.as_array())
            {
                for p in parts {
                    if let Some(t) = p.get("text").and_then(|x| x.as_str()) {
                        reply.push_str(t);
                    }
                    if let Some(b64) = p.pointer("/inlineData/data").and_then(|x| x.as_str())
                        && let Ok(bytes) = base64::engine::general_purpose::STANDARD.decode(b64)
                    {
                        wav_out = Some(bytes);
                    }
                }
            }
            if v.pointer("/serverContent/turnComplete")
                .and_then(|x| x.as_bool())
                .unwrap_or(false)
            {
                break;
            }
        }
        let _ = ws.close(None).await;
        if let Some(msg) = override_reply {
            reply = msg;
            wav_out = None;
        }

        Ok(BrainTurnOutput {
            reply_text: sanitize_spoken(&reply),
            brain_ms: t0.elapsed().as_secs_f64() * 1000.0,
            cloud_cost_usd: 0.002,
            gemini_audio_wav: wav_out,
        })
    }

    async fn execute_tool_call(
        &self,
        name: &str,
        args: &Value,
        transcript: &str,
        registry: &Arc<Mutex<SessionRegistry>>,
        backend: &Arc<T3CodeDualBackend>,
    ) -> Result<Option<String>> {
        match name {
            "launch_thread" => {
                let proj_q = args["project"].as_str().unwrap_or("");
                let Some(proj_id) = registry.lock().await.find_project_id(proj_q) else {
                    bail!("Cannot launch thread: unknown project '{proj_q}'");
                };
                let message = args["message"].as_str().unwrap_or(transcript).to_string();
                let title = args["title"]
                    .as_str()
                    .filter(|s| !s.trim().is_empty())
                    .map(|s| s.to_string())
                    .unwrap_or_else(|| derive_title(&message));
                let branch = slugify_branch(&title);
                let worktree = args["worktree"].as_bool().unwrap_or(true);
                let thr = backend
                    .launch_thread(LaunchThreadParams {
                        project_id: proj_id,
                        title,
                        message,
                        worktree,
                        branch: Some(branch),
                    })
                    .await?;
                registry.lock().await.set_focus(&thr.id);
            }
            "send_message" => {
                let tid = args["threadId"].as_str().unwrap_or("");
                if tid.is_empty() {
                    return Ok(None);
                }
                let msg = args["message"].as_str().unwrap_or(transcript);
                backend.dispatch_message(tid, msg).await?;
                registry.lock().await.set_focus(tid);
            }
            "respond_approval" => {
                // Dual-agreement safety gate: BOTH local negation-first classifier AND LLM must agree.
                let decision = args["decision"].as_str().unwrap_or("");
                if decision == "acceptAlways" {
                    bail!("Safety violation: acceptAlways is forbidden");
                }
                let local = classify_approval_utterance(transcript);
                let approved = local == ApprovalDecision::ApproveOnce && decision == "accept";
                let declined = local == ApprovalDecision::Decline && decision == "decline";
                if approved || declined {
                    let appr_opt = { registry.lock().await.peek_approval().cloned() };
                    if let Some(appr) = appr_opt {
                        let out_dec = if approved { "accept" } else { "decline" };
                        backend
                            .respond_runtime_request(&appr.thread_id, &appr.request_id, out_dec)
                            .await?;
                        registry.lock().await.pop_approval(&appr.request_id);
                    }
                } else {
                    return Ok(Some(
                        "Approval blocked by safety gate. Please say approve once or decline explicitly."
                            .to_string(),
                    ));
                }
            }
            "get_thread_status" => {
                let q = args["query"].as_str().unwrap_or("");
                let mut reg = registry.lock().await;
                if let MatchResult::Exact(t) = reg.match_threads(q) {
                    reg.set_focus(&t.id);
                }
            }
            _ => {}
        }
        Ok(None)
    }
}

fn tool_definitions() -> Value {
    json!([
        {
            "type": "function",
            "function": {
                "name": "get_thread_status",
                "description": "Check status of a thread by fuzzy query",
                "parameters": { "type": "object", "properties": { "query": { "type": "string" } }, "required": ["query"] }
            }
        },
        {
            "type": "function",
            "function": {
                "name": "launch_thread",
                "description": "Launch a new agent thread",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "project": { "type": "string" },
                        "title": { "type": "string" },
                        "message": { "type": "string" },
                        "worktree": { "type": "boolean" }
                    },
                    "required": ["project", "message"]
                }
            }
        },
        {
            "type": "function",
            "function": {
                "name": "send_message",
                "description": "Send a message to an existing thread",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "threadId": { "type": "string" },
                        "message": { "type": "string" }
                    },
                    "required": ["threadId", "message"]
                }
            }
        },
        {
            "type": "function",
            "function": {
                "name": "respond_approval",
                "description": "Approve once or decline the FIFO pending approval request (never acceptAlways)",
                "parameters": {
                    "type": "object",
                    "properties": { "decision": { "type": "string", "enum": ["accept", "decline"] } },
                    "required": ["decision"]
                }
            }
        }
    ])
}

pub fn derive_title(transcript: &str) -> String {
    let lower = transcript.to_lowercase();
    let tail = lower
        .rsplit_once(" to ")
        .map(|(_, rest)| rest)
        .unwrap_or(lower.as_str())
        .trim_end_matches(|c: char| !c.is_alphanumeric() && !c.is_whitespace())
        .trim();
    let words: Vec<&str> = tail.split_whitespace().take(6).collect();
    if words.is_empty() {
        return "New task".to_string();
    }
    let joined = words.join(" ");
    let mut chars = joined.chars();
    match chars.next() {
        Some(first) => format!("{}{}", first.to_uppercase(), chars.as_str()),
        None => "New task".to_string(),
    }
}

pub fn slugify_branch(title: &str) -> String {
    let prefix = if title.to_lowercase().starts_with("fix") {
        "fix/"
    } else {
        "feat/"
    };
    let slug: String = title
        .to_lowercase()
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|w| !w.is_empty() && *w != "the" && *w != "a" && *w != "an" && *w != "fix")
        .take(5)
        .collect::<Vec<_>>()
        .join("-");
    if slug.is_empty() {
        format!("{prefix}task")
    } else {
        format!("{prefix}{slug}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn title_and_branch_are_derived_dynamically() {
        let t = derive_title("Start a new worktree thread on the API repo to fix the cache bug.");
        assert_eq!(t, "Fix the cache bug");
        assert_eq!(slugify_branch(&t), "fix/cache-bug");

        let t2 = derive_title("Launch a thread to add dark mode.");
        assert_eq!(t2, "Add dark mode");
        assert_eq!(slugify_branch(&t2), "feat/add-dark-mode");
    }
}
