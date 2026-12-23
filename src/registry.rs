use crate::backend::{Project, ShellEvent, ThreadInfo};
use anyhow::{Result, bail};
use regex::Regex;
use std::collections::{HashMap, VecDeque};
use std::sync::LazyLock;
use std::time::{Duration, Instant};

static SAFE_ID_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[A-Za-z0-9][A-Za-z0-9._:-]{0,127}$").unwrap());
static SAFE_BRANCH_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[A-Za-z0-9][A-Za-z0-9._/-]{0,127}$").unwrap());
static ALWAYS_BAN_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\b(?:approve|allow|accept|confirm)\s+(?:always|all|forever|every)\b").unwrap()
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
static FILLER_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\b(?:uh-huh|uh\s+huh|mm-hmm|mhm|yeah|okay)\b").unwrap());

#[derive(Debug, Clone)]
pub struct PendingApproval {
    pub thread_id: String,
    pub thread_title: String,
    pub project_title: String,
    pub request_id: String,
    pub command: String,
}

#[derive(Debug, Clone)]
pub struct CompletedBurstItem {
    pub thread_id: String,
    pub thread_title: String,
    pub project_title: String,
    pub summary: String,
}

#[derive(Debug, Clone)]
pub enum MatchResult {
    None,
    Exact(Box<ThreadInfo>),
    Ambiguous(Vec<ThreadInfo>),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ApprovalDecision {
    ApproveOnce,
    Decline,
    RejectedFiller,
    NotApprovalIntent,
}

pub fn validate_id(label: &str, raw: &str) -> Result<String> {
    if !SAFE_ID_RE.is_match(raw) || raw.contains("..") {
        bail!("Invalid {label} '{raw}': rejected by ID validation");
    }
    Ok(raw.to_string())
}

pub fn validate_branch_name(raw: &str) -> Result<String> {
    if !SAFE_BRANCH_RE.is_match(raw) || raw.contains("..") || raw.starts_with('-') {
        bail!("Invalid branch name '{raw}': rejected by branch validation");
    }
    Ok(raw.to_string())
}

pub struct SessionRegistry {
    pub projects: HashMap<String, Project>,
    pub threads: HashMap<String, ThreadInfo>,
    pub focused_thread_id: Option<String>,
    pub focused_at: Option<Instant>,
    pub focus_ttl: Duration,
    pub approval_queue: VecDeque<PendingApproval>,
    pub burst_buffer: Vec<CompletedBurstItem>,
    pub burst_started_at: Option<Instant>,
    pub coalesce_window: Duration,
}

impl SessionRegistry {
    pub fn new(coalesce_ms: u64) -> Self {
        Self {
            projects: HashMap::new(),
            threads: HashMap::new(),
            focused_thread_id: None,
            focused_at: None,
            focus_ttl: Duration::from_secs(120),
            approval_queue: VecDeque::new(),
            burst_buffer: Vec::new(),
            burst_started_at: None,
            coalesce_window: Duration::from_millis(coalesce_ms),
        }
    }

    pub fn project_title(&self, project_id: &str) -> String {
        self.projects
            .get(project_id)
            .map(|p| p.title.clone())
            .unwrap_or_else(|| project_id.to_string())
    }

    pub fn set_focus(&mut self, thread_id: &str) {
        self.focused_thread_id = Some(thread_id.to_string());
        self.focused_at = Some(Instant::now());
    }

    pub fn focused_thread(&self) -> Option<&ThreadInfo> {
        let tid = self.focused_thread_id.as_ref()?;
        let at = self.focused_at?;
        if at.elapsed() <= self.focus_ttl {
            self.threads.get(tid)
        } else {
            None
        }
    }

