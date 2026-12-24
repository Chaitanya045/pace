/// Asymmetric clause chunker balancing sub-second TTFA on the first clause with natural
/// sentence prosody on subsequent clauses. Guards abbreviations, decimals, paths, and colons.
pub struct SmartClauseChunker {
    buf: String,
    clause_idx: usize,
}

impl Default for SmartClauseChunker {
    fn default() -> Self {
        Self::new()
    }
}

impl SmartClauseChunker {
    pub fn new() -> Self {
        Self {
            buf: String::new(),
            clause_idx: 0,
        }
    }

    pub fn push_delta(&mut self, delta: &str) -> Vec<String> {
        self.buf.push_str(delta);
        let mut emitted = Vec::new();
        while let Some(clause) = self.try_extract_clause() {
            let trimmed = clause.trim().to_string();
            if !trimmed.is_empty() && trimmed.chars().any(|c| c.is_alphanumeric()) {
                emitted.push(trimmed);
                self.clause_idx += 1;
            }
        }
        emitted
    }

    pub fn finish(&mut self) -> Option<String> {
        let rest = std::mem::take(&mut self.buf);
        let trimmed = rest.trim().to_string();
        if trimmed.is_empty() || !trimmed.chars().any(|c| c.is_alphanumeric()) {
            None
        } else {
            self.clause_idx += 1;
            Some(trimmed)
        }
    }

    pub fn has_pending(&self) -> bool {
        !self.buf.trim().is_empty()
    }

    pub fn flush_if_sentence_end(&mut self) -> Option<String> {
        let trimmed = self.buf.trim_end();
        let (idx, last) = trimmed.char_indices().next_back()?;
        if !matches!(last, '.' | '?' | '!' | ':') {
            return None;
        }
        if last == '.' && is_guarded_period(trimmed, idx) {
            return None;
        }
        self.finish()
    }

    fn try_extract_clause(&mut self) -> Option<String> {
        let is_first = self.clause_idx == 0;
        let min_strong_words = if is_first { 2 } else { 4 };
        let min_soft_words = if is_first { 6 } else { 11 };
        let min_soft_chars = if is_first { 32 } else { 55 };
        let hard_word_cap = if is_first { 12 } else { 18 };

        let bytes = self.buf.as_bytes();
        for (idx, ch) in self.buf.char_indices() {
            let next_idx = idx + ch.len_utf8();
            let followed_by_ws = self.buf[next_idx..]
                .chars()
                .next()
                .is_some_and(|c| c.is_whitespace());
            if !followed_by_ws && ch != '\n' {
                continue;
            }

            let prefix = &self.buf[..next_idx];
            let words = prefix.split_whitespace().count();

            if matches!(ch, '.' | '?' | '!' | ':' | '\n') {
                if ch == '.' && is_guarded_period(&self.buf, idx) {
                    continue;
                }
                if ch == ':' && is_guarded_colon(bytes, idx) {
                    continue;
                }
                if words >= min_strong_words || (is_first && prefix.trim().len() >= 10) {
                    let out = self.buf[..next_idx].to_string();
                    self.buf.drain(..next_idx);
                    self.buf = self.buf.trim_start().to_string();
                    return Some(out);
                }
            }

            if matches!(ch, ',' | ';' | '—' | '–') {
                if ch == ',' && is_numeric_comma(bytes, idx) {
                    continue;
                }
                if words >= min_soft_words && prefix.trim().len() >= min_soft_chars {
                    let out = self.buf[..next_idx].to_string();
                    self.buf.drain(..next_idx);
                    self.buf = self.buf.trim_start().to_string();
                    return Some(out);
                }
            }
        }

        if self.buf.split_whitespace().count() > hard_word_cap
            && let Some(split_pos) = find_conjunction_or_cap_split(&self.buf, hard_word_cap)
        {
            let out = self.buf[..split_pos].to_string();
            self.buf.drain(..split_pos);
            self.buf = self.buf.trim_start().to_string();
            return Some(out);
        }

        None
    }
}

