use crate::registry::sanitize_spoken;
use regex::Regex;
use std::sync::LazyLock;

/// Engine-aware pre-TTS developer normalization profile.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NormalizationProfile {
    /// For local CPU models (Pocket TTS `wer_rl`, Gradium Phonon 31M): hyphenated initialisms,
    /// phonetic respellings (`OAuth -> oh-auth`, `API -> A-P-I`), file/branch/flag expansion.
    LocalPhonetic,
    /// For neural studio cloud TTS (Deepgram Aura-2, Inworld TTS-2, OpenRouter studio voices):
    /// preserves native acronyms (`API`, `UI`, `JWT`, `JSON`, `OAuth`, `SQL`, `CI`) while
    /// expanding ambiguous jargon (`PRs`, `kubectl`, `nginx`, `regex`) and code syntax.
    CloudSmart,
}

static MD_LINK_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\[([^\]]+)\]\([^)]+\)").unwrap());
static CODE_FENCE_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"```[A-Za-z0-9_-]*\s*").unwrap());
static IP_PORT_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\b(\d{1,3})\.(\d{1,3})\.(\d{1,3})\.(\d{1,3}):(\d{2,5})\b").unwrap()
});
static IP_ONLY_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\b(\d{1,3})\.(\d{1,3})\.(\d{1,3})\.(\d{1,3})\b").unwrap());
static SEMVER_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\bv(\d+)\.(\d+)(?:\.(\d+))?\b").unwrap());
static GIT_BRANCH_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\b(?:feat|fix|chore|docs|refactor|hotfix|release)/([A-Za-z0-9._-]+)\b").unwrap()
});
static FILE_PATH_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\b(?:[A-Za-z0-9_.-]+/)+([A-Za-z0-9_-]+)\.([A-Za-z0-9]{1,5})\b").unwrap()
});
static CLI_FLAG_EQ_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"--([A-Za-z][A-Za-z0-9_-]*)=([A-Za-z0-9_-]+(?:\.[A-Za-z0-9_-]+)*)").unwrap()
});
static CLI_FLAG_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"--([A-Za-z][A-Za-z0-9_-]*)").unwrap());
static STANDALONE_DOUBLE_DASH_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?:^|\s)--(?:\s|$)").unwrap());
static MULTI_SPACE_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\s{2,}").unwrap());

static WORD_PRS_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\bPRs\b").unwrap());
static WORD_PR_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\bPR\b").unwrap());
static WORD_KUBECTL_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\bkubectl\b").unwrap());
static WORD_NGINX_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\bnginx\b").unwrap());
static WORD_REGEX_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\bregex\b").unwrap());
static WORD_STDIN_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\bstdin\b").unwrap());
static WORD_STDOUT_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\bstdout\b").unwrap());
static WORD_STDERR_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\bstderr\b").unwrap());
static WORD_TTS_LOWER_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\btts\b").unwrap());
static SNAKE_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\b([A-Za-z][A-Za-z0-9]*(?:_[A-Za-z0-9]+)+)\b").unwrap());
static KEBAB_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\b([A-Za-z][A-Za-z0-9]*-[A-Za-z0-9-]+)\b").unwrap());
static CAMEL_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\b([a-z]+[A-Z][A-Za-z0-9]*)\b").unwrap());

pub fn normalize_for_tts(text: &str, profile: NormalizationProfile) -> String {
    match profile {
        NormalizationProfile::LocalPhonetic => normalize_local_phonetic(text),
        NormalizationProfile::CloudSmart => normalize_cloud_smart(text),
    }
}

fn preprocess_common(text: &str) -> String {
    let mut s = sanitize_spoken(text);
    s = CODE_FENCE_RE.replace_all(&s, " ").into_owned();
    s = MD_LINK_RE.replace_all(&s, "$1").into_owned();
    s = s.replace(['`', '*', '~'], "");
    s = s
        .replace(" — ", ", ")
        .replace('—', ", ")
        .replace(" – ", ", ")
        .replace('–', ", ")
        .replace(['“', '”'], "\"")
        .replace(['‘', '’'], "'");
    s = IP_PORT_RE
        .replace_all(&s, "$1 dot $2 dot $3 dot $4 port $5")
        .into_owned();
    s = IP_ONLY_RE
        .replace_all(&s, "$1 dot $2 dot $3 dot $4")
        .into_owned();
    s = SEMVER_RE
        .replace_all(&s, |caps: &regex::Captures<'_>| {
            if let Some(patch) = caps.get(3) {
                format!(
                    "version {} point {} point {}",
                    &caps[1],
                    &caps[2],
                    patch.as_str()
                )
            } else {
                format!("version {} point {}", &caps[1], &caps[2])
            }
        })
        .into_owned();
    s = GIT_BRANCH_RE
        .replace_all(&s, |caps: &regex::Captures<'_>| {
            let name = caps[1].replace(['-', '_', '/'], " ");
            format!("{name} branch")
        })
        .into_owned();
    s
}

