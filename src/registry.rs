use crate::backend::{HydratedApproval, Project, ShellEvent, ThreadInfo};
use anyhow::{Result, bail};
use regex::Regex;
use std::collections::{HashMap, VecDeque};
use std::sync::LazyLock;
use std::time::{Duration, Instant};

pub const MAX_SPOKEN_APPROVAL_PROMPT_CHARS: usize = 160;
const MAX_RECENT_NOTICES: usize = 5;
const RECENT_NOTICE_TTL: Duration = Duration::from_secs(300);

static SAFE_ID_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[A-Za-z0-9][A-Za-z0-9._:%-]{0,511}$").unwrap());
static ALWAYS_BAN_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"\b(?:approve|allow|accept|confirm)\s+(?:always|all|forever|every|for\s+session)\b|\b(?:acceptalways|accept_always|acceptforsession|accept_for_session|allowalways|allow_always)\b",
    )
    .unwrap()
});
static NEGATION_DECLINE_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"\b(?:don't|dont|do\s+not|didn't|didnt|never|not|no|nope|cancel|decline|reject|deny|refuse|abort)\b",
    )
    .unwrap()
});
static APPROVE_ONCE_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\b(?:approve|allow|confirm)(?:\s+this|\s+it)?\s+once\b").unwrap()
});
static MIXED_FILLER_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\b(?:uh-huh|uh\s+huh|mm-hmm|mhm|yeah|yes|yep|okay|ok|uh|um|hmm|umm|sure)\b")
        .unwrap()
});

#[derive(Debug, Clone)]
pub struct CompletedBurstItem {
    pub thread_id: String,
    pub thread_title: String,
    pub project_title: String,
    pub status: String,
    pub summary: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ApprovalDecision {
    ApproveOnce,
    Decline,
    RejectedFiller,
    NotApprovalIntent,
}

pub fn is_placeholder_project_title(project_title: &str) -> bool {
    let trimmed = project_title.trim();
    trimmed.is_empty()
        || trimmed.eq_ignore_ascii_case("no project")
        || trimmed.eq_ignore_ascii_case("none")
        || trimmed.eq_ignore_ascii_case("unassigned")
}

/// Formats `"<thread> in <project>"`, omitting `"in <project>"` when the project is a
/// placeholder (e.g. T3 Code's `"No project"`) or strips away under ID sanitization.
pub fn format_thread_label(thread_title: &str, project_title: &str) -> String {
    let t = thread_title.trim();
    if is_placeholder_project_title(project_title) {
        return t.to_string();
    }
    let cleaned_proj = sanitize_spoken(project_title);
    if is_placeholder_project_title(&cleaned_proj) {
        t.to_string()
    } else {
        format!("{t} in {cleaned_proj}")
    }
}

pub fn validate_id(label: &str, raw: &str) -> Result<String> {
    if !SAFE_ID_RE.is_match(raw) || raw.contains("..") {
        bail!("Invalid {label} '{raw}': rejected by ID validation");
    }
    Ok(raw.to_string())
}

pub fn is_voice_approval_eligible(prompt: &str) -> bool {
    let trimmed = prompt.trim();
    !trimmed.is_empty() && trimmed.chars().count() <= MAX_SPOKEN_APPROVAL_PROMPT_CHARS
}

#[derive(Debug, Default)]
pub struct RecentNotices {
    items: VecDeque<(Instant, String)>,
}

impl RecentNotices {
    pub fn new() -> Self {
        Self {
            items: VecDeque::new(),
        }
    }

    pub fn record(&mut self, text: String) {
        self.prune_expired();
        if text.trim().is_empty() {
            return;
        }
        if self.items.len() >= MAX_RECENT_NOTICES {
            self.items.pop_front();
        }
        self.items.push_back((Instant::now(), text));
    }

    pub fn take_unacked(&mut self) -> Vec<String> {
        self.prune_expired();
        self.items.drain(..).map(|(_, msg)| msg).collect()
    }

