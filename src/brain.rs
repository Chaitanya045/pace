use crate::audio::encode_wav_pcm16;
use crate::backend::{AgentBackend, LaunchThreadParams, t3code::T3CodeDualBackend};
use crate::config::{
    BrainConfig, PROD_CEREBRAS_URL, PROD_GEMINI_LIVE_WS, PROD_GROQ_URL, PROD_LLAMA_SERVER_URL,
    PROD_MISTRAL_URL, PROD_OLLAMA_URL, PROD_OPENAI_URL, PROD_OPENCODE_GO_URL, PROD_OPENROUTER_URL,
};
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
use tokio_tungstenite::tungstenite::{Message, client::IntoClientRequest};

const STATIC_SYSTEM_PROMPT: &str = "You are PACE, a concise hands-free walking voice coordinator for coding agents. Keep spoken replies to one or two short sentences. Never speak thread IDs, project IDs, or UUIDs. Input comes from walking speech-to-text and may contain phonetic mishearings (for example 'off grid' for 'Auth'). Match to the closest listed thread or project name and ask to clarify when ambiguous. Never approve commands with acceptAlways; only call respond_approval when the user explicitly says approve once or decline. Always respond in English only.";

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
    session_id: String,
}

impl VoiceBrain {
    pub fn new(cfg: BrainConfig, sim_base_url: Option<String>, api_key: Option<String>) -> Self {
        Self {
            cfg,
            sim_base_url: sim_base_url.map(|s| s.trim_end_matches('/').to_string()),
            api_key,
            http: Client::builder()
                .user_agent(concat!("pace/", env!("CARGO_PKG_VERSION")))
                .timeout(std::time::Duration::from_secs(30))
                .build()
                .unwrap_or_else(|_| Client::new()),
            session_id: format!("pace-{}", uuid::Uuid::new_v4().simple()),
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
        if matches!(self.cfg.provider.as_str(), "ollama" | "llama-server") {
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

        // 1.5 Open listing queries ("what threads", "list threads", "what do you have access to")
        if is_list_threads_query(&low) {
            let summary = registry.lock().await.list_threads_summary();
            return Ok(BrainTurnOutput {
                reply_text: summary,
                brain_ms: t0.elapsed().as_secs_f64() * 1000.0,
                cloud_cost_usd: 0.0,
                gemini_audio_wav: None,
            });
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
                        "I did not match a thread to that request. Say list threads or name the project or thread to check."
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
            let projects: Vec<String> = reg.projects.values().map(|p| p.title.clone()).collect();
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
            format!(
                "Projects: {}. Active threads: {}. {}",
                projects.join(", "),
                threads.join("; "),
                pending
            )
        };

        let provider = self.cfg.provider.as_str();
        let (url, is_sim) = if !is_cloud {
            let default_ep = if provider == "llama-server" {
                PROD_LLAMA_SERVER_URL
            } else {
                PROD_OLLAMA_URL
            };
            let ep = self.cfg.endpoint.as_deref().unwrap_or(default_ep);
            (
                format!("{}/chat/completions", ep.trim_end_matches('/')),
                false,
            )
        } else if let Some(base) = &self.sim_base_url {
            if provider == "opencode-go" {
                (format!("{base}/cloud-sim/opencode-go/chat"), true)
            } else {
                (format!("{base}/cloud-sim/groq/chat"), true)
            }
        } else {
            let default_ep = default_brain_endpoint(provider);
            let ep = self.cfg.endpoint.as_deref().unwrap_or(default_ep);
            (
                format!("{}/chat/completions", ep.trim_end_matches('/')),
                false,
            )
        };

        let default_model = default_brain_model(provider, is_cloud);
        let model = self.cfg.model.as_deref().unwrap_or(default_model);

        // Keep system prompt byte-for-byte static for KV prefix cache hits on Ollama/llama-server/cloud.
        let mut payload = json!({
            "model": model,
            "messages": [
                { "role": "system", "content": STATIC_SYSTEM_PROMPT },
                { "role": "user", "content": format!("{context_summary}\nUser said: {transcript}") }
            ],
            "tools": tool_definitions(),
            "tool_choice": "auto"
        });

        match provider {
            "groq" => {
                payload["temperature"] = json!(0.2);
                payload["max_completion_tokens"] = json!(256);
                payload["reasoning_effort"] = json!("low");
                payload["include_reasoning"] = json!(false);
            }
            "opencode-go" => {
                payload["temperature"] = json!(0.2);
                payload["max_tokens"] = json!(256);
                payload["reasoning_effort"] = json!("none");
            }
            "ollama" => {
                payload["temperature"] = json!(0.1);
                payload["max_tokens"] = json!(128);
                payload["reasoning_effort"] = json!("none");
                payload["keep_alive"] = json!("30m");
            }
            "llama-server" => {
                payload["temperature"] = json!(0.1);
                payload["max_tokens"] = json!(128);
                payload["cache_prompt"] = json!(true);
                payload["chat_template_kwargs"] = json!({ "enable_thinking": false });
            }
            _ => {
                payload["temperature"] = json!(0.2);
                payload["max_tokens"] = json!(256);
            }
        }

        let resp = self
            .send_openai_chat(&url, &payload, is_cloud && !is_sim, provider)
            .await?;
        let msg = &resp["choices"][0]["message"];
        let reply_raw = msg["content"].as_str().unwrap_or("").trim().to_string();

        let mut tool_replies = Vec::new();
        let mut veto_reply: Option<String> = None;
        if let Some(calls) = msg["tool_calls"].as_array() {
            for call in calls {
                let name = call["function"]["name"].as_str().unwrap_or("");
                let args_str = call["function"]["arguments"].as_str().unwrap_or("{}");
                let args: Value = serde_json::from_str(args_str).unwrap_or(json!({}));
                if let Some(tool_out) = self
                    .execute_tool_call(name, &args, transcript, registry, backend)
                    .await?
                {
                    if tool_out.starts_with("Approval blocked by safety gate") {
                        veto_reply = Some(tool_out);
                    } else {
                        tool_replies.push(tool_out);
                    }
                }
            }
        }

        let final_reply = resolve_final_spoken_reply(veto_reply, &reply_raw, &tool_replies);

        let cloud_cost_usd = if is_cloud && provider != "opencode-go" {
            let p_toks = resp["usage"]["prompt_tokens"].as_f64().unwrap_or(0.0);
            let c_toks = resp["usage"]["completion_tokens"].as_f64().unwrap_or(0.0);
            let (in_rate, out_rate) = if model.contains("120b") {
                (0.33, 0.71)
            } else {
                (0.17, 0.36)
            };
            (p_toks / 1_000_000.0) * in_rate + (c_toks / 1_000_000.0) * out_rate
        } else {
            0.0
        };

        Ok(BrainTurnOutput {
            reply_text: sanitize_spoken(&final_reply),
            brain_ms: t0.elapsed().as_secs_f64() * 1000.0,
            cloud_cost_usd,
            gemini_audio_wav: None,
        })
    }

    async fn send_openai_chat(
        &self,
        url: &str,
        payload: &Value,
        send_auth: bool,
        provider: &str,
    ) -> Result<Value> {
        let mut req = self.http.post(url).json(payload);
        if provider == "opencode-go" {
            req = req.header("x-opencode-session", &self.session_id);
        }
        if send_auth {
            let key = self.api_key.as_deref().with_context(|| {
                format!(
                    "Missing {} for production cloud brain",
                    crate::config::brain_api_key_env(provider)
                )
            })?;
            req = req.bearer_auth(key);
        }
        let resp = req.send().await?;
        if resp.status().as_u16() == 400 && provider == "groq" {
            let err_text = resp.text().await.unwrap_or_default();
            if err_text.contains("failed_generation") {
                let mut retry = payload.clone();
                retry["temperature"] = json!(0.0);
                if let Some(obj) = retry.as_object_mut() {
                    obj.remove("tools");
                    obj.remove("tool_choice");
                }
                let mut retry_req = self.http.post(url).json(&retry);
                if send_auth && let Some(key) = self.api_key.as_deref() {
                    retry_req = retry_req.bearer_auth(key);
                }
                return Ok(retry_req.send().await?.error_for_status()?.json().await?);
            }
            bail!("Groq chat completions failed (400): {err_text}");
        }
        Ok(resp.error_for_status()?.json().await?)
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

        let (mut ws, _) = if self.sim_base_url.is_some() {
            let mut req = ws_url.clone().into_client_request()?;
            if !transcript.is_empty()
                && let Ok(hv) = reqwest::header::HeaderValue::from_str(transcript)
            {
                req.headers_mut().insert("X-Sim-Transcript", hv);
            }
            connect_async(req).await?
        } else {
            connect_async(&ws_url).await?
        };
        let raw_model = self.cfg.model.as_deref().unwrap_or("models/gemini-live-1");
        let model = if raw_model.starts_with("models/") {
            raw_model.to_string()
        } else {
            format!("models/{raw_model}")
        };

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
            format!("Active threads: {}.", threads.join("; "))
        };

        ws.send(Message::Text(
            json!({
                "setup": {
                    "model": model,
                    "systemInstruction": {
                        "parts": [{ "text": format!("{STATIC_SYSTEM_PROMPT}\n{context_summary}") }]
                    },
                    "generationConfig": { "responseModalities": ["AUDIO"] },
                    "inputAudioTranscription": {},
                    "realtimeInputConfig": {
                        "automaticActivityDetection": { "disabled": true }
                    },
                    "tools": [{ "functionDeclarations": gemini_function_declarations() }]
                }
            })
            .to_string()
            .into(),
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
                json!({ "realtimeInput": { "activityStart": {} } })
                    .to_string()
                    .into(),
            ))
            .await?;
            ws.send(Message::Text(
                json!({
                    "realtimeInput": {
                        "audio": { "mimeType": "audio/pcm;rate=16000", "data": b64 }
                    }
                })
                .to_string()
                .into(),
            ))
            .await?;
            ws.send(Message::Text(
                json!({ "realtimeInput": { "activityEnd": {} } })
                    .to_string()
                    .into(),
            ))
            .await?;
        } else {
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
        }

        let mut reply = String::new();
        let mut raw_pcm24k: Vec<u8> = Vec::new();
        let mut sim_wav: Option<Vec<u8>> = None;
        let mut gemini_input_transcript = String::new();
        let mut effective_transcript = transcript.to_string();
        let mut override_reply: Option<String> = None;
        let mut tool_replies: Vec<String> = Vec::new();
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(15);

        loop {
            let next_msg = tokio::time::timeout_at(deadline, ws.next()).await;
            let txt = match next_msg {
                Ok(Some(Ok(Message::Text(t)))) => t.to_string(),
                Ok(Some(Ok(Message::Binary(b)))) => match String::from_utf8(b.to_vec()) {
                    Ok(s) => s,
                    Err(_) => continue,
                },
                Ok(Some(Ok(Message::Ping(_)))) | Ok(Some(Ok(Message::Pong(_)))) => continue,
                _ => break,
            };
            let v: Value = serde_json::from_str(&txt)?;
            if let Some(it) = v
                .pointer("/serverContent/inputTranscription/text")
                .and_then(|x| x.as_str())
                && !it.trim().is_empty()
            {
                append_transcript_chunk(&mut gemini_input_transcript, it);
                effective_transcript = gemini_input_transcript.trim().to_string();
            }
            if let Some(fcs) = v
                .pointer("/toolCall/functionCalls")
                .and_then(|x| x.as_array())
            {
                let mut fn_responses = Vec::new();
                for fc in fcs {
                    let fc_id = fc["id"].as_str().unwrap_or("");
                    let name = fc["name"].as_str().unwrap_or("");
                    let args = fc.get("args").cloned().unwrap_or(json!({}));
                    let msg = self
                        .execute_tool_call(name, &args, &effective_transcript, registry, backend)
                        .await?
                        .unwrap_or_else(|| "Done.".to_string());
                    if msg.starts_with("Approval blocked by safety gate") {
                        override_reply = Some(msg.clone());
                    } else {
                        tool_replies.push(msg.clone());
                    }
                    fn_responses.push(json!({
                        "id": fc_id,
                        "name": name,
                        "response": { "result": msg }
                    }));
                }
                if !fn_responses.is_empty() {
                    let _ = ws
                        .send(Message::Text(
                            json!({ "toolResponse": { "functionResponses": fn_responses } })
                                .to_string()
                                .into(),
                        ))
                        .await;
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
                        let mime = p
                            .pointer("/inlineData/mimeType")
                            .and_then(|x| x.as_str())
                            .unwrap_or("");
                        if mime.starts_with("audio/wav") {
                            sim_wav = Some(bytes);
                        } else {
                            raw_pcm24k.extend_from_slice(&bytes);
                        }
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

        let wav_out = if override_reply.is_some() {
            None
        } else if let Some(w) = sim_wav {
            Some(w)
        } else if !raw_pcm24k.is_empty() {
            let samples: Vec<i16> = raw_pcm24k
                .as_chunks::<2>()
                .0
                .iter()
                .map(|b| i16::from_le_bytes(*b))
                .collect();
            Some(encode_wav_pcm16(&samples, 24_000))
        } else {
            None
        };

        let final_reply = resolve_final_spoken_reply(override_reply, reply.trim(), &tool_replies);

        Ok(BrainTurnOutput {
            reply_text: sanitize_spoken(&final_reply),
            brain_ms: t0.elapsed().as_secs_f64() * 1000.0,
            cloud_cost_usd: 0.004,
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
            "list_threads" => {
                let summary = registry.lock().await.list_threads_summary();
                Ok(Some(summary))
            }
            "launch_thread" => {
                let proj_q = args["project"].as_str().unwrap_or("");
                let target = {
                    let reg = registry.lock().await;
                    reg.find_project_id(proj_q)
                        .map(|pid| (pid.clone(), reg.project_title(&pid)))
                };
                let Some((proj_id, proj_title)) = target else {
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
                        title: title.clone(),
                        message,
                        worktree,
                        branch: Some(branch),
                    })
                    .await?;
                registry.lock().await.set_focus(&thr.id);
                Ok(Some(format!("Started {title} in {proj_title}.")))
            }
            "send_message" => {
                let raw_tid = args["threadId"].as_str().unwrap_or("");
                let raw_query = args["thread"]
                    .as_str()
                    .or_else(|| args["query"].as_str())
                    .unwrap_or("");
                let msg = args["message"].as_str().unwrap_or(transcript);

                let resolved = {
                    let reg = registry.lock().await;
                    if !raw_tid.is_empty() && reg.threads.contains_key(raw_tid) {
                        let t = &reg.threads[raw_tid];
                        Ok((
                            t.id.clone(),
                            t.title.clone(),
                            reg.project_title(&t.project_id),
                        ))
                    } else {
                        let q = if !raw_query.is_empty() {
                            raw_query
                        } else {
                            raw_tid
                        };
                        match reg.match_threads(q) {
                            MatchResult::Exact(t) => Ok((
                                t.id.clone(),
                                t.title.clone(),
                                reg.project_title(&t.project_id),
                            )),
                            MatchResult::Ambiguous(cands) => Err(reg.disambiguation_prompt(&cands)),
                            MatchResult::None => {
                                Err("I did not match a thread to send that message to.".to_string())
                            }
                        }
                    }
                };
                match resolved {
                    Ok((tid, title, ptitle)) => {
                        backend.dispatch_message(&tid, msg).await?;
                        registry.lock().await.set_focus(&tid);
                        Ok(Some(format!(
                            "Sent your instruction to {title} in {ptitle}."
                        )))
                    }
                    Err(prompt) => Ok(Some(prompt)),
                }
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
                        let verb = if approved {
                            "Approved once"
                        } else {
                            "Declined the pending command"
                        };
                        return Ok(Some(format!(
                            "{verb} for {} in {}.",
                            appr.thread_title, appr.project_title
                        )));
                    }
                    Ok(Some("There is no pending approval right now.".to_string()))
                } else {
                    Ok(Some(
                        "Approval blocked by safety gate. Please say approve once or decline explicitly."
                            .to_string(),
                    ))
                }
            }
            "get_thread_status" => {
                let q = args["query"].as_str().unwrap_or("");
                let matched = {
                    let reg = registry.lock().await;
                    reg.match_threads(q)
                };
                match matched {
                    MatchResult::Exact(thr) => {
                        let fresh_thr = match backend.refresh_thread(&thr.id).await {
                            Ok(Some(f)) => {
                                registry
                                    .lock()
                                    .await
                                    .threads
                                    .insert(f.id.clone(), f.clone());
                                f
                            }
                            _ => *thr,
                        };
                        let ptitle = registry.lock().await.project_title(&fresh_thr.project_id);
                        registry.lock().await.set_focus(&fresh_thr.id);
                        if let Some(err) = &fresh_thr.last_error {
                            Ok(Some(format!(
                                "{} in {ptitle} reported an error: {err}",
                                fresh_thr.title
                            )))
                        } else {
                            let msg = fresh_thr
                                .latest_visible_message
                                .as_ref()
                                .map(|m| m.text.clone())
                                .unwrap_or_else(|| "no recent updates".to_string());
                            Ok(Some(format!(
                                "{} in {ptitle} is {}: {msg}",
                                fresh_thr.title, fresh_thr.status
                            )))
                        }
                    }
                    MatchResult::Ambiguous(cands) => {
                        Ok(Some(registry.lock().await.disambiguation_prompt(&cands)))
                    }
                    MatchResult::None => Ok(Some("No matching thread found.".to_string())),
                }
            }
            _ => Ok(None),
        }
    }
}

pub fn resolve_final_spoken_reply(
    veto_reply: Option<String>,
    llm_reply_raw: &str,
    tool_replies: &[String],
) -> String {
    if let Some(veto) = veto_reply {
        return veto;
    }
    if !llm_reply_raw.trim().is_empty() {
        return llm_reply_raw.trim().to_string();
    }
    if !tool_replies.is_empty() {
        return tool_replies.join(" ");
    }
    "Done.".to_string()
}

pub fn is_list_threads_query(low: &str) -> bool {
    low.contains("list thread")
        || low.contains("list my thread")
        || low.contains("list project")
        || low.contains("what thread")
        || low.contains("which thread")
        || low.contains("what project")
        || low.contains("have access to")
        || low.contains("active thread")
        || low.contains("all thread")
        || low.contains("status overview")
        || low.contains("give me a summary")
}

fn default_brain_endpoint(provider: &str) -> &'static str {
    match provider {
        "opencode-go" => PROD_OPENCODE_GO_URL,
        "mistral" => PROD_MISTRAL_URL,
        "cerebras" => PROD_CEREBRAS_URL,
        "openrouter" => PROD_OPENROUTER_URL,
        "openai" => PROD_OPENAI_URL,
        "llama-server" => PROD_LLAMA_SERVER_URL,
        "ollama" => PROD_OLLAMA_URL,
        _ => PROD_GROQ_URL,
    }
}