fn normalize_local_phonetic(text: &str) -> String {
    let mut s = preprocess_common(text);
    s = FILE_PATH_RE
        .replace_all(&s, |caps: &regex::Captures<'_>| {
            let stem = split_identifier_local(&caps[1]);
            let ext = expand_extension_local(&caps[2]);
            format!("{stem} dot {ext}")
        })
        .into_owned();
    s = CLI_FLAG_EQ_RE
        .replace_all(&s, |caps: &regex::Captures<'_>| {
            let flag = caps[1].replace(['-', '_'], " ");
            let val = caps[2].replace(['-', '_'], " ");
            format!("{flag} equals {val} flag")
        })
        .into_owned();
    s = CLI_FLAG_RE
        .replace_all(&s, |caps: &regex::Captures<'_>| {
            let flag = caps[1].replace(['-', '_'], " ");
            format!("{flag} flag")
        })
        .into_owned();
    s = STANDALONE_DOUBLE_DASH_RE.replace_all(&s, " ").into_owned();

    let mut tokens_out = Vec::new();
    for raw_tok in s.split_whitespace() {
        let (lead, core, trail) = split_punct(raw_tok);
        if core.is_empty() {
            if !lead.is_empty() || !trail.is_empty() {
                tokens_out.push(format!("{lead}{trail}"));
            }
            continue;
        }
        let expanded = expand_token_local_phonetic(core);
        tokens_out.push(format!("{lead}{expanded}{trail}"));
    }

    let joined = tokens_out.join(" ");
    let collapsed = MULTI_SPACE_RE.replace_all(&joined, " ");
    collapsed
        .replace(" ,", ",")
        .replace(" .", ".")
        .replace(" ?", "?")
        .replace(" !", "!")
        .trim()
        .to_string()
}

fn normalize_cloud_smart(text: &str) -> String {
    let mut s = preprocess_common(text);
    s = FILE_PATH_RE
        .replace_all(&s, |caps: &regex::Captures<'_>| {
            let stem = caps[1].replace(['_', '-'], " ");
            format!("{stem} dot {}", &caps[2])
        })
        .into_owned();
    s = STANDALONE_DOUBLE_DASH_RE
        .replace_all(&s, " with ")
        .into_owned();
    s = CLI_FLAG_EQ_RE
        .replace_all(&s, |caps: &regex::Captures<'_>| {
            let k = caps[1].replace(['-', '_'], " ");
            format!("{k} equals {} flag", &caps[2])
        })
        .into_owned();
    s = CLI_FLAG_RE
        .replace_all(&s, |caps: &regex::Captures<'_>| {
            let k = caps[1].replace(['-', '_'], " ");
            format!("{k} flag")
        })
        .into_owned();
    s = SNAKE_RE
        .replace_all(&s, |caps: &regex::Captures<'_>| caps[1].replace('_', " "))
        .into_owned();
    s = KEBAB_RE
        .replace_all(&s, |caps: &regex::Captures<'_>| {
            let token = &caps[1];
            let low = token.to_ascii_lowercase();
            if is_keep_hyphen_word(&low) {
                return token.to_string();
            }
            match low.as_str() {
                "api-server" => "API server".to_string(),
                "pocket-tts" => "pocket TTS".to_string(),
                "web-app" => "web app".to_string(),
                _ => token.replace('-', " "),
            }
        })
        .into_owned();
    s = CAMEL_RE
        .replace_all(&s, |caps: &regex::Captures<'_>| {
            split_camel_case(&caps[1])
                .into_iter()
                .map(|p| match p.to_ascii_lowercase().as_str() {
                    "id" => "ID".to_string(),
                    "api" => "API".to_string(),
                    "ui" => "UI".to_string(),
                    "url" => "URL".to_string(),
                    "jwt" => "JWT".to_string(),
                    _ => p.to_ascii_lowercase(),
                })
                .collect::<Vec<_>>()
                .join(" ")
        })
        .into_owned();
    s = WORD_PRS_RE.replace_all(&s, "pull requests").into_owned();
    s = WORD_PR_RE.replace_all(&s, "pull request").into_owned();
    s = WORD_KUBECTL_RE.replace_all(&s, "kube-control").into_owned();
    s = WORD_NGINX_RE.replace_all(&s, "engine-ex").into_owned();
    s = WORD_REGEX_RE.replace_all(&s, "rej-ex").into_owned();
    s = WORD_STDIN_RE.replace_all(&s, "standard in").into_owned();
    s = WORD_STDOUT_RE.replace_all(&s, "standard out").into_owned();
    s = WORD_STDERR_RE
        .replace_all(&s, "standard error")
        .into_owned();
    s = WORD_TTS_LOWER_RE.replace_all(&s, "TTS").into_owned();
    let collapsed = MULTI_SPACE_RE.replace_all(s.trim(), " ");
    collapsed
        .replace(" ,", ",")
        .replace(" .", ".")
        .replace(" ?", "?")
        .replace(" !", "!")
        .trim()
        .to_string()
}