    fn prune_expired(&mut self) {
        while let Some((ts, _)) = self.items.front() {
            if ts.elapsed() > RECENT_NOTICE_TTL {
                self.items.pop_front();
            } else {
                break;
            }
        }
    }
}

pub struct SessionRegistry {
    pub projects: HashMap<String, Project>,
    pub threads: HashMap<String, ThreadInfo>,
    pub coordinator_thread_id: Option<String>,
    pub approval_queue: VecDeque<HydratedApproval>,
    pub burst_buffer: Vec<CompletedBurstItem>,
    pub burst_started_at: Option<Instant>,
    pub coalesce_window: Duration,
}

impl SessionRegistry {
    pub fn new(coalesce_ms: u64) -> Self {
        Self {
            projects: HashMap::new(),
            threads: HashMap::new(),
            coordinator_thread_id: None,
            approval_queue: VecDeque::new(),
            burst_buffer: Vec::new(),
            burst_started_at: None,
            coalesce_window: Duration::from_millis(coalesce_ms),
        }
    }

    pub fn set_coordinator_thread_id(&mut self, thread_id: String) {
        self.coordinator_thread_id = Some(thread_id);
    }

    pub fn project_title(&self, project_id: &str) -> String {
        self.projects
            .get(project_id)
            .map(|p| p.title.clone())
            .unwrap_or_else(|| project_id.to_string())
    }

    pub fn vocabulary_terms(&self, max_terms: usize) -> Vec<String> {
        let mut seen = std::collections::HashSet::new();
        let mut out = Vec::new();
        let mut push_term = |raw: &str| {
            let trimmed = raw.trim();
            if trimmed.len() < 2 || out.len() >= max_terms {
                return;
            }
            let key = trimmed.to_lowercase();
            if seen.insert(key) {
                out.push(trimmed.to_string());
            }
        };

        let mut projects: Vec<&Project> = self.projects.values().collect();
        projects.sort_by(|a, b| a.title.cmp(&b.title));
        for p in projects {
            if !is_placeholder_project_title(&p.title) {
                push_term(&p.title);
            }
        }

        let mut threads: Vec<&ThreadInfo> = self.threads.values().collect();
        threads.sort_by(|a, b| a.title.cmp(&b.title));
        for t in threads {
            push_term(&t.title);
            if let Some(br) = &t.branch {
                for seg in br.split(['/', '-', '_']) {
                    if seg.len() >= 3 && !matches!(seg, "feat" | "fix" | "chore" | "docs") {
                        push_term(seg);
                    }
                }
            }
        }

        for fixed in [
            "PACE",
            "UI",
            "worktree",
            "thread",
            "threads",
            "approve once",
            "decline",
            "auth",
            "frontend",
            "backend",
        ] {
            push_term(fixed);
        }
        out
    }

    pub fn list_threads_summary(&self) -> String {
        if self.threads.is_empty() {
            return "No active threads are tracked right now.".to_string();
        }
        let mut items: Vec<(String, String, String)> = self
            .threads
            .values()
            .filter(|t| t.is_active())
            .map(|t| {
                (
                    self.project_title(&t.project_id),
                    t.title.clone(),
                    t.status.clone(),
                )
            })
            .collect();
        items.sort_by(|a, b| a.0.cmp(&b.0).then(a.1.cmp(&b.1)));
        let total = items.len();
        if total == 0 {
            return "No active threads are tracked right now.".to_string();
        }
        let spoken: Vec<String> = items
            .into_iter()
            .take(8)
            .map(|(proj, title, status)| {
                format!("{} is {status}", format_thread_label(&title, &proj))
            })
            .collect();
        let suffix = if total > 8 {
            format!(" And {} more.", total - 8)
        } else {
            String::new()
        };
        sanitize_spoken(&format!(
            "You have {total} tracked {}: {}.{}",
            if total == 1 { "thread" } else { "threads" },
            spoken.join(", "),
            suffix
        ))
    }

