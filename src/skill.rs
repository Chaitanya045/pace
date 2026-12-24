//! Portable `pace-voice` Agent Skill installer and discovery helpers.
//!
//! Never creates or modifies `AGENTS.md` in any user workspace.

use anyhow::{Context, Result};
use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};
use uuid::Uuid;

pub const PACE_VOICE_SKILL_NAME: &str = "pace-voice";
pub const PACE_VOICE_SKILL_MD: &str = include_str!("../skills/pace-voice/SKILL.md");

/// Resolves the user's home directory, honoring `HOME` first so isolated tests and
/// verification runs never touch the caller's real skill directories.
pub fn resolve_home_dir() -> PathBuf {
    if let Some(home) = std::env::var_os("HOME")
        && !home.is_empty()
    {
        return PathBuf::from(home);
    }
    if let Some(base) = directories::BaseDirs::new() {
        return base.home_dir().to_path_buf();
    }
    PathBuf::from(".")
}

/// Canonical universal skill location (`~/.agents/skills/pace-voice/SKILL.md`).
pub fn canonical_skill_path() -> PathBuf {
    resolve_home_dir()
        .join(".agents/skills")
        .join(PACE_VOICE_SKILL_NAME)
        .join("SKILL.md")
}

pub fn is_pace_voice_skill_installed() -> bool {
    canonical_skill_path().is_file()
}

/// One-line directive prepended strictly on turn 1 of a new coordinator thread or session.
pub fn first_turn_skill_directive() -> String {
    format!(
        "[Use the {PACE_VOICE_SKILL_NAME} skill ({}) for this voice session.]",
        canonical_skill_path().display()
    )
}

/// Discovers global skill roots across installed coding-agent harnesses.
pub fn discover_skill_roots(harness: Option<&str>) -> Vec<PathBuf> {
    let home = resolve_home_dir();
    let mut candidates = vec![home.join(".agents/skills")];

    if home.join(".claude").is_dir() || harness == Some("claude") {
        candidates.push(home.join(".claude/skills"));
    }
    if home.join(".codex").is_dir() || harness == Some("codex") {
        candidates.push(home.join(".codex/skills"));
    }
    if home.join(".config/opencode").is_dir() || harness == Some("opencode") {
        candidates.push(home.join(".config/opencode/skills"));
    }
    if home.join(".cursor").is_dir() {
        candidates.push(home.join(".cursor/skills"));
    }
    if home.join(".gemini").is_dir() || harness == Some("t3code") {
        candidates.push(home.join(".gemini/config/skills"));
    }

    let ag_providers = home.join(".t3/userdata/providers/antigravity");
    if let Ok(entries) = fs::read_dir(&ag_providers) {
        for entry in entries.flatten() {
            let config_dir = entry.path().join("config");
            if config_dir.is_dir() {
                candidates.push(config_dir.join("skills"));
            }
        }
    }

    dedupe_roots(candidates)
}

fn dedupe_roots(roots: Vec<PathBuf>) -> Vec<PathBuf> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for root in roots {
        let key = fs::canonicalize(&root).unwrap_or_else(|_| root.clone());
        if seen.insert(key) {
            out.push(root);
        }
    }
    out
}

/// Atomically installs `skills/pace-voice/SKILL.md` into the canonical and discovered
/// harness skill roots, plus any caller-provided extra roots.
pub fn install_pace_voice_skill(
    harness: Option<&str>,
    extra_roots: &[PathBuf],
) -> Result<Vec<PathBuf>> {
    let mut roots = discover_skill_roots(harness);
    roots.extend(extra_roots.iter().cloned());
    let deduped = dedupe_roots(roots);
    install_skill_to_roots(&deduped)
}

/// Installs the embedded `pace-voice` skill atomically into each deduplicated root.
pub fn install_skill_to_roots(roots: &[PathBuf]) -> Result<Vec<PathBuf>> {
    let mut installed = Vec::new();
    for root in dedupe_roots(roots.to_vec()) {
        let skill_dir = root.join(PACE_VOICE_SKILL_NAME);
        fs::create_dir_all(&skill_dir)
            .with_context(|| format!("Failed to create skill dir {}", skill_dir.display()))?;
        let target = skill_dir.join("SKILL.md");
        write_file_atomic(&target, PACE_VOICE_SKILL_MD.as_bytes())?;
        installed.push(target);
    }
    Ok(installed)
}

fn write_file_atomic(path: &Path, bytes: &[u8]) -> Result<()> {
    let tmp = path.with_file_name(format!(".SKILL.md.{}.tmp", Uuid::new_v4().simple()));
    fs::write(&tmp, bytes).with_context(|| format!("Failed to write {}", tmp.display()))?;
    fs::rename(&tmp, path)
        .with_context(|| format!("Failed to rename {} -> {}", tmp.display(), path.display()))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn embedded_skill_has_valid_frontmatter_and_rules() {
        assert!(PACE_VOICE_SKILL_MD.starts_with("---\nname: pace-voice\n"));
        assert!(PACE_VOICE_SKILL_MD.contains("description:"));
        assert!(PACE_VOICE_SKILL_MD.contains("Pre-tool narration"));
        assert!(PACE_VOICE_SKILL_MD.contains("[Already told user:"));
        assert!(PACE_VOICE_SKILL_MD.contains("[Recent voice notices:"));
    }

    #[test]
    fn install_writes_atomically_and_deduplicates_symlinks() {
        let dir = std::env::temp_dir().join(format!("pace-skill-test-{}", Uuid::new_v4()));
        let root_a = dir.join("gemini/config/skills");
        let root_b = dir.join("agents/skills");
        fs::create_dir_all(&root_a).unwrap();
        fs::create_dir_all(&root_b).unwrap();

        #[cfg(unix)]
        let roots = {
            let link_parent = dir.join("antigravity/config");
            fs::create_dir_all(&link_parent).unwrap();
            let link = link_parent.join("skills");
            std::os::unix::fs::symlink(&root_a, &link).unwrap();
            vec![root_a.clone(), link, root_b.clone()]
        };
        #[cfg(not(unix))]
        let roots = vec![root_a.clone(), root_a.clone(), root_b.clone()];

        let installed = install_skill_to_roots(&roots).unwrap();
        assert_eq!(installed.len(), 2);
        for p in &installed {
            assert!(p.is_file());
            assert_eq!(fs::read_to_string(p).unwrap(), PACE_VOICE_SKILL_MD);
        }
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn first_turn_directive_mentions_skill_name() {
        let d = first_turn_skill_directive();
        assert!(d.starts_with("[Use the pace-voice skill ("));
        assert!(d.ends_with("SKILL.md) for this voice session.]"));
    }
}
