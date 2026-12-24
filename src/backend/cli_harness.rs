//! Universal CLI coding-agent harness backend (`claude`, `codex`, `opencode`, `custom-cli`).
//!
//! Spawns the user's chosen CLI coding agent inside their chosen workspace directory,
//! resumes the same session across turns via an atomic state file, primes the portable
//! `pace-voice` skill strictly once on turn 1, streams assistant text deltas (filtering
//! thinking/reasoning blocks), and kills the active child immediately on barge-in.

use crate::backend::t3code::format_turn_text;
use crate::backend::{ConversationBackend, ConversationEvent, TurnOptions};
use crate::config::expand_tilde;
use crate::registry::sanitize_spoken;
use anyhow::{Context, Result, anyhow, bail};
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, Command};
use tokio::sync::{Mutex, broadcast};
use uuid::Uuid;

const SAFE_FORWARDED_ENV_KEYS: &[&str] = &[
    "OPENROUTER_API_KEY",
    "OPENCODE_API_KEY",
    "OPENAI_API_KEY",
    "ANTHROPIC_API_KEY",
    "GROQ_API_KEY",
    "DEEPGRAM_API_KEY",
    "MISTRAL_API_KEY",
];

#[derive(Debug, Clone)]
pub struct CliHarnessConfig {
    pub harness: String,
    pub workspace_dir: PathBuf,
    pub title: String,
    pub state_file: PathBuf,
    pub model: Option<String>,
    pub command: Option<String>,
    pub args: Vec<String>,
    pub secrets: HashMap<String, String>,
    pub verbose: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct CliSessionState {
    pub harness: String,
    pub workspace_dir: String,
    #[serde(default)]
    pub session_id: Option<String>,
    pub title: String,
    #[serde(default)]
    pub skill_primed: bool,
}

/// Returns the default executable name for built-in CLI coding-agent harnesses.
pub fn default_binary_for_harness(harness: &str) -> Option<&'static str> {
    match harness {
        "claude" => Some("claude"),
        "codex" => Some("codex"),
        "opencode" => Some("opencode"),
        _ => None,
    }
}

/// Resolves an executable either directly (when `bin` includes a path separator) or via `PATH`.
pub fn resolve_binary_on_path(bin: &str) -> Option<PathBuf> {
    let trimmed = bin.trim();
    if trimmed.is_empty() {
        return None;
    }
    let has_sep = trimmed.contains('/') || trimmed.contains('\\');
    if has_sep {
        let p = expand_tilde(Path::new(trimmed));
        return is_executable_file(&p).then_some(p);
    }
    let path_var = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path_var) {
        let candidate = dir.join(trimmed);
        if is_executable_file(&candidate) {
            return Some(candidate);
        }
        #[cfg(windows)]
        {
            if let Some(pathext) = std::env::var_os("PATHEXT") {
                for ext in pathext.to_string_lossy().split(';') {
                    if ext.is_empty() {
                        continue;
                    }
                    let c = dir.join(format!("{trimmed}{ext}"));
                    if c.is_file() {
                        return Some(c);
                    }
                }
            }
        }
    }
    None
}

fn is_executable_file(path: &Path) -> bool {
    if !path.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::metadata(path)
            .map(|m| m.permissions().mode() & 0o111 != 0)
            .unwrap_or(false)
    }
    #[cfg(not(unix))]
    {
        true
    }
}

fn load_cli_session_state(path: &Path) -> Option<CliSessionState> {
    serde_json::from_str(&fs::read_to_string(path).ok()?).ok()
}