fn is_guarded_period(buf: &str, dot_idx: usize) -> bool {
    let bytes = buf.as_bytes();
    if (dot_idx > 0 && bytes[dot_idx - 1] == b'.')
        || (dot_idx + 1 < bytes.len() && bytes[dot_idx + 1] == b'.')
    {
        return true;
    }
    if let Some(next_ch) = buf[dot_idx + 1..].chars().next()
        && !next_ch.is_whitespace()
    {
        return true;
    }
    let before = &buf[..dot_idx];
    let token = before
        .rsplit(|c: char| c.is_whitespace())
        .next()
        .unwrap_or("");
    let lower = token
        .trim_start_matches(|c: char| !c.is_alphanumeric())
        .to_ascii_lowercase();
    if matches!(
        lower.as_str(),
        "dr" | "mr" | "mrs" | "ms" | "prof" | "st" | "vs" | "etc" | "e.g" | "i.e" | "fig" | "no"
    ) {
        return true;
    }
    if lower.len() == 1 && lower.chars().all(|c| c.is_ascii_alphabetic()) {
        return true;
    }
    if (token.contains('/') || token.contains('.'))
        && matches!(lower.as_str(), "e.g" | "i.e" | "u.s" | "u.k")
    {
        return true;
    }
    false
}

fn is_guarded_colon(bytes: &[u8], idx: usize) -> bool {
    idx + 1 < bytes.len() && !bytes[idx + 1].is_ascii_whitespace()
}

fn is_numeric_comma(bytes: &[u8], idx: usize) -> bool {
    idx > 0
        && idx + 1 < bytes.len()
        && bytes[idx - 1].is_ascii_digit()
        && bytes[idx + 1].is_ascii_digit()
}

fn find_conjunction_or_cap_split(buf: &str, cap_words: usize) -> Option<usize> {
    let mut word_spans: Vec<(usize, usize, &str)> = Vec::new();
    let mut in_word = false;
    let mut start = 0usize;
    for (i, ch) in buf.char_indices() {
        if ch.is_whitespace() {
            if in_word {
                word_spans.push((start, i, &buf[start..i]));
                in_word = false;
            }
        } else if !in_word {
            start = i;
            in_word = true;
        }
    }
    if in_word {
        word_spans.push((start, buf.len(), &buf[start..]));
    }
    if word_spans.len() <= cap_words {
        return None;
    }
    for idx in (5..cap_words.min(word_spans.len())).rev() {
        let w = word_spans[idx].2.to_ascii_lowercase();
        if matches!(w.as_str(), "and" | "but" | "so" | "because" | "while") {
            return Some(word_spans[idx - 1].1);
        }
    }
    Some(word_spans[cap_words - 1].1)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chunker_flushes_fast_first_clause_and_guards_abbreviations_decimals_paths() {
        let mut c = SmartClauseChunker::new();
        let mut out = Vec::new();
        for piece in [
            "Dr. Smith updated ",
            "v4.0.1 in src/main.rs to ",
            "1,200 tests, and ",
            "all 3.2 second checks passed. ",
            "Want me to deploy next?",
        ] {
            out.extend(c.push_delta(piece));
        }
        if let Some(last) = c.finish() {
            out.push(last);
        }
        assert!(out.len() >= 2, "got {out:?}");
        assert!(out[0].starts_with("Dr. Smith updated v4.0.1 in src/main.rs to 1,200 tests,"));
        assert!(out.last().unwrap().contains("Want me to deploy next?"));
    }

    #[test]
    fn chunker_hard_ceiling_prefers_conjunction() {
        let mut c = SmartClauseChunker::new();
        let text = "Auth Middleware is currently running the full integration suite and updating the cache keys right now ";
        let out = c.push_delta(text);
        assert_eq!(out.len(), 1);
        assert!(out[0].ends_with("suite"));
    }

    #[test]
    fn chunker_flushes_sentence_end_without_trailing_space() {
        let mut c = SmartClauseChunker::new();
        assert!(c.push_delta("Checking your Skydive thread now.").is_empty());
        assert!(c.has_pending());
        assert_eq!(
            c.flush_if_sentence_end().as_deref(),
            Some("Checking your Skydive thread now.")
        );
        assert!(!c.has_pending());

        let mut abbr = SmartClauseChunker::new();
        assert!(abbr.push_delta("Dr.").is_empty());
        assert!(abbr.flush_if_sentence_end().is_none());
    }
}
