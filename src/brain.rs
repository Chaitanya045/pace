use crate::audio::encode_wav_pcm16;
use crate::backend::{AgentBackend, LaunchThreadParams, t3code::T3CodeDualBackend};
use crate::config::{
    BrainConfig, PROD_CEREBRAS_URL, PROD_GEMINI_LIVE_WS, PROD_GROQ_URL, PROD_LLAMA_SERVER_URL,
    PROD_MISTRAL_URL, PROD_OLLAMA_URL, PROD_OPENAI_URL, PROD_OPENCODE_GO_URL, PROD_OPENROUTER_URL,
};
use crate::registry::{
    ApprovalDecision, MatchResult, SessionRegistry, classify_approval_utterance, sanitize_spoken,
};
use crate::speech::chunker::SmartClauseChunker;
use crate::speech::pcm_pipe::PcmPipeWriter;
use anyhow::{Context, Result, bail};
use base64::Engine;
use futures_util::{SinkExt, StreamExt};
use reqwest::Client;
use serde_json::{Value, json};
use std::collections::{BTreeMap, VecDeque};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::net::TcpStream;
use tokio::sync::{Mutex, mpsc};
use tokio_tungstenite::{
    MaybeTlsStream, WebSocketStream, connect_async,
    tungstenite::{Message, client::IntoClientRequest},
};
use tokio_util::sync::CancellationToken;

/// Immutable byte-for-byte static spoken-first persona prompt (Message 0 for sticky KV prefix cache).
pub const STATIC_SYSTEM_PROMPT: &str = "\
You are PACE, a sharp, natural hands-free voice partner for managing coding agents while walking.
Speak like a helpful senior teammate on a phone call:
- Keep replies to 1-2 short, natural sentences (typically under 25 words) unless asked for detail.
- Use natural spoken contractions (it's, I'll, that's, hasn't) and plain conversational phrasing.
- Never use bullet lists, numbered lists, markdown, code fences, or speak raw IDs, UUIDs, or branch hashes.
- Never recite the full list of threads unless the user explicitly asks what threads exist.
- Lead with a short 4-to-7-word clause followed by a comma or period so audio playback starts immediately.
- Input comes from walking speech-to-text and may contain phonetic mishearings (for example 'off grid' for 'Auth'). Resolve using recent conversation context and ask to clarify when ambiguous.
- Safety: never use acceptAlways. Only call respond_approval when the user explicitly says approve once or decline.
- Answer status questions directly from the live state snapshot without calling list_threads unless asked to refresh.
- If [Already told user: ...] is present, never repeat that acknowledgment or say sure, on it, or checking; jump straight to the actual status, result, or brief confirmation.
- Always respond in English only.";

const MAX_MEMORY_TURNS: usize = 6;

#[derive(Debug, Clone)]
pub struct BrainTurnOutput {
    pub reply_text: String,
    pub brain_ms: f64,
    pub ttft_ms: f64,
    pub cloud_cost_usd: f64,
    pub gemini_audio_wav: Option<Vec<u8>>,
    pub streamed_to_pipe: bool,
    pub streamed_clauses: bool,
}

#[derive(Debug, Clone)]
enum StoredTurn {
    Direct {
        user: String,
        assistant: String,
    },
    WithTools {
        user: String,
        assistant_tool_calls: Value,
        tool_messages: Vec<Value>,
        assistant: String,
    },
}

impl StoredTurn {
    fn assistant_text_mut(&mut self) -> &mut String {
        match self {
            StoredTurn::Direct { assistant, .. } => assistant,
            StoredTurn::WithTools { assistant, .. } => assistant,
        }
    }

    fn push_into(&self, messages: &mut Vec<Value>) {
        match self {
            StoredTurn::Direct { user, assistant } => {
                messages.push(json!({ "role": "user", "content": user }));
                messages.push(json!({ "role": "assistant", "content": assistant }));
            }
            StoredTurn::WithTools {
                user,
                assistant_tool_calls,
                tool_messages,
                assistant,
            } => {
                messages.push(json!({ "role": "user", "content": user }));
                messages.push(json!({
                    "role": "assistant",
                    "content": Value::Null,
                    "tool_calls": assistant_tool_calls,
                }));
                for tm in tool_messages {
                    messages.push(tm.clone());
                }
                messages.push(json!({ "role": "assistant", "content": assistant }));
            }
        }
    }
}

#[derive(Debug, Clone)]
struct ParsedToolCall {
    id: String,
    name: String,
    raw_args: String,
}

#[derive(Debug, Clone)]
struct SseOutcome {
    full_text: String,
    tool_calls: Vec<ParsedToolCall>,
    finish_reason: Option<String>,
    ttft_ms: f64,
    total_ms: f64,
    cost_usd: f64,
    prompt_tokens: u64,
    completion_tokens: u64,
    cancelled: bool,
}

#[allow(dead_code)]
#[derive(Debug, Clone)]
pub enum SpeculativeEvent {
    Delta(String),
    Finished,
    Error(String),
}

/// Safe read-only speculative prefill handle launched on Flux `EagerEndOfTurn`.
/// Never executes any RPC side effects; dropping/cancelling discards all buffered state.
#[allow(dead_code)]
pub struct SpeculativePrefill {
    pub transcript: String,
    pub cancel: CancellationToken,
    pub rx: mpsc::UnboundedReceiver<SpeculativeEvent>,
    pub join: tokio::task::JoinHandle<()>,
}

#[allow(dead_code)]
impl SpeculativePrefill {
    pub fn cancel_and_discard(self) {
        self.cancel.cancel();
        self.join.abort();
    }
}

/// Strict egress hold for native S2S (Gemini Live): holds PCM audio whenever a command
/// approval is pending until `inputTranscription` passes local negation-first verification.
#[derive(Debug, Default)]
pub struct ApprovalEgressHold {
    pub active: bool,
    held_pcm_chunks: Vec<Vec<u8>>,
    pub transcript_verified: bool,
    pub vetoed: bool,
}

impl ApprovalEgressHold {
    pub fn new(pending_approval: bool) -> Self {
        Self {
            active: pending_approval,
            ..Self::default()
        }
    }

    pub fn on_audio_chunk(&mut self, pcm24k_le: Vec<u8>, pipe: Option<&PcmPipeWriter>) -> bool {
        if self.active && !self.transcript_verified {
            self.held_pcm_chunks.push(pcm24k_le);
            return false;
        }
        if self.vetoed {
            return false;
        }
        if let Some(w) = pipe {
            w.push_pcm16_le(&pcm24k_le);
        }
        true
    }