fn save_cli_session_state_atomic(path: &Path, state: &CliSessionState) -> Result<()> {
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        fs::create_dir_all(parent)?;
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

#[derive(Debug, Default)]
struct ParsedLine {
    deltas: Vec<(String, String, bool)>,
    session_id: Option<String>,
}

/// Stateful per-turn line parser for `claude`, `codex`, `opencode`, and `custom-cli`.
#[derive(Debug)]
struct HarnessLineParser {
    harness: String,
    claude_block_kind: Option<String>,
    claude_block_emitted: bool,
    claude_saw_partial: bool,
    emitted_any_text: bool,
    opencode_seen_parts: HashMap<String, String>,
    opencode_open_part: Option<String>,
}

impl HarnessLineParser {
    fn new(harness: &str) -> Self {
        Self {
            harness: harness.to_string(),
            claude_block_kind: None,
            claude_block_emitted: false,
            claude_saw_partial: false,
            emitted_any_text: false,
            opencode_seen_parts: HashMap::new(),
            opencode_open_part: None,
        }
    }

    fn parse_line(&mut self, line: &str) -> ParsedLine {
        match self.harness.as_str() {
            "claude" => self.parse_claude(line),
            "codex" => self.parse_codex(line),
            "opencode" => self.parse_opencode(line),
            _ => {
                let trimmed = line.trim();
                if trimmed.is_empty() {
                    ParsedLine::default()
                } else {
                    self.emitted_any_text = true;
                    ParsedLine {
                        deltas: vec![("final_answer".to_string(), trimmed.to_string(), true)],
                        session_id: None,
                    }
                }
            }
        }
    }

    fn parse_claude(&mut self, line: &str) -> ParsedLine {
        let mut out = ParsedLine::default();
        let Ok(v) = serde_json::from_str::<Value>(line) else {
            return out;
        };
        if let Some(sid) = v.get("session_id").and_then(Value::as_str)
            && !sid.is_empty()
        {
            out.session_id = Some(sid.to_string());
        }
        match v.get("type").and_then(Value::as_str).unwrap_or("") {
            "stream_event" => {
                let Some(ev) = v.get("event") else {
                    return out;
                };
                match ev.get("type").and_then(Value::as_str).unwrap_or("") {
                    "content_block_start" => {
                        let kind = ev
                            .pointer("/content_block/type")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_string();
                        self.claude_block_kind = Some(kind);
                        self.claude_block_emitted = false;
                    }
                    "content_block_delta" => {
                        let delta_type = ev
                            .pointer("/delta/type")
                            .and_then(Value::as_str)
                            .unwrap_or("");
                        let is_thinking = matches!(
                            self.claude_block_kind.as_deref(),
                            Some("thinking" | "redacted_thinking")
                        );
                        if !is_thinking
                            && delta_type == "text_delta"
                            && let Some(text) = ev.pointer("/delta/text").and_then(Value::as_str)
                            && !text.is_empty()
                        {
                            self.claude_saw_partial = true;
                            self.claude_block_emitted = true;
                            self.emitted_any_text = true;
                            out.deltas
                                .push(("final_answer".to_string(), text.to_string(), false));
                        }
                    }
                    "content_block_stop" => {
                        if self.claude_block_kind.as_deref() == Some("text")
                            && self.claude_block_emitted
                        {
                            out.deltas
                                .push(("final_answer".to_string(), String::new(), true));
                        }
                        self.claude_block_kind = None;
                        self.claude_block_emitted = false;
                    }
                    _ => {}
                }
            }
            "assistant" => {
                if !self.claude_saw_partial
                    && let Some(blocks) = v.pointer("/message/content").and_then(Value::as_array)
                {
                    for b in blocks {
                        if b.get("type").and_then(Value::as_str) == Some("text")
                            && let Some(text) = b.get("text").and_then(Value::as_str)
                            && !text.trim().is_empty()
                        {
                            self.emitted_any_text = true;
                            out.deltas.push((
                                "final_answer".to_string(),
                                text.trim().to_string(),
                                true,
                            ));
                        }
                    }
                }
                self.claude_saw_partial = false;
            }
            "result" => {
                if !self.emitted_any_text
                    && let Some(text) = v.get("result").and_then(Value::as_str)
                    && !text.trim().is_empty()
                {
                    self.emitted_any_text = true;
                    out.deltas
                        .push(("final_answer".to_string(), text.trim().to_string(), true));
                }
            }
            _ => {}
        }
        out
    }

    fn parse_codex(&mut self, line: &str) -> ParsedLine {
        let mut out = ParsedLine::default();
        let Ok(v) = serde_json::from_str::<Value>(line) else {
            return out;
        };
        let ev_type = v.get("type").and_then(Value::as_str).unwrap_or("");
        if ev_type == "thread.started" {
            if let Some(tid) = v
                .get("thread_id")
                .or_else(|| v.get("session_id"))
                .and_then(Value::as_str)
                && !tid.is_empty()
            {
                out.session_id = Some(tid.to_string());
            }
            return out;
        }
        if ev_type == "item.completed"
            && let Some(item) = v.get("item")
        {
            let kind = item.get("type").and_then(Value::as_str).unwrap_or("");
            if matches!(kind, "reasoning" | "thinking") {
                return out;
            }
            if kind == "agent_message" {
                let mut text = item
                    .get("text")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                if text.is_empty()
                    && let Some(parts) = item.get("content").and_then(Value::as_array)
                {
                    for p in parts {
                        if matches!(
                            p.get("type").and_then(Value::as_str),
                            Some("output_text" | "text")
                        ) && let Some(s) = p.get("text").and_then(Value::as_str)
                        {
                            text.push_str(s);
                        }
                    }
                }
                let trimmed = text.trim();
                if !trimmed.is_empty() {
                    self.emitted_any_text = true;
                    out.deltas
                        .push(("final_answer".to_string(), trimmed.to_string(), true));
                }
            }
        }
        out
    }

    fn parse_opencode(&mut self, line: &str) -> ParsedLine {
        let mut out = ParsedLine::default();
        let Ok(v) = serde_json::from_str::<Value>(line) else {
            return out;
        };
        if let Some(sid) = v
            .get("sessionID")
            .or_else(|| v.get("sessionId"))
            .or_else(|| v.get("session_id"))
            .and_then(Value::as_str)
            && !sid.is_empty()
        {
            out.session_id = Some(sid.to_string());
        }
        let ev_type = v.get("type").and_then(Value::as_str).unwrap_or("");
        let part = v.get("part");
        let part_type = part
            .and_then(|p| p.get("type"))
            .and_then(Value::as_str)
            .unwrap_or("");
        if ev_type == "reasoning" || part_type == "reasoning" {
            return out;
        }
        if ev_type == "text" {
            let part_id = part
                .and_then(|p| p.get("id"))
                .and_then(Value::as_str)
                .unwrap_or("default")
                .to_string();
            let done = part
                .and_then(|p| p.pointer("/time/end"))
                .is_some_and(|x| !x.is_null())
                || v.get("done").and_then(Value::as_bool).unwrap_or(false);
            let full_text = part
                .and_then(|p| p.get("text"))
                .or_else(|| v.get("text"))
                .and_then(Value::as_str)
                .unwrap_or("");
            let delta_hint = part
                .and_then(|p| p.get("delta"))
                .or_else(|| v.get("delta"))
                .and_then(Value::as_str);

            let chunk = if !full_text.is_empty() {
                let prev = self
                    .opencode_seen_parts
                    .get(&part_id)
                    .map(String::as_str)
                    .unwrap_or("");
                let emit = if let Some(suffix) = full_text.strip_prefix(prev) {
                    suffix.to_string()
                } else if let Some(d) = delta_hint {
                    d.to_string()
                } else {
                    full_text.to_string()
                };
                self.opencode_seen_parts
                    .insert(part_id.clone(), full_text.to_string());
                emit
            } else {
                delta_hint.unwrap_or("").to_string()
            };

            if !chunk.is_empty() {
                self.emitted_any_text = true;
                self.opencode_open_part = (!done).then_some(part_id);
                out.deltas.push(("final_answer".to_string(), chunk, done));
            } else if done && self.opencode_open_part.as_deref() == Some(part_id.as_str()) {
                self.opencode_open_part = None;
                out.deltas
                    .push(("final_answer".to_string(), String::new(), true));
            }
            return out;
        }
        if matches!(ev_type, "step_finish" | "tool_use") && self.opencode_open_part.is_some() {
            self.opencode_open_part = None;
            out.deltas
                .push(("final_answer".to_string(), String::new(), true));
        }
        out
    }
}

struct ActiveChild {
    turn_gen: u64,
    child: Child,
}

/// Universal coding-agent backend spawning `claude`, `codex`, `opencode`, or `custom-cli`.
pub struct CliAgentBackend {
    cfg: CliHarnessConfig,
    workspace_canon: Mutex<PathBuf>,
    bin_path: Mutex<Option<PathBuf>>,
    session_state: Arc<Mutex<Option<CliSessionState>>>,
    events_tx: broadcast::Sender<ConversationEvent>,
    turn_gen: Arc<AtomicU64>,
    active_child: Arc<Mutex<Option<ActiveChild>>>,
}

impl CliAgentBackend {
    pub fn new(cfg: CliHarnessConfig) -> Arc<Self> {
        let (events_tx, _) = broadcast::channel::<ConversationEvent>(512);
        let ws = expand_tilde(&cfg.workspace_dir);
        Arc::new(Self {
            cfg,
            workspace_canon: Mutex::new(ws),
            bin_path: Mutex::new(None),
            session_state: Arc::new(Mutex::new(None)),
            events_tx,
            turn_gen: Arc::new(AtomicU64::new(0)),
            active_child: Arc::new(Mutex::new(None)),
        })
    }

    fn requested_binary(&self) -> Result<&str> {
        if let Some(cmd) = self
            .cfg
            .command
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            return Ok(cmd);
        }
        default_binary_for_harness(&self.cfg.harness).ok_or_else(|| {
            anyhow!(
                "No executable configured for harness '{}'",
                self.cfg.harness
            )
        })
    }

    async fn kill_active_child(&self) {
        if let Some(mut active) = self.active_child.lock().await.take() {
            let _ = active.child.kill().await;
            let _ = active.child.wait().await;
        }
    }

    fn build_command_and_stdin(
        &self,
        bin: &Path,
        workspace: &Path,
        session_id: Option<&str>,
        prompt: &str,
    ) -> (Command, Option<String>) {
        let mut cmd = Command::new(bin);
        cmd.current_dir(workspace)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);

        for key in SAFE_FORWARDED_ENV_KEYS {
            if std::env::var_os(key).is_none()
                && let Some(val) = self.cfg.secrets.get(*key)
                && !val.is_empty()
            {
                cmd.env(key, val);
            }
        }

        let ws_str = workspace.to_string_lossy().into_owned();
        let stdin_payload = match self.cfg.harness.as_str() {
            "claude" => {
                cmd.args([
                    "-p",
                    "--output-format",
                    "stream-json",
                    "--verbose",
                    "--include-partial-messages",
                ]);
                if let Some(m) = self.cfg.model.as_deref().filter(|s| !s.trim().is_empty()) {
                    cmd.args(["--model", m]);
                }
                if let Some(sid) = session_id {
                    cmd.args(["--resume", sid]);
                }
                cmd.args(&self.cfg.args);
                Some(prompt.to_string())
            }
            "codex" => {
                // Never pass `-C` to `codex exec resume`; rely on `current_dir(workspace)`.
                cmd.arg("exec");
                if session_id.is_some() {
                    cmd.arg("resume");
                }
                cmd.args(["--json", "--skip-git-repo-check"]);
                if let Some(m) = self.cfg.model.as_deref().filter(|s| !s.trim().is_empty()) {
                    cmd.args(["-m", m]);
                }
                cmd.args(&self.cfg.args);
                if let Some(sid) = session_id {
                    cmd.arg(sid);
                }
                cmd.arg("-");
                Some(prompt.to_string())
            }
            "opencode" => {
                cmd.args(["run", "--format", "json", "--dir", &ws_str]);
                if let Some(sid) = session_id {
                    cmd.args(["--session", sid]);
                } else {
                    cmd.args(["--title", &self.cfg.title]);
                }
                if let Some(m) = self.cfg.model.as_deref().filter(|s| !s.trim().is_empty()) {
                    cmd.args(["--model", m]);
                }
                cmd.args(&self.cfg.args);
                cmd.args(["--", prompt]);
                None
            }
            _ => {
                // custom-cli: expand template placeholders and pass metadata via env vars.
                let mut used_prompt_placeholder = false;
                let sid_str = session_id.unwrap_or("");
                let model_str = self.cfg.model.as_deref().unwrap_or("");
                for arg in &self.cfg.args {
                    if arg.contains("{prompt}") {
                        used_prompt_placeholder = true;
                    }
                    let expanded = arg
                        .replace("{prompt}", prompt)
                        .replace("{workspace}", &ws_str)
                        .replace("{session_id}", sid_str)
                        .replace("{model}", model_str);
                    cmd.arg(expanded);
                }
                cmd.env("PACE_WORKSPACE", &ws_str);
                if let Some(sid) = session_id {
                    cmd.env("PACE_SESSION_ID", sid);
                }
                if let Some(m) = self.cfg.model.as_deref().filter(|s| !s.trim().is_empty()) {
                    cmd.env("PACE_MODEL", m);
                }
                (!used_prompt_placeholder).then(|| prompt.to_string())
            }
        };

        (cmd, stdin_payload)
    }
}