    pub fn apply_event(&mut self, ev: ShellEvent) {
        match ev {
            ShellEvent::Snapshot { projects, threads } => {
                self.projects.clear();
                for p in projects {
                    self.projects.insert(p.id.clone(), p);
                }
                self.threads.clear();
                for t in threads {
                    self.threads.insert(t.id.clone(), t);
                }
                self.burst_buffer.clear();
                self.burst_started_at = None;
            }
            ShellEvent::ThreadUpdated { thread } => {
                let thread = *thread;
                let is_coordinator = self.coordinator_thread_id.as_deref() == Some(&thread.id);
                let prev = self.threads.get(&thread.id);
                let prev_status = prev.map(|t| t.status.as_str()).unwrap_or("");
                let prev_msg_id = prev
                    .and_then(|t| t.latest_visible_message.as_ref())
                    .map(|m| m.id.as_str());
                let next_msg = thread.latest_visible_message.as_ref();
                let next_msg_id = next_msg.map(|m| m.id.as_str());
                let next_msg_is_assistant = next_msg.is_some_and(|m| m.role == "assistant");

                let is_terminal = ThreadInfo::is_terminal_status(&thread.status);
                let has_pending = thread.has_pending_activity();

                if !is_terminal || has_pending {
                    self.burst_buffer.retain(|b| b.thread_id != thread.id);
                    if self.burst_buffer.is_empty() {
                        self.burst_started_at = None;
                    }
                } else {
                    let transitioned = prev.is_some()
                        && ((prev_status != thread.status.as_str()
                            && (ThreadInfo::is_active_status(prev_status)
                                || thread.status == "failed"))
                            || (prev_status == thread.status.as_str()
                                && next_msg_is_assistant
                                && next_msg_id.is_some()
                                && next_msg_id != prev_msg_id));

                    if !is_coordinator && !thread.is_subagent() && transitioned {
                        let ptitle = self.project_title(&thread.project_id);
                        let summary = if thread.status == "failed" {
                            thread
                                .last_error
                                .as_deref()
                                .map(str::trim)
                                .filter(|s| !s.is_empty())
                                .or_else(|| {
                                    thread
                                        .latest_visible_message
                                        .as_ref()
                                        .map(|m| m.text.trim())
                                        .filter(|s| !s.is_empty())
                                })
                                .unwrap_or("")
                                .to_string()
                        } else {
                            thread
                                .latest_visible_message
                                .as_ref()
                                .map(|m| m.text.trim())
                                .filter(|s| !s.is_empty())
                                .unwrap_or("")
                                .to_string()
                        };
                        if self.burst_started_at.is_none() {
                            self.burst_started_at = Some(Instant::now());
                        }
                        if let Some(existing) = self
                            .burst_buffer
                            .iter_mut()
                            .find(|b| b.thread_id == thread.id)
                        {
                            existing.status = thread.status.clone();
                            existing.summary = summary;
                        } else {
                            self.burst_buffer.push(CompletedBurstItem {
                                thread_id: thread.id.clone(),
                                thread_title: thread.title.clone(),
                                project_title: ptitle,
                                status: thread.status.clone(),
                                summary,
                            });
                        }
                    }
                }

                if thread.pending_runtime_request.is_none() {
                    self.approval_queue.retain(|a| a.thread_id != thread.id);
                }
                self.threads.insert(thread.id.clone(), thread);
            }
            ShellEvent::ThreadRemoved { thread_id } => {
                self.threads.remove(&thread_id);
                self.approval_queue.retain(|a| a.thread_id != thread_id);
                self.burst_buffer.retain(|b| b.thread_id != thread_id);
                if self.burst_buffer.is_empty() {
                    self.burst_started_at = None;
                }
            }
            ShellEvent::ProjectUpdated { project } => {
                self.projects.insert(project.id.clone(), project);
            }
            ShellEvent::ProjectRemoved { project_id } => {
                self.projects.remove(&project_id);
            }
        }
    }

    pub fn push_hydrated_approval(&mut self, appr: HydratedApproval) -> bool {
        if self
            .approval_queue
            .iter()
            .any(|a| a.request_id == appr.request_id)
        {
            return false;
        }
        self.approval_queue.push_back(appr);
        true
    }

    pub fn pop_approval(&mut self, request_id: &str) -> Option<HydratedApproval> {
        let pos = self
            .approval_queue
            .iter()
            .position(|a| a.request_id == request_id)?;
        self.approval_queue.remove(pos)
    }

    pub fn burst_ready(&self) -> bool {
        if self.burst_buffer.is_empty() {
            return false;
        }
        self.burst_started_at
            .map(|t| t.elapsed() >= self.coalesce_window)
            .unwrap_or(false)
    }

    pub fn take_ready_burst_items(&mut self) -> Vec<CompletedBurstItem> {
        if !self.burst_ready() {
            return Vec::new();
        }
        self.burst_started_at = None;
        std::mem::take(&mut self.burst_buffer)
    }