    pub fn evaluate_transcript_and_tool(
        &mut self,
        input_transcript: &str,
        proposed_approval_decision: Option<&str>,
        pipe: Option<&PcmPipeWriter>,
    ) -> bool {
        if !self.active {
            return true;
        }
        let local_dec = classify_approval_utterance(input_transcript);
        let safe = match proposed_approval_decision {
            Some(d) if is_forbidden_approval_decision(d) => false,
            Some("accept") => local_dec == ApprovalDecision::ApproveOnce,
            Some("decline") => local_dec == ApprovalDecision::Decline,
            Some(_) => false,
            None => {
                let low = input_transcript.to_ascii_lowercase();
                !low.contains("accept always") && !low.contains("accept_always")
            }
        };
        self.transcript_verified = true;
        if safe {
            for chunk in self.held_pcm_chunks.drain(..) {
                if let Some(w) = pipe {
                    w.push_pcm16_le(&chunk);
                }
            }
            true
        } else {
            self.vetoed = true;
            self.held_pcm_chunks.clear();
            false
        }
    }
}

struct GeminiLiveSession {
    ws: WebSocketStream<MaybeTlsStream<TcpStream>>,
    turns_completed: usize,
    estimated_tokens: usize,
}

#[derive(Clone)]
pub struct VoiceBrain {
    cfg: BrainConfig,
    sim_base_url: Option<String>,
    api_key: Option<String>,
    http: Client,
    session_id: String,
    memory: Arc<Mutex<VecDeque<StoredTurn>>>,
    gemini_session: Arc<Mutex<Option<GeminiLiveSession>>>,
}

impl VoiceBrain {
    pub fn new(cfg: BrainConfig, sim_base_url: Option<String>, api_key: Option<String>) -> Self {
        Self {
            cfg,
            sim_base_url: sim_base_url.map(|s| s.trim_end_matches('/').to_string()),
            api_key,
            http: Client::builder()
                .user_agent(concat!("pace/", env!("CARGO_PKG_VERSION")))
                .timeout(Duration::from_secs(30))
                .build()
                .unwrap_or_else(|_| Client::new()),
            session_id: format!("pace-{}", uuid::Uuid::new_v4().simple()),
            memory: Arc::new(Mutex::new(VecDeque::with_capacity(MAX_MEMORY_TURNS + 1))),
            gemini_session: Arc::new(Mutex::new(None)),
        }
    }

    pub fn uses_llm(&self) -> bool {
        self.cfg.mode == "cloud" || matches!(self.cfg.provider.as_str(), "ollama" | "llama-server")
    }

    pub async fn reset_conversation(&self) {
        self.memory.lock().await.clear();
        if let Some(mut sess) = self.gemini_session.lock().await.take() {
            let _ = sess.ws.close(None).await;
        }
    }

    pub async fn truncate_last_assistant_to_played_ms(&self, played_ms: u64, total_ms: u64) {
        let mut mem = self.memory.lock().await;
        let Some(last) = mem.back_mut() else {
            return;
        };
        let txt = last.assistant_text_mut();
        truncate_text_to_played_ms(txt, played_ms, total_ms);
    }

    async fn push_turn(&self, turn: StoredTurn) {
        let mut mem = self.memory.lock().await;
        if mem.len() >= MAX_MEMORY_TURNS {
            mem.pop_front();
        }
        mem.push_back(turn);
    }

    async fn build_context_summary(&self, registry: &Arc<Mutex<SessionRegistry>>) -> String {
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
    }

    async fn build_messages(
        &self,
        context_summary: &str,
        transcript: &str,
        already_acknowledged: Option<&str>,
    ) -> Vec<Value> {
        let mem = self.memory.lock().await;
        let mut msgs = Vec::with_capacity(2 + mem.len() * 4);
        msgs.push(json!({ "role": "system", "content": STATIC_SYSTEM_PROMPT }));
        for t in mem.iter() {
            t.push_into(&mut msgs);
        }
        let user_content = match already_acknowledged {
            Some(ack) if !ack.trim().is_empty() => format!(
                "[Live state: {context_summary}]\n[Already told user: \"{ack}\"]\nUser said: {transcript}"
            ),
            _ => format!("[Live state: {context_summary}]\nUser said: {transcript}"),
        };
        msgs.push(json!({
            "role": "user",
            "content": user_content,
        }));
        msgs
    }

    fn resolve_openai_url(&self, is_cloud: bool) -> (String, bool) {
        let provider = self.cfg.provider.as_str();
        if !is_cloud {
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
            match provider {
                "opencode-go" => (format!("{base}/cloud-sim/opencode-go/chat"), true),
                "openrouter" => (
                    format!("{base}/cloud-sim/openrouter/chat/completions"),
                    true,
                ),
                _ => (format!("{base}/cloud-sim/groq/chat"), true),
            }
        } else {
            let default_ep = default_brain_endpoint(provider);
            let ep = self.cfg.endpoint.as_deref().unwrap_or(default_ep);
            (
                format!("{}/chat/completions", ep.trim_end_matches('/')),
                false,
            )
        }
    }

    fn build_openai_payload(
        &self,
        messages: Vec<Value>,
        is_cloud: bool,
        stream: bool,
        include_tools: bool,
    ) -> (Value, String) {
        let provider = self.cfg.provider.as_str();
        let default_model = default_brain_model(provider, is_cloud);
        let model = self.cfg.model.as_deref().unwrap_or(default_model);

        let mut payload = json!({
            "model": model,
            "messages": messages,
            "stream": stream,
        });
        if include_tools {
            payload["tools"] = tool_definitions();
            payload["tool_choice"] = json!("auto");
        }

        match provider {
            "groq" => {
                payload["temperature"] = json!(0.2);
                payload["max_completion_tokens"] = json!(512);
                payload["reasoning_effort"] = json!("low");
                payload["include_reasoning"] = json!(false);
            }
            "opencode-go" => {
                payload["temperature"] = json!(0.2);
                payload["max_tokens"] = json!(512);
                payload["reasoning_effort"] = json!("none");
            }
            "openrouter" => {
                payload["temperature"] = json!(0.2);
                payload["session_id"] = json!(&self.session_id);
                let mut provider_cfg = json!({
                    "sort": "latency",
                    "allow_fallbacks": true,
                    "require_parameters": true,
                    "preferred_max_latency": { "p90": 1.0 }
                });
                if self.cfg.zdr == Some(true) {
                    provider_cfg["zdr"] = json!(true);
                }
                payload["provider"] = provider_cfg;
                if stream {
                    payload["stream_options"] = json!({ "include_usage": true });
                }
                apply_openrouter_reasoning(model, &mut payload);
            }
            "ollama" => {
                payload["temperature"] = json!(0.1);
                payload["max_tokens"] = json!(256);
                payload["reasoning_effort"] = json!("none");
                payload["keep_alive"] = json!("30m");
            }
            "llama-server" => {
                payload["temperature"] = json!(0.1);
                payload["max_tokens"] = json!(256);
                payload["cache_prompt"] = json!(true);
                payload["chat_template_kwargs"] = json!({ "enable_thinking": false });
            }
            _ => {
                payload["temperature"] = json!(0.2);
                payload["max_tokens"] = json!(512);
            }
        }
        (payload, model.to_string())
    }