fn append_spoken_chunk(acc: &mut String, chunk: &str, done: bool) {
    if chunk.is_empty() {
        return;
    }
    if done {
        if !acc.is_empty() && !acc.ends_with(char::is_whitespace) {
            acc.push(' ');
        }
        acc.push_str(chunk);
    } else {
        acc.push_str(chunk);
    }
}

#[async_trait]
impl ConversationBackend for CliAgentBackend {
    async fn connect(&self) -> Result<()> {
        let expanded = expand_tilde(&self.cfg.workspace_dir);
        if !expanded.is_dir() {
            bail!(
                "Configured workspace directory does not exist: {}",
                expanded.display()
            );
        }
        let canon = fs::canonicalize(&expanded).unwrap_or(expanded);
        let req_bin = self.requested_binary()?;
        let resolved = resolve_binary_on_path(req_bin).ok_or_else(|| {
            anyhow!(
                "Could not find '{}' executable on PATH for harness '{}'",
                req_bin,
                self.cfg.harness
            )
        })?;

        let canon_str = canon.to_string_lossy().into_owned();
        let state = match load_cli_session_state(&self.cfg.state_file) {
            Some(saved)
                if saved.harness == self.cfg.harness && saved.workspace_dir == canon_str =>
            {
                saved
            }
            _ => CliSessionState {
                harness: self.cfg.harness.clone(),
                workspace_dir: canon_str,
                session_id: None,
                title: self.cfg.title.clone(),
                skill_primed: false,
            },
        };

        *self.workspace_canon.lock().await = canon;
        *self.bin_path.lock().await = Some(resolved);
        *self.session_state.lock().await = Some(state);

        let vocab = self.initial_vocabulary().await;
        let _ = self
            .events_tx
            .send(ConversationEvent::VocabularyUpdated(vocab));
        Ok(())
    }