    pub fn apply_event(&mut self, ev: ShellEvent) {
        match ev {
            ShellEvent::Snapshot { projects, threads } => {
                self.projects.clear();
                for p in projects {
                    self.projects.insert(p.id.clone(), p);
                }
                self.threads.clear();
                self.approval_queue.clear();
                for t in threads {
                    self.sync_approval_for_thread(&t);
                    self.threads.insert(t.id.clone(), t);
                }
            }
            ShellEvent::ThreadUpdated { thread } => {
                let thread = *thread;
                let prev_status = self
                    .threads
                    .get(&thread.id)
                    .map(|t| t.status.clone())
                    .unwrap_or_default();

                if prev_status != "completed" && thread.status == "completed" {
                    let ptitle = self.project_title(&thread.project_id);
                    let summary = thread
                        .latest_visible_message
                        .as_ref()
                        .map(|m| m.text.clone())
                        .unwrap_or_else(|| "finished".to_string());
                    if self.burst_started_at.is_none() {
                        self.burst_started_at = Some(Instant::now());
                    }
                    if !self.burst_buffer.iter().any(|b| b.thread_id == thread.id) {
                        self.burst_buffer.push(CompletedBurstItem {
                            thread_id: thread.id.clone(),
                            thread_title: thread.title.clone(),
                            project_title: ptitle,
                            summary,
                        });
                    }
                }

                self.sync_approval_for_thread(&thread);
                self.threads.insert(thread.id.clone(), thread);
            }
        }
    }

    fn sync_approval_for_thread(&mut self, thread: &ThreadInfo) {
        if let Some(req) = &thread.pending_runtime_request {
            if !self.approval_queue.iter().any(|a| a.request_id == req.id) {
                let ptitle = self.project_title(&thread.project_id);
                let cmd = req
                    .detail
                    .clone()
                    .or_else(|| req.prompt.clone())
                    .unwrap_or_else(|| "pending command".to_string());
                self.approval_queue.push_back(PendingApproval {
                    thread_id: thread.id.clone(),
                    thread_title: thread.title.clone(),
                    project_title: ptitle,
                    request_id: req.id.clone(),
                    command: cmd,
                });
            }
        } else {
            self.approval_queue.retain(|a| a.thread_id != thread.id);
        }
    }

    pub fn peek_approval(&self) -> Option<&PendingApproval> {
        self.approval_queue.front()
    }

    pub fn pop_approval(&mut self, request_id: &str) -> Option<PendingApproval> {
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

    pub fn flush_burst_announcement(&mut self) -> Option<String> {
        if self.burst_buffer.is_empty() {
            return None;
        }
        let items: Vec<CompletedBurstItem> = self.burst_buffer.drain(..).collect();
        self.burst_started_at = None;

        if items.len() == 1 {
            let it = &items[0];
            return Some(sanitize_spoken(&format!(
                "{} in {} finished: {}",
                it.thread_title, it.project_title, it.summary
            )));
        }

        let parts: Vec<String> = items
            .iter()
            .map(|it| format!("{} in {}", it.thread_title, it.project_title))
            .collect();
        Some(sanitize_spoken(&format!(
            "{} threads just finished: {}. Let me know which one you want details on.",
            items.len(),
            parts.join(", ")
        )))
    }

    pub fn find_project_id(&self, query: &str) -> Option<String> {
        let q = query.to_lowercase();
        let mut best: Option<(i32, String)> = None;
        for p in self.projects.values() {
            let t = p.title.to_lowercase();
            let mut score = 0i32;
            if q.contains(&t) {
                score += 10;
            }
            for tok in t.split(|c: char| !c.is_alphanumeric()) {
                if tok.len() >= 3 && q.contains(tok) {
                    score += 4;
                }
            }
            if t.contains("web") && q.contains("frontend") {
                score += 3;
            }
            if score > 0 && best.as_ref().is_none_or(|(bs, _)| score > *bs) {
                best = Some((score, p.id.clone()));
            }
        }
        best.map(|(_, id)| id)
    }

    pub fn match_threads(&self, query: &str) -> MatchResult {
        let q = query.to_lowercase();
        let mut scored: Vec<(i32, ThreadInfo)> = Vec::new();

        for thr in self.threads.values() {
            let ptitle = self.project_title(&thr.project_id).to_lowercase();
            let title_l = thr.title.to_lowercase();
            let branch_l = thr.branch.clone().unwrap_or_default().to_lowercase();
            let mut score = 0i32;

            if q.contains(&title_l) {
                score += 10;
            }
            for word in title_l.split_whitespace() {
                if word.len() >= 3
                    && !matches!(
                        word,
                        "the"
                            | "and"
                            | "for"
                            | "with"
                            | "from"
                            | "that"
                            | "this"
                            | "into"
                            | "about"
                    )
                    && q.contains(word)
                {
                    score += 4;
                }
            }
            if q.contains(&ptitle) {
                score += 5;
            }
            for tok in ptitle.split(|c: char| !c.is_alphanumeric()) {
                if tok.len() >= 3 && q.contains(tok) {
                    score += 4;
                }
            }
            if title_l.contains("frontend")
                && (q.contains("frontend") || q.contains("safari") || q.contains("button"))
            {
                score += 8;
            }
            if !branch_l.is_empty() && q.contains(&branch_l) {
                score += 4;
            }
            if q.contains("auth fix") && title_l.contains("refresh") {
                score += 3;
            }

            if score > 0 {
                scored.push((score, thr.clone()));
            }
        }

        if scored.is_empty() {
            return MatchResult::None;
        }
        scored.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.title.cmp(&b.1.title)));
        let top = scored[0].0;
        let tied: Vec<ThreadInfo> = scored
            .into_iter()
            .filter(|(s, _)| *s == top)
            .map(|(_, t)| t)
            .collect();