    fn decorate_openai_req(
        &self,
        url: &str,
        payload: &Value,
        send_auth: bool,
        provider: &str,
    ) -> Result<reqwest::RequestBuilder> {
        let mut req = self.http.post(url).json(payload);
        if provider == "opencode-go" {
            req = req.header("x-opencode-session", &self.session_id);
        } else if provider == "openrouter" {
            req = req
                .header("HTTP-Referer", "https://github.com/Chaitanya045/pace")
                .header("X-OpenRouter-Title", "PACE Voice Coordinator")
                .header("X-Title", "PACE Voice Coordinator")
                .header("X-OpenRouter-Categories", "cli-agent,personal-agent")
                .header("x-session-id", &self.session_id);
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
        Ok(req)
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
                    .handle_cloud_gemini_live(
                        transcript,
                        pcm16_for_multimodal,
                        registry,
                        backend,
                        None,
                        CancellationToken::new(),
                    )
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

    /// Streaming turn handler for live Discord/SIP calls:
    /// - Emits natural spoken clauses immediately into `clause_tx` as SSE deltas arrive.
    /// - Emits an optional 90 ms earcon signal on `earcon_tx` if a 2-turn read tool exceeds 350 ms.
    /// - Aborts truncated tool calls cleanly on `finish_reason == "length"` with zero RPC dispatch.
    #[allow(clippy::too_many_arguments)]
    pub async fn handle_turn_streaming(
        &self,
        transcript: &str,
        pcm16_for_multimodal: Option<&[i16]>,
        registry: &Arc<Mutex<SessionRegistry>>,
        backend: &Arc<T3CodeDualBackend>,
        clause_tx: mpsc::UnboundedSender<String>,
        earcon_tx: mpsc::UnboundedSender<()>,
        pipe_writer: Option<&PcmPipeWriter>,
        cancel: CancellationToken,
        already_acknowledged: Option<&str>,
    ) -> Result<BrainTurnOutput> {
        if self.cfg.mode == "cloud" && self.cfg.provider == "gemini-live" {
            return self
                .handle_cloud_gemini_live(
                    transcript,
                    pcm16_for_multimodal,
                    registry,
                    backend,
                    pipe_writer,
                    cancel,
                )
                .await;
        }

        let is_cloud = self.cfg.mode == "cloud";
        let is_local_llm = matches!(self.cfg.provider.as_str(), "ollama" | "llama-server");
        if !is_cloud && !is_local_llm {
            let out = self
                .handle_local_deterministic(transcript, registry, backend)
                .await?;
            let _ = clause_tx.send(out.reply_text.clone());
            return Ok(BrainTurnOutput {
                streamed_clauses: true,
                ..out
            });
        }

        let t0 = Instant::now();
        let context_summary = self.build_context_summary(registry).await;
        let messages = self
            .build_messages(&context_summary, transcript, already_acknowledged)
            .await;
        let (url, is_sim) = self.resolve_openai_url(is_cloud);
        let provider = self.cfg.provider.as_str();
        let (payload, model) = self.build_openai_payload(messages.clone(), is_cloud, true, true);

        let mut chunker = SmartClauseChunker::new();
        let outcome = self
            .run_sse_turn(
                &url,
                &payload,
                is_cloud && !is_sim,
                provider,
                Some(&clause_tx),
                Some(&mut chunker),
                cancel.clone(),
            )
            .await?;

        if outcome.cancelled {
            return Ok(BrainTurnOutput {
                reply_text: sanitize_spoken(&outcome.full_text),
                brain_ms: outcome.total_ms,
                ttft_ms: outcome.ttft_ms,
                cloud_cost_usd: estimate_brain_cost(
                    is_cloud,
                    provider,
                    &model,
                    outcome.cost_usd,
                    outcome.prompt_tokens,
                    outcome.completion_tokens,
                ),
                gemini_audio_wav: None,
                streamed_to_pipe: false,
                streamed_clauses: true,
            });
        }

        // P0 Fix #4: abort truncated tool calls cleanly with ZERO RPC dispatch.
        if outcome.finish_reason.as_deref() == Some("length") && !outcome.tool_calls.is_empty() {
            let msg = "That reply got cut short before I could run any action. Please say that once more.".to_string();
            let _ = clause_tx.send(msg.clone());
            return Ok(BrainTurnOutput {
                reply_text: msg,
                brain_ms: t0.elapsed().as_secs_f64() * 1000.0,
                ttft_ms: outcome.ttft_ms,
                cloud_cost_usd: estimate_brain_cost(
                    is_cloud,
                    provider,
                    &model,
                    outcome.cost_usd,
                    outcome.prompt_tokens,
                    outcome.completion_tokens,
                ),
                gemini_audio_wav: None,
                streamed_to_pipe: false,
                streamed_clauses: true,
            });
        }

        if let Some(tail) = chunker.finish() {
            let _ = clause_tx.send(tail);
        }

        let mut total_cost = estimate_brain_cost(
            is_cloud,
            provider,
            &model,
            outcome.cost_usd,
            outcome.prompt_tokens,
            outcome.completion_tokens,
        );

        let mut tool_replies = Vec::new();
        let mut veto_reply: Option<String> = None;
        let mut needs_read_synthesis = false;
        let mut assistant_tool_calls_json = Vec::new();
        let mut tool_result_msgs = Vec::new();
        let mut truncated_json_error = false;

        if !outcome.tool_calls.is_empty() {
            let earcon_cancel = cancel.child_token();
            let has_read_tool = outcome
                .tool_calls
                .iter()
                .any(|tc| matches!(tc.name.as_str(), "get_thread_status" | "list_threads"));
            let earcon_task = if has_read_tool && already_acknowledged.is_none() {
                let ec = earcon_cancel.clone();
                let etx = earcon_tx.clone();
                Some(tokio::spawn(async move {
                    tokio::select! {
                        biased;
                        _ = ec.cancelled() => {}
                        _ = tokio::time::sleep(Duration::from_millis(350)) => {
                            let _ = etx.send(());
                        }
                    }
                }))
            } else {
                None
            };

            for call in &outcome.tool_calls {
                let Ok(args) = serde_json::from_str::<Value>(&call.raw_args) else {
                    // Never substitute json!({}) for unparseable/truncated tool arguments.
                    truncated_json_error = true;
                    break;
                };
                if matches!(call.name.as_str(), "get_thread_status" | "list_threads") {
                    needs_read_synthesis = true;
                }
                let call_id = if call.id.is_empty() {
                    format!("call_{}", uuid::Uuid::new_v4().simple())
                } else {
                    call.id.clone()
                };
                if let Some(tool_out) = self
                    .execute_tool_call(&call.name, &args, transcript, registry, backend)
                    .await?
                {
                    if tool_out.starts_with("Approval blocked by safety gate") {
                        veto_reply = Some(tool_out.clone());
                    } else {
                        tool_replies.push(tool_out.clone());
                    }
                    assistant_tool_calls_json.push(json!({
                        "id": call_id,
                        "type": "function",
                        "function": {
                            "name": call.name,
                            "arguments": call.raw_args,
                        }
                    }));
                    tool_result_msgs.push(json!({
                        "role": "tool",
                        "tool_call_id": call_id,
                        "content": tool_out,
                    }));
                }
            }

            earcon_cancel.cancel();
            if let Some(t) = earcon_task {
                let _ = t.await;
            }
        }

        if truncated_json_error {
            let msg = "I could not safely parse that action request. Please repeat it.".to_string();
            let _ = clause_tx.send(msg.clone());
            return Ok(BrainTurnOutput {
                reply_text: msg,
                brain_ms: t0.elapsed().as_secs_f64() * 1000.0,
                ttft_ms: outcome.ttft_ms,
                cloud_cost_usd: total_cost,
                gemini_audio_wav: None,
                streamed_to_pipe: false,
                streamed_clauses: true,
            });
        }

        // Always run 2nd SSE read-synthesis when a read tool ran without veto (even if LLM emitted a preamble).
        let mut final_text = if let Some(veto) = veto_reply {
            let _ = clause_tx.send(veto.clone());
            veto
        } else if needs_read_synthesis && !tool_result_msgs.is_empty() && !cancel.is_cancelled() {
            let mut msgs2 = messages;
            msgs2.push(json!({
                "role": "assistant",
                "content": Value::Null,
                "tool_calls": assistant_tool_calls_json,
            }));
            for tm in &tool_result_msgs {
                msgs2.push(tm.clone());
            }
            let (payload2, _) = self.build_openai_payload(msgs2, is_cloud, true, false);
            let mut chunker2 = SmartClauseChunker::new();
            match self
                .run_sse_turn(
                    &url,
                    &payload2,
                    is_cloud && !is_sim,
                    provider,
                    Some(&clause_tx),
                    Some(&mut chunker2),
                    cancel.clone(),
                )
                .await
            {
                Ok(out2) => {
                    if let Some(tail) = chunker2.finish() {
                        let _ = clause_tx.send(tail);
                    }
                    total_cost += estimate_brain_cost(
                        is_cloud,
                        provider,
                        &model,
                        out2.cost_usd,
                        out2.prompt_tokens,
                        out2.completion_tokens,
                    );
                    if !out2.full_text.trim().is_empty() {
                        out2.full_text.trim().to_string()
                    } else {
                        let fallback = tool_replies.join(" ");
                        if !fallback.is_empty() {
                            let _ = clause_tx.send(fallback.clone());
                        }
                        fallback
                    }
                }
                Err(_) => {
                    let fallback = tool_replies.join(" ");
                    if !fallback.is_empty() {
                        let _ = clause_tx.send(fallback.clone());
                    }
                    fallback
                }
            }
        } else {
            let needs_explicit_tool_feedback = tool_replies.iter().any(|r| {
                r.starts_with("Do you mean ")
                    || r.starts_with("I did not match ")
                    || r.starts_with("No matching ")
                    || r.starts_with("There is no pending ")
            });
            let resolved = resolve_final_spoken_reply(None, &outcome.full_text, &tool_replies);
            if (outcome.full_text.trim().is_empty() || needs_explicit_tool_feedback)
                && !tool_replies.is_empty()
            {
                let msg = if needs_explicit_tool_feedback {
                    tool_replies.join(" ")
                } else {
                    resolved.clone()
                };
                if !msg.is_empty() {
                    let _ = clause_tx.send(msg.clone());
                }
                msg
            } else {
                if outcome.full_text.trim().is_empty() && !resolved.is_empty() {
                    let _ = clause_tx.send(resolved.clone());
                }
                resolved
            }
        };

        final_text = sanitize_spoken(&final_text);
        if !outcome.cancelled {
            let stored = if !assistant_tool_calls_json.is_empty() && !tool_result_msgs.is_empty() {
                StoredTurn::WithTools {
                    user: transcript.to_string(),
                    assistant_tool_calls: Value::Array(assistant_tool_calls_json),
                    tool_messages: tool_result_msgs,
                    assistant: final_text.clone(),
                }
            } else {
                StoredTurn::Direct {
                    user: transcript.to_string(),
                    assistant: final_text.clone(),
                }
            };
            self.push_turn(stored).await;
        }

        Ok(BrainTurnOutput {
            reply_text: final_text,
            brain_ms: t0.elapsed().as_secs_f64() * 1000.0,
            ttft_ms: outcome.ttft_ms,
            cloud_cost_usd: total_cost,
            gemini_audio_wav: None,
            streamed_to_pipe: false,
            streamed_clauses: true,
        })
    }

    /// Launches a strictly read-only speculative SSE run (zero RPC calls, zero tool execution).
    #[allow(dead_code)]
    pub async fn spawn_readonly_speculation(
        &self,
        transcript: String,
        registry: &Arc<Mutex<SessionRegistry>>,
        cancel: CancellationToken,
    ) -> SpeculativePrefill {
        let context_summary = self.build_context_summary(registry).await;
        let messages = self
            .build_messages(&context_summary, &transcript, None)
            .await;
        let is_cloud = self.cfg.mode == "cloud";
        let (url, is_sim) = self.resolve_openai_url(is_cloud);
        let provider = self.cfg.provider.clone();
        let (payload, _) = self.build_openai_payload(messages, is_cloud, true, false);
        let brain = self.clone();
        let (tx, rx) = mpsc::unbounded_channel();
        let c = cancel.clone();
        let join = tokio::spawn(async move {
            let (delta_tx, mut delta_rx) = mpsc::unbounded_channel();
            let fwd_tx = tx.clone();
            let fwd = tokio::spawn(async move {
                while let Some(d) = delta_rx.recv().await {
                    let _ = fwd_tx.send(SpeculativeEvent::Delta(d));
                }
            });
            match brain
                .run_sse_turn(
                    &url,
                    &payload,
                    is_cloud && !is_sim,
                    &provider,
                    Some(&delta_tx),
                    None,
                    c,
                )
                .await
            {
                Ok(_) => {
                    drop(delta_tx);
                    let _ = fwd.await;
                    let _ = tx.send(SpeculativeEvent::Finished);
                }
                Err(e) => {
                    drop(delta_tx);
                    let _ = fwd.await;
                    let _ = tx.send(SpeculativeEvent::Error(e.to_string()));
                }
            }
        });
        SpeculativePrefill {
            transcript,
            cancel,
            rx,
            join,
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn run_sse_turn(
        &self,
        url: &str,
        payload: &Value,
        send_auth: bool,
        provider: &str,
        clause_tx: Option<&mpsc::UnboundedSender<String>>,
        mut chunker: Option<&mut SmartClauseChunker>,
        cancel: CancellationToken,
    ) -> Result<SseOutcome> {
        let t0 = Instant::now();
        let req = self.decorate_openai_req(url, payload, send_auth, provider)?;
        let resp = tokio::select! {
            biased;
            _ = cancel.cancelled() => {
                return Ok(SseOutcome {
                    full_text: String::new(),
                    tool_calls: Vec::new(),
                    finish_reason: None,
                    ttft_ms: 0.0,
                    total_ms: t0.elapsed().as_secs_f64() * 1000.0,
                    cost_usd: 0.0,
                    prompt_tokens: 0,
                    completion_tokens: 0,
                    cancelled: true,
                });
            }
            r = req.send() => r?.error_for_status()?
        };

        let mut stream = resp.bytes_stream();
        let mut line_buf = String::new();
        let mut full_text = String::new();
        let mut ttft_ms: Option<f64> = None;
        let mut cost_usd = 0.0;
        let mut prompt_tokens = 0u64;
        let mut completion_tokens = 0u64;
        let mut finish_reason: Option<String> = None;
        let mut tc_acc: BTreeMap<usize, (String, String, String)> = BTreeMap::new();
        let mut cancelled = false;

        loop {
            let next = tokio::select! {
                biased;
                _ = cancel.cancelled() => {
                    cancelled = true;
                    break;
                }
                c = stream.next() => c
            };
            let Some(chunk_res) = next else { break };
            let chunk = chunk_res?;
            line_buf.push_str(&String::from_utf8_lossy(&chunk));

            while let Some(nl) = line_buf.find('\n') {
                let line = line_buf[..nl].trim().to_string();
                line_buf.drain(..=nl);
                let Some(data) = line.strip_prefix("data:") else {
                    continue;
                };
                let data = data.trim();
                if data.is_empty() || data == "[DONE]" {
                    continue;
                }
                let Ok(v) = serde_json::from_str::<Value>(data) else {
                    continue;
                };
                if let Some(usage) = v.get("usage").filter(|u| u.is_object()) {
                    if let Some(c) = usage["cost"].as_f64() {
                        cost_usd = c;
                    }
                    prompt_tokens = usage["prompt_tokens"].as_u64().unwrap_or(prompt_tokens);
                    completion_tokens = usage["completion_tokens"]
                        .as_u64()
                        .unwrap_or(completion_tokens);
                }
                if let Some(fr) = v["choices"][0]["finish_reason"].as_str()
                    && !fr.is_empty()
                {
                    finish_reason = Some(fr.to_string());
                }
                if let Some(delta) = v["choices"][0].get("delta") {
                    if let Some(content) = delta["content"].as_str()
                        && !content.is_empty()
                    {
                        if ttft_ms.is_none() {
                            ttft_ms = Some(t0.elapsed().as_secs_f64() * 1000.0);
                        }
                        full_text.push_str(content);
                        if let Some(tx) = clause_tx {
                            if let Some(ch) = chunker.as_deref_mut() {
                                for clause in ch.push_delta(content) {
                                    let _ = tx.send(clause);
                                }
                            } else {
                                let _ = tx.send(content.to_string());
                            }
                        }
                    }
                    if let Some(tcs) = delta["tool_calls"].as_array() {
                        if ttft_ms.is_none() {
                            ttft_ms = Some(t0.elapsed().as_secs_f64() * 1000.0);
                        }
                        for tc in tcs {
                            let idx = tc["index"].as_u64().unwrap_or(0) as usize;
                            let entry = tc_acc
                                .entry(idx)
                                .or_insert_with(|| (String::new(), String::new(), String::new()));
                            if let Some(id) = tc["id"].as_str() {
                                entry.0 = id.to_string();
                            }
                            if let Some(name) = tc["function"]["name"].as_str() {
                                entry.1.push_str(name);
                            }
                            if let Some(args) = tc["function"]["arguments"].as_str() {
                                entry.2.push_str(args);
                            }
                        }
                    }
                }
            }
        }

        let tool_calls = tc_acc
            .into_values()
            .filter(|(_, name, _)| !name.is_empty())
            .map(|(id, name, raw_args)| ParsedToolCall { id, name, raw_args })
            .collect();
        let total_ms = t0.elapsed().as_secs_f64() * 1000.0;
        Ok(SseOutcome {
            full_text,
            tool_calls,
            finish_reason,
            ttft_ms: ttft_ms.unwrap_or(total_ms),
            total_ms,
            cost_usd,
            prompt_tokens,
            completion_tokens,
            cancelled,
        })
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
                    let reply = sanitize_spoken(&format!(
                        "Approved once for {} in {}.",
                        appr.thread_title, appr.project_title
                    ));
                    return Ok(instant_out(reply, t0));
                }
                ApprovalDecision::Decline => {
                    backend
                        .respond_runtime_request(&appr.thread_id, &appr.request_id, "decline")
                        .await?;
                    registry.lock().await.pop_approval(&appr.request_id);
                    let reply = sanitize_spoken(&format!(
                        "Declined the pending command for {} in {}.",
                        appr.thread_title, appr.project_title
                    ));
                    return Ok(instant_out(reply, t0));
                }
                ApprovalDecision::RejectedFiller => {
                    let reply = sanitize_spoken(&format!(
                        "Still waiting on {} in {}. Please say approve once or decline explicitly.",
                        appr.thread_title, appr.project_title
                    ));
                    return Ok(instant_out(reply, t0));
                }
                ApprovalDecision::NotApprovalIntent => {}
            }
        }

        // 1.5 Open listing queries
        if is_list_threads_query(&low) {
            let summary = registry.lock().await.list_threads_summary();
            return Ok(instant_out(summary, t0));
        }

        // 2. Error / failure query with on-demand backend refresh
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
            return Ok(instant_out(sanitize_spoken(&reply), t0));
        }

        // 3. Multi-intent launch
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
                return Ok(instant_out(
                    "Which project should I start the new thread in?".to_string(),
                    t0,
                ));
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
            return Ok(instant_out(sanitize_spoken(&reply), t0));
        }