fn expand_extension_local(ext: &str) -> String {
    match ext.to_ascii_lowercase().as_str() {
        "rs" => "R-S".to_string(),
        "ts" => "T-S".to_string(),
        "tsx" => "T-S-X".to_string(),
        "js" => "J-S".to_string(),
        "py" => "pie".to_string(),
        "md" => "M-D".to_string(),
        "json" => "jay-son".to_string(),
        "yaml" | "yml" => "yam-ul".to_string(),
        "toml" => "tom-ul".to_string(),
        "sql" => "sequel".to_string(),
        other => other.to_string(),
    }
}

fn expand_token_local_phonetic(core: &str) -> String {
    if let Some(base) = core.strip_suffix("'s") {
        return format!("{}'s", expand_token_local_phonetic(base));
    }
    if let Some(hit) = lookup_dev_phonetic(core) {
        return hit.to_string();
    }
    if core.contains('-') && is_hyphen_initialism(core) {
        return core.to_string();
    }
    if core.contains('_')
        || (core.contains('-') && !is_keep_hyphen_word(&core.to_ascii_lowercase()))
    {
        return core
            .split(['_', '-'])
            .filter(|p| !p.is_empty())
            .map(expand_subtoken_local)
            .collect::<Vec<_>>()
            .join(" ");
    }
    expand_subtoken_local(core)
}

fn is_hyphen_initialism(s: &str) -> bool {
    let parts: Vec<&str> = s.split('-').collect();
    parts.len() >= 2
        && parts
            .iter()
            .all(|p| p.len() == 1 && p.chars().all(|c| c.is_ascii_alphanumeric()))
}

fn is_keep_hyphen_word(low: &str) -> bool {
    matches!(
        low,
        "twenty-one"
            | "twenty-two"
            | "twenty-three"
            | "twenty-four"
            | "twenty-five"
            | "twenty-six"
            | "twenty-seven"
            | "twenty-eight"
            | "twenty-nine"
            | "thirty-one"
            | "thirty-two"
            | "thirty-three"
            | "thirty-four"
            | "thirty-five"
            | "thirty-six"
            | "thirty-seven"
            | "thirty-eight"
            | "thirty-nine"
            | "forty-two"
            | "hands-free"
            | "real-time"
            | "follow-up"
            | "mid-sentence"
            | "read-only"
            | "end-to-end"
            | "kube-control"
            | "engine-ex"
            | "rej-ex"
    )
}

fn expand_subtoken_local(tok: &str) -> String {
    if let Some(hit) = lookup_dev_phonetic(tok) {
        return hit.to_string();
    }
    let split = split_camel_case(tok);
    if split.len() > 1 {
        return split
            .into_iter()
            .map(|p| lookup_dev_phonetic(&p).map(str::to_string).unwrap_or(p))
            .collect::<Vec<_>>()
            .join(" ");
    }
    tok.to_string()
}

fn split_identifier_local(ident: &str) -> String {
    ident
        .split(['_', '-'])
        .filter(|p| !p.is_empty())
        .map(expand_subtoken_local)
        .collect::<Vec<_>>()
        .join(" ")
}

fn split_camel_case(tok: &str) -> Vec<String> {
    let chars: Vec<char> = tok.chars().collect();
    if chars.len() <= 2 {
        return vec![tok.to_string()];
    }
    let has_lower = chars.iter().any(|c| c.is_ascii_lowercase());
    let has_upper = chars.iter().any(|c| c.is_ascii_uppercase());
    if !(has_lower && has_upper) {
        return vec![tok.to_string()];
    }
    let mut parts = Vec::new();
    let mut cur = String::new();
    for i in 0..chars.len() {
        let c = chars[i];
        let prev = if i > 0 { Some(chars[i - 1]) } else { None };
        let next = chars.get(i + 1).copied();
        let boundary = prev.is_some_and(|p| {
            (p.is_ascii_lowercase() && c.is_ascii_uppercase())
                || (p.is_ascii_uppercase()
                    && c.is_ascii_uppercase()
                    && next.is_some_and(|n| n.is_ascii_lowercase()))
        });
        if boundary && !cur.is_empty() {
            parts.push(std::mem::take(&mut cur));
        }
        cur.push(c);
    }
    if !cur.is_empty() {
        parts.push(cur);
    }
    parts
}

