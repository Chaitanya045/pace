use crate::backend::{AckPolicy, ApprovalPolicy};
use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::str::FromStr;

pub const PROD_DEEPGRAM_URL: &str = "https://api.deepgram.com/v1";
#[allow(dead_code)]
pub const PROD_DEEPGRAM_IN_URL: &str = "https://api.in.deepgram.com/v1";
pub const PROD_OPENAI_URL: &str = "https://api.openai.com/v1";
pub const PROD_FISH_URL: &str = "https://api.fish.audio/v1";
pub const PROD_INWORLD_URL: &str = "https://api.inworld.ai/v1";
pub const PROD_GROQ_URL: &str = "https://api.groq.com/openai/v1";
pub const PROD_OPENCODE_GO_URL: &str = "https://opencode.ai/inference/go/openai/v1";
pub const PROD_MISTRAL_URL: &str = "https://api.mistral.ai/v1";
pub const PROD_OPENROUTER_URL: &str = "https://openrouter.ai/api/v1";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "kebab-case")]
pub enum ListeningMode {
    #[default]
    VoiceprintSmart,
    WakeWindow,
    OpenFiltered,
}

impl std::fmt::Display for ListeningMode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::VoiceprintSmart => f.write_str("voiceprint-smart"),
            Self::WakeWindow => f.write_str("wake-window"),
            Self::OpenFiltered => f.write_str("open-filtered"),
        }
    }
}

impl FromStr for ListeningMode {
    type Err = anyhow::Error;

    fn from_str(s: &str) -> Result<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "voiceprint-smart" => Ok(Self::VoiceprintSmart),
            "wake-window" => Ok(Self::WakeWindow),
            "open-filtered" => Ok(Self::OpenFiltered),
            other => bail!(
                "Invalid listening.mode='{other}': expected voiceprint-smart|wake-window|open-filtered"
            ),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ListeningConfig {
    #[serde(default)]
    pub mode: ListeningMode,
    #[serde(default = "default_active_window_ms")]
    pub active_window_ms: u64,
    #[serde(default = "default_approval_window_ms")]
    pub approval_window_ms: u64,
    #[serde(default = "default_wake_keywords")]
    pub wake_keywords: Vec<String>,
    #[serde(default)]
    pub unmute_opens_window: bool,
    #[serde(default)]
    pub speaker_verif: SpeakerVerifConfig,
    #[serde(default)]
    pub backchannel: BackchannelConfig,
    #[serde(default)]
    pub ddsd: DdsdConfig,
}

impl Default for ListeningConfig {
    fn default() -> Self {
        Self {
            mode: ListeningMode::default(),
            active_window_ms: default_active_window_ms(),
            approval_window_ms: default_approval_window_ms(),
            wake_keywords: default_wake_keywords(),
            unmute_opens_window: false,
            speaker_verif: SpeakerVerifConfig::default(),
            backchannel: BackchannelConfig::default(),
            ddsd: DdsdConfig::default(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SpeakerVerifConfig {
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default)]
    pub voiceprint_path: Option<PathBuf>,
    #[serde(default = "default_min_score_floor")]
    pub min_score_floor: f32,
    #[serde(default = "default_strict_floor")]
    pub strict_floor: f32,
}

impl Default for SpeakerVerifConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            voiceprint_path: None,
            min_score_floor: default_min_score_floor(),
            strict_floor: default_strict_floor(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BackchannelConfig {
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default = "default_floor_take_threshold")]
    pub floor_take_threshold: f32,
    #[serde(default = "default_backchannel_threshold")]
    pub backchannel_threshold: f32,
}

impl Default for BackchannelConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            floor_take_threshold: default_floor_take_threshold(),
            backchannel_threshold: default_backchannel_threshold(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DdsdConfig {
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default = "default_ddsd_provider")]
    pub provider: String,
    #[serde(default = "default_ddsd_model")]
    pub model: String,
    #[serde(default = "default_ddsd_fallback_model")]
    pub fallback_model: String,
    #[serde(default = "default_ddsd_timeout_ms")]
    pub timeout_ms: u64,
    #[serde(default)]
    pub endpoint: Option<String>,
}

impl Default for DdsdConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            provider: default_ddsd_provider(),
            model: default_ddsd_model(),
            fallback_model: default_ddsd_fallback_model(),
            timeout_ms: default_ddsd_timeout_ms(),
            endpoint: None,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct AppConfig {
    #[serde(default)]
    pub speech: SpeechConfig,
    #[serde(default)]
    pub listening: ListeningConfig,
    #[serde(default)]
    pub coordinator: CoordinatorConfig,
    #[serde(default)]
    pub approval_policy: ApprovalPolicy,
    #[serde(default)]
    pub ack_policy: AckPolicy,
    #[serde(default)]
    pub transport: TransportConfig,
    #[serde(default)]
    pub app: AppTransportConfig,
    #[serde(default)]
    pub audio: AudioConfig,
    #[serde(default)]
    pub backends: Vec<BackendEndpointConfig>,
    #[serde(default)]
    pub cloud_base_url: Option<String>,
    #[serde(default)]
    pub secrets_file: Option<PathBuf>,
    #[serde(default)]
    pub coalesce_ms: Option<u64>,
    #[serde(default)]
    pub device: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CoordinatorConfig {
    #[serde(default = "default_harness")]
    pub harness: String,
    #[serde(default)]
    pub workspace_dir: Option<PathBuf>,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub command: Option<String>,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default)]
    pub thread_id: Option<String>,
    #[serde(default)]
    pub project_id: Option<String>,
    #[serde(default = "default_coordinator_title")]
    pub title: String,
    #[serde(default)]
    pub state_file: Option<PathBuf>,
    #[serde(default)]
    pub model_selection: Option<Value>,
}

