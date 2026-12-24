use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::net::Ipv4Addr;
use std::path::{Path, PathBuf};

pub const PROD_DEEPGRAM_URL: &str = "https://api.deepgram.com/v1";
#[allow(dead_code)]
pub const PROD_DEEPGRAM_IN_URL: &str = "https://api.in.deepgram.com/v1";
pub const PROD_OPENAI_URL: &str = "https://api.openai.com/v1";
pub const PROD_FISH_URL: &str = "https://api.fish.audio/v1";
pub const PROD_INWORLD_URL: &str = "https://api.inworld.ai/v1";
pub const PROD_GROQ_URL: &str = "https://api.groq.com/openai/v1";
pub const PROD_OPENCODE_GO_URL: &str = "https://opencode.ai/inference/go/openai/v1";
#[allow(dead_code)]
pub const PROD_OPENCODE_GO_USAGE_URL: &str = "https://opencode.ai/inference/go/v1/usage";
pub const PROD_MISTRAL_URL: &str = "https://api.mistral.ai/v1";
pub const PROD_CEREBRAS_URL: &str = "https://api.cerebras.ai/v1";
pub const PROD_OPENROUTER_URL: &str = "https://openrouter.ai/api/v1";
pub const PROD_GEMINI_LIVE_WS: &str = "wss://generativelanguage.googleapis.com/ws/google.ai.generativelanguage.v1beta.GenerativeService.BidiGenerateContent";
pub const PROD_OLLAMA_URL: &str = "http://127.0.0.1:11434/v1";
pub const PROD_LLAMA_SERVER_URL: &str = "http://127.0.0.1:8080/v1";

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct AppConfig {
    #[serde(default)]
    pub speech: SpeechConfig,
    #[serde(default)]
    pub brain: BrainConfig,
    #[serde(default)]
    pub transport: TransportConfig,
    #[serde(default)]
    pub sip: SipConfig,
    #[serde(default)]
    pub discord: DiscordConfig,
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
pub struct BrainConfig {
    #[serde(default = "default_local")]
    pub mode: String,
    #[serde(default = "default_det_router")]
    pub provider: String,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub endpoint: Option<String>,
    #[serde(default)]
    pub zdr: Option<bool>,
}

impl Default for BrainConfig {
    fn default() -> Self {
        Self {
            mode: default_local(),
            provider: default_det_router(),
            model: None,
            endpoint: None,
            zdr: None,
        }
    }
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

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SipConfig {
    #[serde(default = "default_sip_bind")]
    pub bind_addr: String,
    #[serde(default = "default_loopback_ip")]
    pub advertise_ip: String,
    #[serde(default = "default_sip_rtp_port")]
    pub rtp_port: u16,
    #[serde(default = "default_sip_user")]
    pub username: String,
    #[serde(default = "default_sip_realm")]
    pub realm: String,
    #[serde(default = "default_sip_password_env")]
    pub password_env: String,
    #[serde(default)]
    pub password: Option<String>,
    #[serde(default = "default_allowed_cidrs")]
    pub allowed_cidrs: Vec<String>,
    #[serde(default = "default_allowed_callers")]
    pub allowed_callers: Vec<String>,
}

impl Default for SipConfig {
    fn default() -> Self {
        Self {
            bind_addr: default_sip_bind(),
            advertise_ip: default_loopback_ip(),
            rtp_port: default_sip_rtp_port(),
            username: default_sip_user(),
            realm: default_sip_realm(),
            password_env: default_sip_password_env(),
            password: None,
            allowed_cidrs: default_allowed_cidrs(),
            allowed_callers: default_allowed_callers(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DiscordConfig {
    #[serde(default = "default_discord_token_env")]
    pub bot_token_env: String,
    #[serde(default)]
    pub bot_token: Option<String>,
    #[serde(default)]
    pub guild_id: Option<u64>,
    #[serde(default)]
    pub voice_channel_id: Option<u64>,
    #[serde(default)]
    pub companion_text_channel_id: Option<u64>,
    #[serde(default)]
    pub allowed_user_ids: Vec<u64>,
    #[serde(default = "default_true")]
    pub auto_join: bool,
    #[serde(default = "default_true")]
    pub auto_leave_when_empty: bool,
}

impl Default for DiscordConfig {
    fn default() -> Self {
        Self {
            bot_token_env: default_discord_token_env(),
            bot_token: None,
            guild_id: None,
            voice_channel_id: None,
            companion_text_channel_id: None,
            allowed_user_ids: Vec::new(),
            auto_join: true,
            auto_leave_when_empty: true,
        }
    }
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

#[derive(Debug, Clone, Copy)]
pub struct CliOverrides<'a> {
    pub speech_mode: Option<&'a str>,
    pub brain_mode: Option<&'a str>,
    pub speech_backend: Option<&'a str>,
    pub device: Option<&'a str>,
    pub cloud_base_url: Option<&'a str>,
    pub coalesce_ms: Option<u64>,
    pub sim_port: Option<u16>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Ipv4Cidr {
    pub network: u32,
    pub mask: u32,
}

impl Ipv4Cidr {
    pub fn parse(raw: &str) -> Result<Self> {
        let (ip_s, prefix_s) = raw
            .split_once('/')
            .with_context(|| format!("Invalid CIDR '{raw}', expected a.b.c.d/prefix"))?;
        let ip: Ipv4Addr = ip_s
            .parse()
            .with_context(|| format!("Invalid IPv4 address in CIDR '{raw}'"))?;
        let prefix: u32 = prefix_s
            .parse()
            .with_context(|| format!("Invalid prefix length in CIDR '{raw}'"))?;
        if prefix > 32 {
            bail!("CIDR prefix out of range (0..=32): {raw}");
        }
        let mask = if prefix == 0 {
            0
        } else {
            u32::MAX << (32 - prefix)
        };
        let network = u32::from(ip) & mask;
        Ok(Self { network, mask })
    }

    pub fn contains(&self, ip: Ipv4Addr) -> bool {
        (u32::from(ip) & self.mask) == self.network
    }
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
fn default_det_router() -> String {
    "deterministic-router".to_string()
}
fn default_sim() -> String {
    "sim".to_string()
}
fn default_sip_bind() -> String {
    "127.0.0.1:5060".to_string()
}
fn default_loopback_ip() -> String {
    "127.0.0.1".to_string()
}
fn default_sip_rtp_port() -> u16 {
    5062
}
fn default_sip_user() -> String {
    "pace".to_string()
}
fn default_sip_realm() -> String {
    "pace.local".to_string()
}
fn default_sip_password_env() -> String {
    "PACE_SIP_PASSWORD".to_string()
}
fn default_allowed_cidrs() -> Vec<String> {
    vec!["100.64.0.0/10".to_string(), "127.0.0.1/32".to_string()]
}
fn default_allowed_callers() -> Vec<String> {
    vec!["pace".to_string()]
}
fn default_discord_token_env() -> String {
    "DISCORD_BOT_TOKEN".to_string()
}
fn default_true() -> bool {
    true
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

pub fn brain_api_key_env(provider: &str) -> &'static str {
    match provider {
        "opencode-go" => "OPENCODE_API_KEY",
        "groq" => "GROQ_API_KEY",
        "gemini-live" | "gemini" => "GEMINI_API_KEY",
        "mistral" => "MISTRAL_API_KEY",
        "cerebras" => "CEREBRAS_API_KEY",
        "openrouter" => "OPENROUTER_API_KEY",
        "openai" => "OPENAI_API_KEY",
        _ => "GROQ_API_KEY",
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
        let mut cfg = if let Some(path) = config_path {
            let raw = std::fs::read_to_string(path)
                .with_context(|| format!("Failed to read config {}", path.display()))?;
            let parsed: AppConfig = serde_json::from_str(&raw)
                .with_context(|| format!("Invalid JSON in config {}", path.display()))?;
            let has_inline_secret = parsed
                .sip
                .password
                .as_deref()
                .is_some_and(|s| !s.is_empty())
                || parsed
                    .discord
                    .bot_token
                    .as_deref()
                    .is_some_and(|s| !s.is_empty())
                || parsed
                    .backends
                    .iter()
                    .any(|b| b.token.as_deref().is_some_and(|s| !s.is_empty()));
            if has_inline_secret {
                check_secret_file_mode(path)?;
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
                    cfg.speech.stt.provider = "groq".to_string();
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
        if let Some(bm) = overrides.brain_mode {
            cfg.brain.mode = bm.to_string();
            if bm == "cloud" {
                if cfg.brain.provider == "deterministic-router"
                    || cfg.brain.provider == "ollama"
                    || cfg.brain.provider == "llama-server"
                {
                    cfg.brain.provider = "groq".to_string();
                }
            } else {
                cfg.brain.provider = "deterministic-router".to_string();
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
                cfg.speech.stt.provider = "groq".to_string();
            }
            if cfg.speech.tts.mode == "cloud"
                && matches!(
                    cfg.speech.tts.provider.as_str(),
                    "pocket" | "phonon" | "phonon-31m"
                )
            {
                cfg.speech.tts.provider = "deepgram".to_string();
            }
            if cfg.brain.mode == "cloud" && cfg.brain.provider == "deterministic-router" {
                cfg.brain.provider = "groq".to_string();
            }
        }

        if let Some(port) = overrides.sim_port {
            let base = format!("http://127.0.0.1:{port}");
            if cfg.speech.backend == "t3" {
                cfg.speech.t3_voice_url = base.clone();
            }
            if cfg.backends.is_empty() {
                cfg.backends = vec![
                    BackendEndpointConfig {
                        id: "t3code".to_string(),
                        url: base.clone(),
                        token: None,
                        token_env: Some("PACE_T3_TOKEN".to_string()),
                        cli_path: None,
                    },
                    BackendEndpointConfig {
                        id: "opencode".to_string(),
                        url: format!("{base}/opencode"),
                        token: None,
                        token_env: None,
                        cli_path: None,
                    },
                ];
            } else {
                for b in &mut cfg.backends {
                    if b.id == "t3code" {
                        b.url = base.clone();
                    } else if b.id == "opencode" {
                        b.url = format!("{base}/opencode");
                    }
                }
            }
        }

        if cfg.backends.is_empty() {
            cfg.backends = vec![
                BackendEndpointConfig {
                    id: "t3code".to_string(),
                    url: "http://127.0.0.1:3773".to_string(),
                    token: None,
                    token_env: Some("PACE_T3_TOKEN".to_string()),
                    cli_path: None,
                },
                BackendEndpointConfig {
                    id: "opencode".to_string(),
                    url: "http://127.0.0.1:4096".to_string(),
                    token: None,
                    token_env: None,
                    cli_path: None,
                },
            ];
        }

        cfg.validate()?;
        Ok(cfg)
    }

    pub fn validate(&self) -> Result<()> {
        for (label, mode) in [
            ("speech.stt.mode", self.speech.stt.mode.as_str()),
            ("speech.tts.mode", self.speech.tts.mode.as_str()),
            ("brain.mode", self.brain.mode.as_str()),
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
        if !matches!(self.transport.mode.as_str(), "sim" | "sip" | "discord") {
            bail!(
                "Invalid transport.mode='{}': expected sim|sip|discord",
                self.transport.mode
            );
        }
        for cidr in &self.sip.allowed_cidrs {
            Ipv4Cidr::parse(cidr)?;
        }
        let _adv: Ipv4Addr = self
            .sip
            .advertise_ip
            .parse()
            .with_context(|| format!("Invalid sip.advertise_ip '{}'", self.sip.advertise_ip))?;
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
            && (self.speech.stt.mode == "cloud"
                || self.speech.tts.mode == "cloud"
                || self.brain.mode == "cloud")
    }

    pub fn uses_gemini_live_audio(&self) -> bool {
        self.brain.mode == "cloud" && self.brain.provider == "gemini-live"
    }

    pub fn requested_device(&self) -> &str {
        self.device.as_deref().unwrap_or("cpu")
    }

    pub fn effective_coalesce_ms(&self) -> u64 {
        self.coalesce_ms.unwrap_or(2500)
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
        let stt = if self.uses_gemini_live_audio() {
            "gemini-live-audio-in".to_string()
        } else if self.speech.stt.mode == "local" {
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
        let tts = if self.uses_gemini_live_audio() {
            "gemini-live-audio-out".to_string()
        } else if self.speech.tts.mode == "local" {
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

    pub fn brain_backend_label(&self) -> String {
        if self.brain.mode == "local" {
            format!("local-{}", self.brain.provider)
        } else {
            format!("cloud-{}", self.brain.provider)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cli_none_preserves_config_file_modes() {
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
                speech_mode: None,
                brain_mode: None,
                speech_backend: None,
                device: None,
                cloud_base_url: None,
                coalesce_ms: None,
                sim_port: Some(18799),
            },
        )
        .unwrap();
        assert_eq!(cfg.speech.stt.mode, "cloud");
        assert_eq!(cfg.speech.tts.mode, "local");
        assert_eq!(cfg.brain.mode, "cloud");
        assert_eq!(cfg.effective_speech_mode(), "hybrid");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn secret_file_rejects_world_readable_and_accepts_0600() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("pace-sec-test-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("secrets.json");
        std::fs::write(&path, r#"{"GROQ_API_KEY":"x"}"#).unwrap();

        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert!(load_secrets_map(&path).is_err());

        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        let map = load_secrets_map(&path).unwrap();
        assert_eq!(map.get("GROQ_API_KEY").map(String::as_str), Some("x"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn cidr_allowlist_matches_tailscale_and_loopback_only() {
        let ts = Ipv4Cidr::parse("100.64.0.0/10").unwrap();
        assert!(ts.contains("100.64.0.1".parse().unwrap()));
        assert!(ts.contains("100.127.255.254".parse().unwrap()));
        assert!(!ts.contains("192.168.1.5".parse().unwrap()));
        assert!(!ts.contains("8.8.8.8".parse().unwrap()));
    }

    #[test]
    fn provider_api_key_env_mapping_covers_opencode_go_and_cloud() {
        assert_eq!(stt_api_key_env("groq"), "GROQ_API_KEY");
        assert_eq!(stt_api_key_env("opencode-go"), "OPENCODE_API_KEY");
        assert_eq!(stt_api_key_env("deepgram"), "DEEPGRAM_API_KEY");
        assert_eq!(tts_api_key_env("deepgram"), "DEEPGRAM_API_KEY");
        assert_eq!(tts_api_key_env("inworld"), "INWORLD_API_KEY");
        assert_eq!(tts_api_key_env("fish"), "FISH_API_KEY");
        assert_eq!(brain_api_key_env("opencode-go"), "OPENCODE_API_KEY");
        assert_eq!(brain_api_key_env("groq"), "GROQ_API_KEY");
        assert_eq!(brain_api_key_env("gemini-live"), "GEMINI_API_KEY");
        assert_eq!(brain_api_key_env("openrouter"), "OPENROUTER_API_KEY");
        assert_eq!(stt_api_key_env("deepgram-flux"), "DEEPGRAM_API_KEY");
        assert_eq!(stt_api_key_env("openrouter"), "OPENROUTER_API_KEY");
        assert_eq!(tts_api_key_env("openrouter"), "OPENROUTER_API_KEY");
        assert_eq!(tts_api_key_env("inworld-ws"), "INWORLD_API_KEY");
    }

    #[cfg(unix)]
    #[test]
    fn inline_discord_token_requires_0600_mode() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("pace-disc-sec-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("cfg.json");
        std::fs::write(&path, r#"{"discord":{"bot_token":"secret"}}"#).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        let ov = CliOverrides {
            speech_mode: None,
            brain_mode: None,
            speech_backend: None,
            device: None,
            cloud_base_url: None,
            coalesce_ms: None,
            sim_port: None,
        };
        assert!(AppConfig::load(Some(&path), ov).is_err());
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        assert!(AppConfig::load(Some(&path), ov).is_ok());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