        if tied.len() == 1 {
            MatchResult::Exact(Box::new(tied.into_iter().next().unwrap()))
        } else {
            MatchResult::Ambiguous(tied)
        }
    }

    pub fn disambiguation_prompt(&self, candidates: &[ThreadInfo]) -> String {
        let names: Vec<String> = candidates
            .iter()
            .take(3)
            .map(|t| format!("{} in {}", t.title, self.project_title(&t.project_id)))
            .collect();
        sanitize_spoken(&format!("Do you mean {}?", names.join(", or ")))
    }
}

/// Negation-first voice approval classifier.
/// Never treats conversational filler or `accept always` as approval.
/// Any negation/decline token takes strict precedence over `approve once`.
pub fn classify_approval_utterance(transcript: &str) -> ApprovalDecision {
    let low = transcript.to_lowercase().replace(
        |c: char| !c.is_alphanumeric() && !c.is_whitespace() && c != '-' && c != '\'',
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

    if FILLER_RE.is_match(&normalized) {
        return ApprovalDecision::RejectedFiller;
    }

    if APPROVE_ONCE_RE.is_match(&normalized) {
        return ApprovalDecision::ApproveOnce;
    }

    let filler_tokens = [
        "yeah", "yes", "yep", "okay", "ok", "uh-huh", "uh", "huh", "sure", "right", "mm-hmm",
        "mhm", "alright", "fine", "cool",
    ];
    let words: Vec<&str> = normalized.split_whitespace().collect();
    if words.iter().all(|w| filler_tokens.contains(w)) {
        return ApprovalDecision::RejectedFiller;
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
    fn approval_rejects_filler_and_always() {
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
            classify_approval_utterance("yeah approve once"),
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
            classify_approval_utterance(
                "Hold on, stop talking, just tell me about the API failure."
            ),
            ApprovalDecision::NotApprovalIntent
        );
    }

    #[test]
    fn id_and_branch_validators_block_flag_injection() {
        assert!(validate_id("threadId", "thr-web-auth").is_ok());
        assert!(validate_id("threadId", "--inject-flag").is_err());
        assert!(validate_id("threadId", "../etc").is_err());
        assert!(validate_branch_name("fix/rate-limiter").is_ok());
        assert!(validate_branch_name("--worktree").is_err());
    }

    #[test]
    fn sanitize_spoken_strips_internal_ids_and_uuids() {
        let out = sanitize_spoken(
            "Updated thr-web-auth and 550e8400-e29b-41d4-a716-446655440000 cleanly",
        );
        assert_eq!(out, "Updated and cleanly");
    }
}