    fn subscribe_events(&self) -> broadcast::Receiver<ConversationEvent> {
        self.events_tx.subscribe()
    }

    async fn send_turn(&self, text: &str, opts: TurnOptions) -> Result<u64> {
        self.kill_active_child().await;
        let my_gen = self.turn_gen.fetch_add(1, Ordering::Relaxed) + 1;

        let bin = self
            .bin_path
            .lock()
            .await
            .clone()
            .context("CliAgentBackend is not connected")?;
        let workspace = self.workspace_canon.lock().await.clone();
        let (session_id, skill_primed) = {
            let guard = self.session_state.lock().await;
            let st = guard.as_ref().context("CliAgentBackend is not connected")?;
            (st.session_id.clone(), st.skill_primed)
        };

        let body = format_turn_text(text, &opts);
        let prompt = if !skill_primed {
            format!("{}\n{body}", crate::skill::first_turn_skill_directive())
        } else {
            body
        };

        let (mut cmd, stdin_payload) =
            self.build_command_and_stdin(&bin, &workspace, session_id.as_deref(), &prompt);
        let mut child = cmd.spawn().with_context(|| {
            format!(
                "Failed to spawn '{}' for harness '{}'",
                bin.display(),
                self.cfg.harness
            )
        })?;

        if let Some(mut stdin) = child.stdin.take()
            && let Some(payload) = stdin_payload
        {
            let _ = stdin.write_all(payload.as_bytes()).await;
            let _ = stdin.flush().await;
        }
        let stdout = child
            .stdout
            .take()
            .context("Failed to capture child stdout")?;
        let stderr = child.stderr.take();

        *self.active_child.lock().await = Some(ActiveChild {
            turn_gen: my_gen,
            child,
        });

        let harness = self.cfg.harness.clone();
        let state_file = self.cfg.state_file.clone();
        let session_state = self.session_state.clone();
        let events_tx = self.events_tx.clone();
        let turn_gen_ref = self.turn_gen.clone();
        let active_child_ref = self.active_child.clone();
        let verbose = self.cfg.verbose;

        tokio::spawn(async move {
            let stderr_task = tokio::spawn(async move {
                let mut buf = String::new();
                if let Some(mut s) = stderr {
                    let _ = s.read_to_string(&mut buf).await;
                }
                buf
            });

            let mut reader = BufReader::new(stdout).lines();
            let mut parser = HarnessLineParser::new(&harness);
            let mut full_text = String::new();
            let mut discovered_session: Option<String> = None;

            while let Ok(Some(line)) = reader.next_line().await {
                if turn_gen_ref.load(Ordering::Relaxed) != my_gen {
                    break;
                }
                let parsed = parser.parse_line(&line);
                if let Some(sid) = parsed.session_id {
                    discovered_session = Some(sid);
                }
                for (phase, chunk, done) in parsed.deltas {
                    if turn_gen_ref.load(Ordering::Relaxed) != my_gen {
                        break;
                    }
                    append_spoken_chunk(&mut full_text, &chunk, done);
                    let _ = events_tx.send(ConversationEvent::TextDelta {
                        turn_gen: my_gen,
                        phase,
                        chunk,
                        done,
                    });
                }
            }

            let exit_status = {
                let mut guard = active_child_ref.lock().await;
                if guard.as_ref().is_some_and(|a| a.turn_gen == my_gen) {
                    if let Some(mut active) = guard.take() {
                        active.child.wait().await.ok()
                    } else {
                        None
                    }
                } else {
                    None
                }
            };
            let stderr_out = stderr_task.await.unwrap_or_default();

            if turn_gen_ref.load(Ordering::Relaxed) != my_gen {
                return;
            }

            {
                let mut guard = session_state.lock().await;
                if let Some(st) = guard.as_mut() {
                    if let Some(sid) = discovered_session {
                        st.session_id = Some(sid);
                    }
                    st.skill_primed = true;
                    let _ = save_cli_session_state_atomic(&state_file, st);
                }
            }

            if verbose && !stderr_out.trim().is_empty() {
                eprintln!("[pace:{harness}] stderr: {}", stderr_out.trim());
            }

            let ok = exit_status.is_some_and(|s| s.success());
            let final_spoken = if !ok && full_text.trim().is_empty() {
                "The coding agent returned an error. Check the terminal logs.".to_string()
            } else {
                sanitize_spoken(&full_text)
            };

            let _ = events_tx.send(ConversationEvent::TurnComplete {
                turn_gen: my_gen,
                full_text: final_spoken,
            });
        });

        Ok(my_gen)
    }

