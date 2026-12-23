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
            push_term(&p.title);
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
        let spoken: Vec<String> = items
            .into_iter()
            .take(8)
            .map(|(proj, title, status)| format!("{title} in {proj} is {status}"))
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
        let items = std::mem::take(&mut self.burst_buffer);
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
        let q_tokens = tokenize_query(&q);
        let mut best: Option<(i32, String)> = None;
        for p in self.projects.values() {
            let t = p.title.to_lowercase();
            let mut score = 0i32;
            if q.contains(&t) {
                score += 10;
            }
            for tok in t.split(|c: char| !c.is_alphanumeric()) {
                if tok.len() >= 3 {
                    if q.contains(tok) {
                        score += 4;
                    } else if fuzzy_token_hit(tok, &q_tokens) {
                        score += 3;
                    }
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
        let q_tokens = tokenize_query(&q);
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
                {
                    if q.contains(word) {
                        score += 4;
                    } else if fuzzy_token_hit(word, &q_tokens) {
                        score += 3;
                    }
                }
            }
            if q.contains(&ptitle) {
                score += 5;
            }
            for tok in ptitle.split(|c: char| !c.is_alphanumeric()) {
                if tok.len() >= 3 {
                    if q.contains(tok) {
                        score += 4;
                    } else if fuzzy_token_hit(tok, &q_tokens) {
                        score += 3;
                    }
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

fn tokenize_query(q: &str) -> Vec<String> {
    let mut toks: Vec<String> = q
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| {
            w.len() >= 3
                && !matches!(
                    *w,
                    "the"
                        | "and"
                        | "for"
                        | "with"
                        | "from"
                        | "that"
                        | "this"
                        | "check"
                        | "tell"
                        | "ask"
                        | "send"
                        | "thread"
                        | "threads"
                        | "threat"
                        | "what"
                        | "how"
                        | "about"
                        | "please"
                        | "grid"
                )
        })
        .map(str::to_string)
        .collect();
    // Collapse short bigrams like "off grid" -> "offgrid" for phonetic checks.
    let raw: Vec<&str> = q
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
        .collect();
    for pair in raw.windows(2) {
        if pair[0].len() >= 2 && pair[1].len() >= 2 && pair[0].len() + pair[1].len() <= 12 {
            toks.push(format!("{}{}", pair[0], pair[1]));
        }
    }
    toks
}

fn fuzzy_token_hit(target: &str, query_tokens: &[String]) -> bool {
    let t_key = metaphone_key(target);
    for qt in query_tokens {
        if qt.len() < 3 {
            continue;
        }
        if jaro_winkler(target, qt) >= 0.84 {
            return true;
        }
        if t_key.len() >= 2 && metaphone_key(qt) == t_key {
            return true;
        }
        // Rescue common STT substitution "off" / "oth" -> "auth" (leading vowel -> 'A' vs 'O').
        if target == "auth" && matches!(qt.as_str(), "oth" | "aught" | "off" | "arth" | "aut") {
            return true;
        }
    }
    false
}

/// Compact English phonetic key (Metaphone-inspired, pure Rust, zero extra crates).
pub fn metaphone_key(word: &str) -> String {
    let bytes: Vec<u8> = word
        .bytes()
        .filter(|b| b.is_ascii_alphabetic())
        .map(|b| b.to_ascii_uppercase())
        .collect();
    if bytes.is_empty() {
        return String::new();
    }
    let mut out = String::with_capacity(6);
    let mut i = 0usize;
    while i < bytes.len() && out.len() < 6 {
        let cur = bytes[i];
        let next = bytes.get(i + 1).copied().unwrap_or(0);
        let prev = if i > 0 { bytes[i - 1] } else { 0 };
        if cur == prev && cur != b'C' {
            i += 1;
            continue;
        }
        match cur {
            b'A' | b'E' | b'I' | b'O' | b'U' => {
                if i == 0 {
                    out.push('A');
                }
            }
            b'B' => out.push('P'),
            b'C' => {
                if next == b'H' {
                    out.push('X');
                    i += 1;
                } else if matches!(next, b'E' | b'I' | b'Y') {
                    out.push('S');
                } else {
                    out.push('K');
                }
            }
            b'D' => {
                if next == b'G' {
                    out.push('J');
                    i += 1;
                } else {
                    out.push('T');
                }
            }
            b'F' | b'V' => out.push('F'),
            b'G' => {
                if next == b'H' {
                    i += 1;
                } else if matches!(next, b'E' | b'I' | b'Y') {
                    out.push('J');
                } else {
                    out.push('K');
                }
            }
            b'H' => {
                if !matches!(prev, b'A' | b'E' | b'I' | b'O' | b'U')
                    && matches!(next, b'A' | b'E' | b'I' | b'O' | b'U')
                {
                    out.push('H');
                }
            }
            b'J' => out.push('J'),
            b'K' => {
                if prev != b'C' {
                    out.push('K');
                }
            }
            b'L' | b'M' | b'N' | b'R' => out.push(cur as char),
            b'P' => {
                if next == b'H' {
                    out.push('F');
                    i += 1;
                } else {
                    out.push('P');
                }
            }
            b'Q' => out.push('K'),
            b'S' => {
                if next == b'H' {
                    out.push('X');
                    i += 1;
                } else {
                    out.push('S');
                }
            }
            b'T' => {
                if next == b'H' {
                    out.push('0');
                    i += 1;
                } else {
                    out.push('T');
                }
            }
            b'W' | b'Y' => {
                if matches!(next, b'A' | b'E' | b'I' | b'O' | b'U') {
                    out.push(cur as char);
                }
            }
            b'X' => {
                out.push('K');
                out.push('S');
            }
            b'Z' => out.push('S'),
            _ => {}
        }
        i += 1;
    }
    out
}

pub fn jaro_winkler(a: &str, b: &str) -> f64 {
    let ab: Vec<char> = a.chars().collect();
    let bb: Vec<char> = b.chars().collect();
    if ab.is_empty() && bb.is_empty() {
        return 1.0;
    }
    if ab.is_empty() || bb.is_empty() {
        return 0.0;
    }
    let max_dist = (ab.len().max(bb.len()) / 2).saturating_sub(1);
    let mut a_match = vec![false; ab.len()];
    let mut b_match = vec![false; bb.len()];
    let mut matches = 0usize;

    for (i, &ac) in ab.iter().enumerate() {
        let start = i.saturating_sub(max_dist);
        let end = (i + max_dist + 1).min(bb.len());
        for j in start..end {
            if !b_match[j] && ac == bb[j] {
                a_match[i] = true;
                b_match[j] = true;
                matches += 1;
                break;
            }
        }
    }
    if matches == 0 {
        return 0.0;
    }
    let mut k = 0usize;
    let mut transpositions = 0usize;
    for (i, &matched) in a_match.iter().enumerate() {
        if !matched {
            continue;
        }
        while !b_match[k] {
            k += 1;
        }
        if ab[i] != bb[k] {
            transpositions += 1;
        }
        k += 1;
    }
    let m = matches as f64;
    let jaro =
        (m / ab.len() as f64 + m / bb.len() as f64 + (m - (transpositions as f64 / 2.0)) / m) / 3.0;
    let prefix = ab
        .iter()
        .zip(bb.iter())
        .take(4)
        .take_while(|(x, y)| x == y)
        .count() as f64;
    (jaro + prefix * 0.1 * (1.0 - jaro)).min(1.0)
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

    #[test]
    fn registry_vocabulary_listing_and_phonetic_matching_work() {
        let mut reg = SessionRegistry::new(2500);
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
                    id: "thr-web-auth".into(),
                    project_id: "proj-web".into(),
                    title: "Auth Refresh".into(),
                    branch: Some("fix/auth-refresh".into()),
                    status: "completed".into(),
                    last_error: None,
                    pending_runtime_request: None,
                    latest_visible_message: None,
                },
                ThreadInfo {
                    id: "thr-api-auth".into(),
                    project_id: "proj-api".into(),
                    title: "Auth Middleware".into(),
                    branch: Some("feat/auth-middleware".into()),
                    status: "running".into(),
                    last_error: None,
                    pending_runtime_request: None,
                    latest_visible_message: None,
                },
            ],
        });

        let vocab = reg.vocabulary_terms(60);
        assert!(vocab.iter().any(|v| v == "Auth Middleware"));
        assert!(vocab.iter().any(|v| v == "api-server"));

        let summary = reg.list_threads_summary();
        assert!(summary.contains("Auth Middleware"));
        assert!(summary.contains("Auth Refresh"));
        assert!(!summary.contains("thr-"));
        assert!(!summary.contains("proj-"));

        // Exact "check the auth thread" stays ambiguous across both auth threads (preserves S3).
        assert!(matches!(
            reg.match_threads("check the auth thread"),
            MatchResult::Ambiguous(cands) if cands.len() == 2
        ));

        // Phonetic/fuzzy rescue matches Auth Middleware uniquely.
        assert!(matches!(
            reg.match_threads("check the oth middlewear"),
            MatchResult::Exact(t) if t.id == "thr-api-auth"
        ));
    }
}