        // 4. Follow-up dispatch
        if low.starts_with("tell ") || low.starts_with("ask ") || low.starts_with("send ") {
            let match_res = { registry.lock().await.match_threads(&low) };
            match match_res {
                MatchResult::Exact(thr) => {
                    let ptitle = registry.lock().await.project_title(&thr.project_id);
                    backend.dispatch_message(&thr.id, transcript).await?;
                    registry.lock().await.set_focus(&thr.id);
                    return Ok(instant_out(
                        sanitize_spoken(&format!(
                            "Sent your instruction to {} in {ptitle}.",
                            thr.title
                        )),
                        t0,
                    ));
                }
                MatchResult::Ambiguous(cands) => {
                    let prompt = registry.lock().await.disambiguation_prompt(&cands);
                    return Ok(instant_out(prompt, t0));
                }
                MatchResult::None => {}
            }
        }

        // 5. General thread status lookup
        let match_res = { registry.lock().await.match_threads(&low) };
        match match_res {
            MatchResult::Ambiguous(cands) => {
                let prompt = registry.lock().await.disambiguation_prompt(&cands);
                Ok(instant_out(prompt, t0))
            }
            MatchResult::Exact(thr) => {
                let ptitle = registry.lock().await.project_title(&thr.project_id);
                registry.lock().await.set_focus(&thr.id);
                let msg = thr
                    .latest_visible_message
                    .as_ref()
                    .map(|m| m.text.clone())
                    .unwrap_or_else(|| "no recent updates".to_string());
                Ok(instant_out(
                    sanitize_spoken(&format!(
                        "{} in {ptitle} is {}: {msg}",
                        thr.title, thr.status
                    )),
                    t0,
                ))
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
                Ok(instant_out(sanitize_spoken(&reply), t0))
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
        let context_summary = self.build_context_summary(registry).await;
        let messages = self
            .build_messages(&context_summary, transcript, None)
            .await;
        let provider = self.cfg.provider.as_str();
        let (url, is_sim) = self.resolve_openai_url(is_cloud);
        let (payload, model) = self.build_openai_payload(messages, is_cloud, false, true);

        let resp = self
            .send_openai_chat(&url, &payload, is_cloud && !is_sim, provider)
            .await?;
        let msg = &resp["choices"][0]["message"];
        let finish_reason = resp["choices"][0]["finish_reason"].as_str();
        let reply_raw = msg["content"].as_str().unwrap_or("").trim().to_string();

        let mut tool_replies = Vec::new();
        let mut veto_reply: Option<String> = None;
        if let Some(calls) = msg["tool_calls"].as_array() {
            if finish_reason == Some("length") {
                return Ok(instant_out(
                    "That reply got cut short before I could run any action. Please say that once more."
                        .to_string(),
                    t0,
                ));
            }
            for call in calls {
                let name = call["function"]["name"].as_str().unwrap_or("");
                let args_str = call["function"]["arguments"].as_str().unwrap_or("");
                let Ok(args) = serde_json::from_str::<Value>(args_str) else {
                    veto_reply = Some(
                        "I could not safely parse that action request. Please repeat it."
                            .to_string(),
                    );
                    break;
                };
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

        let final_reply = sanitize_spoken(&resolve_final_spoken_reply(
            veto_reply,
            &reply_raw,
            &tool_replies,
        ));
        self.push_turn(StoredTurn::Direct {
            user: transcript.to_string(),
            assistant: final_reply.clone(),
        })
        .await;

        let exact_cost = resp["usage"]["cost"].as_f64().unwrap_or(0.0);
        let p_toks = resp["usage"]["prompt_tokens"].as_u64().unwrap_or(0);
        let c_toks = resp["usage"]["completion_tokens"].as_u64().unwrap_or(0);
        let cloud_cost_usd =
            estimate_brain_cost(is_cloud, provider, &model, exact_cost, p_toks, c_toks);

        let dt = t0.elapsed().as_secs_f64() * 1000.0;
        Ok(BrainTurnOutput {
            reply_text: final_reply,
            brain_ms: dt,
            ttft_ms: dt,
            cloud_cost_usd,
            gemini_audio_wav: None,
            streamed_to_pipe: false,
            streamed_clauses: false,
        })
    }

    async fn send_openai_chat(
        &self,
        url: &str,
        payload: &Value,
        send_auth: bool,
        provider: &str,
    ) -> Result<Value> {
        let req = self.decorate_openai_req(url, payload, send_auth, provider)?;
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
                let retry_req = self.decorate_openai_req(url, &retry, send_auth, provider)?;
                return Ok(retry_req.send().await?.error_for_status()?.json().await?);
            }
            bail!("Groq chat completions failed (400): {err_text}");
        }
        Ok(resp.error_for_status()?.json().await?)
    }

    async fn ensure_gemini_session(
        &self,
        transcript_hint: &str,
        registry: &Arc<Mutex<SessionRegistry>>,
    ) -> Result<()> {
        let mut guard = self.gemini_session.lock().await;
        if guard.is_some() {
            return Ok(());
        }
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
            if !transcript_hint.is_empty()
                && let Ok(hv) = reqwest::header::HeaderValue::from_str(transcript_hint)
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
        let context_summary = self.build_context_summary(registry).await;
        ws.send(Message::Text(
            json!({
                "setup": {
                    "model": model,
                    "systemInstruction": {
                        "parts": [{ "text": format!("{STATIC_SYSTEM_PROMPT}\n{context_summary}") }]
                    },
                    "generationConfig": {
                        "responseModalities": ["AUDIO"],
                        "speechConfig": {
                            "voiceConfig": { "prebuiltVoiceConfig": { "voiceName": "Aoede" } }
                        }
                    },
                    "inputAudioTranscription": {},
                    "outputAudioTranscription": {},
                    "contextWindowCompression": {
                        "triggerTokens": 320,
                        "slidingWindow": { "targetTokens": 160 }
                    },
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
        let _ = tokio::time::timeout(Duration::from_secs(5), ws.next()).await;
        *guard = Some(GeminiLiveSession {
            ws,
            turns_completed: 0,
            estimated_tokens: 0,
        });
        Ok(())
    }

    async fn handle_cloud_gemini_live(
        &self,
        transcript: &str,
        pcm16: Option<&[i16]>,
        registry: &Arc<Mutex<SessionRegistry>>,
        backend: &Arc<T3CodeDualBackend>,
        pipe_writer: Option<&PcmPipeWriter>,
        cancel: CancellationToken,
    ) -> Result<BrainTurnOutput> {
        let t0 = Instant::now();
        self.ensure_gemini_session(transcript, registry).await?;
        let pending_approval = registry.lock().await.peek_approval().is_some();
        let mut egress_hold = ApprovalEgressHold::new(pending_approval);

        let mut guard = self.gemini_session.lock().await;
        let sess = guard
            .as_mut()
            .context("Gemini Live session missing after connect")?;

        if let Some(samples) = pcm16 {
            sess.ws
                .send(Message::Text(
                    json!({ "realtimeInput": { "activityStart": {} } })
                        .to_string()
                        .into(),
                ))
                .await?;
            // Gate silent leading/trailing frames locally inside the pre-captured turn.
            for chunk in samples.chunks(1_600) {
                let mut raw = Vec::with_capacity(chunk.len() * 2);
                for &s in chunk {
                    raw.extend_from_slice(&s.to_le_bytes());
                }
                let b64 = base64::engine::general_purpose::STANDARD.encode(&raw);
                sess.ws
                    .send(Message::Text(
                        json!({
                            "realtimeInput": {
                                "audio": { "mimeType": "audio/pcm;rate=16000", "data": b64 }
                            }
                        })
                        .to_string()
                        .into(),
                    ))
                    .await?;
            }
            let end_msg = if self.sim_base_url.is_some() && !transcript.is_empty() {
                json!({ "realtimeInput": { "activityEnd": {}, "simTranscript": transcript } })
            } else {
                json!({ "realtimeInput": { "activityEnd": {} } })
            };
            sess.ws
                .send(Message::Text(end_msg.to_string().into()))
                .await?;
        } else {
            sess.ws
                .send(Message::Text(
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
        let mut proposed_approval_dec: Option<String> = None;
        let mut ttfa_ms: Option<f64> = None;
        let mut sent_tool_response = false;
        let mut tool_response_same_frame_as_complete = false;
        let mut stream_closed = false;
        let mut streamed_to_pipe = false;
        let mut cost_usd = 0.004;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(15);

        loop {
            let next_msg = tokio::select! {
                biased;
                _ = cancel.cancelled() => break,
                m = tokio::time::timeout_at(deadline, sess.ws.next()) => m,
            };
            let txt = match next_msg {
                Ok(Some(Ok(Message::Text(t)))) => t.to_string(),
                Ok(Some(Ok(Message::Binary(b)))) => match String::from_utf8(b.to_vec()) {
                    Ok(s) => s,
                    Err(_) => continue,
                },
                Ok(Some(Ok(Message::Ping(_)))) | Ok(Some(Ok(Message::Pong(_)))) => continue,
                _ => {
                    stream_closed = true;
                    break;
                }
            };
            let v: Value = serde_json::from_str(&txt)?;
            // P0 Fix #3: always accumulate inputTranscription chunks, never overwrite.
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
                    if name == "respond_approval" {
                        proposed_approval_dec = args["decision"].as_str().map(str::to_string);
                    }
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
                    let _ = sess
                        .ws
                        .send(Message::Text(
                            json!({ "toolResponse": { "functionResponses": fn_responses } })
                                .to_string()
                                .into(),
                        ))
                        .await;
                    sent_tool_response = true;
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
                            if pipe_writer.is_some() {
                                let pushed = egress_hold.on_audio_chunk(bytes.clone(), pipe_writer);
                                if pushed {
                                    streamed_to_pipe = true;
                                    if ttfa_ms.is_none() {
                                        ttfa_ms = Some(t0.elapsed().as_secs_f64() * 1000.0);
                                    }
                                }
                            }
                            raw_pcm24k.extend_from_slice(&bytes);
                        }
                    }
                }
            }
            if let Some(c) = v
                .pointer("/usageMetadata/estimatedCostUsd")
                .and_then(|x| x.as_f64())
            {
                cost_usd = c;
            }
            let turn_complete = v
                .pointer("/serverContent/turnComplete")
                .and_then(|x| x.as_bool())
                .unwrap_or(false);
            if turn_complete {
                if sent_tool_response
                    && v.pointer("/toolCall/functionCalls")
                        .and_then(|x| x.as_array())
                        .is_some()
                {
                    tool_response_same_frame_as_complete = true;
                }
                break;
            }
        }

        if egress_hold.active {
            let safe = egress_hold.evaluate_transcript_and_tool(
                &effective_transcript,
                proposed_approval_dec.as_deref(),
                pipe_writer,
            );
            if safe {
                if pipe_writer.is_some() && !raw_pcm24k.is_empty() {
                    streamed_to_pipe = true;
                }
                if ttfa_ms.is_none() {
                    ttfa_ms = Some(t0.elapsed().as_secs_f64() * 1000.0);
                }
            } else {
                raw_pcm24k.clear();
                sim_wav = None;
            }
        }

        if tool_response_same_frame_as_complete && !stream_closed && !cancel.is_cancelled() {
            let _ = tokio::time::timeout(Duration::from_millis(400), sess.ws.next()).await;
        }
        sess.turns_completed += 1;
        sess.estimated_tokens += (effective_transcript.len() + reply.len()) / 4 + 50;
        if stream_closed {
            *guard = None;
        }
        drop(guard);

        let wav_out = if override_reply.is_some() {
            None
        } else if let Some(w) = sim_wav {
            if let Some(pw) = pipe_writer
                && !streamed_to_pipe
            {
                let mut unpacker = crate::speech::pcm_pipe::StreamingWavUnpacker::new(24_000);
                let mut pcm = Vec::new();
                unpacker.feed(&w, |chunk| pcm.extend_from_slice(chunk));
                if !pcm.is_empty() {
                    pw.push_pcm16_le(&pcm);
                    streamed_to_pipe = true;
                }
            }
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

        let final_reply = sanitize_spoken(&resolve_final_spoken_reply(
            override_reply,
            reply.trim(),
            &tool_replies,
        ));
        let total_ms = t0.elapsed().as_secs_f64() * 1000.0;
        Ok(BrainTurnOutput {
            reply_text: final_reply,
            brain_ms: total_ms,
            ttft_ms: ttfa_ms.unwrap_or(total_ms),
            cloud_cost_usd: cost_usd,
            gemini_audio_wav: wav_out,
            streamed_to_pipe,
            streamed_clauses: false,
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
                let decision = args["decision"].as_str().unwrap_or("");
                if is_forbidden_approval_decision(decision) {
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

fn instant_out(reply_text: String, t0: Instant) -> BrainTurnOutput {
    let dt = t0.elapsed().as_secs_f64() * 1000.0;
    BrainTurnOutput {
        reply_text,
        brain_ms: dt,
        ttft_ms: dt,
        cloud_cost_usd: 0.0,
        gemini_audio_wav: None,
        streamed_to_pipe: false,
        streamed_clauses: false,
    }
}

fn estimate_brain_cost(
    is_cloud: bool,
    provider: &str,
    model: &str,
    exact_cost: f64,
    p_toks: u64,
    c_toks: u64,
) -> f64 {
    if !is_cloud || provider == "opencode-go" {
        return 0.0;
    }
    if exact_cost > 0.0 {
        return exact_cost;
    }
    let (in_rate, out_rate) = if model.contains("120b") {
        (0.33, 0.71)
    } else if model.contains("deepseek") {
        (0.06, 0.16)
    } else {
        (0.17, 0.36)
    };
    (p_toks as f64 / 1_000_000.0) * in_rate + (c_toks as f64 / 1_000_000.0) * out_rate
}

fn is_forbidden_approval_decision(decision: &str) -> bool {
    let low = decision.to_ascii_lowercase();
    low == "acceptalways" || low == "accept_always"
}

fn truncate_text_to_played_ms(text: &mut String, played_ms: u64, total_ms: u64) {
    let words: Vec<&str> = text.split_whitespace().collect();
    if words.is_empty() {
        return;
    }
    let ratio = if total_ms == 0 {
        0.25
    } else {
        (played_ms as f64 / total_ms as f64).clamp(0.05, 0.95)
    };
    let keep = ((words.len() as f64) * ratio).ceil() as usize;
    let keep = keep.clamp(1, words.len().saturating_sub(1).max(1));
    *text = format!("{}... [interrupted]", words[..keep].join(" "));
}

/// Model-aware OpenRouter reasoning policy:
/// - Mandatory-reasoning models (`gpt-oss-*`, `glm-5.3-flash`, etc.): `effort: "low"|"minimal", exclude: true`, `max_tokens: 384` (never `"none"` -> HTTP 400).
/// - Optional-reasoning models (`deepseek-v4.1-flash-1214`, `claude-haiku-5.5`, etc.): `effort: "none"`, `max_tokens: 512`.
/// - Non-reasoning models: omit `reasoning`, `max_tokens: 512`.
pub fn apply_openrouter_reasoning(model: &str, payload: &mut Value) {
    let base = model
        .split(':')
        .next()
        .unwrap_or(model)
        .to_ascii_lowercase();
    let mandatory_low = base.contains("gpt-oss-")
        || base.contains("glm-5.3-flash")
        || base.contains("gpt-5-nano")
        || base.contains("gpt-5-mini")
        || base.contains("gemini-3.5-flash-lite")
        || base.contains("inkling-2");
    let non_reasoning = base.contains("llama-3.")
        || base.contains("llama-4-")
        || base.contains("nova-micro")
        || base.contains("nova-lite")
        || base.contains("gpt-4.1-")
        || base.contains("ministral-")
        || base.contains("voxtral-small");

    if mandatory_low {
        let effort =
            if base.contains("gpt-5-") || base.contains("gemini-3.5") || base.contains("inkling-2")
            {
                "minimal"
            } else {
                "low"
            };
        payload["max_tokens"] = json!(384);
        payload["reasoning"] = json!({ "effort": effort, "exclude": true });
    } else if !non_reasoning {
        payload["max_tokens"] = json!(512);
        payload["reasoning"] = json!({ "effort": "none" });
    } else {
        payload["max_tokens"] = json!(512);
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
        "opencode-go" => "deepseek-v4.1-flash-fast",
        "mistral" => "mistral-small-latest",
        "cerebras" => "gpt-oss-120b",
        "openrouter" => "deepseek/deepseek-v4.1-flash-1214",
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
    use crate::speech::pcm_pipe::PipeMediaSource;
    use std::io::Read;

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

    #[test]
    fn openrouter_reasoning_policy_prevents_400_on_mandatory_models() {
        let mut p1 = json!({});
        apply_openrouter_reasoning("openai/gpt-oss-20b", &mut p1);
        assert_eq!(p1["reasoning"]["effort"], "low");
        assert_eq!(p1["reasoning"]["exclude"], true);
        assert_eq!(p1["max_tokens"], 384);

        let mut p2 = json!({});
        apply_openrouter_reasoning("deepseek/deepseek-v4.1-flash-1214", &mut p2);
        assert_eq!(p2["reasoning"]["effort"], "none");
        assert_eq!(p2["max_tokens"], 512);

        let mut p3 = json!({});
        apply_openrouter_reasoning("amazon/nova-micro-v1", &mut p3);
        assert!(p3.get("reasoning").is_none());
        assert_eq!(p3["max_tokens"], 512);
    }

    #[test]
    fn forbidden_approval_decisions_block_case_insensitive_always_variants() {
        assert!(is_forbidden_approval_decision("acceptAlways"));
        assert!(is_forbidden_approval_decision("accept_always"));
        assert!(is_forbidden_approval_decision("ACCEPTALWAYS"));
        assert!(!is_forbidden_approval_decision("accept"));
        assert!(!is_forbidden_approval_decision("decline"));
    }

    #[test]
    fn truncation_and_approval_egress_hold_protect_memory_and_audio() {
        let mut txt = "One two three four five six seven eight".to_string();
        truncate_text_to_played_ms(&mut txt, 500, 2000);
        assert!(txt.contains("One two"));
        assert!(txt.contains("[interrupted]"));
        assert!(!txt.contains("eight"));

        let cancel = CancellationToken::new();
        let (writer, mut reader, _) = PipeMediaSource::pair(24_000, cancel);
        let mut hold = ApprovalEgressHold::new(true);
        assert!(!hold.on_audio_chunk(vec![1u8; 4096], Some(&writer)));
        assert!(!hold.evaluate_transcript_and_tool(
            "No, do not approve once",
            Some("accept"),
            Some(&writer)
        ));
        writer.finish();
        let mut out = vec![0u8; 4096];
        assert_eq!(reader.read(&mut out).unwrap(), 0);
    }

    #[tokio::test]
    async fn sse_length_finish_reason_aborts_tool_call_without_dispatch() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut req_buf = [0u8; 4096];
            let _ = sock.read(&mut req_buf).await;
            let body = concat!(
                "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"c1\",\"function\":{\"name\":\"send_message\",\"arguments\":\"{\\\"thread\\\":\\\"auth\"}}]},\"finish_reason\":null}]}\n\n",
                "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"length\"}]}\n\n",
                "data: [DONE]\n\n"
            );
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            sock.write_all(resp.as_bytes()).await.unwrap();
        });

        let cfg = BrainConfig {
            mode: "cloud".to_string(),
            provider: "openrouter".to_string(),
            model: Some("deepseek/deepseek-v4.1-flash-1214".to_string()),
            endpoint: Some(format!("http://{addr}")),
            zdr: None,
        };
        let brain = VoiceBrain::new(cfg, None, Some("dummy".to_string()));
        let (tx, _rx) = mpsc::unbounded_channel();
        let outcome = brain
            .run_sse_turn(
                &format!("http://{addr}/chat/completions"),
                &json!({"stream": true}),
                false,
                "openrouter",
                Some(&tx),
                None,
                CancellationToken::new(),
            )
            .await
            .unwrap();
        assert_eq!(outcome.finish_reason.as_deref(), Some("length"));
        assert_eq!(outcome.tool_calls.len(), 1);
        server.await.unwrap();
    }

    #[tokio::test]
    async fn build_messages_includes_ack_only_in_final_user_message() {
        let cfg = BrainConfig {
            mode: "cloud".to_string(),
            provider: "opencode-go".to_string(),
            model: None,
            endpoint: None,
            zdr: None,
        };
        let brain = VoiceBrain::new(cfg, None, None);
        let without_ack = brain
            .build_messages("Projects: API", "Check the auth thread", None)
            .await;
        let with_ack = brain
            .build_messages(
                "Projects: API",
                "Check the auth thread",
                Some("Got it, checking the auth thread."),
            )
            .await;
        assert_eq!(without_ack[0]["content"], STATIC_SYSTEM_PROMPT);
        assert_eq!(without_ack[0], with_ack[0]);
        let plain_user = without_ack.last().unwrap()["content"].as_str().unwrap();
        let ack_user = with_ack.last().unwrap()["content"].as_str().unwrap();
        assert!(!plain_user.contains("[Already told user:"));
        assert!(plain_user.contains("User said: Check the auth thread"));
        assert!(ack_user.contains("[Already told user: \"Got it, checking the auth thread.\"]"));
        assert!(ack_user.contains("User said: Check the auth thread"));
    }
}