fn lookup_dev_phonetic(tok: &str) -> Option<&'static str> {
    match tok {
        "PACE" => Some("Pace"),
        "API" | "api" => Some("A-P-I"),
        "APIs" => Some("A-P-I's"),
        "UI" | "ui" => Some("U-I"),
        "JWT" | "jwt" => Some("J-W-T"),
        "CI" => Some("C-I"),
        "PR" => Some("pull request"),
        "PRs" => Some("pull requests"),
        "URL" => Some("U-R-L"),
        "URLs" => Some("U-R-L's"),
        "HTTP" => Some("H-T-T-P"),
        "HTTPS" => Some("H-T-T-P-S"),
        "OAuth" | "oauth" => Some("oh-auth"),
        "TTS" | "tts" => Some("T-T-S"),
        "STT" | "stt" => Some("S-T-T"),
        "CLI" => Some("C-L-I"),
        "JSON" | "json" => Some("jay-son"),
        "SQL" | "sql" => Some("sequel"),
        "README" => Some("read me"),
        "async" => Some("ay-sink"),
        "kubectl" => Some("kube-control"),
        "nginx" => Some("engine-ex"),
        "regex" => Some("rej-ex"),
        "stdin" => Some("standard in"),
        "stdout" => Some("standard out"),
        "stderr" => Some("standard error"),
        "npm" | "NPM" => Some("N-P-M"),
        "pnpm" => Some("P-N-P-M"),
        "Id" | "ID" => Some("I-D"),
        "T3" => Some("T-3"),
        _ => None,
    }
}

fn split_punct(tok: &str) -> (&str, &str, &str) {
    let bytes = tok.as_bytes();
    let mut start = 0;
    while start < bytes.len() && is_edge_punct(bytes[start]) {
        start += 1;
    }
    let mut end = bytes.len();
    while end > start && is_edge_punct(bytes[end - 1]) {
        end -= 1;
    }
    (&tok[..start], &tok[start..end], &tok[end..])
}

fn is_edge_punct(b: u8) -> bool {
    matches!(
        b,
        b'.' | b',' | b'?' | b'!' | b';' | b':' | b'(' | b')' | b'[' | b']' | b'"'
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn local_phonetic_and_cloud_smart_handle_dev_stress_and_trailing_period_flags() {
        let local_u2 = normalize_for_tts(
            "PACE checked api-server, Frontend UI, JWT, PRs, and CI — all green.",
            NormalizationProfile::LocalPhonetic,
        );
        assert!(local_u2.contains("Pace"));
        assert!(local_u2.contains("A-P-I server"));
        assert!(local_u2.contains("pull requests"));
        assert!(local_u2.contains("C-I"));
        assert!(!local_u2.contains("P Rs"));

        let local_u3 = normalize_for_tts(
            "rate_limiter and getUserId in src/speech/tts.rs passed cargo test.",
            NormalizationProfile::LocalPhonetic,
        );
        assert!(local_u3.contains("rate limiter"));
        assert!(local_u3.contains("get User I-D"));
        assert!(local_u3.contains("T-T-S dot R-S"));

        let local_u8 = normalize_for_tts(
            "Deploy Script wants to run npm run test -- --watch=false. Say approve once.",
            NormalizationProfile::LocalPhonetic,
        );
        assert!(
            local_u8.contains("watch equals false flag."),
            "got {local_u8}"
        );

        let cloud_u2 = normalize_for_tts(
            "PACE checked api-server, Frontend UI, JWT, PRs, and CI — all green.",
            NormalizationProfile::CloudSmart,
        );
        assert!(cloud_u2.contains("API server"));
        assert!(cloud_u2.contains("JWT"));
        assert!(cloud_u2.contains("pull requests"));
        assert!(cloud_u2.contains("CI"));

        let cloud_u8 = normalize_for_tts(
            "Deploy Script wants to run npm run test -- --watch=false. Say approve once.",
            NormalizationProfile::CloudSmart,
        );
        assert!(
            cloud_u8.contains("watch equals false flag."),
            "got {cloud_u8}"
        );
    }
}