    async fn suppress_active_output(&self) {
        self.turn_gen.fetch_add(1, Ordering::Relaxed);
        self.kill_active_child().await;
    }

    async fn initial_vocabulary(&self) -> Vec<String> {
        let ws = self.workspace_canon.lock().await.clone();
        let mut terms = Vec::new();
        if let Some(name) = ws.file_name().and_then(|n| n.to_str())
            && !name.is_empty()
        {
            terms.push(name.to_string());
        }
        if let Ok(entries) = fs::read_dir(&ws) {
            for entry in entries.flatten() {
                let name = entry.file_name().to_string_lossy().into_owned();
                if name.starts_with('.')
                    || matches!(name.as_str(), "target" | "node_modules" | "dist" | "build")
                    || name.len() > 40
                {
                    continue;
                }
                terms.push(name);
                if terms.len() >= 26 {
                    break;
                }
            }
        }
        terms
    }

    async fn interrupt(&self, _reason: &str) -> Result<()> {
        self.turn_gen.fetch_add(1, Ordering::Relaxed);
        self.kill_active_child().await;
        Ok(())
    }

    async fn respond_approval(
        &self,
        _thread_id: &str,
        _request_id: &str,
        _decision: &str,
    ) -> Result<()> {
        Err(anyhow!(
            "Voice approvals are only supported with the T3 Code harness; approve directly in {}",
            self.cfg.harness
        ))
    }