    pub fn has_still_terminal_thread(&self, thread_ids: &[String]) -> bool {
        if thread_ids.is_empty() {
            return true;
        }
        thread_ids.iter().any(|tid| {
            self.threads.get(tid).is_some_and(|t| {
                ThreadInfo::is_terminal_status(&t.status) && !t.has_pending_activity()
            })
        })
    }

    #[cfg(test)]
    pub fn flush_burst_announcement(&mut self) -> Option<(String, usize)> {
        if self.burst_buffer.is_empty() {
            return None;
        }
        let items = std::mem::take(&mut self.burst_buffer);
        self.burst_started_at = None;
        format_burst_announcement(&items)
    }
}

pub fn format_burst_announcement(items: &[CompletedBurstItem]) -> Option<(String, usize)> {
    if items.is_empty() {
        return None;
    }
    let count = items.len();

    let text = if count == 1 {
        let it = &items[0];
        let label = format_thread_label(&it.thread_title, &it.project_title);
        let detail = sanitize_spoken(&it.summary);
        let norm_detail = detail.trim_end_matches(['.', '!', ':']);
        let redundant = detail.is_empty()
            || if it.status == "failed" {
                norm_detail.eq_ignore_ascii_case("failed")
                    || norm_detail.eq_ignore_ascii_case("error")
            } else {
                norm_detail.eq_ignore_ascii_case("finished")
                    || norm_detail.eq_ignore_ascii_case("completed")
                    || norm_detail.eq_ignore_ascii_case("done")
            };
        if it.status == "failed" {
            if redundant {
                sanitize_spoken(&format!("{label} failed."))
            } else {
                sanitize_spoken(&format!("{label} failed: {detail}"))
            }
        } else if redundant {
            sanitize_spoken(&format!("{label} finished."))
        } else {
            sanitize_spoken(&format!("{label} finished: {detail}"))
        }
    } else {
        let parts: Vec<String> = items
            .iter()
            .map(|it| {
                let label = format_thread_label(&it.thread_title, &it.project_title);
                if it.status == "failed" {
                    format!("{label} (failed)")
                } else {
                    label
                }
            })
            .collect();
        let any_failed = items.iter().any(|it| it.status == "failed");
        let verb = if any_failed {
            "just updated"
        } else {
            "just finished"
        };
        sanitize_spoken(&format!(
            "{count} threads {verb}: {}. Let me know which one you want details on.",
            parts.join(", ")
        ))
    };

    Some((text, count))
}

/// Negation-first voice approval classifier.
/// Precedence: `AlwaysBan` -> `Negation` -> pure/mixed filler check -> `ApproveOnce`.
/// Rejects `"yeah approve once"` and `"accept for session"` while letting normal follow-up
/// questions like `"Okay, what does that run?"` pass through to the coordinator.
pub fn classify_approval_utterance(transcript: &str) -> ApprovalDecision {
    let low = transcript.to_lowercase().replace(
        |c: char| !c.is_alphanumeric() && !c.is_whitespace() && c != '-' && c != '\'' && c != '_',
        " ",
    );
    let normalized = low.split_whitespace().collect::<Vec<_>>().join(" ");
    if normalized.is_empty() {
        return ApprovalDecision::NotApprovalIntent;
    }

    if ALWAYS_BAN_RE.is_match(&normalized) {
        return ApprovalDecision::RejectedFiller;
    }

    if NEGATION_DECLINE_RE.is_match(&normalized) {
        return ApprovalDecision::Decline;
    }

    let filler_tokens = [
        "yeah", "yes", "yep", "okay", "ok", "uh-huh", "uh", "huh", "sure", "right", "mm-hmm",
        "mhm", "alright", "fine", "cool", "um", "umm", "hmm",
    ];
    let words: Vec<&str> = normalized.split_whitespace().collect();
    if words.iter().all(|w| filler_tokens.contains(w)) {
        return ApprovalDecision::RejectedFiller;
    }

    if APPROVE_ONCE_RE.is_match(&normalized) {
        if MIXED_FILLER_RE.is_match(&normalized) {
            return ApprovalDecision::RejectedFiller;
        }
        return ApprovalDecision::ApproveOnce;
    }

    ApprovalDecision::NotApprovalIntent
}

/// Strips raw internal thread/project/request IDs and UUIDs before TTS output.
pub fn sanitize_spoken(text: &str) -> String {
    let mut cleaned = Vec::new();
    for tok in text.split_whitespace() {
        let bare = tok.trim_matches(|c: char| !c.is_alphanumeric() && c != '-');
        if bare.starts_with("thr-") || bare.starts_with("proj-") || bare.starts_with("req-") {
            continue;
        }
        let parts: Vec<&str> = bare.split('-').collect();
        if parts.len() == 5 && parts[0].len() == 8 && parts[1].len() == 4 {
            continue;
        }
        cleaned.push(tok);
    }
    cleaned.join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn approval_negation_beats_approve_once() {
        assert_eq!(
            classify_approval_utterance("don't approve once"),
            ApprovalDecision::Decline
        );
        assert_eq!(
            classify_approval_utterance("do not allow once"),
            ApprovalDecision::Decline
        );
        assert_eq!(
            classify_approval_utterance("No, approve once is a mistake"),
            ApprovalDecision::Decline
        );
        assert_eq!(
            classify_approval_utterance("I didn't say approve once"),
            ApprovalDecision::Decline
        );
        assert_eq!(
            classify_approval_utterance("never approve that"),
            ApprovalDecision::Decline
        );
        assert_eq!(
            classify_approval_utterance("decline"),
            ApprovalDecision::Decline
        );
    }

    #[test]
    fn approval_rejects_filler_session_and_always_while_allowing_questions() {
        assert_eq!(
            classify_approval_utterance("Yeah, okay, uh-huh."),
            ApprovalDecision::RejectedFiller
        );
        assert_eq!(
            classify_approval_utterance("approve always"),
            ApprovalDecision::RejectedFiller
        );
        assert_eq!(
            classify_approval_utterance("accept always"),
            ApprovalDecision::RejectedFiller
        );
        assert_eq!(
            classify_approval_utterance("allow always"),
            ApprovalDecision::RejectedFiller
        );
        assert_eq!(
            classify_approval_utterance("accept for session"),
            ApprovalDecision::RejectedFiller
        );
        assert_eq!(
            classify_approval_utterance("acceptForSession"),
            ApprovalDecision::RejectedFiller
        );
        assert_eq!(
            classify_approval_utterance("accept_for_session"),
            ApprovalDecision::RejectedFiller
        );
        assert_eq!(
            classify_approval_utterance("allow for session"),
            ApprovalDecision::RejectedFiller
        );
        assert_eq!(
            classify_approval_utterance("yeah approve once"),
            ApprovalDecision::RejectedFiller
        );
        assert_eq!(
            classify_approval_utterance("yes approve once"),
            ApprovalDecision::RejectedFiller
        );
        assert_eq!(
            classify_approval_utterance("sure approve once"),
            ApprovalDecision::RejectedFiller
        );
        assert_eq!(
            classify_approval_utterance("um approve once"),
            ApprovalDecision::RejectedFiller
        );
        assert_eq!(
            classify_approval_utterance("Approve once."),
            ApprovalDecision::ApproveOnce
        );
        assert_eq!(
            classify_approval_utterance("allow this once"),
            ApprovalDecision::ApproveOnce
        );
        assert_eq!(
            classify_approval_utterance("Okay, what does that run?"),
            ApprovalDecision::NotApprovalIntent
        );
        assert_eq!(
            classify_approval_utterance(
                "Hold on, stop talking, just tell me about the API failure."
            ),
            ApprovalDecision::NotApprovalIntent
        );
    }

    #[test]
    fn voice_approval_eligibility_enforces_160_char_cap() {
        assert!(is_voice_approval_eligible("rm -rf dist && pnpm build"));
        assert!(!is_voice_approval_eligible("   "));
        let exact_160 = "a".repeat(MAX_SPOKEN_APPROVAL_PROMPT_CHARS);
        let too_long = "a".repeat(MAX_SPOKEN_APPROVAL_PROMPT_CHARS + 1);
        assert!(is_voice_approval_eligible(&exact_160));
        assert!(!is_voice_approval_eligible(&too_long));
    }

    #[test]
    fn id_validator_blocks_flag_injection() {
        assert!(validate_id("threadId", "thr-web-auth").is_ok());
        let urn = "runtime-request:provider:codex:provider-turn:provider-turn%3Aprovider%3Acodex%3Anative-turn%3A01a12edd-0a3a-7882-836e-61bde231c9c5:native-request:async%3Acall_6fe9b2c2692744c29cba7f69c96443b5:37016915-1c66-487b-8440-8f9e911a1828";
        assert_eq!(urn.len(), 228);
        assert!(validate_id("requestId", urn).is_ok());
        assert!(validate_id("threadId", "--inject-flag").is_err());
        assert!(validate_id("threadId", "../etc").is_err());
        assert!(validate_id("threadId", "foo bar").is_err());
    }

    #[test]
    fn sanitize_spoken_strips_internal_ids_and_uuids() {
        let out = sanitize_spoken(
            "Updated thr-web-auth and 550e8400-e29b-41d4-a716-446655440000 cleanly",
        );
        assert_eq!(out, "Updated and cleanly");
    }

    #[test]
    fn burst_coalescer_handles_completed_failed_excludes_coordinator_and_tracks_notices() {
        let mut reg = SessionRegistry::new(0);
        reg.set_coordinator_thread_id("thr-coord".to_string());
        reg.apply_event(ShellEvent::Snapshot {
            projects: vec![
                Project {
                    id: "proj-web".into(),
                    title: "web-app".into(),
                    workspace_root: None,
                },
                Project {
                    id: "proj-api".into(),
                    title: "api-server".into(),
                    workspace_root: None,
                },
            ],
            threads: vec![
                ThreadInfo {
                    id: "thr-coord".into(),
                    project_id: "proj-web".into(),
                    title: "PACE Voice".into(),
                    status: "running".into(),
                    ..Default::default()
                },
                ThreadInfo {
                    id: "thr-web-auth".into(),
                    project_id: "proj-web".into(),
                    title: "Auth Refresh".into(),
                    branch: Some("fix/auth-refresh".into()),
                    status: "running".into(),
                    ..Default::default()
                },
                ThreadInfo {
                    id: "thr-deploy".into(),
                    project_id: "proj-api".into(),
                    title: "Deploy Script".into(),
                    branch: Some("chore/deploy".into()),
                    status: "running".into(),
                    ..Default::default()
                },
            ],
        });

        // Coordinator completion must never trigger a proactive burst.
        reg.apply_event(ShellEvent::ThreadUpdated {
            thread: Box::new(ThreadInfo {
                id: "thr-coord".into(),
                project_id: "proj-web".into(),
                title: "PACE Voice".into(),
                status: "completed".into(),
                ..Default::default()
            }),
        });
        assert!(reg.flush_burst_announcement().is_none());

        // Worker completed + worker failed both coalesce into 1 burst announcement.
        reg.apply_event(ShellEvent::ThreadUpdated {
            thread: Box::new(ThreadInfo {
                id: "thr-web-auth".into(),
                project_id: "proj-web".into(),
                title: "Auth Refresh".into(),
                branch: Some("fix/auth-refresh".into()),
                status: "completed".into(),
                ..Default::default()
            }),
        });
        reg.apply_event(ShellEvent::ThreadUpdated {
            thread: Box::new(ThreadInfo {
                id: "thr-deploy".into(),
                project_id: "proj-api".into(),
                title: "Deploy Script".into(),
                branch: Some("chore/deploy".into()),
                status: "failed".into(),
                last_error: Some("staging build failed".into()),
                ..Default::default()
            }),
        });

        let (summary, count) = reg.flush_burst_announcement().unwrap();
        assert_eq!(count, 2);
        assert!(summary.contains("Auth Refresh"));
        assert!(summary.contains("Deploy Script"));
        assert!(summary.contains("failed"));

        let mut notices = RecentNotices::new();
        notices.record(summary.clone());
        let taken = notices.take_unacked();
        assert_eq!(taken.len(), 1);
        assert_eq!(taken[0], summary);
        assert!(notices.take_unacked().is_empty());
    }

    #[test]
    fn completion_and_status_notices_omit_no_project_and_redundant_status() {
        let mut reg = SessionRegistry::new(0);
        let mk_thread = |id: &str,
                         proj: &str,
                         title: &str,
                         status: &str,
                         err: Option<&str>,
                         msg: Option<&str>| ThreadInfo {
            id: id.into(),
            project_id: proj.into(),
            title: title.into(),
            status: status.into(),
            last_error: err.map(str::to_string),
            latest_visible_message: msg.map(|t| crate::backend::VisibleMessage {
                id: format!("msg-{id}-{status}"),
                role: "assistant".into(),
                text: t.into(),
                updated_at: None,
            }),
            ..Default::default()
        };

        reg.apply_event(ShellEvent::Snapshot {
            projects: vec![
                Project {
                    id: "proj-none".into(),
                    title: "No project".into(),
                    workspace_root: None,
                },
                Project {
                    id: "proj-web".into(),
                    title: "web-app".into(),
                    workspace_root: None,
                },
                Project {
                    id: "proj-api".into(),
                    title: "api-server".into(),
                    workspace_root: None,
                },
            ],
            threads: vec![
                mk_thread(
                    "thr-chore",
                    "proj-none",
                    "Pace chore",
                    "running",
                    None,
                    None,
                ),
                mk_thread(
                    "thr-auth",
                    "proj-web",
                    "Auth Refresh",
                    "running",
                    None,
                    None,
                ),
                mk_thread(
                    "thr-deploy",
                    "proj-api",
                    "Deploy Script",
                    "running",
                    None,
                    None,
                ),
            ],
        });

        // 1. Single completed thread in "No project" with no visible message.
        reg.apply_event(ShellEvent::ThreadUpdated {
            thread: Box::new(mk_thread(
                "thr-chore",
                "proj-none",
                "Pace chore",
                "completed",
                None,
                None,
            )),
        });
        assert_eq!(
            reg.flush_burst_announcement().unwrap().0,
            "Pace chore finished."
        );

        // 2. Single completed thread in "No project" with redundant "Finished." message.
        reg.apply_event(ShellEvent::ThreadUpdated {
            thread: Box::new(mk_thread(
                "thr-chore",
                "proj-none",
                "Pace chore",
                "completed",
                None,
                Some("Finished."),
            )),
        });
        assert_eq!(
            reg.flush_burst_announcement().unwrap().0,
            "Pace chore finished."
        );

        // 3. Single failed thread in "No project" with no last_error.
        reg.apply_event(ShellEvent::ThreadUpdated {
            thread: Box::new(mk_thread(
                "thr-chore",
                "proj-none",
                "Pace chore",
                "failed",
                None,
                None,
            )),
        });
        assert_eq!(
            reg.flush_burst_announcement().unwrap().0,
            "Pace chore failed."
        );

        // 4. Single completed thread in "web-app" with meaningful detail.
        reg.apply_event(ShellEvent::ThreadUpdated {
            thread: Box::new(mk_thread(
                "thr-auth",
                "proj-web",
                "Auth Refresh",
                "completed",
                None,
                Some("PR merged"),
            )),
        });
        assert_eq!(
            reg.flush_burst_announcement().unwrap().0,
            "Auth Refresh in web-app finished: PR merged"
        );

        // 5. Single failed thread in "api-server" with meaningful error detail.
        reg.apply_event(ShellEvent::ThreadUpdated {
            thread: Box::new(mk_thread(
                "thr-deploy",
                "proj-api",
                "Deploy Script",
                "failed",
                Some("staging build failed"),
                None,
            )),
        });
        assert_eq!(
            reg.flush_burst_announcement().unwrap().0,
            "Deploy Script in api-server failed: staging build failed"
        );

        // 6. Multi-thread burst mixing real project and "No project".
        reg.apply_event(ShellEvent::ThreadUpdated {
            thread: Box::new(mk_thread(
                "thr-auth",
                "proj-web",
                "Auth Refresh",
                "running",
                None,
                None,
            )),
        });
        reg.apply_event(ShellEvent::ThreadUpdated {
            thread: Box::new(mk_thread(
                "thr-chore",
                "proj-none",
                "Pace chore",
                "running",
                None,
                None,
            )),
        });
        reg.apply_event(ShellEvent::ThreadUpdated {
            thread: Box::new(mk_thread(
                "thr-auth",
                "proj-web",
                "Auth Refresh",
                "completed",
                None,
                None,
            )),
        });
        reg.apply_event(ShellEvent::ThreadUpdated {
            thread: Box::new(mk_thread(
                "thr-chore",
                "proj-none",
                "Pace chore",
                "failed",
                None,
                None,
            )),
        });
        let (multi, count) = reg.flush_burst_announcement().unwrap();
        assert_eq!(count, 2);
        assert!(multi.contains("Auth Refresh in web-app"));
        assert!(multi.contains("Pace chore (failed)"));
        assert!(!multi.contains("No project"));

        // 7. list_threads_summary omits "in No project" and keeps real project.
        let list_summary = reg.list_threads_summary();
        assert!(list_summary.contains("Pace chore is failed"));
        assert!(!list_summary.contains("in No project"));
        assert!(list_summary.contains("Auth Refresh in web-app is completed"));

        // 8. vocabulary_terms skips "No project" and includes PACE + UI hotwords.
        let vocab = reg.vocabulary_terms(32);
        assert!(!vocab.iter().any(|t| t == "No project"));
        assert!(vocab.iter().any(|t| t == "PACE"));
        assert!(vocab.iter().any(|t| t == "UI"));

        // 9. UUID project fallback strips cleanly.
        assert_eq!(
            format_thread_label("Pace chore", "29b7a03f-5433-41cf-9a5e-d45c7facdd0f"),
            "Pace chore"
        );
    }

    #[test]
    fn premature_burst_is_cancelled_on_resume_and_blocked_for_user_msg_unseen_or_idle_thread() {
        let mut reg = SessionRegistry::new(0);
        reg.set_coordinator_thread_id("thr-coord".to_string());

        let mk_thread =
            |id: &str, title: &str, status: &str, msg: Option<(&str, &str, &str)>| ThreadInfo {
                id: id.into(),
                project_id: "proj-web".into(),
                title: title.into(),
                status: status.into(),
                latest_visible_message: msg.map(|(mid, role, text)| {
                    crate::backend::VisibleMessage {
                        id: mid.into(),
                        role: role.into(),
                        text: text.into(),
                        updated_at: None,
                    }
                }),
                ..Default::default()
            };

        reg.apply_event(ShellEvent::Snapshot {
            projects: vec![Project {
                id: "proj-web".into(),
                title: "web-app".into(),
                workspace_root: None,
            }],
            threads: vec![
                mk_thread("thr-coord", "PACE Voice", "idle", None),
                mk_thread("thr-resume", "Resume Worker", "running", None),
                mk_thread(
                    "thr-done",
                    "Done Worker",
                    "completed",
                    Some(("m-1", "assistant", "All set.")),
                ),
                mk_thread("thr-idle", "Idle Worker", "idle", None),
            ],
        });

        // 1. Running -> completed -> running before flush cancels the queued burst.
        reg.apply_event(ShellEvent::ThreadUpdated {
            thread: Box::new(mk_thread("thr-resume", "Resume Worker", "completed", None)),
        });
        reg.apply_event(ShellEvent::ThreadUpdated {
            thread: Box::new(mk_thread("thr-resume", "Resume Worker", "running", None)),
        });
        assert!(
            reg.flush_burst_announcement().is_none(),
            "burst must be cancelled when thread resumes running before flush"
        );

        // 2. Already-completed thread receiving a new user message must NOT enqueue a burst.
        reg.apply_event(ShellEvent::ThreadUpdated {
            thread: Box::new(mk_thread(
                "thr-done",
                "Done Worker",
                "completed",
                Some(("m-2", "user", "Can you also check tests?")),
            )),
        });
        assert!(
            reg.flush_burst_announcement().is_none(),
            "new user message on completed thread must not enqueue a burst"
        );

        // 3. Previously unseen thread arriving already completed must NOT enqueue a burst.
        reg.apply_event(ShellEvent::ThreadUpdated {
            thread: Box::new(mk_thread("thr-unseen", "Unseen Worker", "completed", None)),
        });
        assert!(
            reg.flush_burst_announcement().is_none(),
            "previously unseen completed thread must not enqueue a burst"
        );

        // 4. Idle thread transitioning to completed without ever being active must NOT enqueue a burst.
        reg.apply_event(ShellEvent::ThreadUpdated {
            thread: Box::new(mk_thread("thr-idle", "Idle Worker", "completed", None)),
        });
        assert!(
            reg.flush_burst_announcement().is_none(),
            "idle -> completed transition without active phase must not enqueue a burst"
        );
    }
}