impl Default for CoordinatorConfig {
    fn default() -> Self {
        Self {
            harness: default_harness(),
            workspace_dir: None,
            model: None,
            command: None,
            args: Vec::new(),
            thread_id: None,
            project_id: None,
            title: default_coordinator_title(),
            state_file: None,
            model_selection: None,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SpeechConfig {
    #[serde(default = "default_auto")]
    pub backend: String,
    #[serde(default = "default_vad")]
    pub vad: VadConfig,
    #[serde(default = "default_turn")]
    pub turn: TurnConfig,
    #[serde(default = "default_stt")]
    pub stt: SttConfig,
    #[serde(default = "default_tts")]
    pub tts: TtsConfig,
    #[serde(default = "default_pocket_lang")]
    pub pocket_language: String,
    #[serde(default = "default_t3_voice_url")]
    pub t3_voice_url: String,
}

impl Default for SpeechConfig {
    fn default() -> Self {
        Self {
            backend: default_auto(),
            vad: default_vad(),
            turn: default_turn(),
            stt: default_stt(),
            tts: default_tts(),
            pocket_language: default_pocket_lang(),
            t3_voice_url: default_t3_voice_url(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VadConfig {
    #[serde(default = "default_local")]
    pub provider: String,
    #[serde(default = "default_silero")]
    pub engine: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TurnConfig {
    #[serde(default = "default_local")]
    pub provider: String,
    #[serde(default = "default_smart_turn")]
    pub engine: String,
    #[serde(default = "default_fast_commit_ms")]
    pub fast_commit_ms: usize,
    #[serde(default = "default_walking_hold_ms")]
    pub walking_hold_ms: usize,
    #[serde(default = "default_probe_ms")]
    pub probe_ms: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SttConfig {
    #[serde(default = "default_local")]
    pub mode: String,
    #[serde(default = "default_moonshine")]
    pub provider: String,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub language: Option<String>,
    #[serde(default)]
    pub endpoint: Option<String>,
    #[serde(default)]
    pub hotwords_enabled: Option<bool>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TtsConfig {
    #[serde(default = "default_local")]
    pub mode: String,
    #[serde(default = "default_pocket")]
    pub provider: String,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub voice: Option<String>,
    #[serde(default)]
    pub endpoint: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TransportConfig {
    #[serde(default = "default_sim")]
    pub mode: String,
}

impl Default for TransportConfig {
    fn default() -> Self {
        Self {
            mode: default_sim(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct AppTransportConfig {
    #[serde(default)]
    pub relay_url: Option<String>,
    #[serde(default)]
    pub identity_file: Option<PathBuf>,
    #[serde(default)]
    pub devices_file: Option<PathBuf>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "kebab-case")]
pub enum HostDenoiserMode {
    #[default]
    Gtcrn,
    Off,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct AudioConfig {
    #[serde(default)]
    pub host_denoiser: HostDenoiserMode,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BackendEndpointConfig {
    pub id: String,
    pub url: String,
    #[serde(default)]
    pub token: Option<String>,
    #[serde(default)]
    pub token_env: Option<String>,
    #[serde(default)]
    pub cli_path: Option<PathBuf>,
}

#[derive(Debug, Clone, Copy, Default)]
pub struct CliOverrides<'a> {
    pub speech_mode: Option<&'a str>,
    pub speech_backend: Option<&'a str>,
    pub device: Option<&'a str>,
    pub cloud_base_url: Option<&'a str>,
    pub coalesce_ms: Option<u64>,
    pub sim_port: Option<u16>,
    pub thread_id: Option<&'a str>,
    pub project: Option<&'a str>,
    pub harness: Option<&'a str>,
    pub workspace: Option<&'a Path>,
    pub model: Option<&'a str>,
    pub approval_policy: Option<&'a str>,
    pub ack_policy: Option<&'a str>,
    pub listening_mode: Option<&'a str>,
    pub transport: Option<&'a str>,
}

fn default_harness() -> String {
    "t3code".to_string()
}
fn default_coordinator_title() -> String {
    "PACE Voice".to_string()
}

pub fn expand_tilde(path: &Path) -> PathBuf {
    let s = path.to_string_lossy();
    if s == "~" {
        return crate::skill::resolve_home_dir();
    }
    if let Some(rest) = s.strip_prefix("~/") {
        return crate::skill::resolve_home_dir().join(rest);
    }
    path.to_path_buf()
}
fn default_auto() -> String {
    "auto".to_string()
}
fn default_local() -> String {
    "local".to_string()
}
fn default_silero() -> String {
    "silero-v6".to_string()
}
fn default_smart_turn() -> String {
    "smart-turn-v3.2".to_string()
}
fn default_fast_commit_ms() -> usize {
    600
}
fn default_walking_hold_ms() -> usize {
    1450
}
fn default_probe_ms() -> usize {
    240
}
fn default_moonshine() -> String {
    "moonshine-v2-small".to_string()
}
fn default_pocket() -> String {
    "pocket".to_string()
}
fn default_pocket_lang() -> String {
    "english_2026-10_wer_rl".to_string()
}
fn default_t3_voice_url() -> String {
    "http://127.0.0.1:3773".to_string()
}
fn default_sim() -> String {
    "sim".to_string()
}
fn default_true() -> bool {
    true
}
fn default_active_window_ms() -> u64 {
    20_000
}
fn default_approval_window_ms() -> u64 {
    30_000
}
fn default_wake_keywords() -> Vec<String> {
    vec!["hey pace".to_string(), "okay pace".to_string()]
}
fn default_min_score_floor() -> f32 {
    0.32
}
fn default_strict_floor() -> f32 {
    0.48
}
fn default_floor_take_threshold() -> f32 {
    0.70
}
fn default_backchannel_threshold() -> f32 {
    0.70
}
fn default_ddsd_provider() -> String {
    "openrouter".to_string()
}
fn default_ddsd_model() -> String {
    "openai/gpt-oss-20b".to_string()
}
fn default_ddsd_fallback_model() -> String {
    "nvidia/nemotron-3.5-lightning".to_string()
}
fn default_ddsd_timeout_ms() -> u64 {
    1500
}
fn default_vad() -> VadConfig {
    VadConfig {
        provider: default_local(),
        engine: default_silero(),
    }
}
fn default_turn() -> TurnConfig {
    TurnConfig {
        provider: default_local(),
        engine: default_smart_turn(),
        fast_commit_ms: default_fast_commit_ms(),
        walking_hold_ms: default_walking_hold_ms(),
        probe_ms: default_probe_ms(),
    }
}
fn default_stt() -> SttConfig {
    SttConfig {
        mode: default_local(),
        provider: default_moonshine(),
        model: None,
        language: None,
        endpoint: None,
        hotwords_enabled: None,
    }
}
fn default_tts() -> TtsConfig {
    TtsConfig {
        mode: default_local(),
        provider: default_pocket(),
        model: None,
        voice: None,
        endpoint: None,
    }
}

pub fn stt_api_key_env(provider: &str) -> &'static str {
    match provider {
        "groq" => "GROQ_API_KEY",
        "opencode-go" => "OPENCODE_API_KEY",
        "deepgram" | "deepgram-flux" | "deepgram-ws" => "DEEPGRAM_API_KEY",
        "openrouter" => "OPENROUTER_API_KEY",
        "mistral" => "MISTRAL_API_KEY",
        "openai" => "OPENAI_API_KEY",
        _ => "GROQ_API_KEY",
    }
}

pub fn tts_api_key_env(provider: &str) -> &'static str {
    match provider {
        "deepgram" | "deepgram-ws" => "DEEPGRAM_API_KEY",
        "inworld" | "inworld-ws" => "INWORLD_API_KEY",
        "openrouter" => "OPENROUTER_API_KEY",
        "fish" => "FISH_API_KEY",
        "openai" => "OPENAI_API_KEY",
        "groq" => "GROQ_API_KEY",
        _ => "DEEPGRAM_API_KEY",
    }
}

pub fn check_secret_file_mode(path: &Path) -> Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(path)
            .with_context(|| format!("Failed to stat secret file {}", path.display()))?
            .permissions()
            .mode();
        if mode & 0o077 != 0 {
            bail!(
                "Refusing to read secret file {} with permissions {:o}; run chmod 600 {}",
                path.display(),
                mode & 0o777,
                path.display()
            );
        }
    }
    let _ = path;
    Ok(())
}

pub fn load_secrets_map(path: &Path) -> Result<HashMap<String, String>> {
    check_secret_file_mode(path)?;
    let raw = std::fs::read_to_string(path)
        .with_context(|| format!("Failed to read secrets file {}", path.display()))?;
    let map: HashMap<String, String> = serde_json::from_str(&raw)
        .with_context(|| format!("Secrets file {} must be a JSON string map", path.display()))?;
    Ok(map)
}

pub fn resolve_secret(
    env_key: &str,
    inline: Option<&str>,
    secrets_map: &HashMap<String, String>,
) -> Option<String> {
    if let Ok(v) = std::env::var(env_key)
        && !v.is_empty()
    {
        return Some(v);
    }
    if let Some(v) = secrets_map.get(env_key)
        && !v.is_empty()
    {
        return Some(v.clone());
    }
    inline.filter(|s| !s.is_empty()).map(|s| s.to_string())
}

impl AppConfig {
    pub fn load(config_path: Option<&Path>, overrides: CliOverrides<'_>) -> Result<Self> {
        Self::load_with_migration(config_path, overrides).map(|(cfg, _)| cfg)
    }

    pub fn load_with_migration(
        config_path: Option<&Path>,
        overrides: CliOverrides<'_>,
    ) -> Result<(Self, bool)> {
        let mut migrated_legacy_transport = false;
        let mut cfg = if let Some(path) = config_path {
            let raw = std::fs::read_to_string(path)
                .with_context(|| format!("Failed to read config {}", path.display()))?;
            let mut parsed: AppConfig = serde_json::from_str(&raw)
                .with_context(|| format!("Invalid JSON in config {}", path.display()))?;
            let has_inline_secret = parsed
                .backends
                .iter()
                .any(|b| b.token.as_deref().is_some_and(|s| !s.is_empty()));
            if has_inline_secret {
                check_secret_file_mode(path)?;
            }
            if matches!(
                parsed.transport.mode.trim().to_ascii_lowercase().as_str(),
                "discord" | "sip"
            ) {
                eprintln!(
                    "[pace] migrating legacy transport.mode='{}' to 'app' (Discord/SIP were replaced by the PACE Android app)",
                    parsed.transport.mode
                );
                parsed.transport.mode = "app".to_string();
                migrated_legacy_transport = true;
            }
            parsed
        } else {
            AppConfig::default()
        };

        if let Some(sb) = overrides.speech_backend {
            cfg.speech.backend = sb.to_string();
        }
        if let Some(sm) = overrides.speech_mode {
            if overrides.speech_backend.is_none() {
                cfg.speech.backend = sm.to_string();
            }
            cfg.speech.stt.mode = sm.to_string();
            cfg.speech.tts.mode = sm.to_string();
            if sm == "cloud" {
                if matches!(
                    cfg.speech.stt.provider.as_str(),
                    "moonshine"
                        | "moonshine-tiny"
                        | "moonshine-v2"
                        | "moonshine-v2-small"
                        | "parakeet"
                        | "parakeet-v2"
                        | "cohere"
                        | "cohere-nano"
                        | "t3-audio-cpp"
                ) {
                    cfg.speech.stt.provider = "deepgram".to_string();
                }
                if matches!(
                    cfg.speech.tts.provider.as_str(),
                    "pocket" | "phonon" | "phonon-31m" | "t3-audio-cpp"
                ) {
                    cfg.speech.tts.provider = "deepgram".to_string();
                }
            } else {
                cfg.speech.stt.provider = "moonshine-v2-small".to_string();
                cfg.speech.tts.provider = "pocket".to_string();
            }
        }
        if let Some(dev) = overrides.device {
            cfg.device = Some(dev.to_string());
        }
        if let Some(cbu) = overrides.cloud_base_url {
            cfg.cloud_base_url = Some(cbu.to_string());
        }
        if let Some(ms) = overrides.coalesce_ms {
            cfg.coalesce_ms = Some(ms);
        }
        if let Some(tid) = overrides.thread_id {
            cfg.coordinator.thread_id = Some(tid.to_string());
        }
        if let Some(proj) = overrides.project {
            cfg.coordinator.project_id = Some(proj.to_string());
        }
        if let Some(h) = overrides.harness {
            cfg.coordinator.harness = h.to_string();
        }
        if let Some(ws) = overrides.workspace {
            cfg.coordinator.workspace_dir = Some(ws.to_path_buf());
        }
        if let Some(m) = overrides.model {
            cfg.coordinator.model = Some(m.to_string());
        }
        if let Some(ap) = overrides.approval_policy {
            cfg.approval_policy = ApprovalPolicy::from_str(ap)?;
        }
        if let Some(ak) = overrides.ack_policy {
            cfg.ack_policy = AckPolicy::from_str(ak)?;
        }
        if let Some(lm) = overrides.listening_mode {
            cfg.listening.mode = ListeningMode::from_str(lm)?;
        }
        if let Some(t) = overrides.transport {
            cfg.transport.mode = t.trim().to_ascii_lowercase();
        }

        if cfg.speech.backend == "t3" {
            cfg.speech.stt.mode = "local".to_string();
            cfg.speech.tts.mode = "local".to_string();
            cfg.speech.stt.provider = "t3-audio-cpp".to_string();
            cfg.speech.tts.provider = "t3-audio-cpp".to_string();
        } else {
            if cfg.speech.stt.mode == "cloud"
                && matches!(
                    cfg.speech.stt.provider.as_str(),
                    "moonshine"
                        | "moonshine-tiny"
                        | "moonshine-v2"
                        | "moonshine-v2-small"
                        | "parakeet"
                        | "parakeet-v2"
                        | "cohere"
                        | "cohere-nano"
                )
            {
                cfg.speech.stt.provider = "deepgram".to_string();
            }
            if cfg.speech.tts.mode == "cloud"
                && matches!(
                    cfg.speech.tts.provider.as_str(),
                    "pocket" | "phonon" | "phonon-31m"
                )
            {
                cfg.speech.tts.provider = "deepgram".to_string();
            }
        }

        if let Some(port) = overrides.sim_port {
            let base = format!("http://127.0.0.1:{port}");
            if cfg.speech.backend == "t3" {
                cfg.speech.t3_voice_url = base.clone();
            }
            if cfg.backends.is_empty() {
                cfg.backends = vec![BackendEndpointConfig {
                    id: "t3code".to_string(),
                    url: base,
                    token: None,
                    token_env: Some("PACE_T3_TOKEN".to_string()),
                    cli_path: None,
                }];
            } else {
                for b in &mut cfg.backends {
                    if b.id == "t3code" {
                        b.url = base.clone();
                    }
                }
            }
        }

        if cfg.backends.is_empty() {
            cfg.backends = vec![BackendEndpointConfig {
                id: "t3code".to_string(),
                url: "http://127.0.0.1:3773".to_string(),
                token: None,
                token_env: Some("PACE_T3_TOKEN".to_string()),
                cli_path: None,
            }];
        }

        cfg.validate()?;
        Ok((cfg, migrated_legacy_transport))
    }

    pub fn validate(&self) -> Result<()> {
        for (label, mode) in [
            ("speech.stt.mode", self.speech.stt.mode.as_str()),
            ("speech.tts.mode", self.speech.tts.mode.as_str()),
        ] {
            if mode != "local" && mode != "cloud" {
                bail!("Invalid {label}='{mode}': expected 'local' or 'cloud'");
            }
        }
        if !matches!(
            self.speech.backend.as_str(),
            "auto" | "local" | "cloud" | "t3"
        ) {
            bail!(
                "Invalid speech.backend='{}': expected auto|local|cloud|t3",
                self.speech.backend
            );
        }
        if !matches!(self.transport.mode.as_str(), "sim" | "app") {
            bail!(
                "Invalid transport.mode='{}': expected sim|app",
                self.transport.mode
            );
        }
        if !matches!(
            self.coordinator.harness.as_str(),
            "t3code" | "claude" | "codex" | "opencode" | "custom-cli"
        ) {
            bail!(
                "Invalid coordinator.harness='{}': expected t3code|claude|codex|opencode|custom-cli",
                self.coordinator.harness
            );
        }
        if self.coordinator.harness == "custom-cli"
            && self
                .coordinator
                .command
                .as_deref()
                .map(str::trim)
                .unwrap_or("")
                .is_empty()
        {
            bail!("coordinator.command is required when coordinator.harness='custom-cli'");
        }
        if self.listening.ddsd.timeout_ms < 100 {
            bail!(
                "Invalid listening.ddsd.timeout_ms={}: expected >= 100",
                self.listening.ddsd.timeout_ms
            );
        }
        if !(0.1..=0.9).contains(&self.listening.speaker_verif.min_score_floor) {
            bail!(
                "Invalid listening.speaker_verif.min_score_floor={}: expected 0.1..=0.9",
                self.listening.speaker_verif.min_score_floor
            );
        }
        if !(0.48..=0.95).contains(&self.listening.speaker_verif.strict_floor) {
            bail!(
                "Invalid listening.speaker_verif.strict_floor={}: expected 0.48..=0.95",
                self.listening.speaker_verif.strict_floor
            );
        }
        if self.listening.active_window_ms < 1_000 {
            bail!(
                "Invalid listening.active_window_ms={}: expected >= 1000",
                self.listening.active_window_ms
            );
        }
        if self.listening.approval_window_ms < 1_000 {
            bail!(
                "Invalid listening.approval_window_ms={}: expected >= 1000",
                self.listening.approval_window_ms
            );
        }
        Ok(())
    }

    pub fn secrets_map(&self) -> Result<HashMap<String, String>> {
        if let Some(path) = &self.secrets_file {
            load_secrets_map(path)
        } else {
            Ok(HashMap::new())
        }
    }

    pub fn is_simulated_cloud(&self) -> bool {
        self.cloud_base_url.is_some()
            && (self.speech.stt.mode == "cloud" || self.speech.tts.mode == "cloud")
    }

    pub fn requested_device(&self) -> &str {
        self.device.as_deref().unwrap_or("cpu")
    }

    pub fn effective_coalesce_ms(&self) -> u64 {
        self.coalesce_ms.unwrap_or(2500)
    }

    pub fn effective_coordinator_state_file(&self) -> PathBuf {
        self.coordinator
            .state_file
            .clone()
            .unwrap_or_else(|| crate::assets::default_config_dir().join("coordinator-state.json"))
    }

    pub fn effective_voiceprint_path(&self) -> PathBuf {
        self.listening
            .speaker_verif
            .voiceprint_path
            .as_deref()
            .map(expand_tilde)
            .unwrap_or_else(crate::assets::default_voiceprint_path)
    }

    pub fn effective_speech_mode(&self) -> String {
        if self.speech.backend == "t3" {
            return "t3-local".to_string();
        }
        if self.speech.stt.mode == self.speech.tts.mode {
            self.speech.stt.mode.clone()
        } else {
            "hybrid".to_string()
        }
    }

    pub fn speech_backend_label(&self) -> String {
        if self.speech.backend == "t3" {
            return "silero-v6+smart-turn-v3.2+t3-audio-cpp-stt+t3-audio-cpp-tts".to_string();
        }
        let stt = if self.speech.stt.mode == "local" {
            match self.speech.stt.provider.as_str() {
                "parakeet" | "parakeet-v2" => "parakeet-tdt-0.6b-v2-int8".to_string(),
                "cohere" | "cohere-nano" => "cohere-transcribe-2.0-nano-int8".to_string(),
                "moonshine-v2" | "moonshine-v2-small" => "moonshine-v2-small-int8".to_string(),
                "moonshine-v2-medium" => "moonshine-v2-medium-int8".to_string(),
                "moonshine" | "moonshine-tiny" => "moonshine-tiny-int8".to_string(),
                other => other.to_string(),
            }
        } else {
            format!("cloud-{}", self.speech.stt.provider)
        };
        let tts = if self.speech.tts.mode == "local" {
            match self.speech.tts.provider.as_str() {
                "phonon" | "phonon-31m" => "phonon-31m-en-q8".to_string(),
                _ if self.speech.pocket_language.contains("wer_rl") => {
                    "pocket-tts-v4-100m-wer-rl-q8".to_string()
                }
                _ => "pocket-tts-v4-18m-q8".to_string(),
            }
        } else {
            format!("cloud-{}", self.speech.tts.provider)
        };
        format!("silero-v6+smart-turn-v3.2+{stt}+{tts}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cli_none_preserves_config_file_modes_and_ignores_legacy_brain_field() {
        let dir = std::env::temp_dir().join(format!("pace-cfg-test-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("cfg.json");
        std::fs::write(
            &path,
            r#"{
              "speech": {
                "stt": { "mode": "cloud", "provider": "deepgram" },
                "tts": { "mode": "local", "provider": "pocket" }
              },
              "brain": { "mode": "cloud", "provider": "groq" }
            }"#,
        )
        .unwrap();

        let cfg = AppConfig::load(
            Some(&path),
            CliOverrides {
                sim_port: Some(18799),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(cfg.speech.stt.mode, "cloud");
        assert_eq!(cfg.speech.tts.mode, "local");
        assert_eq!(cfg.effective_speech_mode(), "hybrid");
        assert_eq!(cfg.approval_policy, ApprovalPolicy::NotifyOnly);
        assert_eq!(cfg.ack_policy, AckPolicy::Earcon);
        assert_eq!(cfg.coordinator.harness, "t3code");
        assert_eq!(cfg.coordinator.title, "PACE Voice");
        assert_eq!(cfg.backends.len(), 1);
        assert_eq!(cfg.backends[0].id, "t3code");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn coordinator_harness_validation_and_tilde_expansion() {
        let mut cfg = AppConfig::default();
        cfg.coordinator.harness = "opencode".to_string();
        assert!(cfg.validate().is_ok());

        cfg.coordinator.harness = "unknown-agent".to_string();
        assert!(cfg.validate().is_err());

        cfg.coordinator.harness = "custom-cli".to_string();
        cfg.coordinator.command = None;
        assert!(cfg.validate().is_err());

        cfg.coordinator.command = Some("my-agent".to_string());
        assert!(cfg.validate().is_ok());

        let expanded = expand_tilde(Path::new("~/projects/demo"));
        assert!(expanded.ends_with("projects/demo"));
        assert_ne!(expanded, Path::new("~/projects/demo"));
    }

    #[cfg(unix)]
    #[test]
    fn secret_file_rejects_world_readable_and_accepts_0600() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("pace-sec-test-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("secrets.json");
        std::fs::write(&path, r#"{"DEEPGRAM_API_KEY":"x"}"#).unwrap();

        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert!(load_secrets_map(&path).is_err());

        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        let map = load_secrets_map(&path).unwrap();
        assert_eq!(map.get("DEEPGRAM_API_KEY").map(String::as_str), Some("x"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn app_and_audio_config_defaults_and_transport_validation() {
        let mut cfg: AppConfig = serde_json::from_str("{}").unwrap();
        assert_eq!(cfg.transport.mode, "sim");
        assert!(cfg.app.relay_url.is_none());
        assert!(cfg.app.identity_file.is_none());
        assert!(cfg.app.devices_file.is_none());
        assert_eq!(cfg.audio.host_denoiser, HostDenoiserMode::Gtcrn);
        assert!(cfg.validate().is_ok());

        cfg.transport.mode = "app".to_string();
        assert!(cfg.validate().is_ok());

        cfg.transport.mode = "legacy".to_string();
        assert!(cfg.validate().is_err());

        let parsed: AppConfig = serde_json::from_str(
            r#"{
              "transport": { "mode": "app" },
              "app": {
                "relay_url": "https://relay.example.com",
                "identity_file": "identity.key",
                "devices_file": "devices.json"
              },
              "audio": { "host_denoiser": "off" }
            }"#,
        )
        .unwrap();
        assert_eq!(parsed.transport.mode, "app");
        assert_eq!(
            parsed.app.relay_url.as_deref(),
            Some("https://relay.example.com")
        );
        assert_eq!(
            parsed.app.identity_file.as_deref(),
            Some(Path::new("identity.key"))
        );
        assert_eq!(
            parsed.app.devices_file.as_deref(),
            Some(Path::new("devices.json"))
        );
        assert_eq!(parsed.audio.host_denoiser, HostDenoiserMode::Off);
        assert!(parsed.validate().is_ok());
    }

    #[test]
    fn legacy_discord_and_sip_configs_migrate_to_app_and_reject_unknown() {
        let dir = std::env::temp_dir().join(format!("pace-cfg-migrate-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();

        let discord_path = dir.join("discord-v006.json");
        std::fs::write(
            &discord_path,
            r#"{
              "speech": { "backend": "auto", "stt": { "mode": "cloud", "provider": "openrouter" } },
              "listening": { "mode": "voiceprint-smart" },
              "coordinator": {
                "harness": "t3code",
                "title": "PACE Voice",
                "model_selection": { "instanceId": "antigravity", "model": "gemini-4-neon" }
              },
              "transport": { "mode": "discord" },
              "discord": { "guild_id": 123, "voice_channel_id": 456 },
              "sip": { "bind_addr": "127.0.0.1:5060" },
              "backends": [{ "id": "t3code", "url": "http://127.0.0.1:3773" }]
            }"#,
        )
        .unwrap();

        let (cfg, migrated) =
            AppConfig::load_with_migration(Some(&discord_path), CliOverrides::default()).unwrap();
        assert!(migrated);
        assert_eq!(cfg.transport.mode, "app");
        assert_eq!(cfg.speech.stt.provider, "openrouter");
        assert_eq!(cfg.listening.mode, ListeningMode::VoiceprintSmart);
        assert_eq!(cfg.coordinator.harness, "t3code");
        assert_eq!(
            cfg.coordinator
                .model_selection
                .as_ref()
                .and_then(|v| v.get("model"))
                .and_then(|v| v.as_str()),
            Some("gemini-4-neon")
        );
        assert_eq!(cfg.backends.len(), 1);

        let sip_path = dir.join("sip.json");
        std::fs::write(&sip_path, r#"{ "transport": { "mode": " sip " } }"#).unwrap();
        let (sip_cfg, sip_migrated) =
            AppConfig::load_with_migration(Some(&sip_path), CliOverrides::default()).unwrap();
        assert!(sip_migrated);
        assert_eq!(sip_cfg.transport.mode, "app");

        let mixed_path = dir.join("mixed.json");
        std::fs::write(&mixed_path, r#"{ "transport": { "mode": "Discord" } }"#).unwrap();
        let (mixed_cfg, mixed_migrated) =
            AppConfig::load_with_migration(Some(&mixed_path), CliOverrides::default()).unwrap();
        assert!(mixed_migrated);
        assert_eq!(mixed_cfg.transport.mode, "app");

        let unknown_path = dir.join("unknown.json");
        std::fs::write(&unknown_path, r#"{ "transport": { "mode": "legacy" } }"#).unwrap();
        assert!(
            AppConfig::load_with_migration(Some(&unknown_path), CliOverrides::default()).is_err()
        );

        assert!(
            AppConfig::load_with_migration(
                Some(&unknown_path),
                CliOverrides {
                    transport: Some("discord"),
                    ..Default::default()
                },
            )
            .is_err()
        );

        let (overridden, overridden_migrated) = AppConfig::load_with_migration(
            Some(&unknown_path),
            CliOverrides {
                transport: Some(" APP "),
                ..Default::default()
            },
        )
        .unwrap();
        assert!(!overridden_migrated);
        assert_eq!(overridden.transport.mode, "app");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn provider_api_key_env_mapping_covers_speech_providers() {
        assert_eq!(stt_api_key_env("groq"), "GROQ_API_KEY");
        assert_eq!(stt_api_key_env("opencode-go"), "OPENCODE_API_KEY");
        assert_eq!(stt_api_key_env("deepgram"), "DEEPGRAM_API_KEY");
        assert_eq!(stt_api_key_env("deepgram-flux"), "DEEPGRAM_API_KEY");
        assert_eq!(stt_api_key_env("openrouter"), "OPENROUTER_API_KEY");
        assert_eq!(tts_api_key_env("deepgram"), "DEEPGRAM_API_KEY");
        assert_eq!(tts_api_key_env("inworld"), "INWORLD_API_KEY");
        assert_eq!(tts_api_key_env("inworld-ws"), "INWORLD_API_KEY");
        assert_eq!(tts_api_key_env("fish"), "FISH_API_KEY");
        assert_eq!(tts_api_key_env("openrouter"), "OPENROUTER_API_KEY");
    }

    #[cfg(unix)]
    #[test]
    fn inline_backend_token_requires_0600_mode() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("pace-sec-tok-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("cfg.json");
        std::fs::write(
            &path,
            r#"{"backends":[{"id":"t3code","url":"http://127.0.0.1:3773","token":"secret"}]}"#,
        )
        .unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert!(AppConfig::load(Some(&path), CliOverrides::default()).is_err());
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        assert!(AppConfig::load(Some(&path), CliOverrides::default()).is_ok());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn v04_config_without_listening_defaults_cleanly_and_validation_rejects_invalid_values() {
        let dir = std::env::temp_dir().join(format!("pace-v04-cfg-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("v04.json");
        std::fs::write(
            &path,
            r#"{
              "speech": {
                "stt": { "mode": "local", "provider": "moonshine-v2-small" },
                "tts": { "mode": "local", "provider": "pocket" }
              }
            }"#,
        )
        .unwrap();

        let cfg = AppConfig::load(Some(&path), CliOverrides::default()).unwrap();
        assert_eq!(cfg.listening.mode, ListeningMode::VoiceprintSmart);
        assert_eq!(cfg.listening.mode.to_string(), "voiceprint-smart");
        assert_eq!(cfg.listening.active_window_ms, 20_000);
        assert_eq!(cfg.listening.approval_window_ms, 30_000);
        assert_eq!(cfg.listening.wake_keywords, vec!["hey pace", "okay pace"]);
        assert!(!cfg.listening.unmute_opens_window);
        assert!(cfg.listening.speaker_verif.enabled);
        assert!((cfg.listening.speaker_verif.min_score_floor - 0.32).abs() < 1e-6);
        assert!((cfg.listening.speaker_verif.strict_floor - 0.48).abs() < 1e-6);
        assert!(cfg.listening.backchannel.enabled);
        assert!((cfg.listening.backchannel.floor_take_threshold - 0.70).abs() < 1e-6);
        assert!((cfg.listening.backchannel.backchannel_threshold - 0.70).abs() < 1e-6);
        assert!(cfg.listening.ddsd.enabled);
        assert_eq!(cfg.listening.ddsd.provider, "openrouter");
        assert_eq!(cfg.listening.ddsd.model, "openai/gpt-oss-20b");
        assert_eq!(
            cfg.listening.ddsd.fallback_model,
            "nvidia/nemotron-3.5-lightning"
        );
        assert_eq!(cfg.listening.ddsd.timeout_ms, 1500);
        assert!(cfg.listening.ddsd.endpoint.is_none());
        assert_eq!(
            cfg.effective_voiceprint_path(),
            crate::assets::default_voiceprint_path()
        );

        // CLI override works for valid modes and rejects invalid mode
        let wake_cfg = AppConfig::load(
            Some(&path),
            CliOverrides {
                listening_mode: Some("wake-window"),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(wake_cfg.listening.mode, ListeningMode::WakeWindow);
        assert_eq!(wake_cfg.listening.mode.to_string(), "wake-window");
        assert_eq!(
            ListeningMode::from_str("open-filtered").unwrap(),
            ListeningMode::OpenFiltered
        );
        assert!(
            AppConfig::load(
                Some(&path),
                CliOverrides {
                    listening_mode: Some("bogus-mode"),
                    ..Default::default()
                },
            )
            .is_err()
        );

        // Validation guards
        let mut bad = cfg.clone();
        bad.listening.ddsd.timeout_ms = 50;
        assert!(bad.validate().is_err());

        let mut bad = cfg.clone();
        bad.listening.speaker_verif.min_score_floor = 0.05;
        assert!(bad.validate().is_err());

        let mut bad = cfg.clone();
        bad.listening.speaker_verif.strict_floor = 0.99;
        assert!(bad.validate().is_err());

        let mut bad = cfg.clone();
        bad.listening.active_window_ms = 500;
        assert!(bad.validate().is_err());

        let mut bad = cfg.clone();
        bad.listening.approval_window_ms = 500;
        assert!(bad.validate().is_err());

        let mut custom_vp = cfg;
        custom_vp.listening.speaker_verif.voiceprint_path =
            Some(PathBuf::from("~/custom-voiceprint.json"));
        let resolved = custom_vp.effective_voiceprint_path();
        assert!(resolved.ends_with("custom-voiceprint.json"));
        assert_ne!(resolved, PathBuf::from("~/custom-voiceprint.json"));

        let _ = std::fs::remove_dir_all(&dir);
    }
}