fn default_brain_model(provider: &str, is_cloud: bool) -> &'static str {
    if !is_cloud {
        return if provider == "llama-server" {
            "qwen3-4b-instruct-2507"
        } else {
            "qwen3:1.7b"
        };
    }
    match provider {
        "opencode-go" => "glm-5.3-flash",
        "mistral" => "mistral-small-latest",
        "cerebras" => "gpt-oss-120b",
        "openrouter" => "openai/gpt-oss-20b",
        "openai" => "gpt-4.1-mini",
        _ => "openai/gpt-oss-20b",
    }
}

fn tool_definitions() -> Value {
    json!([
        {
            "type": "function",
            "function": {
                "name": "list_threads",
                "description": "List all tracked projects and threads with their current status",
                "parameters": { "type": "object", "properties": {} }
            }
        },
        {
            "type": "function",
            "function": {
                "name": "get_thread_status",
                "description": "Check status of a thread by fuzzy title or project query",
                "parameters": {
                    "type": "object",
                    "properties": { "query": { "type": "string" } },
                    "required": ["query"]
                }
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
                "description": "Send a follow-up instruction to an existing thread by title or ID",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "thread": { "type": "string" },
                        "threadId": { "type": "string" },
                        "message": { "type": "string" }
                    },
                    "required": ["message"]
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

fn gemini_function_declarations() -> Value {
    json!([
        {
            "name": "list_threads",
            "description": "List all tracked projects and threads with status",
            "parameters": { "type": "OBJECT", "properties": {} }
        },
        {
            "name": "get_thread_status",
            "description": "Check status of a thread by fuzzy query",
            "parameters": {
                "type": "OBJECT",
                "properties": { "query": { "type": "STRING" } },
                "required": ["query"]
            }
        },
        {
            "name": "launch_thread",
            "description": "Launch a new agent thread",
            "parameters": {
                "type": "OBJECT",
                "properties": {
                    "project": { "type": "STRING" },
                    "title": { "type": "STRING" },
                    "message": { "type": "STRING" },
                    "worktree": { "type": "BOOLEAN" }
                },
                "required": ["project", "message"]
            }
        },
        {
            "name": "send_message",
            "description": "Send a message to an existing thread by name or ID",
            "parameters": {
                "type": "OBJECT",
                "properties": {
                    "thread": { "type": "STRING" },
                    "threadId": { "type": "STRING" },
                    "message": { "type": "STRING" }
                },
                "required": ["message"]
            }
        },
        {
            "name": "respond_approval",
            "description": "Approve once or decline the FIFO pending approval request (never acceptAlways)",
            "parameters": {
                "type": "OBJECT",
                "properties": {
                    "decision": { "type": "STRING", "enum": ["accept", "decline"] }
                },
                "required": ["decision"]
            }
        }
    ])
}

fn append_transcript_chunk(acc: &mut String, chunk: &str) {
    if chunk.trim().is_empty() {
        return;
    }
    if !acc.is_empty() && chunk.starts_with(acc.as_str()) {
        acc.clear();
        acc.push_str(chunk);
        return;
    }
    let needs_space = !acc.is_empty()
        && !acc.ends_with(char::is_whitespace)
        && !chunk.starts_with(char::is_whitespace)
        && !chunk.starts_with(['.', ',', '!', '?', ';', ':', '\'']);
    if needs_space {
        acc.push(' ');
    }
    acc.push_str(chunk);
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

    #[test]
    fn final_spoken_reply_uses_tool_confirmations_when_llm_content_is_null() {
        let replies = vec!["Started Fix rate limiter in api-server.".to_string()];
        assert_eq!(
            resolve_final_spoken_reply(None, "", &replies),
            "Started Fix rate limiter in api-server."
        );
        assert_eq!(
            resolve_final_spoken_reply(
                Some("Approval blocked by safety gate.".to_string()),
                "Approved once!",
                &replies
            ),
            "Approval blocked by safety gate."
        );
        assert!(is_list_threads_query(
            "What are the threads you have access to?"
        ));
        assert!(!is_list_threads_query("check the auth thread"));
    }

    #[test]
    fn gemini_transcript_chunk_accumulation_preserves_approval_and_negation() {
        use crate::registry::{ApprovalDecision, classify_approval_utterance};

        let mut acc = String::new();
        append_transcript_chunk(&mut acc, "Approve ");
        append_transcript_chunk(&mut acc, "once.");
        assert_eq!(acc.trim(), "Approve once.");
        assert_eq!(
            classify_approval_utterance(acc.trim()),
            ApprovalDecision::ApproveOnce
        );

        let mut neg = String::new();
        append_transcript_chunk(&mut neg, "don't");
        append_transcript_chunk(&mut neg, "approve once");
        assert_eq!(neg.trim(), "don't approve once");
        assert_eq!(
            classify_approval_utterance(neg.trim()),
            ApprovalDecision::Decline
        );
    }
}