    async fn status_summary(&self) -> Result<String> {
        let ws = self.workspace_canon.lock().await.clone();
        let ws_name = ws
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("workspace");
        let active = self
            .session_state
            .lock()
            .await
            .as_ref()
            .is_some_and(|s| s.session_id.is_some());
        let sess = if active {
            "active session"
        } else {
            "ready for a new session"
        };
        Ok(format!(
            "Connected to {} in {} ({sess}).",
            self.cfg.harness, ws_name
        ))
    }

    async fn disconnect(&self) -> Result<()> {
        self.turn_gen.fetch_add(1, Ordering::Relaxed);
        self.kill_active_child().await;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn claude_stream_json_parser_handles_partials_thinking_stop_and_fallback() {
        let mut p = HarnessLineParser::new("claude");

        let sys = p.parse_line(r#"{"type":"system","session_id":"sess-claude-1"}"#);
        assert_eq!(sys.session_id.as_deref(), Some("sess-claude-1"));

        // Thinking block must be completely dropped.
        p.parse_line(
            r#"{"type":"stream_event","event":{"type":"content_block_start","content_block":{"type":"thinking"}}}"#,
        );
        let th = p.parse_line(
            r#"{"type":"stream_event","event":{"type":"content_block_delta","delta":{"type":"thinking_delta","thinking":"secret"}}}"#,
        );
        assert!(th.deltas.is_empty());
        p.parse_line(r#"{"type":"stream_event","event":{"type":"content_block_stop"}}"#);

        // Text block streams partial chunks and flushes done:true on stop.
        p.parse_line(
            r#"{"type":"stream_event","event":{"type":"content_block_start","content_block":{"type":"text"}}}"#,
        );
        let d1 = p.parse_line(
            r#"{"type":"stream_event","event":{"type":"content_block_delta","delta":{"type":"text_delta","text":"Checking "}}}"#,
        );
        let d2 = p.parse_line(
            r#"{"type":"stream_event","event":{"type":"content_block_delta","delta":{"type":"text_delta","text":"now."}}}"#,
        );
        let stop = p.parse_line(r#"{"type":"stream_event","event":{"type":"content_block_stop"}}"#);
        assert_eq!(
            d1.deltas,
            vec![("final_answer".into(), "Checking ".into(), false)]
        );
        assert_eq!(
            d2.deltas,
            vec![("final_answer".into(), "now.".into(), false)]
        );
        assert_eq!(
            stop.deltas,
            vec![("final_answer".into(), String::new(), true)]
        );

        // Assistant summary after partials must not duplicate text.
        let dup = p.parse_line(
            r#"{"type":"assistant","message":{"content":[{"type":"text","text":"Checking now."}]}}"#,
        );
        assert!(dup.deltas.is_empty());

        // Non-partial assistant message works as fallback.
        let fallback = p.parse_line(
            r#"{"type":"assistant","message":{"content":[{"type":"thinking","thinking":"hmm"},{"type":"text","text":"All green."}]}}"#,
        );
        assert_eq!(
            fallback.deltas,
            vec![("final_answer".into(), "All green.".into(), true)]
        );
    }

    #[test]
    fn codex_jsonl_parser_captures_thread_id_and_blocks_reasoning() {
        let mut p = HarnessLineParser::new("codex");

        let started = p.parse_line(r#"{"type":"thread.started","thread_id":"codex-thr-9"}"#);
        assert_eq!(started.session_id.as_deref(), Some("codex-thr-9"));

        let reason = p.parse_line(
            r#"{"type":"item.completed","item":{"type":"reasoning","text":"internal chain"}}"#,
        );
        assert!(reason.deltas.is_empty());

        let msg = p.parse_line(
            r#"{"type":"item.completed","item":{"type":"agent_message","text":"Tests passed."}}"#,
        );
        assert_eq!(
            msg.deltas,
            vec![("final_answer".into(), "Tests passed.".into(), true)]
        );
    }

    #[test]
    fn opencode_json_parser_dedups_cumulative_text_and_blocks_reasoning() {
        let mut p = HarnessLineParser::new("opencode");

        let r = p.parse_line(
            r#"{"type":"reasoning","sessionID":"ses_1","part":{"id":"r1","type":"reasoning","text":"hidden"}}"#,
        );
        assert_eq!(r.session_id.as_deref(), Some("ses_1"));
        assert!(r.deltas.is_empty());

        let t1 = p.parse_line(
            r#"{"type":"text","sessionID":"ses_1","part":{"id":"p1","type":"text","text":"Reading "}}"#,
        );
        let t2 = p.parse_line(
            r#"{"type":"text","sessionID":"ses_1","part":{"id":"p1","type":"text","text":"Reading config."}}"#,
        );
        let fin = p.parse_line(r#"{"type":"step_finish","sessionID":"ses_1"}"#);
        assert_eq!(
            t1.deltas,
            vec![("final_answer".into(), "Reading ".into(), false)]
        );
        assert_eq!(
            t2.deltas,
            vec![("final_answer".into(), "config.".into(), false)]
        );
        assert_eq!(
            fin.deltas,
            vec![("final_answer".into(), String::new(), true)]
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn custom_cli_streams_primes_skill_once_and_interrupts_cleanly() {
        let dir = std::env::temp_dir().join(format!("pace-cli-harness-{}", Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();
        let state_file = dir.join("cli-state.json");
        let log_file = dir.join("prompts.log");

        // Records stdin lines and echoes two spoken progress/result lines.
        let script = format!(
            "cat >> '{}' && printf '\\n---\\n' >> '{}' && printf 'Checking files now.\\nAll tests pass.\\n'",
            log_file.display(),
            log_file.display()
        );

        let backend = CliAgentBackend::new(CliHarnessConfig {
            harness: "custom-cli".into(),
            workspace_dir: dir.clone(),
            title: "PACE Voice".into(),
            state_file: state_file.clone(),
            model: Some("test-model".into()),
            command: Some("/bin/sh".into()),
            args: vec!["-c".into(), script],
            secrets: HashMap::new(),
            verbose: false,
        });
        backend.connect().await.unwrap();
        let mut rx = backend.subscribe_events();

        // Turn 1 primes pace-voice skill.
        let g1 = backend
            .send_turn("Check the repo", TurnOptions::default())
            .await
            .unwrap();
        let mut deltas = Vec::new();
        let complete = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                match rx.recv().await.unwrap() {
                    ConversationEvent::TextDelta {
                        turn_gen, chunk, ..
                    } if turn_gen == g1 => deltas.push(chunk),
                    ConversationEvent::TurnComplete {
                        turn_gen,
                        full_text,
                    } if turn_gen == g1 => return full_text,
                    _ => {}
                }
            }
        })
        .await
        .unwrap();
        assert_eq!(deltas, vec!["Checking files now.", "All tests pass."]);
        assert_eq!(complete, "Checking files now. All tests pass.");

        let saved = load_cli_session_state(&state_file).unwrap();
        assert!(saved.skill_primed);

        // Turn 2 must NOT prepend the skill directive again.
        let g2 = backend
            .send_turn("Second turn", TurnOptions::default())
            .await
            .unwrap();
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if let ConversationEvent::TurnComplete { turn_gen, .. } = rx.recv().await.unwrap()
                    && turn_gen == g2
                {
                    break;
                }
            }
        })
        .await
        .unwrap();
        let logged = fs::read_to_string(&log_file).unwrap();
        assert_eq!(logged.matches("[Use the pace-voice skill").count(), 1);
        assert!(logged.contains("Second turn"));

        // Interrupt kills a long-running child cleanly.
        let sleeper = CliAgentBackend::new(CliHarnessConfig {
            harness: "custom-cli".into(),
            workspace_dir: dir.clone(),
            title: "PACE Voice".into(),
            state_file: dir.join("sleep-state.json"),
            model: None,
            command: Some("/bin/sh".into()),
            args: vec!["-c".into(), "sleep 30".into()],
            secrets: HashMap::new(),
            verbose: false,
        });
        sleeper.connect().await.unwrap();
        let _ = sleeper
            .send_turn("Wait forever", TurnOptions::default())
            .await
            .unwrap();
        tokio::time::timeout(Duration::from_secs(2), sleeper.interrupt("barge-in"))
            .await
            .unwrap()
            .unwrap();
        assert!(sleeper.active_child.lock().await.is_none());

        let _ = fs::remove_dir_all(&dir);
    }
}
