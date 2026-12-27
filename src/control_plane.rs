use crate::assets::{
    AssetReadiness, AssetSpec, DownloadProgressEvent, ProgressCallback, asset_readiness_snapshot,
    download_verified_asset_with_progress, download_verified_kws_zh_en_with_progress,
    load_manifest_lock, missing_assets_for_config, phonon_31m_assets_if_supported,
    save_manifest_lock, write_bytes_0600, write_secrets_0600,
};
use crate::backend::{
    AckPolicy, ApprovalPolicy, ConversationBackend, HydratedApproval,
    cli_harness::{default_binary_for_harness, resolve_binary_on_path},
    t3code::{
        extract_catalog_models, is_loopback_url, is_t3_auth_error, issue_local_t3_token,
        normalize_model_selection, probe_server_config, probe_ws_handshake,
        validate_approval_decision,
    },
};
use crate::config::{
    AppConfig, HostDenoiserMode, ListeningMode, PROD_DEEPGRAM_URL, PROD_FISH_URL, PROD_GROQ_URL,
    PROD_INWORLD_URL, PROD_MISTRAL_URL, PROD_OPENAI_URL, PROD_OPENCODE_GO_URL, PROD_OPENROUTER_URL,
    expand_tilde, resolve_secret, stt_api_key_env, tts_api_key_env,
};
use crate::pairing::DeviceRegistry;
use crate::sim::AssetPaths;
use crate::skill::resolve_home_dir;
use crate::speech::speaker::{VoiceprintProfile, VoiceprintStore};
use crate::transport::protocol::{ControlDispatcher, RpcEvent, RpcRequest, RpcResponse};
use crate::voice_loop::{PipelineControl, PipelineUiEvent};
use anyhow::{Context, Result};
use async_trait::async_trait;
use reqwest::Client;
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::sync::{broadcast, mpsc, oneshot};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

const PROD_ANTHROPIC_URL: &str = "https://api.anthropic.com/v1";
const MAX_BROWSE_ENTRIES: usize = 200;
const EVENT_CHANNEL_CAPACITY: usize = 512;
const REVOKE_CHANNEL_CAPACITY: usize = 64;

#[derive(Clone)]
pub struct ActivePipelineHandle {
    pub control_tx: mpsc::UnboundedSender<PipelineControl>,
    pub backend: Arc<dyn ConversationBackend>,
}

#[async_trait]
pub trait PipelineStarter: Send + Sync {
    async fn start_or_reload_speech(
        &self,
        cfg: &AppConfig,
        secrets: &HashMap<String, String>,
        assets: &AssetPaths,
        current: Option<&ActivePipelineHandle>,
    ) -> Result<Option<ActivePipelineHandle>>;

    async fn start_or_reload_backend(
        &self,
        cfg: &AppConfig,
        secrets: &HashMap<String, String>,
        assets: &AssetPaths,
        current: Option<&ActivePipelineHandle>,
    ) -> Result<Option<ActivePipelineHandle>>;
}

pub struct NoopPipelineStarter;

#[async_trait]
impl PipelineStarter for NoopPipelineStarter {
    async fn start_or_reload_speech(
        &self,
        _cfg: &AppConfig,
        _secrets: &HashMap<String, String>,
        _assets: &AssetPaths,
        _current: Option<&ActivePipelineHandle>,
    ) -> Result<Option<ActivePipelineHandle>> {
        Ok(None)
    }

    async fn start_or_reload_backend(
        &self,
        _cfg: &AppConfig,
        _secrets: &HashMap<String, String>,
        _assets: &AssetPaths,
        _current: Option<&ActivePipelineHandle>,
    ) -> Result<Option<ActivePipelineHandle>> {
        Ok(None)
    }
}

pub struct ControlPlaneInit {
    pub host_name: String,
    pub host_endpoint_id: String,
    pub config_path: PathBuf,
    pub secrets_path: PathBuf,
    pub devices_path: PathBuf,
    pub devices_lock: Arc<tokio::sync::Mutex<()>>,
    pub data_dir: PathBuf,
    pub cfg: AppConfig,
    pub secrets: HashMap<String, String>,
    pub assets_paths: AssetPaths,
    pub pipeline_handle: Option<ActivePipelineHandle>,
    pub pipeline_starter: Arc<dyn PipelineStarter>,
    pub validation_base_urls: HashMap<String, String>,
}

struct ControlState {
    cfg: AppConfig,
    secrets: HashMap<String, String>,
    key_validated_at: HashMap<String, u64>,
    pipeline_handle: Option<ActivePipelineHandle>,
}

struct ActiveDownloadJob {
    cancel: CancellationToken,
    reload_on_finish: bool,
}

#[derive(Debug, Clone, Copy)]
struct PostDownloadReload {
    expected_gen: u64,
    speech_changed: bool,
    backend_changed: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PostDownloadReloadOutcome {
    Applied,
    Superseded,
}

pub struct ControlPlane {
    host_name: String,
    host_endpoint_id: String,
    config_path: PathBuf,
    secrets_path: PathBuf,
    devices_path: PathBuf,
    data_dir: PathBuf,
    assets_paths: AssetPaths,
    pipeline_starter: Arc<dyn PipelineStarter>,
    validation_base_urls: HashMap<String, String>,
    http: Client,
    download_http: Client,
    // std::sync locks enforce at compile time that guards are never held across `.await`.
    state: Arc<RwLock<ControlState>>,
    download_jobs: Arc<Mutex<HashMap<String, ActiveDownloadJob>>>,
    // Shared with IrohApp daemon to serialize all devices.json load/mutate/save sequences.
    // Leaf lock: NEVER held across network I/O or while holding/acquiring any other lock.
    devices_lock: Arc<tokio::sync::Mutex<()>>,
    // Serializes read-modify-write mutations to secrets.json, pace.json, voiceprint.json, and ControlState.
    // Always released BEFORE awaiting reload_mutex, download_mutex, or network I/O.
    mutation_mutex: Arc<tokio::sync::Mutex<()>>,
    // Serializes `.part` HTTP Range downloads and manifest.lock read/write operations.
    download_mutex: Arc<tokio::sync::Mutex<()>>,
    // Serializes pipeline boots and reloads across boot_initial_pipeline, config.apply, and post-download reloads.
    reload_mutex: Arc<tokio::sync::Mutex<()>>,
    // Serializes local `t3 auth session issue` calls outside mutation_mutex.
    t3_token_issue_mutex: Arc<tokio::sync::Mutex<()>>,
    // Monotonically incremented on every accepted config.apply to fence stale reloads.
    config_generation: Arc<AtomicU64>,
    config_apply_inline_timeout_ms: Arc<AtomicU64>,
    event_tx: broadcast::Sender<RpcEvent>,
    revoke_tx: broadcast::Sender<String>,
}

#[derive(Debug, Clone, Copy)]
enum KeyValidationMode {
    BearerGet(&'static str),
    TokenGet(&'static str),
    AnthropicGet(&'static str),
    UnverifiedSaved,
}

#[derive(Debug, Clone, Copy)]
struct ProviderSpec {
    id: &'static str,
    env_key: &'static str,
    default_base_url: &'static str,
    validation: KeyValidationMode,
}

const PROVIDERS: &[ProviderSpec] = &[
    ProviderSpec {
        id: "openrouter",
        env_key: "OPENROUTER_API_KEY",
        default_base_url: PROD_OPENROUTER_URL,
        validation: KeyValidationMode::BearerGet("/auth/key"),
    },
    ProviderSpec {
        id: "deepgram",
        env_key: "DEEPGRAM_API_KEY",
        default_base_url: PROD_DEEPGRAM_URL,
        validation: KeyValidationMode::TokenGet("/projects"),
    },
    ProviderSpec {
        id: "inworld",
        env_key: "INWORLD_API_KEY",
        default_base_url: PROD_INWORLD_URL,
        validation: KeyValidationMode::UnverifiedSaved,
    },
    ProviderSpec {
        id: "openai",
        env_key: "OPENAI_API_KEY",
        default_base_url: PROD_OPENAI_URL,
        validation: KeyValidationMode::BearerGet("/models"),
    },
    ProviderSpec {
        id: "anthropic",
        env_key: "ANTHROPIC_API_KEY",
        default_base_url: PROD_ANTHROPIC_URL,
        validation: KeyValidationMode::AnthropicGet("/models"),
    },
    ProviderSpec {
        id: "groq",
        env_key: "GROQ_API_KEY",
        default_base_url: PROD_GROQ_URL,
        validation: KeyValidationMode::BearerGet("/models"),
    },
    ProviderSpec {
        id: "mistral",
        env_key: "MISTRAL_API_KEY",
        default_base_url: PROD_MISTRAL_URL,
        validation: KeyValidationMode::BearerGet("/models"),
    },
    ProviderSpec {
        id: "fish",
        env_key: "FISH_API_KEY",
        default_base_url: PROD_FISH_URL,
        validation: KeyValidationMode::UnverifiedSaved,
    },
    ProviderSpec {
        id: "opencode_go",
        env_key: "OPENCODE_API_KEY",
        default_base_url: PROD_OPENCODE_GO_URL,
        validation: KeyValidationMode::UnverifiedSaved,
    },
    ProviderSpec {
        id: "t3code",
        env_key: "PACE_T3_TOKEN",
        default_base_url: "",
        validation: KeyValidationMode::UnverifiedSaved,
    },
];

fn lookup_provider(raw: &str) -> Option<&'static ProviderSpec> {
    let normalized = raw.trim().to_ascii_lowercase();
    let canonical = match normalized.as_str() {
        "opencode-go" | "opencode_go" => "opencode_go",
        other => other,
    };
    PROVIDERS.iter().find(|p| p.id == canonical)
}

fn auto_detect_provider(api_key: &str) -> Option<&'static ProviderSpec> {
    let k = api_key.trim();
    if k.starts_with("sk-or-v1-") {
        lookup_provider("openrouter")
    } else if k.starts_with("sk-ant-") {
        lookup_provider("anthropic")
    } else if k.starts_with("gsk_") {
        lookup_provider("groq")
    } else if k.starts_with("sk-proj-") || k.starts_with("sk-") {
        lookup_provider("openai")
    } else {
        None
    }
}

pub fn mask_api_key(key: &str) -> String {
    let trimmed = key.trim();
    let chars: Vec<char> = trimmed.chars().collect();
    if chars.len() <= 10 {
        return "••••".to_string();
    }
    let desired_prefix = if trimmed.starts_with("sk-or-")
        || trimmed.starts_with("sk-ant-")
        || trimmed.starts_with("sk-proj-")
    {
        6
    } else if trimmed.starts_with("gsk_") || trimmed.starts_with("sk-") {
        4
    } else {
        3
    };
    let prefix_len = desired_prefix.min(chars.len().saturating_sub(6)).max(2);
    let prefix: String = chars[..prefix_len].iter().collect();
    let suffix: String = chars[chars.len() - 4..].iter().collect();
    format!("{prefix}••••{suffix}")
}

fn detect_cpu_avx2() -> bool {
    #[cfg(target_arch = "x86_64")]
    {
        std::arch::is_x86_feature_detected!("avx2")
    }
    #[cfg(not(target_arch = "x86_64"))]
    {
        false
    }
}

fn detect_cpu_avx2_fma() -> bool {
    #[cfg(target_arch = "x86_64")]
    {
        std::arch::is_x86_feature_detected!("avx2") && std::arch::is_x86_feature_detected!("fma")
    }
    #[cfg(not(target_arch = "x86_64"))]
    {
        true
    }
}

fn now_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

fn redacted_config(cfg: &AppConfig) -> AppConfig {
    let mut clean = cfg.clone();
    for backend in &mut clean.backends {
        backend.token = None;
    }
    clean
}

fn has_non_empty(map: &HashMap<String, String>, key: &str) -> bool {
    map.get(key).is_some_and(|v| !v.trim().is_empty())
}

fn effective_secrets_from(stored: &HashMap<String, String>) -> HashMap<String, String> {
    let mut merged = stored.clone();
    for spec in PROVIDERS {
        if let Ok(val) = std::env::var(spec.env_key)
            && !val.trim().is_empty()
        {
            merged.insert(spec.env_key.to_string(), val);
        }
    }
    merged
}

pub fn recommended_defaults(
    cfg: &AppConfig,
    secrets: &HashMap<String, String>,
    assets: &AssetReadiness,
) -> Value {
    if has_non_empty(secrets, "OPENROUTER_API_KEY") {
        json!({
            "profile": "hybrid-openrouter",
            "stt": {
                "mode": "cloud",
                "provider": "openrouter",
                "model": "deepgram/nova-3",
                "language": "en-IN"
            },
            "tts": {
                "mode": "local",
                "provider": "pocket",
                "voice": "michael"
            },
            "ddsd": {
                "enabled": true,
                "provider": "openrouter",
                "model": "openai/gpt-oss-20b"
            },
            "listening_mode": "voiceprint-smart",
            "coordinator_harness": cfg.coordinator.harness,
            "local_tts_ready": assets.pocket_tts
        })
    } else if has_non_empty(secrets, "DEEPGRAM_API_KEY") {
        let has_inworld = has_non_empty(secrets, "INWORLD_API_KEY");
        let tts = if has_inworld {
            json!({
                "mode": "cloud",
                "provider": "inworld-ws",
                "model": "inworld-tts-2-flash",
                "voice": "Dennis"
            })
        } else {
            json!({
                "mode": "local",
                "provider": "pocket",
                "voice": "michael"
            })
        };
        json!({
            "profile": if has_inworld { "featherweight-cloud" } else { "hybrid-deepgram" },
            "stt": {
                "mode": "cloud",
                "provider": "deepgram",
                "model": "nova-3",
                "language": "en-IN"
            },
            "tts": tts,
            "ddsd": {
                "enabled": false,
                "provider": "openrouter",
                "model": "openai/gpt-oss-20b"
            },
            "listening_mode": "voiceprint-smart",
            "coordinator_harness": cfg.coordinator.harness,
            "local_tts_ready": assets.pocket_tts
        })
    } else {
        json!({
            "profile": "local-pocket",
            "stt": {
                "mode": "local",
                "provider": "moonshine-v2-small",
                "model": Value::Null,
                "language": "en"
            },
            "tts": {
                "mode": "local",
                "provider": "pocket",
                "voice": "michael"
            },
            "ddsd": {
                "enabled": false,
                "provider": "openrouter",
                "model": "openai/gpt-oss-20b"
            },
            "listening_mode": "wake-window",
            "coordinator_harness": cfg.coordinator.harness,
            "local_stt_ready": assets.moonshine_v2_small,
            "local_tts_ready": assets.pocket_tts
        })
    }
}

fn write_config_atomic(path: &Path, cfg: &AppConfig) -> Result<()> {
    let body = serde_json::to_vec_pretty(cfg)?;
    let has_inline_secret = cfg
        .backends
        .iter()
        .any(|b| b.token.as_deref().is_some_and(|s| !s.is_empty()));
    if has_inline_secret {
        return write_bytes_0600(path, &body);
    }
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent)?;
    }
    let file_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("pace.json");
    let tmp = path.with_file_name(format!("{file_name}.{}.part", Uuid::new_v4().simple()));
    fs::write(&tmp, &body).with_context(|| format!("Failed to write {}", tmp.display()))?;
    fs::rename(&tmp, path)
        .with_context(|| format!("Failed to move {} to {}", tmp.display(), path.display()))?;
    Ok(())
}

fn voiceprint_profiles_json(store: &VoiceprintStore) -> Vec<Value> {
    store
        .profiles
        .values()
        .map(|p| {
            json!({
                "name": p.name,
                "clip_count": p.clip_count,
                "enrolled_at_unix": p.enrolled_at_unix,
                "t_base": p.t_base,
                "t_strict": p.t_strict,
            })
        })
        .collect()
}

fn voiceprint_updated_payload(store: &VoiceprintStore) -> Value {
    let profiles = voiceprint_profiles_json(store);
    let remaining_profiles: Vec<String> = store.profiles.keys().cloned().collect();
    let active_profile = store.active_voiceprint().map(|p| p.name.clone());
    json!({
        "enrolled": !profiles.is_empty(),
        "active_profile": active_profile,
        "remaining_profiles": remaining_profiles,
        "profiles": profiles,
    })
}

async fn persist_completed_enrollment(
    mutation_mutex: &Arc<tokio::sync::Mutex<()>>,
    state: &Arc<RwLock<ControlState>>,
    config_path: &Path,
    event_tx: &broadcast::Sender<RpcEvent>,
    vp: VoiceprintProfile,
) -> Result<Value> {
    let (safe_cfg, vp_payload, vp_path_display) = {
        let _mut_guard = mutation_mutex.lock().await;
        let mut candidate = {
            let guard = state.read().expect("control plane state lock poisoned");
            guard.cfg.clone()
        };
        let vp_path = candidate.effective_voiceprint_path();
        let mut store = VoiceprintStore::load(&vp_path)?;
        store.upsert_active(vp.clone());
        store.save_0600(&vp_path)?;

        candidate.listening.mode = ListeningMode::VoiceprintSmart;
        write_config_atomic(config_path, &candidate)?;
        {
            let mut guard = state.write().expect("control plane state lock poisoned");
            guard.cfg.listening.mode = ListeningMode::VoiceprintSmart;
        }
        (
            redacted_config(&candidate),
            voiceprint_updated_payload(&store),
            vp_path.display().to_string(),
        )
    };

    let _ = event_tx.send(RpcEvent::new(
        "config.updated",
        json!({ "active_config": safe_cfg }),
    ));
    let _ = event_tx.send(RpcEvent::new("voice.voiceprint.updated", vp_payload));

    Ok(json!({
        "profile": vp.name,
        "clip_count": vp.clip_count,
        "loo_mean": vp.loo_mean,
        "t_base": vp.t_base,
        "t_strict": vp.t_strict,
        "path": vp_path_display,
    }))
}

fn map_pipeline_event_name(raw_tag: &str) -> String {
    match raw_tag {
        "VoiceState" => "voice.state".to_string(),
        "Transcript" => "voice.transcript".to_string(),
        "EnrollProgress" => "voice.enroll.progress".to_string(),
        "ApprovalPending" => "approval.pending".to_string(),
        "ApprovalCleared" => "approval.cleared".to_string(),
        "Notice" => "notice".to_string(),
        other => other.to_string(),
    }
}

fn parse_optional_nullable_string(
    obj: &serde_json::Map<String, Value>,
    key: &str,
) -> Option<Option<String>> {
    let val = obj.get(key)?;
    if val.is_null() {
        return Some(None);
    }
    val.as_str().map(|s| {
        let trimmed = s.trim();
        if trimmed.is_empty() {
            None
        } else {
            Some(trimmed.to_string())
        }
    })
}

fn parse_host_denoiser(raw: &str) -> Result<HostDenoiserMode> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "gtcrn" => Ok(HostDenoiserMode::Gtcrn),
        "off" => Ok(HostDenoiserMode::Off),
        other => anyhow::bail!("Invalid host_denoiser='{other}': expected gtcrn|off"),
    }
}

struct PipelineReloadArgs<'a> {
    starter: &'a Arc<dyn PipelineStarter>,
    state: &'a Arc<RwLock<ControlState>>,
    assets_paths: &'a AssetPaths,
    cfg: &'a AppConfig,
    secrets: &'a HashMap<String, String>,
    current: Option<ActivePipelineHandle>,
    speech_changed: bool,
    backend_changed: bool,
}

async fn apply_pipeline_reload_shared(
    args: PipelineReloadArgs<'_>,
    _reload_guard: &tokio::sync::MutexGuard<'_, ()>,
) -> Result<()> {
    let PipelineReloadArgs {
        starter,
        state,
        assets_paths,
        cfg,
        secrets,
        mut current,
        speech_changed,
        backend_changed,
    } = args;

    let mut handle_updated = false;
    let booting = current.is_none();

    if (booting || speech_changed)
        && let Some(new_handle) = starter
            .start_or_reload_speech(cfg, secrets, assets_paths, current.as_ref())
            .await?
    {
        current = Some(new_handle);
        handle_updated = true;
    }
    if ((booting && current.is_none()) || backend_changed)
        && let Some(new_handle) = starter
            .start_or_reload_backend(cfg, secrets, assets_paths, current.as_ref())
            .await?
    {
        current = Some(new_handle);
        handle_updated = true;
    }

    if handle_updated && let Some(handle) = current {
        let mut guard = state.write().expect("control plane state lock poisoned");
        guard.pipeline_handle = Some(handle);
    }
    Ok(())
}

struct PostDownloadReloadArgs<'a> {
    starter: &'a Arc<dyn PipelineStarter>,
    state: &'a Arc<RwLock<ControlState>>,
    reload_mutex: &'a Arc<tokio::sync::Mutex<()>>,
    config_generation: &'a Arc<AtomicU64>,
    assets_paths: &'a AssetPaths,
    reload: PostDownloadReload,
}

async fn run_post_download_reload(
    args: PostDownloadReloadArgs<'_>,
) -> Result<PostDownloadReloadOutcome> {
    if args.config_generation.load(Ordering::SeqCst) != args.reload.expected_gen {
        return Ok(PostDownloadReloadOutcome::Superseded);
    }
    let reload_guard = args.reload_mutex.lock().await;
    if args.config_generation.load(Ordering::SeqCst) != args.reload.expected_gen {
        return Ok(PostDownloadReloadOutcome::Superseded);
    }
    let (cfg, stored_secrets, current_handle) = {
        let guard = args
            .state
            .read()
            .expect("control plane state lock poisoned");
        (
            guard.cfg.clone(),
            guard.secrets.clone(),
            guard.pipeline_handle.clone(),
        )
    };
    let effective = effective_secrets_from(&stored_secrets);
    apply_pipeline_reload_shared(
        PipelineReloadArgs {
            starter: args.starter,
            state: args.state,
            assets_paths: args.assets_paths,
            cfg: &cfg,
            secrets: &effective,
            current: current_handle,
            speech_changed: args.reload.speech_changed,
            backend_changed: args.reload.backend_changed,
        },
        &reload_guard,
    )
    .await?;
    Ok(PostDownloadReloadOutcome::Applied)
}

fn emit_asset_cancelled(
    event_tx: &broadcast::Sender<RpcEvent>,
    job_id: &str,
    asset_id: &str,
    asset_index: usize,
    asset_count: usize,
) {
    let _ = event_tx.send(RpcEvent::new(
        "assets.progress",
        json!({
            "job_id": job_id,
            "asset_id": asset_id,
            "asset_index": asset_index,
            "asset_count": asset_count,
            "stage": "cancelled",
            "bytes_done": 0,
            "bytes_total": Value::Null,
        }),
    ));
}

impl ControlPlane {
    pub fn new(init: ControlPlaneInit) -> Arc<Self> {
        let (event_tx, _) = broadcast::channel(EVENT_CHANNEL_CAPACITY);
        let (revoke_tx, _) = broadcast::channel(REVOKE_CHANNEL_CAPACITY);
        let http = Client::builder()
            .user_agent(concat!("pace/", env!("CARGO_PKG_VERSION")))
            .timeout(Duration::from_secs(5))
            .build()
            .unwrap_or_else(|_| Client::new());
        let download_http = Client::builder()
            .user_agent(concat!("pace/", env!("CARGO_PKG_VERSION")))
            .connect_timeout(Duration::from_secs(15))
            .read_timeout(Duration::from_secs(60))
            .build()
            .unwrap_or_else(|_| Client::new());

        Arc::new(Self {
            host_name: init.host_name,
            host_endpoint_id: init.host_endpoint_id,
            config_path: init.config_path,
            secrets_path: init.secrets_path,
            devices_path: init.devices_path,
            data_dir: init.data_dir,
            assets_paths: init.assets_paths,
            pipeline_starter: init.pipeline_starter,
            validation_base_urls: init.validation_base_urls,
            http,
            download_http,
            state: Arc::new(RwLock::new(ControlState {
                cfg: init.cfg,
                secrets: init.secrets,
                key_validated_at: HashMap::new(),
                pipeline_handle: init.pipeline_handle,
            })),
            download_jobs: Arc::new(Mutex::new(HashMap::new())),
            devices_lock: init.devices_lock,
            mutation_mutex: Arc::new(tokio::sync::Mutex::new(())),
            download_mutex: Arc::new(tokio::sync::Mutex::new(())),
            reload_mutex: Arc::new(tokio::sync::Mutex::new(())),
            t3_token_issue_mutex: Arc::new(tokio::sync::Mutex::new(())),
            config_generation: Arc::new(AtomicU64::new(0)),
            config_apply_inline_timeout_ms: Arc::new(AtomicU64::new(10_000)),
            event_tx,
            revoke_tx,
        })
    }

    pub fn for_selftest(temp_dir: &Path, host_name: String, host_endpoint_id: String) -> Arc<Self> {
        let config_path = temp_dir.join("pace.json");
        let secrets_path = temp_dir.join("secrets.json");
        let devices_path = temp_dir.join("devices.json");
        let data_dir = temp_dir.join("data");
        let voiceprint_path = temp_dir.join("voiceprint.json");

        let mut cfg = AppConfig::default();
        cfg.transport.mode = "app".to_string();
        cfg.secrets_file = Some(secrets_path.clone());
        cfg.listening.speaker_verif.voiceprint_path = Some(voiceprint_path);
        let assets_paths = AssetPaths::resolve(Some(&data_dir), None, None, None, None, None);

        Self::new(ControlPlaneInit {
            host_name,
            host_endpoint_id,
            config_path,
            secrets_path,
            devices_path,
            devices_lock: Arc::new(tokio::sync::Mutex::new(())),
            data_dir,
            cfg,
            secrets: HashMap::new(),
            assets_paths,
            pipeline_handle: None,
            pipeline_starter: Arc::new(NoopPipelineStarter),
            validation_base_urls: HashMap::new(),
        })
    }

    pub fn emit_pipeline_event(&self, ev: PipelineUiEvent) {
        if let Ok(Value::Object(mut obj)) = serde_json::to_value(&ev) {
            let tag = obj
                .remove("event")
                .and_then(|v| v.as_str().map(str::to_string))
                .unwrap_or_else(|| "pipeline.event".to_string());
            let data = obj.remove("data").unwrap_or_else(|| json!({}));
            self.publish_event(&map_pipeline_event_name(&tag), data);
        }
    }

    pub fn publish_event(&self, event: &str, data: Value) {
        let _ = self.event_tx.send(RpcEvent::new(event, data));
    }

    pub fn devices_lock(&self) -> Arc<tokio::sync::Mutex<()>> {
        Arc::clone(&self.devices_lock)
    }

    #[cfg(test)]
    pub async fn set_pipeline_handle(&self, handle: ActivePipelineHandle) {
        if let Ok(mut guard) = self.state.write() {
            guard.pipeline_handle = Some(handle);
        }
    }

    #[cfg(test)]
    pub fn set_config_apply_inline_timeout_ms(&self, ms: u64) {
        self.config_apply_inline_timeout_ms
            .store(ms, Ordering::SeqCst);
    }

    /// Boots the voice pipeline using the latest `ControlState` under `reload_mutex`.
    /// Returns `Ok(None)` if a pipeline is already running or required assets are missing.
    pub async fn boot_initial_pipeline(&self) -> Result<Option<(String, String)>> {
        let reload_guard = self.reload_mutex.lock().await;
        let (cfg, stored_secrets, current_handle) = {
            let guard = self
                .state
                .read()
                .expect("control plane state lock poisoned");
            (
                guard.cfg.clone(),
                guard.secrets.clone(),
                guard.pipeline_handle.clone(),
            )
        };
        if current_handle.is_some() {
            return Ok(None);
        }
        if !missing_assets_for_config(&cfg, &self.data_dir).is_empty() {
            return Ok(None);
        }
        let effective = effective_secrets_from(&stored_secrets);
        apply_pipeline_reload_shared(
            PipelineReloadArgs {
                starter: &self.pipeline_starter,
                state: &self.state,
                assets_paths: &self.assets_paths,
                cfg: &cfg,
                secrets: &effective,
                current: None,
                speech_changed: false,
                backend_changed: false,
            },
            &reload_guard,
        )
        .await?;
        Ok(Some((
            cfg.effective_speech_mode().to_string(),
            cfg.coordinator.harness.clone(),
        )))
    }

    fn snapshot_state(
        &self,
    ) -> (
        AppConfig,
        HashMap<String, String>,
        HashMap<String, u64>,
        Option<ActivePipelineHandle>,
    ) {
        let guard = self
            .state
            .read()
            .expect("control plane state lock poisoned");
        (
            guard.cfg.clone(),
            guard.secrets.clone(),
            guard.key_validated_at.clone(),
            guard.pipeline_handle.clone(),
        )
    }

    fn key_status_entries(
        &self,
        stored_secrets: &HashMap<String, String>,
        validated_at: &HashMap<String, u64>,
    ) -> Vec<Value> {
        PROVIDERS
            .iter()
            .map(|spec| {
                let env_val = std::env::var(spec.env_key)
                    .ok()
                    .filter(|s| !s.trim().is_empty());
                let file_val = stored_secrets
                    .get(spec.env_key)
                    .filter(|s| !s.trim().is_empty())
                    .cloned();
                let (configured, source, masked_hint) = if let Some(v) = env_val {
                    (true, "env", Some(mask_api_key(&v)))
                } else if let Some(v) = file_val {
                    (true, "secrets_file", Some(mask_api_key(&v)))
                } else {
                    (false, "none", None)
                };
                json!({
                    "provider": spec.id,
                    "env_key": spec.env_key,
                    "configured": configured,
                    "source": source,
                    "masked_hint": masked_hint,
                    "validated_at_unix": validated_at.get(spec.env_key).copied(),
                })
            })
            .collect()
    }

    async fn ensure_t3_token_and_probe(
        &self,
        cfg: &AppConfig,
        secrets: &HashMap<String, String>,
    ) -> (String, bool, Option<Value>) {
        let t3_cfg = cfg.backends.iter().find(|b| b.id == "t3code");
        let t3_url = t3_cfg
            .map(|b| b.url.clone())
            .unwrap_or_else(|| "http://127.0.0.1:3773".to_string());
        let token_env = t3_cfg
            .and_then(|b| b.token_env.as_deref())
            .unwrap_or("PACE_T3_TOKEN");
        let t3_token = t3_cfg
            .and_then(|b| resolve_secret(token_env, b.token.as_deref(), secrets))
            .or_else(|| resolve_secret("PACE_T3_TOKEN", None, secrets));

        let probe_res = tokio::time::timeout(
            Duration::from_millis(1500),
            probe_server_config(&t3_url, t3_token.as_deref()),
        )
        .await;

        match probe_res {
            Ok(Ok(server_cfg)) => return (t3_url, true, Some(server_cfg)),
            Ok(Err(ref err))
                if t3_token.is_none()
                    && is_t3_auth_error(err)
                    && is_loopback_url(&t3_url)
                    && token_env == "PACE_T3_TOKEN" =>
            {
                let _issue_guard = self.t3_token_issue_mutex.lock().await;
                let existing = {
                    let guard = self
                        .state
                        .read()
                        .expect("control plane state lock poisoned");
                    guard.secrets.get("PACE_T3_TOKEN").cloned()
                };
                let candidate_token = if let Some(tok) = existing.filter(|s| !s.is_empty()) {
                    Some(tok)
                } else {
                    let cli_path = t3_cfg.and_then(|b| b.cli_path.clone());
                    let issued = tokio::time::timeout(
                        Duration::from_secs(4),
                        tokio::task::spawn_blocking(move || {
                            issue_local_t3_token(cli_path.as_deref())
                        }),
                    )
                    .await;
                    match issued {
                        Ok(Ok(Ok(tok))) => {
                            let persisted = {
                                let _mut_guard = self.mutation_mutex.lock().await;
                                let mut updated_secrets = {
                                    let guard = self
                                        .state
                                        .read()
                                        .expect("control plane state lock poisoned");
                                    guard.secrets.clone()
                                };
                                updated_secrets.insert("PACE_T3_TOKEN".to_string(), tok.clone());
                                if write_secrets_0600(&self.secrets_path, &updated_secrets).is_ok()
                                {
                                    let mut guard = self
                                        .state
                                        .write()
                                        .expect("control plane state lock poisoned");
                                    guard.secrets = updated_secrets;
                                    guard
                                        .key_validated_at
                                        .insert("PACE_T3_TOKEN".to_string(), now_unix_secs());
                                    true
                                } else {
                                    false
                                }
                            };
                            if persisted {
                                self.publish_event(
                                    "keys.updated",
                                    json!({
                                        "provider": "t3code",
                                        "env_key": "PACE_T3_TOKEN",
                                        "configured": true,
                                        "masked_hint": mask_api_key(&tok),
                                        "validation_status": "verified",
                                    }),
                                );
                            }
                            Some(tok)
                        }
                        _ => None,
                    }
                };

                if let Some(tok) = candidate_token
                    && let Ok(Ok(server_cfg)) = tokio::time::timeout(
                        Duration::from_millis(1500),
                        probe_server_config(&t3_url, Some(&tok)),
                    )
                    .await
                {
                    return (t3_url, true, Some(server_cfg));
                }
            }
            _ => {}
        }

        (t3_url, false, None)
    }

    async fn probe_harnesses_with_t3_config(
        &self,
        cfg: &AppConfig,
        secrets: &HashMap<String, String>,
    ) -> (Vec<Value>, Option<Value>) {
        let (t3_url, t3_reachable, t3_server_cfg) =
            self.ensure_t3_token_and_probe(cfg, secrets).await;

        let mut out = vec![json!({
            "id": "t3code",
            "available": t3_reachable,
            "url": t3_url,
        })];

        for harness in ["claude", "codex", "opencode"] {
            let bin = default_binary_for_harness(harness).and_then(resolve_binary_on_path);
            out.push(json!({
                "id": harness,
                "available": bin.is_some(),
                "binary": bin.map(|p| p.to_string_lossy().into_owned()),
            }));
        }

        let custom_bin = cfg
            .coordinator
            .command
            .as_deref()
            .and_then(resolve_binary_on_path);
        out.push(json!({
            "id": "custom-cli",
            "available": true,
            "binary": custom_bin.map(|p| p.to_string_lossy().into_owned()),
        }));

        (out, t3_server_cfg)
    }

    fn voiceprint_summary(&self, cfg: &AppConfig) -> Value {
        let vp_path = cfg.effective_voiceprint_path();
        let store = VoiceprintStore::load(&vp_path).unwrap_or_default();
        let profiles = voiceprint_profiles_json(&store);
        let active_profile = store.active_voiceprint().map(|p| p.name.clone());
        json!({
            "enrolled": !profiles.is_empty(),
            "active_profile": active_profile,
            "path": vp_path.to_string_lossy(),
            "profiles": profiles,
        })
    }

    async fn handle_host_get_snapshot(&self, req_id: String) -> RpcResponse {
        let (cfg, secrets, _, _) = self.snapshot_state();
        let (harnesses, _) = self.probe_harnesses_with_t3_config(&cfg, &secrets).await;
        let (cfg, secrets, validated_at, handle) = self.snapshot_state();
        let setup_pending = handle.is_none();
        let onboarding_complete = self.config_path.is_file() && !setup_pending;
        let keys = self.key_status_entries(&secrets, &validated_at);
        let voiceprint = self.voiceprint_summary(&cfg);
        let assets = asset_readiness_snapshot(&self.data_dir);
        let pending_approvals: Vec<Value> = match handle {
            Some(h) => h
                .backend
                .pending_approvals()
                .await
                .into_iter()
                .map(serialize_approval)
                .collect(),
            None => Vec::new(),
        };

        RpcResponse::ok(
            req_id,
            json!({
                "version": env!("CARGO_PKG_VERSION"),
                "host_name": self.host_name,
                "host_endpoint_id": self.host_endpoint_id,
                "arch": std::env::consts::ARCH,
                "cpu_avx2": detect_cpu_avx2(),
                "onboarding_complete": onboarding_complete,
                "setup_pending": setup_pending,
                "active_config": redacted_config(&cfg),
                "keys": keys,
                "voiceprint": voiceprint,
                "assets": assets,
                "harnesses": harnesses,
                "pending_approvals": pending_approvals,
            }),
        )
    }

    async fn handle_devices_list(&self, caller_device_id: &str, req_id: String) -> RpcResponse {
        let registry = {
            let _guard = self.devices_lock.lock().await;
            match DeviceRegistry::load(&self.devices_path) {
                Ok(r) => r,
                Err(e) => return RpcResponse::err(req_id, "INTERNAL_ERROR", e.to_string()),
            }
        };
        let devices: Vec<Value> = registry
            .active_devices()
            .into_iter()
            .map(|d| {
                json!({
                    "device_id": d.device_id,
                    "name": d.name,
                    "platform": d.platform,
                    "paired_at_unix": d.paired_at_unix,
                    "last_seen_unix": d.last_seen_unix,
                    "is_current": d.device_id == caller_device_id,
                })
            })
            .collect();
        RpcResponse::ok(req_id, json!({ "devices": devices }))
    }

    async fn handle_devices_revoke(&self, req_id: String, params: Value) -> RpcResponse {
        let Some(target_id) = params
            .get("device_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
        else {
            return RpcResponse::err(req_id, "INVALID_PARAMS", "Missing required 'device_id'");
        };

        let revoked = {
            let _guard = self.devices_lock.lock().await;
            let mut registry = match DeviceRegistry::load(&self.devices_path) {
                Ok(r) => r,
                Err(e) => return RpcResponse::err(req_id, "INTERNAL_ERROR", e.to_string()),
            };
            if !registry.revoke(&target_id) {
                false
            } else if let Err(e) = registry.save_0600(&self.devices_path) {
                return RpcResponse::err(req_id, "INTERNAL_ERROR", e.to_string());
            } else {
                true
            }
        };
        if !revoked {
            return RpcResponse::err(
                req_id,
                "NOT_FOUND",
                format!("Active device '{target_id}' not found"),
            );
        }
        let _ = self.revoke_tx.send(target_id.clone());
        self.publish_event("devices.revoked", json!({ "device_id": target_id }));
        RpcResponse::ok(
            req_id,
            json!({
                "revoked": true,
                "device_id": target_id,
            }),
        )
    }

    async fn handle_keys_list(&self, req_id: String) -> RpcResponse {
        let (_, secrets, validated_at, _) = self.snapshot_state();
        let keys = self.key_status_entries(&secrets, &validated_at);
        RpcResponse::ok(req_id, json!({ "keys": keys }))
    }

    async fn validate_provider_key(
        &self,
        spec: &ProviderSpec,
        api_key: &str,
    ) -> std::result::Result<&'static str, String> {
        if spec.id == "t3code" {
            let t3_url = {
                let guard = self
                    .state
                    .read()
                    .expect("control plane state lock poisoned");
                guard
                    .cfg
                    .backends
                    .iter()
                    .find(|b| b.id == "t3code")
                    .map(|b| b.url.clone())
                    .unwrap_or_else(|| "http://127.0.0.1:3773".to_string())
            };
            return match tokio::time::timeout(
                Duration::from_secs(3),
                probe_ws_handshake(&t3_url, Some(api_key)),
            )
            .await
            {
                Ok(Ok(())) => Ok("verified"),
                Ok(Err(err)) if is_t3_auth_error(&err) => Err(format!(
                    "T3 Code rejected token at {t3_url}; issue one with `t3 auth session issue`"
                )),
                Ok(Err(_)) | Err(_) => Err(format!(
                    "Could not reach T3 Code at {t3_url} to verify token"
                )),
            };
        }

        let base = self
            .validation_base_urls
            .get(spec.id)
            .map(String::as_str)
            .unwrap_or(spec.default_base_url)
            .trim_end_matches('/');

        let req = match spec.validation {
            KeyValidationMode::UnverifiedSaved => return Ok("unverified_saved"),
            KeyValidationMode::BearerGet(path) => {
                self.http.get(format!("{base}{path}")).bearer_auth(api_key)
            }
            KeyValidationMode::TokenGet(path) => self
                .http
                .get(format!("{base}{path}"))
                .header("Authorization", format!("Token {api_key}")),
            KeyValidationMode::AnthropicGet(path) => self
                .http
                .get(format!("{base}{path}"))
                .header("x-api-key", api_key)
                .header("anthropic-version", "2023-06-01"),
        };

        let resp = req
            .timeout(Duration::from_secs(5))
            .send()
            .await
            .map_err(|_| format!("Network error validating key with provider '{}'", spec.id))?;

        let status = resp.status();
        if status.is_success() {
            Ok("verified")
        } else if status.as_u16() == 401 || status.as_u16() == 403 {
            Err(format!(
                "Provider '{}' rejected API key (HTTP {})",
                spec.id,
                status.as_u16()
            ))
        } else {
            Err(format!(
                "Provider '{}' key validation failed (HTTP {})",
                spec.id,
                status.as_u16()
            ))
        }
    }

    async fn handle_keys_set(&self, req_id: String, params: Value) -> RpcResponse {
        let Some(api_key) = params
            .get("api_key")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
        else {
            return RpcResponse::err(req_id, "INVALID_PARAMS", "Missing non-empty 'api_key'");
        };

        let raw_provider = params
            .get("provider")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("auto");
        let spec = if raw_provider.is_empty() || raw_provider.eq_ignore_ascii_case("auto") {
            match auto_detect_provider(&api_key) {
                Some(s) => s,
                None => {
                    return RpcResponse::err(
                        req_id,
                        "INVALID_PROVIDER",
                        "Could not auto-detect provider from key prefix; specify 'provider' explicitly",
                    );
                }
            }
        } else {
            match lookup_provider(raw_provider) {
                Some(s) => s,
                None => {
                    return RpcResponse::err(
                        req_id,
                        "INVALID_PROVIDER",
                        format!("Unsupported provider '{raw_provider}'"),
                    );
                }
            }
        };

        let should_validate = params
            .get("validate")
            .and_then(Value::as_bool)
            .unwrap_or(true);

        let validation_status = if should_validate {
            match self.validate_provider_key(spec, &api_key).await {
                Ok(status) => status,
                Err(msg) => return RpcResponse::err(req_id, "INVALID_KEY", msg),
            }
        } else {
            "unverified_saved"
        };

        let (cfg, updated_secrets) = {
            let _mut_guard = self.mutation_mutex.lock().await;
            let (cfg, mut updated_secrets, _, _) = self.snapshot_state();
            updated_secrets.insert(spec.env_key.to_string(), api_key.clone());
            if let Err(e) = write_secrets_0600(&self.secrets_path, &updated_secrets) {
                return RpcResponse::err(req_id, "INTERNAL_ERROR", e.to_string());
            }

            let validated_unix = (validation_status == "verified").then(now_unix_secs);
            {
                let mut guard = self
                    .state
                    .write()
                    .expect("control plane state lock poisoned");
                guard.secrets = updated_secrets.clone();
                if let Some(ts) = validated_unix {
                    guard.key_validated_at.insert(spec.env_key.to_string(), ts);
                }
            }
            (cfg, updated_secrets)
        };

        let masked_hint = mask_api_key(&api_key);
        let effective = effective_secrets_from(&updated_secrets);
        let readiness = asset_readiness_snapshot(&self.data_dir);
        let recommended = recommended_defaults(&cfg, &effective, &readiness);

        self.publish_event(
            "keys.updated",
            json!({
                "provider": spec.id,
                "env_key": spec.env_key,
                "configured": true,
                "masked_hint": masked_hint,
                "validation_status": validation_status,
            }),
        );

        RpcResponse::ok(
            req_id,
            json!({
                "valid": true,
                "validation_status": validation_status,
                "masked_hint": masked_hint,
                "provider": spec.id,
                "env_key": spec.env_key,
                "recommended_defaults": recommended,
            }),
        )
    }

    async fn handle_keys_delete(&self, req_id: String, params: Value) -> RpcResponse {
        let Some(raw_provider) = params
            .get("provider")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            return RpcResponse::err(req_id, "INVALID_PARAMS", "Missing required 'provider'");
        };
        let Some(spec) = lookup_provider(raw_provider) else {
            return RpcResponse::err(
                req_id,
                "INVALID_PROVIDER",
                format!("Unsupported provider '{raw_provider}'"),
            );
        };

        let (cfg, updated_secrets, existed) = {
            let _mut_guard = self.mutation_mutex.lock().await;
            let (cfg, mut updated_secrets, _, _) = self.snapshot_state();
            let existed = updated_secrets.remove(spec.env_key).is_some();
            if let Err(e) = write_secrets_0600(&self.secrets_path, &updated_secrets) {
                return RpcResponse::err(req_id, "INTERNAL_ERROR", e.to_string());
            }
            {
                let mut guard = self
                    .state
                    .write()
                    .expect("control plane state lock poisoned");
                guard.secrets = updated_secrets.clone();
                guard.key_validated_at.remove(spec.env_key);
            }
            (cfg, updated_secrets, existed)
        };

        let effective = effective_secrets_from(&updated_secrets);
        let readiness = asset_readiness_snapshot(&self.data_dir);
        let fallback_defaults = recommended_defaults(&cfg, &effective, &readiness);

        self.publish_event(
            "keys.updated",
            json!({
                "provider": spec.id,
                "env_key": spec.env_key,
                "configured": false,
            }),
        );

        RpcResponse::ok(
            req_id,
            json!({
                "deleted": existed,
                "provider": spec.id,
                "env_key": spec.env_key,
                "fallback_defaults": fallback_defaults,
            }),
        )
    }

    async fn fetch_openrouter_live_models(&self, api_key: &str) -> Option<Vec<Value>> {
        let base = self
            .validation_base_urls
            .get("openrouter")
            .map(String::as_str)
            .unwrap_or(PROD_OPENROUTER_URL)
            .trim_end_matches('/');
        let resp = self
            .http
            .get(format!("{base}/models"))
            .bearer_auth(api_key)
            .timeout(Duration::from_secs(4))
            .send()
            .await
            .ok()?;
        if !resp.status().is_success() {
            return None;
        }
        let body: Value = resp.json().await.ok()?;
        body.get("data").and_then(Value::as_array).cloned()
    }

    async fn handle_models_catalog(&self, req_id: String, params: Value) -> RpcResponse {
        let refresh_live = params
            .get("refresh_live")
            .and_then(Value::as_bool)
            .unwrap_or(false);

        let (cfg, stored_secrets, _, _) = self.snapshot_state();
        let secrets = effective_secrets_from(&stored_secrets);
        let assets = asset_readiness_snapshot(&self.data_dir);
        let recommended = recommended_defaults(&cfg, &secrets, &assets);
        let avx2_fma = detect_cpu_avx2_fma();

        let key_ready = |env_key: &str| has_non_empty(&secrets, env_key);

        let mut stt = vec![
            json!({
                "id": "moonshine-v2-small",
                "provider": "moonshine-v2-small",
                "mode": "local",
                "label": "Moonshine v2 Small INT8",
                "languages": ["en"],
                "installed": assets.moonshine_v2_small,
                "requires_key": Value::Null,
                "key_configured": true,
                "badges": ["Local", "Offline", "$0", "Recommended Local"],
            }),
            json!({
                "id": "parakeet-v2",
                "provider": "parakeet-v2",
                "mode": "local",
                "label": "Parakeet TDT 0.6B v2 INT8",
                "languages": ["en"],
                "installed": assets.parakeet_v2,
                "requires_key": Value::Null,
                "key_configured": true,
                "badges": ["Local", "Offline", "High Accuracy"],
            }),
            json!({
                "id": "cohere-nano",
                "provider": "cohere-nano",
                "mode": "local",
                "label": "Cohere Transcribe 2.0 Nano INT8",
                "languages": ["en"],
                "installed": assets.cohere_nano,
                "requires_key": Value::Null,
                "key_configured": true,
                "badges": ["Local", "Offline", "Compact"],
            }),
            json!({
                "id": "moonshine-tiny",
                "provider": "moonshine-tiny",
                "mode": "local",
                "label": "Moonshine Tiny INT8",
                "languages": ["en"],
                "installed": assets.moonshine_tiny,
                "requires_key": Value::Null,
                "key_configured": true,
                "badges": ["Local", "Offline", "Lightweight"],
            }),
            json!({
                "id": "t3-audio-cpp",
                "provider": "t3-audio-cpp",
                "mode": "local",
                "label": "T3 Audio.cpp Local STT",
                "languages": ["en"],
                "installed": Value::Null,
                "requires_key": Value::Null,
                "key_configured": true,
                "badges": ["Local", "T3 Sidecar"],
            }),
            json!({
                "id": "deepgram/nova-3",
                "provider": "openrouter",
                "mode": "cloud",
                "label": "Deepgram Nova-3 (OpenRouter)",
                "languages": ["en-IN", "en"],
                "installed": Value::Null,
                "requires_key": stt_api_key_env("openrouter"),
                "key_configured": key_ready("OPENROUTER_API_KEY"),
                "badges": ["Cloud", "Recommended", "en-IN"],
            }),
            json!({
                "id": "openai/whisper-large-v3-turbo",
                "provider": "openrouter",
                "mode": "cloud",
                "label": "Whisper Large v3 Turbo (OpenRouter)",
                "languages": ["en", "en-IN"],
                "installed": Value::Null,
                "requires_key": stt_api_key_env("openrouter"),
                "key_configured": key_ready("OPENROUTER_API_KEY"),
                "badges": ["Cloud", "Ultra-Low-Cost"],
            }),
            json!({
                "id": "nova-3",
                "provider": "deepgram",
                "mode": "cloud",
                "label": "Deepgram Nova-3",
                "languages": ["en-IN", "en"],
                "installed": Value::Null,
                "requires_key": stt_api_key_env("deepgram"),
                "key_configured": key_ready("DEEPGRAM_API_KEY"),
                "badges": ["Cloud", "en-IN", "Low Latency"],
            }),
            json!({
                "id": "flux-general-en",
                "provider": "deepgram",
                "mode": "cloud",
                "label": "Deepgram Flux General EN",
                "languages": ["en"],
                "installed": Value::Null,
                "requires_key": stt_api_key_env("deepgram"),
                "key_configured": key_ready("DEEPGRAM_API_KEY"),
                "badges": ["Cloud", "Streaming"],
            }),
            json!({
                "id": "whisper-large-v3-turbo",
                "provider": "groq",
                "mode": "cloud",
                "label": "Groq Whisper Large v3 Turbo",
                "languages": ["en"],
                "installed": Value::Null,
                "requires_key": stt_api_key_env("groq"),
                "key_configured": key_ready("GROQ_API_KEY"),
                "badges": ["Cloud", "Fast", "Low Cost"],
            }),
            json!({
                "id": "whisper-large-v3",
                "provider": "groq",
                "mode": "cloud",
                "label": "Groq Whisper Large v3",
                "languages": ["en"],
                "installed": Value::Null,
                "requires_key": stt_api_key_env("groq"),
                "key_configured": key_ready("GROQ_API_KEY"),
                "badges": ["Cloud", "High Accuracy"],
            }),
            json!({
                "id": "gpt-4o-mini-transcribe",
                "provider": "openai",
                "mode": "cloud",
                "label": "OpenAI GPT-4o Mini Transcribe",
                "languages": ["en"],
                "installed": Value::Null,
                "requires_key": stt_api_key_env("openai"),
                "key_configured": key_ready("OPENAI_API_KEY"),
                "badges": ["Cloud"],
            }),
            json!({
                "id": "voxtral-mini-transcribe-3.1",
                "provider": "mistral",
                "mode": "cloud",
                "label": "Mistral Voxtral Mini Transcribe 3.1",
                "languages": ["en"],
                "installed": Value::Null,
                "requires_key": stt_api_key_env("mistral"),
                "key_configured": key_ready("MISTRAL_API_KEY"),
                "badges": ["Cloud"],
            }),
            json!({
                "id": "mimo-v2.6-flash",
                "provider": "opencode-go",
                "mode": "cloud",
                "label": "OpenCode Go MiMo v2.6 Flash",
                "languages": ["en"],
                "installed": Value::Null,
                "requires_key": stt_api_key_env("opencode-go"),
                "key_configured": key_ready("OPENCODE_API_KEY"),
                "badges": ["Cloud"],
            }),
        ];

        let tts = vec![
            json!({
                "id": "pocket",
                "provider": "pocket",
                "mode": "local",
                "label": "Kyutai Pocket TTS 100M wer_rl",
                "voices": ["michael", "eve"],
                "installed": assets.pocket_tts,
                "requires_key": Value::Null,
                "key_configured": true,
                "badges": ["Local", "Offline", "$0", "Recommended"],
            }),
            json!({
                "id": "phonon",
                "provider": "phonon",
                "mode": "local",
                "label": "Gradium Phonon 31M Q8",
                "voices": ["Easton", "Zoey"],
                "installed": assets.phonon_31m,
                "supported_on_host": avx2_fma,
                "requires_key": Value::Null,
                "key_configured": true,
                "badges": ["Local", "Offline", "AVX2+FMA", "Fast"],
            }),
            json!({
                "id": "t3-audio-cpp",
                "provider": "t3-audio-cpp",
                "mode": "local",
                "label": "T3 Audio.cpp Local TTS",
                "voices": [],
                "installed": Value::Null,
                "requires_key": Value::Null,
                "key_configured": true,
                "badges": ["Local", "T3 Sidecar"],
            }),
            json!({
                "id": "inworld-tts-2-flash",
                "provider": "inworld-ws",
                "mode": "cloud",
                "label": "Inworld TTS-2 Flash WS",
                "voices": ["Dennis"],
                "installed": Value::Null,
                "requires_key": tts_api_key_env("inworld-ws"),
                "key_configured": key_ready("INWORLD_API_KEY"),
                "badges": ["Cloud", "Streaming WS", "Low Latency"],
            }),
            json!({
                "id": "aura-2-arcas-en",
                "provider": "deepgram-ws",
                "mode": "cloud",
                "label": "Deepgram Aura-2 Arcas",
                "voices": ["aura-2-arcas-en"],
                "installed": Value::Null,
                "requires_key": tts_api_key_env("deepgram-ws"),
                "key_configured": key_ready("DEEPGRAM_API_KEY"),
                "badges": ["Cloud", "Streaming WS"],
            }),
            json!({
                "id": "inworld/inworld-tts-2-flash",
                "provider": "openrouter",
                "mode": "cloud",
                "label": "Inworld TTS-2 Flash (OpenRouter)",
                "voices": ["Dennis"],
                "installed": Value::Null,
                "requires_key": tts_api_key_env("openrouter"),
                "key_configured": key_ready("OPENROUTER_API_KEY"),
                "badges": ["Cloud", "OpenRouter"],
            }),
            json!({
                "id": "s3-pro",
                "provider": "fish",
                "mode": "cloud",
                "label": "Fish Audio S3 Pro",
                "voices": [],
                "installed": Value::Null,
                "requires_key": tts_api_key_env("fish"),
                "key_configured": key_ready("FISH_API_KEY"),
                "badges": ["Cloud", "Expressive"],
            }),
            json!({
                "id": "gpt-4o-mini-tts",
                "provider": "openai",
                "mode": "cloud",
                "label": "OpenAI GPT-4o Mini TTS",
                "voices": ["alloy"],
                "installed": Value::Null,
                "requires_key": tts_api_key_env("openai"),
                "key_configured": key_ready("OPENAI_API_KEY"),
                "badges": ["Cloud"],
            }),
        ];

        let mut ddsd = vec![
            json!({
                "id": "openai/gpt-oss-20b",
                "provider": "openrouter",
                "label": "GPT-OSS 20B (OpenRouter)",
                "requires_key": "OPENROUTER_API_KEY",
                "key_configured": key_ready("OPENROUTER_API_KEY"),
                "badges": ["Recommended", "Fast", "DDSD"],
            }),
            json!({
                "id": "nvidia/nemotron-3.5-lightning",
                "provider": "openrouter",
                "label": "Nemotron 3.5 Lightning (OpenRouter)",
                "requires_key": "OPENROUTER_API_KEY",
                "key_configured": key_ready("OPENROUTER_API_KEY"),
                "badges": ["Fallback", "Fast", "DDSD"],
            }),
        ];

        let (harnesses, t3_server_cfg) = self.probe_harnesses_with_t3_config(&cfg, &secrets).await;
        let live_t3_models = t3_server_cfg
            .as_ref()
            .map(|sc| extract_catalog_models(sc, cfg.coordinator.model_selection.as_ref()))
            .unwrap_or_default();
        let mut live_agent_models: Vec<Value> = Vec::new();
        let mut live_refreshed = false;

        if refresh_live
            && let Some(or_key) = secrets.get("OPENROUTER_API_KEY").filter(|s| !s.is_empty())
            && let Some(models) = self.fetch_openrouter_live_models(or_key).await
        {
            live_refreshed = true;
            let mut seen_stt: HashSet<String> = stt
                .iter()
                .filter_map(|v| v.get("id").and_then(Value::as_str).map(str::to_string))
                .collect();
            let mut seen_ddsd: HashSet<String> = ddsd
                .iter()
                .filter_map(|v| v.get("id").and_then(Value::as_str).map(str::to_string))
                .collect();
            let mut extra_stt = 0usize;
            let mut extra_chat = 0usize;

            for m in models {
                let Some(id) = m.get("id").and_then(Value::as_str).map(str::trim) else {
                    continue;
                };
                if id.is_empty() {
                    continue;
                }
                let name = m.get("name").and_then(Value::as_str).unwrap_or(id);
                let input_mods = m
                    .pointer("/architecture/input_modalities")
                    .and_then(Value::as_array);
                let has_audio_in = input_mods
                    .is_some_and(|arr| arr.iter().any(|x| x.as_str() == Some("audio")))
                    || id.contains("whisper")
                    || id.contains("transcribe")
                    || id.contains("nova");

                if has_audio_in && extra_stt < 12 && seen_stt.insert(id.to_string()) {
                    stt.push(json!({
                        "id": id,
                        "provider": "openrouter",
                        "mode": "cloud",
                        "label": name,
                        "languages": ["en"],
                        "installed": Value::Null,
                        "requires_key": "OPENROUTER_API_KEY",
                        "key_configured": true,
                        "badges": ["Cloud", "Live", "OpenRouter"],
                    }));
                    extra_stt += 1;
                } else if extra_chat < 15 && seen_ddsd.insert(id.to_string()) {
                    live_agent_models.push(json!({
                        "id": id,
                        "label": name,
                        "badges": ["Live", "OpenRouter"],
                    }));
                    if id.contains("mini") || id.contains("flash") || id.contains("lightning") {
                        ddsd.push(json!({
                            "id": id,
                            "provider": "openrouter",
                            "label": name,
                            "requires_key": "OPENROUTER_API_KEY",
                            "key_configured": true,
                            "badges": ["Live", "OpenRouter"],
                        }));
                    }
                    extra_chat += 1;
                }
            }
        }

        let agent: Vec<Value> = harnesses
            .into_iter()
            .map(|h| {
                let id = h
                    .get("id")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                let available = h.get("available").and_then(Value::as_bool).unwrap_or(false);
                let (label, badges, mut models) = match id.as_str() {
                    "t3code" => {
                        let fallback_models = vec![
                            json!({
                                "id": "gemini-4-neon",
                                "label": "Gemini Neon",
                                "provider_instance_id": "antigravity",
                                "provider_label": "Antigravity",
                                "badges": ["Antigravity", "Recommended"],
                                "reasoning_option": {
                                    "id": "thought_level",
                                    "label": "Thinking Level",
                                    "default_value": "high",
                                    "values": [
                                        { "id": "low", "label": "Low" },
                                        { "id": "medium", "label": "Medium" },
                                        { "id": "high", "label": "High" },
                                        { "id": "xhigh", "label": "Extra" }
                                    ]
                                }
                            }),
                            json!({
                                "id": "claude-sonnet-4-6",
                                "label": "Claude Sonnet 4.6",
                                "provider_instance_id": "claudeAgent",
                                "provider_label": "Claude",
                                "badges": ["Claude"]
                            }),
                            json!({
                                "id": "gpt-5.3-codex",
                                "label": "GPT-5.3 Codex",
                                "provider_instance_id": "codex",
                                "provider_label": "Codex",
                                "badges": ["Codex"]
                            }),
                        ];
                        (
                            "T3 Code",
                            vec!["Coordinator", "Voice Approvals"],
                            if live_t3_models.is_empty() {
                                fallback_models
                            } else {
                                live_t3_models.clone()
                            },
                        )
                    }
                    "claude" => (
                        "Claude Code CLI",
                        vec!["CLI Harness"],
                        vec![
                            json!({ "id": "sonnet", "label": "Claude Sonnet", "badges": ["Recommended"] }),
                            json!({ "id": "opus", "label": "Claude Opus", "badges": ["Deep Reasoning"] }),
                            json!({ "id": "haiku", "label": "Claude Haiku", "badges": ["Fast"] }),
                        ],
                    ),
                    "codex" => (
                        "Codex CLI",
                        vec!["CLI Harness"],
                        vec![
                            json!({ "id": "gpt-5.3-codex", "label": "GPT-5.3 Codex", "badges": ["Recommended"] }),
                            json!({ "id": "gpt-5.4-mini", "label": "GPT-5.4 Mini", "badges": ["Fast"] }),
                        ],
                    ),
                    "opencode" => (
                        "OpenCode CLI",
                        vec!["CLI Harness", "Multi-Provider"],
                        vec![
                            json!({ "id": "openrouter/anthropic/claude-sonnet-4", "label": "Claude Sonnet 4 (OpenRouter)", "badges": ["OpenRouter"] }),
                            json!({ "id": "openrouter/openai/gpt-5", "label": "GPT-5 (OpenRouter)", "badges": ["OpenRouter"] }),
                        ],
                    ),
                    _ => ("Custom CLI", vec!["Custom"], vec![]),
                };
                if id == "opencode" && !live_agent_models.is_empty() {
                    models.extend(live_agent_models.clone());
                }
                let mut entry = json!({
                    "id": id,
                    "label": label,
                    "available": available,
                    "badges": badges,
                    "models": models,
                });
                if let Some(bin) = h.get("binary") {
                    entry["binary"] = bin.clone();
                }
                if let Some(url) = h.get("url") {
                    entry["url"] = url.clone();
                }
                entry
            })
            .collect();

        RpcResponse::ok(
            req_id,
            json!({
                "recommended": recommended,
                "live_refreshed": live_refreshed,
                "stt": stt,
                "tts": tts,
                "ddsd": ddsd,
                "agent": agent,
            }),
        )
    }

    async fn handle_workspaces_browse(&self, req_id: String, params: Value) -> RpcResponse {
        let target = match params.get("path") {
            None | Some(Value::Null) => resolve_home_dir(),
            Some(Value::String(raw)) => {
                if raw.contains('\0') {
                    return RpcResponse::err(
                        req_id,
                        "INVALID_PATH",
                        "Workspace path must not contain NUL bytes",
                    );
                }
                let trimmed = raw.trim();
                if trimmed.is_empty() {
                    resolve_home_dir()
                } else {
                    expand_tilde(Path::new(trimmed))
                }
            }
            Some(_) => {
                return RpcResponse::err(req_id, "INVALID_PATH", "'path' must be a string");
            }
        };

        let meta = match fs::metadata(&target) {
            Ok(m) => m,
            Err(_) => {
                return RpcResponse::err(
                    req_id,
                    "INVALID_PATH",
                    format!("Directory does not exist: {}", target.display()),
                );
            }
        };
        if !meta.is_dir() {
            return RpcResponse::err(
                req_id,
                "INVALID_PATH",
                format!("Path is not a directory: {}", target.display()),
            );
        }

        let cwd = fs::canonicalize(&target).unwrap_or(target);
        let read_dir = match fs::read_dir(&cwd) {
            Ok(rd) => rd,
            Err(e) => {
                return RpcResponse::err(
                    req_id,
                    "INVALID_PATH",
                    format!("Failed to read directory {}: {e}", cwd.display()),
                );
            }
        };

        let mut dirs: Vec<(String, PathBuf, bool)> = Vec::new();
        for entry in read_dir.flatten() {
            let path = entry.path();
            if !path.is_dir() {
                continue;
            }
            let name = entry.file_name().to_string_lossy().into_owned();
            let is_git_repo = path.join(".git").exists();
            dirs.push((name, path, is_git_repo));
        }

        dirs.sort_by(|a, b| {
            a.0.to_ascii_lowercase()
                .cmp(&b.0.to_ascii_lowercase())
                .then_with(|| a.0.cmp(&b.0))
        });

        let truncated = dirs.len() > MAX_BROWSE_ENTRIES;
        dirs.truncate(MAX_BROWSE_ENTRIES);

        let entries: Vec<Value> = dirs
            .into_iter()
            .map(|(name, path, is_git_repo)| {
                json!({
                    "name": name,
                    "path": path.to_string_lossy(),
                    "is_git_repo": is_git_repo,
                })
            })
            .collect();

        RpcResponse::ok(
            req_id,
            json!({
                "cwd": cwd.to_string_lossy(),
                "entries": entries,
                "truncated": truncated,
            }),
        )
    }

    async fn handle_config_apply(&self, req_id: String, params: Value) -> RpcResponse {
        let Some(patch) = params.as_object() else {
            return RpcResponse::err(
                req_id,
                "INVALID_CONFIG",
                "config.apply params must be a JSON object",
            );
        };

        let mut_guard = self.mutation_mutex.lock().await;
        let (mut candidate, _, _, _) = self.snapshot_state();
        let mut speech_changed = false;
        let mut backend_changed = false;

        if let Some(sb) = patch.get("speech_backend").and_then(Value::as_str) {
            candidate.speech.backend = sb.trim().to_string();
            speech_changed = true;
        }

        if let Some(stt_val) = patch.get("stt") {
            let Some(stt_obj) = stt_val.as_object() else {
                return RpcResponse::err(req_id, "INVALID_CONFIG", "'stt' must be an object");
            };
            if let Some(m) = stt_obj.get("mode").and_then(Value::as_str) {
                candidate.speech.stt.mode = m.trim().to_string();
            }
            if let Some(p) = stt_obj.get("provider").and_then(Value::as_str) {
                candidate.speech.stt.provider = p.trim().to_string();
            }
            if let Some(model) = parse_optional_nullable_string(stt_obj, "model") {
                candidate.speech.stt.model = model;
            }
            if let Some(lang) = parse_optional_nullable_string(stt_obj, "language") {
                candidate.speech.stt.language = lang;
            }
            if let Some(ep) = parse_optional_nullable_string(stt_obj, "endpoint") {
                candidate.speech.stt.endpoint = ep;
            }
            if let Some(hw) = stt_obj.get("hotwords_enabled") {
                if hw.is_null() {
                    candidate.speech.stt.hotwords_enabled = None;
                } else if let Some(b) = hw.as_bool() {
                    candidate.speech.stt.hotwords_enabled = Some(b);
                } else {
                    return RpcResponse::err(
                        req_id,
                        "INVALID_CONFIG",
                        "'stt.hotwords_enabled' must be boolean or null",
                    );
                }
            }
            speech_changed = true;
        }

        if let Some(tts_val) = patch.get("tts") {
            let Some(tts_obj) = tts_val.as_object() else {
                return RpcResponse::err(req_id, "INVALID_CONFIG", "'tts' must be an object");
            };
            if let Some(m) = tts_obj.get("mode").and_then(Value::as_str) {
                candidate.speech.tts.mode = m.trim().to_string();
            }
            if let Some(p) = tts_obj.get("provider").and_then(Value::as_str) {
                candidate.speech.tts.provider = p.trim().to_string();
            }
            if let Some(model) = parse_optional_nullable_string(tts_obj, "model") {
                candidate.speech.tts.model = model;
            }
            if let Some(voice) = parse_optional_nullable_string(tts_obj, "voice") {
                candidate.speech.tts.voice = voice;
            }
            if let Some(ep) = parse_optional_nullable_string(tts_obj, "endpoint") {
                candidate.speech.tts.endpoint = ep;
            }
            speech_changed = true;
        }

        if let Some(ddsd_val) = patch.get("ddsd") {
            let Some(ddsd_obj) = ddsd_val.as_object() else {
                return RpcResponse::err(req_id, "INVALID_CONFIG", "'ddsd' must be an object");
            };
            if let Some(enabled) = ddsd_obj.get("enabled") {
                let Some(b) = enabled.as_bool() else {
                    return RpcResponse::err(
                        req_id,
                        "INVALID_CONFIG",
                        "'ddsd.enabled' must be a boolean",
                    );
                };
                candidate.listening.ddsd.enabled = b;
            }
            if let Some(p) = ddsd_obj.get("provider").and_then(Value::as_str) {
                candidate.listening.ddsd.provider = p.trim().to_string();
            }
            if let Some(m) = ddsd_obj.get("model").and_then(Value::as_str) {
                candidate.listening.ddsd.model = m.trim().to_string();
            }
            if let Some(fb) = ddsd_obj.get("fallback_model").and_then(Value::as_str) {
                candidate.listening.ddsd.fallback_model = fb.trim().to_string();
            }
            if let Some(ms) = ddsd_obj.get("timeout_ms") {
                let Some(v) = ms.as_u64() else {
                    return RpcResponse::err(
                        req_id,
                        "INVALID_CONFIG",
                        "'ddsd.timeout_ms' must be an unsigned integer",
                    );
                };
                candidate.listening.ddsd.timeout_ms = v;
            }
            if let Some(ep) = parse_optional_nullable_string(ddsd_obj, "endpoint") {
                candidate.listening.ddsd.endpoint = ep;
            }
            speech_changed = true;
        }

        if let Some(sv_val) = patch.get("speaker_verif") {
            let Some(sv_obj) = sv_val.as_object() else {
                return RpcResponse::err(
                    req_id,
                    "INVALID_CONFIG",
                    "'speaker_verif' must be an object",
                );
            };
            if let Some(enabled) = sv_obj.get("enabled") {
                let Some(b) = enabled.as_bool() else {
                    return RpcResponse::err(
                        req_id,
                        "INVALID_CONFIG",
                        "'speaker_verif.enabled' must be a boolean",
                    );
                };
                candidate.listening.speaker_verif.enabled = b;
            }
            if let Some(min_floor) = sv_obj.get("min_score_floor") {
                let Some(v) = min_floor.as_f64().filter(|n| n.is_finite()) else {
                    return RpcResponse::err(
                        req_id,
                        "INVALID_CONFIG",
                        "'speaker_verif.min_score_floor' must be a finite number",
                    );
                };
                candidate.listening.speaker_verif.min_score_floor = v as f32;
            }
            if let Some(strict_floor) = sv_obj.get("strict_floor") {
                let Some(v) = strict_floor.as_f64().filter(|n| n.is_finite()) else {
                    return RpcResponse::err(
                        req_id,
                        "INVALID_CONFIG",
                        "'speaker_verif.strict_floor' must be a finite number",
                    );
                };
                candidate.listening.speaker_verif.strict_floor = v as f32;
            }
            speech_changed = true;
        }

        if let Some(coord_val) = patch.get("coordinator") {
            let Some(coord_obj) = coord_val.as_object() else {
                return RpcResponse::err(
                    req_id,
                    "INVALID_CONFIG",
                    "'coordinator' must be an object",
                );
            };
            if let Some(h) = coord_obj.get("harness").and_then(Value::as_str) {
                candidate.coordinator.harness = h.trim().to_string();
            }
            if let Some(ws) = parse_optional_nullable_string(coord_obj, "workspace_dir") {
                candidate.coordinator.workspace_dir = ws.map(PathBuf::from);
            }
            if let Some(m) = parse_optional_nullable_string(coord_obj, "model") {
                candidate.coordinator.model = m;
            }
            if let Some(c) = parse_optional_nullable_string(coord_obj, "command") {
                candidate.coordinator.command = c;
            }
            if let Some(args_val) = coord_obj.get("args") {
                let Some(arr) = args_val.as_array() else {
                    return RpcResponse::err(
                        req_id,
                        "INVALID_CONFIG",
                        "'coordinator.args' must be an array of strings",
                    );
                };
                let mut parsed_args = Vec::with_capacity(arr.len());
                for item in arr {
                    let Some(s) = item.as_str() else {
                        return RpcResponse::err(
                            req_id,
                            "INVALID_CONFIG",
                            "'coordinator.args' entries must be strings",
                        );
                    };
                    parsed_args.push(s.to_string());
                }
                candidate.coordinator.args = parsed_args;
            }
            if let Some(tid) = parse_optional_nullable_string(coord_obj, "thread_id") {
                candidate.coordinator.thread_id = tid;
            }
            if let Some(pid) = parse_optional_nullable_string(coord_obj, "project_id") {
                candidate.coordinator.project_id = pid;
            }
            if let Some(title) = coord_obj.get("title").and_then(Value::as_str) {
                let trimmed = title.trim();
                if !trimmed.is_empty() {
                    candidate.coordinator.title = trimmed.to_string();
                }
            }
            if let Some(ms) = coord_obj.get("model_selection") {
                if ms.is_null() {
                    candidate.coordinator.model_selection = None;
                } else if let Some(normalized) = normalize_model_selection(ms) {
                    candidate.coordinator.model_selection = Some(normalized);
                } else {
                    return RpcResponse::err(
                        req_id,
                        "INVALID_CONFIG",
                        "'coordinator.model_selection' must be an object with non-empty 'instanceId' and 'model'",
                    );
                }
            }
            backend_changed = true;
        }

        if let Some(lm_val) = patch.get("listening_mode") {
            let Some(lm_str) = lm_val.as_str() else {
                return RpcResponse::err(
                    req_id,
                    "INVALID_CONFIG",
                    "'listening_mode' must be a string",
                );
            };
            match ListeningMode::from_str(lm_str) {
                Ok(mode) => {
                    candidate.listening.mode = mode;
                    speech_changed = true;
                }
                Err(e) => return RpcResponse::err(req_id, "INVALID_CONFIG", e.to_string()),
            }
        }

        if let Some(ack_val) = patch.get("ack_policy") {
            let Some(ack_str) = ack_val.as_str() else {
                return RpcResponse::err(req_id, "INVALID_CONFIG", "'ack_policy' must be a string");
            };
            match AckPolicy::from_str(ack_str) {
                Ok(policy) => {
                    candidate.ack_policy = policy;
                    speech_changed = true;
                }
                Err(e) => return RpcResponse::err(req_id, "INVALID_CONFIG", e.to_string()),
            }
        }

        if let Some(ap_val) = patch.get("approval_policy") {
            let Some(ap_str) = ap_val.as_str() else {
                return RpcResponse::err(
                    req_id,
                    "INVALID_CONFIG",
                    "'approval_policy' must be a string",
                );
            };
            match ApprovalPolicy::from_str(ap_str) {
                Ok(policy) => {
                    candidate.approval_policy = policy;
                    backend_changed = true;
                }
                Err(e) => return RpcResponse::err(req_id, "INVALID_CONFIG", e.to_string()),
            }
        }

        if let Some(hd_val) = patch.get("host_denoiser") {
            let Some(hd_str) = hd_val.as_str() else {
                return RpcResponse::err(
                    req_id,
                    "INVALID_CONFIG",
                    "'host_denoiser' must be a string",
                );
            };
            match parse_host_denoiser(hd_str) {
                Ok(mode) => {
                    candidate.audio.host_denoiser = mode;
                    speech_changed = true;
                }
                Err(e) => return RpcResponse::err(req_id, "INVALID_CONFIG", e.to_string()),
            }
        }

        if let Err(e) = candidate.validate() {
            return RpcResponse::err(req_id, "INVALID_CONFIG", e.to_string());
        }

        if let Err(e) = write_config_atomic(&self.config_path, &candidate) {
            return RpcResponse::err(req_id, "INTERNAL_ERROR", e.to_string());
        }

        let expected_gen = self.config_generation.fetch_add(1, Ordering::SeqCst) + 1;
        {
            let mut guard = self
                .state
                .write()
                .expect("control plane state lock poisoned");
            guard.cfg = candidate.clone();
        }
        self.cancel_superseded_reload_downloads();

        let safe_cfg = redacted_config(&candidate);
        self.publish_event("config.updated", json!({ "active_config": safe_cfg }));

        let missing = missing_assets_for_config(&candidate, &self.data_dir);
        if !missing.is_empty() {
            let job_id = self.spawn_asset_download_job(
                missing,
                Some(PostDownloadReload {
                    expected_gen,
                    speech_changed,
                    backend_changed,
                }),
            );
            drop(mut_guard);
            return RpcResponse::ok(
                req_id,
                json!({
                    "applied": true,
                    "download_job_id": job_id,
                    "active_config": safe_cfg,
                }),
            );
        }

        // Release mutation_mutex BEFORE awaiting reload_mutex to keep lock ordering acyclic.
        drop(mut_guard);

        let inline_timeout = Duration::from_millis(
            self.config_apply_inline_timeout_ms
                .load(Ordering::SeqCst)
                .max(1),
        );
        let (done_tx, done_rx) = tokio::sync::oneshot::channel::<Result<bool>>();
        let reload_mutex = Arc::clone(&self.reload_mutex);
        let config_generation = Arc::clone(&self.config_generation);
        let state = Arc::clone(&self.state);
        let starter = Arc::clone(&self.pipeline_starter);
        let assets_paths = self.assets_paths.clone();
        let event_tx = self.event_tx.clone();
        let candidate_for_reload = candidate.clone();

        tokio::spawn(async move {
            let outcome: Result<bool> = async {
                let reload_guard = reload_mutex.lock().await;
                if config_generation.load(Ordering::SeqCst) != expected_gen {
                    return Ok(true);
                }
                let (stored_secrets, current_handle) = {
                    let guard = state.read().expect("control plane state lock poisoned");
                    (guard.secrets.clone(), guard.pipeline_handle.clone())
                };
                let effective = effective_secrets_from(&stored_secrets);
                apply_pipeline_reload_shared(
                    PipelineReloadArgs {
                        starter: &starter,
                        state: &state,
                        assets_paths: &assets_paths,
                        cfg: &candidate_for_reload,
                        secrets: &effective,
                        current: current_handle,
                        speech_changed,
                        backend_changed,
                    },
                    &reload_guard,
                )
                .await?;
                Ok(false)
            }
            .await;

            match done_tx.send(outcome) {
                Ok(()) => {}
                Err(Err(e)) => {
                    let _ = event_tx.send(RpcEvent::new(
                        "notice",
                        json!({
                            "title": "Configuration reload failed",
                            "body": e.to_string(),
                        }),
                    ));
                }
                Err(Ok(_)) => {}
            }
        });

        match tokio::time::timeout(inline_timeout, done_rx).await {
            Ok(Ok(Ok(true))) => RpcResponse::ok(
                req_id,
                json!({
                    "applied": true,
                    "superseded": true,
                    "download_job_id": Value::Null,
                    "active_config": safe_cfg,
                }),
            ),
            Ok(Ok(Ok(false))) => RpcResponse::ok(
                req_id,
                json!({
                    "applied": true,
                    "download_job_id": Value::Null,
                    "active_config": safe_cfg,
                }),
            ),
            Ok(Ok(Err(e))) => RpcResponse::err(req_id, "RELOAD_FAILED", e.to_string()),
            Ok(Err(_)) => RpcResponse::err(
                req_id,
                "RELOAD_FAILED",
                "Configuration reload task terminated unexpectedly",
            ),
            Err(_) => RpcResponse::ok(
                req_id,
                json!({
                    "applied": true,
                    "reloading": true,
                    "download_job_id": Value::Null,
                    "active_config": safe_cfg,
                }),
            ),
        }
    }

    fn cancel_superseded_reload_downloads(&self) {
        let mut jobs = self
            .download_jobs
            .lock()
            .expect("download jobs lock poisoned");
        let superseded_ids: Vec<String> = jobs
            .iter()
            .filter(|(_, job)| job.reload_on_finish)
            .map(|(id, _)| id.clone())
            .collect();
        for id in superseded_ids {
            if let Some(job) = jobs.remove(&id) {
                job.cancel.cancel();
            }
        }
    }

    fn spawn_asset_download_job(
        &self,
        specs: Vec<AssetSpec>,
        reload: Option<PostDownloadReload>,
    ) -> String {
        let job_id = format!("dl_{}", Uuid::new_v4().simple());
        let cancel = CancellationToken::new();
        {
            let mut jobs = self
                .download_jobs
                .lock()
                .expect("download jobs lock poisoned");
            jobs.insert(
                job_id.clone(),
                ActiveDownloadJob {
                    cancel: cancel.clone(),
                    reload_on_finish: reload.is_some(),
                },
            );
        }

        let task_job_id = job_id.clone();
        let data_dir = self.data_dir.clone();
        let assets_paths = self.assets_paths.clone();
        let download_http = self.download_http.clone();
        let event_tx = self.event_tx.clone();
        let download_jobs = Arc::clone(&self.download_jobs);
        let download_mutex = Arc::clone(&self.download_mutex);
        let reload_mutex = Arc::clone(&self.reload_mutex);
        let config_generation = Arc::clone(&self.config_generation);
        let state = Arc::clone(&self.state);
        let starter = Arc::clone(&self.pipeline_starter);

        tokio::spawn(async move {
            let asset_count = specs.len();
            let first_asset = specs.first().map_or("", |s| s.id);
            let mut all_ok = true;

            // Serialize `.part` HTTP Range downloads and manifest.lock updates across concurrent
            // jobs while allowing cancelled jobs to exit immediately without touching disk.
            let dl_guard = tokio::select! {
                biased;
                _ = cancel.cancelled() => {
                    emit_asset_cancelled(&event_tx, &task_job_id, first_asset, 0, asset_count);
                    all_ok = false;
                    None
                }
                guard = download_mutex.lock() => Some(guard),
            };

            if let Some(_dl_guard) = dl_guard {
                if cancel.is_cancelled() {
                    emit_asset_cancelled(&event_tx, &task_job_id, first_asset, 0, asset_count);
                    all_ok = false;
                } else {
                    let mut lock = load_manifest_lock(&data_dir);

                    for (idx, spec) in specs.iter().enumerate() {
                        if cancel.is_cancelled() {
                            emit_asset_cancelled(
                                &event_tx,
                                &task_job_id,
                                spec.id,
                                idx,
                                asset_count,
                            );
                            all_ok = false;
                            break;
                        }

                        let ev_tx = event_tx.clone();
                        let ev_job_id = task_job_id.clone();
                        let progress_cb: ProgressCallback =
                            Arc::new(move |ev: DownloadProgressEvent| {
                                let _ = ev_tx.send(RpcEvent::new(
                                    "assets.progress",
                                    json!({
                                        "job_id": ev_job_id,
                                        "asset_id": ev.asset_id,
                                        "asset_index": idx,
                                        "asset_count": asset_count,
                                        "stage": ev.stage,
                                        "bytes_done": ev.bytes_done,
                                        "bytes_total": ev.bytes_total,
                                    }),
                                ));
                            });

                        let dl_res = tokio::select! {
                            biased;
                            _ = cancel.cancelled() => {
                                emit_asset_cancelled(
                                    &event_tx,
                                    &task_job_id,
                                    spec.id,
                                    idx,
                                    asset_count,
                                );
                                all_ok = false;
                                break;
                            }
                            res = async {
                                if spec.id == "kws-zh-en-3m" {
                                    download_verified_kws_zh_en_with_progress(
                                        &download_http,
                                        &data_dir,
                                        &mut lock,
                                        Some(&progress_cb),
                                    )
                                    .await
                                } else {
                                    download_verified_asset_with_progress(
                                        &download_http,
                                        spec,
                                        &data_dir,
                                        &mut lock,
                                        Some(&progress_cb),
                                    )
                                    .await
                                }
                            } => res,
                        };

                        match dl_res {
                            Ok(_) => {
                                let _ = save_manifest_lock(&data_dir, &lock);
                            }
                            Err(e) => {
                                let _ = event_tx.send(RpcEvent::new(
                                    "assets.progress",
                                    json!({
                                        "job_id": task_job_id,
                                        "asset_id": spec.id,
                                        "asset_index": idx,
                                        "asset_count": asset_count,
                                        "stage": "error",
                                        "bytes_done": 0,
                                        "bytes_total": Value::Null,
                                        "error": e.to_string(),
                                    }),
                                ));
                                all_ok = false;
                                break;
                            }
                        }
                    }
                }
            }

            {
                let mut jobs = download_jobs.lock().expect("download jobs lock poisoned");
                jobs.remove(&task_job_id);
            }

            if all_ok && cancel.is_cancelled() {
                let last_asset = specs.last().map_or("", |s| s.id);
                emit_asset_cancelled(
                    &event_tx,
                    &task_job_id,
                    last_asset,
                    asset_count,
                    asset_count,
                );
                all_ok = false;
            }

            if all_ok {
                let readiness = asset_readiness_snapshot(&data_dir);
                let _ = event_tx.send(RpcEvent::new(
                    "assets.progress",
                    json!({
                        "job_id": task_job_id,
                        "asset_id": "",
                        "asset_index": asset_count,
                        "asset_count": asset_count,
                        "stage": "completed",
                        "bytes_done": 0,
                        "bytes_total": Value::Null,
                        "assets": readiness,
                    }),
                ));

                if let Some(reload_cfg) = reload {
                    match run_post_download_reload(PostDownloadReloadArgs {
                        starter: &starter,
                        state: &state,
                        reload_mutex: &reload_mutex,
                        config_generation: &config_generation,
                        assets_paths: &assets_paths,
                        reload: reload_cfg,
                    })
                    .await
                    {
                        Ok(PostDownloadReloadOutcome::Applied) => {}
                        Ok(PostDownloadReloadOutcome::Superseded) => {
                            let _ = event_tx.send(RpcEvent::new(
                                "notice",
                                json!({
                                    "title": "Reload superseded",
                                    "body": format!(
                                        "Skipped stale post-download reload for job {task_job_id} because configuration changed"
                                    ),
                                    "job_id": task_job_id,
                                    "superseded": true,
                                }),
                            ));
                        }
                        Err(e) => {
                            let _ = event_tx.send(RpcEvent::new(
                                "notice",
                                json!({
                                    "title": "Reload failed",
                                    "body": e.to_string(),
                                }),
                            ));
                        }
                    }
                }
            }
        });

        job_id
    }

    async fn handle_assets_ensure(&self, req_id: String, params: Value) -> RpcResponse {
        let (cfg, _, _, _) = self.snapshot_state();
        let mut missing = missing_assets_for_config(&cfg, &self.data_dir);

        if let Some(ids) = params.get("asset_ids").and_then(Value::as_array) {
            let wanted: HashSet<&str> = ids.iter().filter_map(Value::as_str).collect();
            if !wanted.is_empty() {
                for extra in phonon_31m_assets_if_supported() {
                    if wanted.contains(extra.id)
                        && !self.data_dir.join(extra.dest_rel).is_file()
                        && missing.iter().all(|m| m.id != extra.id)
                    {
                        missing.push(extra);
                    }
                }
                missing.retain(|s| wanted.contains(s.id));
            }
        }

        if missing.is_empty() {
            return RpcResponse::ok(
                req_id,
                json!({
                    "job_id": Value::Null,
                    "missing_count": 0,
                    "already_ready": true,
                    "assets": asset_readiness_snapshot(&self.data_dir),
                }),
            );
        }

        let missing_count = missing.len();
        let job_id = self.spawn_asset_download_job(missing, None);
        RpcResponse::ok(
            req_id,
            json!({
                "job_id": job_id,
                "missing_count": missing_count,
                "already_ready": false,
            }),
        )
    }

    async fn handle_assets_cancel(&self, req_id: String, params: Value) -> RpcResponse {
        let job_id = params
            .get("job_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);

        let mut jobs = self
            .download_jobs
            .lock()
            .expect("download jobs lock poisoned");
        if let Some(id) = job_id {
            let cancelled = if let Some(job) = jobs.remove(&id) {
                job.cancel.cancel();
                true
            } else {
                false
            };
            RpcResponse::ok(
                req_id,
                json!({
                    "cancelled": cancelled,
                    "job_id": id,
                }),
            )
        } else {
            let count = jobs.len();
            for (_, job) in jobs.drain() {
                job.cancel.cancel();
            }
            RpcResponse::ok(
                req_id,
                json!({
                    "cancelled": count > 0,
                    "cancelled_count": count,
                }),
            )
        }
    }

    async fn handle_voice_set_state(&self, req_id: String, params: Value) -> RpcResponse {
        let Some(state_str) = params
            .get("state")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            return RpcResponse::err(req_id, "INVALID_PARAMS", "Missing required 'state'");
        };

        let cmd = match state_str {
            "listen" => PipelineControl::OpenActiveWindow,
            "standby" => PipelineControl::EnterStandby,
            "mute" => PipelineControl::SetMuted(true),
            "unmute" => PipelineControl::SetMuted(false),
            "barge_in_stop" => PipelineControl::BargeInStop,
            other => {
                return RpcResponse::err(
                    req_id,
                    "INVALID_PARAMS",
                    format!(
                        "Unsupported voice state '{other}': expected listen|standby|mute|unmute|barge_in_stop"
                    ),
                );
            }
        };

        let (_, _, _, handle) = self.snapshot_state();
        let Some(handle) = handle else {
            return RpcResponse::err(
                req_id,
                "SETUP_PENDING",
                "Voice pipeline is not active yet; complete setup first",
            );
        };

        if handle.control_tx.send(cmd).is_err() {
            return RpcResponse::err(
                req_id,
                "PIPELINE_UNAVAILABLE",
                "Voice pipeline control channel is closed",
            );
        }

        RpcResponse::ok(req_id, json!({ "ok": true, "state": state_str }))
    }

    async fn handle_voice_set_mode(&self, req_id: String, params: Value) -> RpcResponse {
        let Some(mode_str) = params
            .get("mode")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            return RpcResponse::err(req_id, "INVALID_PARAMS", "Missing required 'mode'");
        };

        let mode = match ListeningMode::from_str(mode_str) {
            Ok(m) => m,
            Err(e) => return RpcResponse::err(req_id, "INVALID_PARAMS", e.to_string()),
        };

        let safe_cfg = {
            let _mut_guard = self.mutation_mutex.lock().await;
            let (mut candidate, _, _, handle) = self.snapshot_state();
            let Some(handle) = handle else {
                return RpcResponse::err(
                    req_id,
                    "SETUP_PENDING",
                    "Voice pipeline is not active yet; complete setup first",
                );
            };

            candidate.listening.mode = mode;
            if let Err(e) = write_config_atomic(&self.config_path, &candidate) {
                return RpcResponse::err(req_id, "INTERNAL_ERROR", e.to_string());
            }

            if handle
                .control_tx
                .send(PipelineControl::SetMode(mode))
                .is_err()
            {
                return RpcResponse::err(
                    req_id,
                    "PIPELINE_UNAVAILABLE",
                    "Voice pipeline control channel is closed",
                );
            }

            let mut guard = self
                .state
                .write()
                .expect("control plane state lock poisoned");
            guard.cfg.listening.mode = mode;
            redacted_config(&candidate)
        };

        self.publish_event("config.updated", json!({ "active_config": safe_cfg }));

        RpcResponse::ok(req_id, json!({ "ok": true, "mode": mode.to_string() }))
    }

    async fn handle_voice_enroll_start(&self, req_id: String, params: Value) -> RpcResponse {
        let profile = params
            .get("profile")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("default")
            .to_string();
        if profile.chars().any(char::is_control) {
            return RpcResponse::err(
                req_id,
                "INVALID_PARAMS",
                "Profile name must not contain control characters",
            );
        }

        let (_, _, _, handle) = self.snapshot_state();
        let Some(handle) = handle else {
            return RpcResponse::err(
                req_id,
                "SETUP_PENDING",
                "Voice pipeline is not active yet; complete setup first",
            );
        };

        let (reply_tx, mut reply_rx) = oneshot::channel();
        if handle
            .control_tx
            .send(PipelineControl::StartEnrollment {
                profile: profile.clone(),
                reply_tx,
            })
            .is_err()
        {
            return RpcResponse::err(
                req_id,
                "PIPELINE_UNAVAILABLE",
                "Voice pipeline control channel is closed",
            );
        }

        // Catch immediate rejections (e.g. CAM++ model missing) without blocking on 5 spoken clips.
        match tokio::time::timeout(Duration::from_millis(50), &mut reply_rx).await {
            Ok(Ok(Err(e))) => RpcResponse::err(req_id, "ENROLL_FAILED", e.to_string()),
            Ok(Err(_)) => RpcResponse::err(
                req_id,
                "ENROLL_FAILED",
                "Enrollment request cancelled before start",
            ),
            Ok(Ok(Ok(vp))) => {
                match persist_completed_enrollment(
                    &self.mutation_mutex,
                    &self.state,
                    &self.config_path,
                    &self.event_tx,
                    vp,
                )
                .await
                {
                    Ok(summary) => RpcResponse::ok(
                        req_id,
                        json!({ "started": true, "profile": profile, "summary": summary }),
                    ),
                    Err(e) => RpcResponse::err(req_id, "INTERNAL_ERROR", e.to_string()),
                }
            }
            Err(_) => {
                let mutation_mutex = Arc::clone(&self.mutation_mutex);
                let state = Arc::clone(&self.state);
                let config_path = self.config_path.clone();
                let event_tx = self.event_tx.clone();
                tokio::spawn(async move {
                    if let Ok(Ok(vp)) = reply_rx.await
                        && let Err(e) = persist_completed_enrollment(
                            &mutation_mutex,
                            &state,
                            &config_path,
                            &event_tx,
                            vp,
                        )
                        .await
                    {
                        let _ = event_tx.send(RpcEvent::new(
                            "notice",
                            json!({
                                "title": "Voiceprint save failed",
                                "body": e.to_string(),
                            }),
                        ));
                    }
                });
                RpcResponse::ok(req_id, json!({ "started": true, "profile": profile }))
            }
        }
    }

    async fn handle_voice_enroll_cancel(&self, req_id: String) -> RpcResponse {
        let (_, _, _, handle) = self.snapshot_state();
        let Some(handle) = handle else {
            return RpcResponse::err(
                req_id,
                "SETUP_PENDING",
                "Voice pipeline is not active yet; complete setup first",
            );
        };
        if handle
            .control_tx
            .send(PipelineControl::CancelEnrollment)
            .is_err()
        {
            return RpcResponse::err(
                req_id,
                "PIPELINE_UNAVAILABLE",
                "Voice pipeline control channel is closed",
            );
        }
        RpcResponse::ok(req_id, json!({ "cancelled": true }))
    }

    async fn handle_voice_enroll_reset(&self, req_id: String, params: Value) -> RpcResponse {
        let profile = params
            .get("profile")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);

        let (removed_count, enrolled, vp_payload) = {
            let _mut_guard = self.mutation_mutex.lock().await;
            let (cfg, _, _, handle) = self.snapshot_state();
            let vp_path = cfg.effective_voiceprint_path();
            let mut store = match VoiceprintStore::load(&vp_path) {
                Ok(s) => s,
                Err(e) => return RpcResponse::err(req_id, "INTERNAL_ERROR", e.to_string()),
            };

            let removed_count = store.remove_profile(profile.as_deref());
            if let Err(e) = store.save_or_remove_0600(&vp_path) {
                return RpcResponse::err(req_id, "INTERNAL_ERROR", e.to_string());
            }

            let next_voiceprint = store.active_voiceprint().cloned();
            if let Some(h) = handle {
                let _ = h
                    .control_tx
                    .send(PipelineControl::UpdateVoiceprint(next_voiceprint));
            }

            let enrolled = !store.profiles.is_empty();
            let vp_payload = voiceprint_updated_payload(&store);
            (removed_count, enrolled, vp_payload)
        };

        self.publish_event("voice.voiceprint.updated", vp_payload);

        RpcResponse::ok(
            req_id,
            json!({
                "reset": true,
                "enrolled": enrolled,
                "removed_count": removed_count,
            }),
        )
    }

    async fn handle_approval_respond(&self, req_id: String, params: Value) -> RpcResponse {
        let Some(decision_raw) = params.get("decision").and_then(Value::as_str) else {
            return RpcResponse::err(
                req_id,
                "FORBIDDEN_DECISION",
                "Missing approval decision: only 'accept' or 'decline' are permitted",
            );
        };

        let decision = match validate_approval_decision(decision_raw) {
            Ok(d) => d,
            Err(e) => return RpcResponse::err(req_id, "FORBIDDEN_DECISION", e.to_string()),
        };

        let Some(request_id) = params
            .get("request_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
        else {
            return RpcResponse::err(req_id, "INVALID_PARAMS", "Missing required 'request_id'");
        };
        let Some(thread_id) = params
            .get("thread_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
        else {
            return RpcResponse::err(req_id, "INVALID_PARAMS", "Missing required 'thread_id'");
        };

        let (_, _, _, handle) = self.snapshot_state();
        let Some(handle) = handle else {
            return RpcResponse::err(
                req_id,
                "SETUP_PENDING",
                "Voice pipeline is not active yet; complete setup first",
            );
        };

        match handle
            .backend
            .respond_approval(&thread_id, &request_id, decision)
            .await
        {
            Ok(()) => RpcResponse::ok(
                req_id,
                json!({
                    "ok": true,
                    "request_id": request_id,
                    "thread_id": thread_id,
                    "decision": decision,
                }),
            ),
            Err(e) => RpcResponse::err(req_id, "APPROVAL_FAILED", e.to_string()),
        }
    }
}

fn serialize_approval(a: HydratedApproval) -> Value {
    json!({
        "request_id": a.request_id,
        "thread_id": a.thread_id,
        "thread_title": a.thread_title,
        "project_title": a.project_title,
        "prompt": a.prompt,
        "reason": a.reason,
        "voice_eligible": a.voice_eligible,
    })
}

#[async_trait]
impl ControlDispatcher for ControlPlane {
    async fn handle_request(&self, device_id: &str, req: RpcRequest) -> RpcResponse {
        match req.method.as_str() {
            "host.get_snapshot" => self.handle_host_get_snapshot(req.id).await,
            "devices.list" => self.handle_devices_list(device_id, req.id).await,
            "devices.revoke" => self.handle_devices_revoke(req.id, req.params).await,
            "keys.list" => self.handle_keys_list(req.id).await,
            "keys.set" => self.handle_keys_set(req.id, req.params).await,
            "keys.delete" => self.handle_keys_delete(req.id, req.params).await,
            "models.catalog" => self.handle_models_catalog(req.id, req.params).await,
            "workspaces.browse" => self.handle_workspaces_browse(req.id, req.params).await,
            "config.apply" => self.handle_config_apply(req.id, req.params).await,
            "assets.ensure" => self.handle_assets_ensure(req.id, req.params).await,
            "assets.cancel" => self.handle_assets_cancel(req.id, req.params).await,
            "voice.set_state" => self.handle_voice_set_state(req.id, req.params).await,
            "voice.set_mode" => self.handle_voice_set_mode(req.id, req.params).await,
            "voice.enroll.start" => self.handle_voice_enroll_start(req.id, req.params).await,
            "voice.enroll.cancel" => self.handle_voice_enroll_cancel(req.id).await,
            "voice.enroll.reset" => self.handle_voice_enroll_reset(req.id, req.params).await,
            "approval.respond" => self.handle_approval_respond(req.id, req.params).await,
            other => RpcResponse::err(
                req.id,
                "METHOD_NOT_FOUND",
                format!("Unknown RPC method '{other}'"),
            ),
        }
    }

    fn subscribe_events(&self) -> broadcast::Receiver<RpcEvent> {
        self.event_tx.subscribe()
    }

    fn subscribe_revocations(&self) -> broadcast::Receiver<String> {
        self.revoke_tx.subscribe()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::{ConversationEvent, TurnOptions};
    use crate::pairing::{DevicePlatform, HostIdentity};
    use crate::transport::protocol::PROTOCOL_VERSION;
    use std::sync::atomic::AtomicUsize;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    fn temp_test_dir(prefix: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("pace-cp-{prefix}-{}", Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn rpc(id: &str, method: &str, params: Value) -> RpcRequest {
        RpcRequest {
            v: PROTOCOL_VERSION,
            id: id.to_string(),
            method: method.to_string(),
            params,
        }
    }

    struct MockBackend {
        approvals: Mutex<Vec<(String, String, String)>>,
        events_tx: broadcast::Sender<ConversationEvent>,
    }

    impl MockBackend {
        fn new() -> Arc<Self> {
            let (events_tx, _) = broadcast::channel(16);
            Arc::new(Self {
                approvals: Mutex::new(Vec::new()),
                events_tx,
            })
        }

        fn recorded_approvals(&self) -> Vec<(String, String, String)> {
            self.approvals.lock().unwrap().clone()
        }
    }

    #[async_trait]
    impl ConversationBackend for MockBackend {
        async fn connect(&self) -> Result<()> {
            Ok(())
        }
        fn subscribe_events(&self) -> broadcast::Receiver<ConversationEvent> {
            self.events_tx.subscribe()
        }
        async fn send_turn(&self, _text: &str, _opts: TurnOptions) -> Result<u64> {
            Ok(1)
        }
        async fn interrupt(&self, _reason: &str) -> Result<()> {
            Ok(())
        }
        async fn respond_approval(
            &self,
            thread_id: &str,
            request_id: &str,
            decision: &str,
        ) -> Result<()> {
            self.approvals.lock().unwrap().push((
                thread_id.to_string(),
                request_id.to_string(),
                decision.to_string(),
            ));
            Ok(())
        }
        async fn status_summary(&self) -> Result<String> {
            Ok("mock".to_string())
        }
        async fn disconnect(&self) -> Result<()> {
            Ok(())
        }
    }

    struct RecordingStarter {
        speech_calls: AtomicUsize,
        backend_calls: AtomicUsize,
        handle: ActivePipelineHandle,
    }

    #[async_trait]
    impl PipelineStarter for RecordingStarter {
        async fn start_or_reload_speech(
            &self,
            _cfg: &AppConfig,
            _secrets: &HashMap<String, String>,
            _assets: &AssetPaths,
            _current: Option<&ActivePipelineHandle>,
        ) -> Result<Option<ActivePipelineHandle>> {
            self.speech_calls.fetch_add(1, Ordering::SeqCst);
            Ok(Some(self.handle.clone()))
        }

        async fn start_or_reload_backend(
            &self,
            _cfg: &AppConfig,
            _secrets: &HashMap<String, String>,
            _assets: &AssetPaths,
            _current: Option<&ActivePipelineHandle>,
        ) -> Result<Option<ActivePipelineHandle>> {
            self.backend_calls.fetch_add(1, Ordering::SeqCst);
            Ok(Some(self.handle.clone()))
        }
    }

    fn populate_all_dummy_assets(data_dir: &Path) {
        let touch = |rel: &str| {
            let p = data_dir.join(rel);
            fs::create_dir_all(p.parent().unwrap()).unwrap();
            fs::write(p, b"ok").unwrap();
        };
        touch(&format!("lib/{}", crate::speech::ort_dylib_filename()));
        touch("models/silero_vad_16k_op15.onnx");
        touch("models/smart-turn-v3.2-cpu.onnx");
        touch("models/3dspeaker_speech_campplus_sv_en_voxceleb_16k.onnx");
        touch("models/backchannel-fp32.onnx");
        touch("models/gtcrn_simple.onnx");
        for f in [
            "encoder-epoch-13-avg-2-chunk-8-left-64.int8.onnx",
            "decoder-epoch-13-avg-2-chunk-8-left-64.onnx",
            "joiner-epoch-13-avg-2-chunk-8-left-64.int8.onnx",
            "tokens.txt",
            "en.phone",
        ] {
            touch(&format!("models/kws-zh-en-3m/{f}"));
        }
        for f in [
            "adapter.ort",
            "cross_kv.ort",
            "decoder_kv.ort",
            "encoder.ort",
            "frontend.model.ort",
            "frontend.weights.ort",
            "streaming_config.json",
            "tokenizer.bin",
        ] {
            touch(&format!("models/moonshine-v2-small/{f}"));
        }
        touch("bin/pocket-tts");
        touch("models/pocket-tts/english_2026-10_wer_rl.yaml");
        touch("models/pocket-tts/voices/michael.safetensors");
        touch("models/pocket-tts/voices/eve.safetensors");
    }

    #[tokio::test]
    async fn keys_list_and_set_never_echo_raw_secrets_and_write_0600() {
        assert_eq!(mask_api_key("short12345"), "••••");
        let valid_secret = "sk-or-v1-valid-secret-9988776655";
        let bad_secret = "sk-or-v1-invalid-secret-1122334455";
        let masked = mask_api_key(valid_secret);
        assert!(masked.contains("••••"));
        assert!(masked.ends_with("6655"));
        assert!(!masked.contains(valid_secret));

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let expected_auth = format!("authorization: bearer {valid_secret}");
        let server = tokio::spawn(async move {
            for _ in 0..2 {
                let (mut sock, _) = listener.accept().await.unwrap();
                let mut buf = vec![0u8; 4096];
                let n = sock.read(&mut buf).await.unwrap_or(0);
                let req_str = String::from_utf8_lossy(&buf[..n]).to_ascii_lowercase();
                let (status, body) = if req_str.contains(&expected_auth) {
                    ("200 OK", r#"{"data":{"label":"test"}}"#)
                } else {
                    ("401 Unauthorized", r#"{"error":"bad key"}"#)
                };
                let resp = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = sock.write_all(resp.as_bytes()).await;
            }
        });

        let dir = temp_test_dir("keys");
        let secrets_path = dir.join("secrets.json");
        let mut validation_base_urls = HashMap::new();
        validation_base_urls.insert("openrouter".to_string(), format!("http://{addr}"));

        let cp = ControlPlane::new(ControlPlaneInit {
            host_name: "test-host".to_string(),
            host_endpoint_id: "ep_test".to_string(),
            config_path: dir.join("pace.json"),
            secrets_path: secrets_path.clone(),
            devices_path: dir.join("devices.json"),
            devices_lock: Arc::new(tokio::sync::Mutex::new(())),
            data_dir: dir.join("data"),
            cfg: AppConfig::default(),
            secrets: HashMap::new(),
            assets_paths: AssetPaths::resolve(
                Some(&dir.join("data")),
                None,
                None,
                None,
                None,
                None,
            ),
            pipeline_handle: None,
            pipeline_starter: Arc::new(NoopPipelineStarter),
            validation_base_urls,
        });

        let mut events_rx = cp.subscribe_events();

        // 401 rejected key must NOT save and must NEVER echo the raw secret.
        let bad_resp = cp
            .handle_request(
                "dev_1",
                rpc(
                    "k1",
                    "keys.set",
                    json!({ "provider": "auto", "api_key": bad_secret }),
                ),
            )
            .await;
        assert!(!bad_resp.ok);
        assert_eq!(bad_resp.error.as_ref().unwrap().code, "INVALID_KEY");
        let bad_json = serde_json::to_string(&bad_resp).unwrap();
        assert!(!bad_json.contains(bad_secret));
        assert!(!secrets_path.exists());

        // 200 valid key auto-detects openrouter, writes 0600 secrets.json, and masks everywhere.
        let ok_resp = cp
            .handle_request(
                "dev_1",
                rpc(
                    "k2",
                    "keys.set",
                    json!({ "provider": "auto", "api_key": valid_secret }),
                ),
            )
            .await;
        assert!(ok_resp.ok, "unexpected error: {:?}", ok_resp.error);
        let ok_json = serde_json::to_string(&ok_resp).unwrap();
        assert!(!ok_json.contains(valid_secret));
        let res = ok_resp.result.as_ref().unwrap();
        assert_eq!(res["provider"], "openrouter");
        assert_eq!(res["env_key"], "OPENROUTER_API_KEY");
        assert_eq!(res["validation_status"], "verified");
        assert_eq!(res["valid"], true);
        assert!(res["masked_hint"].as_str().unwrap().contains("••••"));

        let ev = events_rx.recv().await.unwrap();
        assert_eq!(ev.event, "keys.updated");
        assert!(!serde_json::to_string(&ev).unwrap().contains(valid_secret));

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&secrets_path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }
        let stored: HashMap<String, String> =
            serde_json::from_str(&fs::read_to_string(&secrets_path).unwrap()).unwrap();
        assert_eq!(
            stored.get("OPENROUTER_API_KEY").map(String::as_str),
            Some(valid_secret)
        );

        let list_resp = cp
            .handle_request("dev_1", rpc("k3", "keys.list", json!({})))
            .await;
        assert!(list_resp.ok);
        let list_json = serde_json::to_string(&list_resp).unwrap();
        assert!(!list_json.contains(valid_secret));
        let keys = list_resp.result.unwrap()["keys"]
            .as_array()
            .unwrap()
            .clone();
        assert_eq!(keys.len(), 10);
        let or_entry = keys.iter().find(|k| k["provider"] == "openrouter").unwrap();
        assert_eq!(or_entry["configured"], true);
        assert!(or_entry["masked_hint"].as_str().unwrap().contains("••••"));

        let del_resp = cp
            .handle_request(
                "dev_1",
                rpc("k4", "keys.delete", json!({ "provider": "openrouter" })),
            )
            .await;
        assert!(del_resp.ok);
        assert_eq!(del_resp.result.unwrap()["deleted"], true);
        let stored_after: HashMap<String, String> =
            serde_json::from_str(&fs::read_to_string(&secrets_path).unwrap()).unwrap();
        assert!(!stored_after.contains_key("OPENROUTER_API_KEY"));

        server.await.unwrap();
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn smart_defaults_select_local_openrouter_and_deepgram_inworld() {
        let cfg = AppConfig::default();
        let assets = asset_readiness_snapshot(Path::new("/nonexistent-pace-test-assets"));

        // 0 keys -> local moonshine-v2-small + pocket michael + DDSD disabled + wake-window
        let empty = HashMap::new();
        let local = recommended_defaults(&cfg, &empty, &assets);
        assert_eq!(local["stt"]["mode"], "local");
        assert_eq!(local["stt"]["provider"], "moonshine-v2-small");
        assert_eq!(local["tts"]["mode"], "local");
        assert_eq!(local["tts"]["provider"], "pocket");
        assert_eq!(local["tts"]["voice"], "michael");
        assert_eq!(local["ddsd"]["enabled"], false);
        assert_eq!(local["listening_mode"], "wake-window");

        // OpenRouter key -> OpenRouter deepgram/nova-3 en-IN + pocket michael + DDSD gpt-oss-20b + voiceprint-smart
        let mut or_secrets = HashMap::new();
        or_secrets.insert(
            "OPENROUTER_API_KEY".to_string(),
            "sk-or-v1-test".to_string(),
        );
        let or_def = recommended_defaults(&cfg, &or_secrets, &assets);
        assert_eq!(or_def["stt"]["mode"], "cloud");
        assert_eq!(or_def["stt"]["provider"], "openrouter");
        assert_eq!(or_def["stt"]["model"], "deepgram/nova-3");
        assert_eq!(or_def["stt"]["language"], "en-IN");
        assert_eq!(or_def["tts"]["mode"], "local");
        assert_eq!(or_def["tts"]["provider"], "pocket");
        assert_eq!(or_def["tts"]["voice"], "michael");
        assert_eq!(or_def["ddsd"]["enabled"], true);
        assert_eq!(or_def["ddsd"]["provider"], "openrouter");
        assert_eq!(or_def["ddsd"]["model"], "openai/gpt-oss-20b");
        assert_eq!(or_def["listening_mode"], "voiceprint-smart");

        // Deepgram only -> Deepgram nova-3 en-IN + local pocket michael
        let mut dg_secrets = HashMap::new();
        dg_secrets.insert("DEEPGRAM_API_KEY".to_string(), "dg-test".to_string());
        let dg_def = recommended_defaults(&cfg, &dg_secrets, &assets);
        assert_eq!(dg_def["stt"]["provider"], "deepgram");
        assert_eq!(dg_def["stt"]["model"], "nova-3");
        assert_eq!(dg_def["stt"]["language"], "en-IN");
        assert_eq!(dg_def["tts"]["mode"], "local");
        assert_eq!(dg_def["tts"]["provider"], "pocket");
        assert_eq!(dg_def["tts"]["voice"], "michael");

        // Deepgram + Inworld -> Deepgram nova-3 en-IN + Inworld WS Dennis
        dg_secrets.insert("INWORLD_API_KEY".to_string(), "iw-test".to_string());
        let dg_iw_def = recommended_defaults(&cfg, &dg_secrets, &assets);
        assert_eq!(dg_iw_def["stt"]["provider"], "deepgram");
        assert_eq!(dg_iw_def["tts"]["mode"], "cloud");
        assert_eq!(dg_iw_def["tts"]["provider"], "inworld-ws");
        assert_eq!(dg_iw_def["tts"]["model"], "inworld-tts-2-flash");
        assert_eq!(dg_iw_def["tts"]["voice"], "Dennis");
    }

    #[tokio::test]
    async fn approval_respond_hard_bans_always_and_session_decisions() {
        let dir = temp_test_dir("approval");
        let cp = ControlPlane::for_selftest(&dir, "host".to_string(), "ep".to_string());
        let backend = MockBackend::new();
        let (control_tx, _control_rx) = mpsc::unbounded_channel();
        cp.set_pipeline_handle(ActivePipelineHandle {
            control_tx,
            backend: backend.clone(),
        })
        .await;

        for forbidden in [
            "acceptAlways",
            "accept_always",
            "acceptForSession",
            "accept_for_session",
            "ACCEPTALWAYS",
            "allow",
            "approve",
            "",
        ] {
            let resp = cp
                .handle_request(
                    "dev_1",
                    rpc(
                        "a_bad",
                        "approval.respond",
                        json!({
                            "request_id": "req_1",
                            "thread_id": "th_1",
                            "decision": forbidden,
                        }),
                    ),
                )
                .await;
            assert!(!resp.ok, "decision '{forbidden}' must be rejected");
            assert_eq!(resp.error.unwrap().code, "FORBIDDEN_DECISION");
        }
        assert!(backend.recorded_approvals().is_empty());

        let ok_accept = cp
            .handle_request(
                "dev_1",
                rpc(
                    "a_ok_1",
                    "approval.respond",
                    json!({ "request_id": "req_1", "thread_id": "th_1", "decision": "accept" }),
                ),
            )
            .await;
        assert!(ok_accept.ok);

        let ok_decline = cp
            .handle_request(
                "dev_1",
                rpc(
                    "a_ok_2",
                    "approval.respond",
                    json!({ "request_id": "req_2", "thread_id": "th_1", "decision": "decline" }),
                ),
            )
            .await;
        assert!(ok_decline.ok);

        assert_eq!(
            backend.recorded_approvals(),
            vec![
                (
                    "th_1".to_string(),
                    "req_1".to_string(),
                    "accept".to_string()
                ),
                (
                    "th_1".to_string(),
                    "req_2".to_string(),
                    "decline".to_string()
                ),
            ]
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn devices_revoke_updates_0600_registry_and_broadcasts_revocation() {
        let dir = temp_test_dir("devices");
        let cp = ControlPlane::for_selftest(&dir, "host".to_string(), "ep".to_string());
        let devices_path = dir.join("devices.json");

        let id1 = HostIdentity::generate(Some("dev-one".to_string())).unwrap();
        let id2 = HostIdentity::generate(Some("dev-two".to_string())).unwrap();
        let mut reg = DeviceRegistry::default();
        let dev1 = reg.upsert_device(
            &id1.endpoint_id(),
            "Pixel 9".to_string(),
            DevicePlatform::Android,
        );
        let dev2 = reg.upsert_device(
            &id2.endpoint_id(),
            "Galaxy S25".to_string(),
            DevicePlatform::Android,
        );
        reg.save_0600(&devices_path).unwrap();

        let list1 = cp
            .handle_request(&dev1.device_id, rpc("d1", "devices.list", json!({})))
            .await;
        assert!(list1.ok);
        let arr1 = list1.result.unwrap()["devices"].as_array().unwrap().clone();
        assert_eq!(arr1.len(), 2);
        assert!(
            arr1.iter()
                .any(|d| d["device_id"] == dev1.device_id && d["is_current"] == true)
        );
        assert!(
            arr1.iter()
                .any(|d| d["device_id"] == dev2.device_id && d["is_current"] == false)
        );

        let mut rev_rx = cp.subscribe_revocations();
        let rev_resp = cp
            .handle_request(
                &dev1.device_id,
                rpc(
                    "d2",
                    "devices.revoke",
                    json!({ "device_id": dev2.device_id }),
                ),
            )
            .await;
        assert!(rev_resp.ok);
        assert_eq!(rev_resp.result.unwrap()["revoked"], true);
        assert_eq!(rev_rx.recv().await.unwrap(), dev2.device_id);

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&devices_path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }

        let list2 = cp
            .handle_request(&dev1.device_id, rpc("d3", "devices.list", json!({})))
            .await;
        let arr2 = list2.result.unwrap()["devices"].as_array().unwrap().clone();
        assert_eq!(arr2.len(), 1);
        assert_eq!(arr2[0]["device_id"], dev1.device_id);

        let rev_again = cp
            .handle_request(
                &dev1.device_id,
                rpc(
                    "d4",
                    "devices.revoke",
                    json!({ "device_id": dev2.device_id }),
                ),
            )
            .await;
        assert!(!rev_again.ok);
        assert_eq!(rev_again.error.unwrap().code, "NOT_FOUND");

        let _ = fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn config_apply_validates_persists_atomically_and_updates_snapshot() {
        let dir = temp_test_dir("cfg-apply");
        let data_dir = dir.join("data");
        populate_all_dummy_assets(&data_dir);

        let backend = MockBackend::new();
        let (control_tx, _control_rx) = mpsc::unbounded_channel();
        let starter = Arc::new(RecordingStarter {
            speech_calls: AtomicUsize::new(0),
            backend_calls: AtomicUsize::new(0),
            handle: ActivePipelineHandle {
                control_tx,
                backend,
            },
        });

        let config_path = dir.join("pace.json");
        let mut initial_cfg = AppConfig::default();
        initial_cfg.transport.mode = "app".to_string();
        initial_cfg.listening.speaker_verif.voiceprint_path = Some(dir.join("voiceprint.json"));

        let cp = ControlPlane::new(ControlPlaneInit {
            host_name: "desk-linux".to_string(),
            host_endpoint_id: "ep_123".to_string(),
            config_path: config_path.clone(),
            secrets_path: dir.join("secrets.json"),
            devices_path: dir.join("devices.json"),
            devices_lock: Arc::new(tokio::sync::Mutex::new(())),
            data_dir: data_dir.clone(),
            cfg: initial_cfg,
            secrets: HashMap::new(),
            assets_paths: AssetPaths::resolve(Some(&data_dir), None, None, None, None, None),
            pipeline_handle: None,
            pipeline_starter: starter.clone(),
            validation_base_urls: HashMap::new(),
        });

        let mut events_rx = cp.subscribe_events();

        // Invalid patches must fail validation and NOT write to disk.
        let bad = cp
            .handle_request(
                "dev_1",
                rpc(
                    "c_bad",
                    "config.apply",
                    json!({
                        "coordinator": { "harness": "custom-cli" },
                        "listening_mode": "wake-window"
                    }),
                ),
            )
            .await;
        assert!(!bad.ok);
        assert_eq!(bad.error.unwrap().code, "INVALID_CONFIG");
        assert!(!config_path.exists());

        // Valid patch persists atomically, emits config.updated, and reloads pipeline.
        let apply = cp
            .handle_request(
                "dev_1",
                rpc(
                    "c_ok",
                    "config.apply",
                    json!({
                        "stt": { "mode": "local", "provider": "moonshine-v2-small", "language": "en" },
                        "tts": { "mode": "local", "provider": "pocket", "voice": "eve" },
                        "ddsd": { "enabled": false, "timeout_ms": 1200 },
                        "coordinator": { "harness": "codex", "workspace_dir": dir.to_string_lossy() },
                        "listening_mode": "wake-window",
                        "ack_policy": "none",
                        "approval_policy": "voice-strict",
                        "host_denoiser": "off"
                    }),
                ),
            )
            .await;
        assert!(apply.ok, "unexpected error: {:?}", apply.error);
        let res = apply.result.unwrap();
        assert_eq!(res["applied"], true);
        assert!(res["download_job_id"].is_null());
        assert!(config_path.is_file());

        let persisted: AppConfig =
            serde_json::from_str(&fs::read_to_string(&config_path).unwrap()).unwrap();
        assert_eq!(persisted.speech.tts.voice.as_deref(), Some("eve"));
        assert_eq!(persisted.coordinator.harness, "codex");
        assert_eq!(persisted.listening.mode, ListeningMode::WakeWindow);
        assert_eq!(persisted.ack_policy, AckPolicy::None);
        assert_eq!(persisted.approval_policy, ApprovalPolicy::VoiceStrict);
        assert_eq!(persisted.audio.host_denoiser, HostDenoiserMode::Off);
        assert_eq!(starter.speech_calls.load(Ordering::SeqCst), 1);
        assert_eq!(starter.backend_calls.load(Ordering::SeqCst), 1);

        let ev = events_rx.recv().await.unwrap();
        assert_eq!(ev.event, "config.updated");

        let snap = cp
            .handle_request("dev_1", rpc("s1", "host.get_snapshot", json!({})))
            .await;
        assert!(snap.ok);
        let snap_val = snap.result.unwrap();
        assert_eq!(snap_val["setup_pending"], false);
        assert_eq!(snap_val["onboarding_complete"], true);
        assert_eq!(snap_val["active_config"]["coordinator"]["harness"], "codex");
        assert_eq!(snap_val["active_config"]["audio"]["host_denoiser"], "off");

        let _ = fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn workspaces_browse_lists_git_repos_and_rejects_bad_paths() {
        let dir = temp_test_dir("browse");
        fs::create_dir_all(dir.join("beta_repo/.git")).unwrap();
        fs::create_dir_all(dir.join("alpha_dir")).unwrap();
        fs::create_dir_all(dir.join("gamma_worktree")).unwrap();
        fs::write(dir.join("gamma_worktree/.git"), "gitdir: ../somewhere").unwrap();
        let file_path = dir.join("not_a_dir.txt");
        fs::write(&file_path, "hello").unwrap();

        let cp = ControlPlane::for_selftest(&dir, "host".to_string(), "ep".to_string());
        let resp = cp
            .handle_request(
                "dev_1",
                rpc(
                    "w1",
                    "workspaces.browse",
                    json!({ "path": dir.to_string_lossy() }),
                ),
            )
            .await;
        assert!(resp.ok, "unexpected error: {:?}", resp.error);
        let entries = resp.result.unwrap()["entries"].as_array().unwrap().clone();
        let summary: Vec<(&str, bool)> = entries
            .iter()
            .map(|e| {
                (
                    e["name"].as_str().unwrap(),
                    e["is_git_repo"].as_bool().unwrap(),
                )
            })
            .collect();
        assert_eq!(
            summary,
            vec![
                ("alpha_dir", false),
                ("beta_repo", true),
                ("gamma_worktree", true),
            ]
        );

        for bad_path in [
            format!("{}\0bad", dir.display()),
            dir.join("does-not-exist").to_string_lossy().into_owned(),
            file_path.to_string_lossy().into_owned(),
        ] {
            let err_resp = cp
                .handle_request(
                    "dev_1",
                    rpc("w_bad", "workspaces.browse", json!({ "path": bad_path })),
                )
                .await;
            assert!(!err_resp.ok);
            assert_eq!(err_resp.error.unwrap().code, "INVALID_PATH");
        }

        let _ = fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn models_catalog_returns_all_categories_and_badges() {
        let dir = temp_test_dir("catalog");
        let cp = ControlPlane::for_selftest(&dir, "host".to_string(), "ep".to_string());
        let resp = cp
            .handle_request("dev_1", rpc("m1", "models.catalog", json!({})))
            .await;
        assert!(resp.ok, "unexpected error: {:?}", resp.error);
        let res = resp.result.unwrap();

        assert!(res["recommended"].is_object());
        let stt = res["stt"].as_array().unwrap();
        let tts = res["tts"].as_array().unwrap();
        let ddsd = res["ddsd"].as_array().unwrap();
        let agent = res["agent"].as_array().unwrap();

        let stt_ids: HashSet<&str> = stt.iter().filter_map(|v| v["id"].as_str()).collect();
        for expected in [
            "moonshine-v2-small",
            "parakeet-v2",
            "cohere-nano",
            "moonshine-tiny",
            "t3-audio-cpp",
            "deepgram/nova-3",
            "openai/whisper-large-v3-turbo",
            "nova-3",
            "flux-general-en",
            "whisper-large-v3-turbo",
            "whisper-large-v3",
            "gpt-4o-mini-transcribe",
            "voxtral-mini-transcribe-3.1",
            "mimo-v2.6-flash",
        ] {
            assert!(stt_ids.contains(expected), "missing STT model {expected}");
        }

        let tts_ids: HashSet<&str> = tts.iter().filter_map(|v| v["id"].as_str()).collect();
        for expected in [
            "pocket",
            "phonon",
            "t3-audio-cpp",
            "inworld-tts-2-flash",
            "aura-2-arcas-en",
            "inworld/inworld-tts-2-flash",
            "s3-pro",
            "gpt-4o-mini-tts",
        ] {
            assert!(tts_ids.contains(expected), "missing TTS model {expected}");
        }

        let ddsd_ids: HashSet<&str> = ddsd.iter().filter_map(|v| v["id"].as_str()).collect();
        assert!(ddsd_ids.contains("openai/gpt-oss-20b"));
        assert!(ddsd_ids.contains("nvidia/nemotron-3.5-lightning"));

        let agent_ids: HashSet<&str> = agent.iter().filter_map(|v| v["id"].as_str()).collect();
        for expected in ["t3code", "claude", "codex", "opencode", "custom-cli"] {
            assert!(agent_ids.contains(expected), "missing agent {expected}");
        }

        for list in [stt, tts, ddsd, agent] {
            for item in list {
                let badges = item["badges"].as_array().unwrap();
                assert!(!badges.is_empty(), "catalog entry missing badges: {item}");
            }
        }

        let _ = fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn pipeline_events_and_voice_setup_pending_work_cleanly() {
        let dir = temp_test_dir("voice-events");
        let cp = ControlPlane::for_selftest(&dir, "host".to_string(), "ep".to_string());
        let mut rx = cp.subscribe_events();

        cp.emit_pipeline_event(PipelineUiEvent::VoiceState {
            listening_state: "listening".to_string(),
            mode: "wake-window".to_string(),
            effective_mode: "wake-window".to_string(),
            muted: false,
            window_remaining_ms: Some(15_000),
        });
        let ev = rx.recv().await.unwrap();
        assert_eq!(ev.event, "voice.state");
        assert_eq!(ev.data["listening_state"], "listening");

        // Voice controls return SETUP_PENDING while pipeline_handle is None, except enroll.reset.
        let pending = cp
            .handle_request(
                "dev_1",
                rpc("v1", "voice.set_state", json!({ "state": "listen" })),
            )
            .await;
        assert!(!pending.ok);
        assert_eq!(pending.error.unwrap().code, "SETUP_PENDING");

        let reset = cp
            .handle_request("dev_1", rpc("v2", "voice.enroll.reset", json!({})))
            .await;
        assert!(reset.ok);
        assert_eq!(reset.result.unwrap()["reset"], true);

        let _ = fs::remove_dir_all(&dir);
    }

    struct SlowOverlapCheckingStarter {
        in_flight: AtomicUsize,
        max_concurrent: AtomicUsize,
        speech_calls: AtomicUsize,
        backend_calls: AtomicUsize,
        delay: Duration,
        handle: ActivePipelineHandle,
    }

    impl SlowOverlapCheckingStarter {
        fn enter(&self) {
            let active = self.in_flight.fetch_add(1, Ordering::SeqCst) + 1;
            self.max_concurrent.fetch_max(active, Ordering::SeqCst);
        }

        fn exit(&self) {
            self.in_flight.fetch_sub(1, Ordering::SeqCst);
        }
    }

    #[async_trait]
    impl PipelineStarter for SlowOverlapCheckingStarter {
        async fn start_or_reload_speech(
            &self,
            _cfg: &AppConfig,
            _secrets: &HashMap<String, String>,
            _assets: &AssetPaths,
            _current: Option<&ActivePipelineHandle>,
        ) -> Result<Option<ActivePipelineHandle>> {
            self.enter();
            tokio::time::sleep(self.delay).await;
            self.speech_calls.fetch_add(1, Ordering::SeqCst);
            self.exit();
            Ok(Some(self.handle.clone()))
        }

        async fn start_or_reload_backend(
            &self,
            _cfg: &AppConfig,
            _secrets: &HashMap<String, String>,
            _assets: &AssetPaths,
            _current: Option<&ActivePipelineHandle>,
        ) -> Result<Option<ActivePipelineHandle>> {
            self.enter();
            tokio::time::sleep(self.delay).await;
            self.backend_calls.fetch_add(1, Ordering::SeqCst);
            self.exit();
            Ok(Some(self.handle.clone()))
        }
    }

    #[tokio::test]
    async fn superseded_config_generation_cancels_reload_download_and_skips_stale_reload() {
        let dir = temp_test_dir("superseded-gen");
        let data_dir = dir.join("data");
        fs::create_dir_all(&data_dir).unwrap();

        let backend = MockBackend::new();
        let (control_tx, _control_rx) = mpsc::unbounded_channel();
        let starter = Arc::new(RecordingStarter {
            speech_calls: AtomicUsize::new(0),
            backend_calls: AtomicUsize::new(0),
            handle: ActivePipelineHandle {
                control_tx,
                backend,
            },
        });

        let mut initial_cfg = AppConfig::default();
        initial_cfg.transport.mode = "app".to_string();
        initial_cfg.listening.speaker_verif.voiceprint_path = Some(dir.join("voiceprint.json"));

        let cp = ControlPlane::new(ControlPlaneInit {
            host_name: "desk-linux".to_string(),
            host_endpoint_id: "ep_gen".to_string(),
            config_path: dir.join("pace.json"),
            secrets_path: dir.join("secrets.json"),
            devices_path: dir.join("devices.json"),
            devices_lock: Arc::new(tokio::sync::Mutex::new(())),
            data_dir: data_dir.clone(),
            cfg: initial_cfg,
            secrets: HashMap::new(),
            assets_paths: AssetPaths::resolve(Some(&data_dir), None, None, None, None, None),
            pipeline_handle: None,
            pipeline_starter: starter.clone(),
            validation_base_urls: HashMap::new(),
        });

        let mut events_rx = cp.subscribe_events();

        // Hold download_mutex to simulate an active download; queued jobs must select against
        // cancellation and exit immediately without touching disk.
        let dl_hold = cp.download_mutex.lock().await;

        let apply1 = cp
            .handle_request(
                "dev_1",
                rpc(
                    "g1",
                    "config.apply",
                    json!({
                        "stt": { "mode": "local", "provider": "moonshine-v2-small", "language": "en" },
                        "tts": { "mode": "local", "provider": "pocket", "voice": "michael" },
                        "listening_mode": "wake-window"
                    }),
                ),
            )
            .await;
        assert!(apply1.ok, "unexpected error: {:?}", apply1.error);
        let job1 = apply1.result.unwrap()["download_job_id"]
            .as_str()
            .expect("missing assets should return download_job_id")
            .to_string();
        assert_eq!(cp.config_generation.load(Ordering::SeqCst), 1);

        // A standalone assets.ensure job (reload_on_finish = false) should NOT be cancelled by
        // config.apply, only by assets.cancel.
        let ensure = cp
            .handle_request("dev_1", rpc("g_ens", "assets.ensure", json!({})))
            .await;
        assert!(ensure.ok, "unexpected error: {:?}", ensure.error);
        let ensure_job = ensure.result.unwrap()["job_id"]
            .as_str()
            .expect("missing assets should start ensure job")
            .to_string();

        // Populate dummy assets and issue a superseding config.apply.
        populate_all_dummy_assets(&data_dir);
        let apply2 = cp
            .handle_request(
                "dev_1",
                rpc(
                    "g2",
                    "config.apply",
                    json!({
                        "tts": { "mode": "local", "provider": "pocket", "voice": "eve" },
                        "listening_mode": "wake-window"
                    }),
                ),
            )
            .await;
        assert!(apply2.ok, "unexpected error: {:?}", apply2.error);
        assert!(apply2.result.unwrap()["download_job_id"].is_null());
        assert_eq!(cp.config_generation.load(Ordering::SeqCst), 2);
        assert_eq!(starter.speech_calls.load(Ordering::SeqCst), 1);

        // Superseded job1 must cancel promptly even while download_mutex is still held.
        let mut saw_job1_cancelled = false;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        while tokio::time::Instant::now() < deadline {
            match tokio::time::timeout(Duration::from_millis(200), events_rx.recv()).await {
                Ok(Ok(ev))
                    if ev.event == "assets.progress"
                        && ev.data["job_id"] == job1
                        && ev.data["stage"] == "cancelled" =>
                {
                    saw_job1_cancelled = true;
                    break;
                }
                Ok(Ok(_)) => continue,
                _ => break,
            }
        }
        assert!(
            saw_job1_cancelled,
            "superseded reload download job1 should emit cancelled while download_mutex is held"
        );
        assert!(
            !data_dir.join("manifest.lock").exists(),
            "cancelled download job must not touch manifest.lock"
        );

        // Standalone ensure_job is still tracked until explicitly cancelled via assets.cancel.
        let cancel_resp = cp
            .handle_request(
                "dev_1",
                rpc("g_can", "assets.cancel", json!({ "job_id": ensure_job })),
            )
            .await;
        assert!(cancel_resp.ok);
        assert_eq!(cancel_resp.result.unwrap()["cancelled"], true);

        let mut saw_ensure_cancelled = false;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        while tokio::time::Instant::now() < deadline {
            match tokio::time::timeout(Duration::from_millis(200), events_rx.recv()).await {
                Ok(Ok(ev))
                    if ev.event == "assets.progress"
                        && ev.data["job_id"] == ensure_job
                        && ev.data["stage"] == "cancelled" =>
                {
                    saw_ensure_cancelled = true;
                    break;
                }
                Ok(Ok(_)) => continue,
                _ => break,
            }
        }
        assert!(
            saw_ensure_cancelled,
            "explicitly cancelled assets.ensure job should exit promptly while download_mutex is held"
        );

        drop(dl_hold);

        // Direct check: a stale post-download reload for generation 1 must be skipped as Superseded.
        let stale_outcome = run_post_download_reload(PostDownloadReloadArgs {
            starter: &cp.pipeline_starter,
            state: &cp.state,
            reload_mutex: &cp.reload_mutex,
            config_generation: &cp.config_generation,
            assets_paths: &cp.assets_paths,
            reload: PostDownloadReload {
                expected_gen: 1,
                speech_changed: true,
                backend_changed: true,
            },
        })
        .await
        .unwrap();
        assert_eq!(stale_outcome, PostDownloadReloadOutcome::Superseded);
        assert_eq!(starter.speech_calls.load(Ordering::SeqCst), 1);
        assert_eq!(starter.backend_calls.load(Ordering::SeqCst), 0);

        // A post-download reload matching the current generation (2) must apply cleanly.
        let current_outcome = run_post_download_reload(PostDownloadReloadArgs {
            starter: &cp.pipeline_starter,
            state: &cp.state,
            reload_mutex: &cp.reload_mutex,
            config_generation: &cp.config_generation,
            assets_paths: &cp.assets_paths,
            reload: PostDownloadReload {
                expected_gen: 2,
                speech_changed: true,
                backend_changed: false,
            },
        })
        .await
        .unwrap();
        assert_eq!(current_outcome, PostDownloadReloadOutcome::Applied);
        assert_eq!(starter.speech_calls.load(Ordering::SeqCst), 2);

        let _ = fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn concurrent_pipeline_reloads_are_serialized_by_reload_mutex() {
        let dir = temp_test_dir("serial-reload");
        let data_dir = dir.join("data");
        populate_all_dummy_assets(&data_dir);

        let backend = MockBackend::new();
        let (control_tx, _control_rx) = mpsc::unbounded_channel();
        let starter = Arc::new(SlowOverlapCheckingStarter {
            in_flight: AtomicUsize::new(0),
            max_concurrent: AtomicUsize::new(0),
            speech_calls: AtomicUsize::new(0),
            backend_calls: AtomicUsize::new(0),
            delay: Duration::from_millis(40),
            handle: ActivePipelineHandle {
                control_tx,
                backend,
            },
        });

        let mut initial_cfg = AppConfig::default();
        initial_cfg.transport.mode = "app".to_string();
        initial_cfg.listening.speaker_verif.voiceprint_path = Some(dir.join("voiceprint.json"));

        let cp = ControlPlane::new(ControlPlaneInit {
            host_name: "desk-linux".to_string(),
            host_endpoint_id: "ep_serial".to_string(),
            config_path: dir.join("pace.json"),
            secrets_path: dir.join("secrets.json"),
            devices_path: dir.join("devices.json"),
            devices_lock: Arc::new(tokio::sync::Mutex::new(())),
            data_dir: data_dir.clone(),
            cfg: initial_cfg,
            secrets: HashMap::new(),
            assets_paths: AssetPaths::resolve(Some(&data_dir), None, None, None, None, None),
            pipeline_handle: None,
            pipeline_starter: starter.clone(),
            validation_base_urls: HashMap::new(),
        });

        let req_a = cp.handle_request(
            "dev_1",
            rpc(
                "s_a",
                "config.apply",
                json!({
                    "tts": { "mode": "local", "provider": "pocket", "voice": "michael" },
                    "listening_mode": "wake-window"
                }),
            ),
        );
        let req_b = cp.handle_request(
            "dev_1",
            rpc(
                "s_b",
                "config.apply",
                json!({
                    "tts": { "mode": "local", "provider": "pocket", "voice": "eve" },
                    "listening_mode": "wake-window"
                }),
            ),
        );

        let (resp_a, resp_b) = tokio::join!(req_a, req_b);
        assert!(resp_a.ok, "unexpected error A: {:?}", resp_a.error);
        assert!(resp_b.ok, "unexpected error B: {:?}", resp_b.error);
        assert_eq!(cp.config_generation.load(Ordering::SeqCst), 2);

        // Also race two post-download reloads at the current generation to verify serialization.
        let r1 = run_post_download_reload(PostDownloadReloadArgs {
            starter: &cp.pipeline_starter,
            state: &cp.state,
            reload_mutex: &cp.reload_mutex,
            config_generation: &cp.config_generation,
            assets_paths: &cp.assets_paths,
            reload: PostDownloadReload {
                expected_gen: 2,
                speech_changed: true,
                backend_changed: true,
            },
        });
        let r2 = run_post_download_reload(PostDownloadReloadArgs {
            starter: &cp.pipeline_starter,
            state: &cp.state,
            reload_mutex: &cp.reload_mutex,
            config_generation: &cp.config_generation,
            assets_paths: &cp.assets_paths,
            reload: PostDownloadReload {
                expected_gen: 2,
                speech_changed: true,
                backend_changed: true,
            },
        });
        let (out1, out2) = tokio::join!(r1, r2);
        assert_eq!(out1.unwrap(), PostDownloadReloadOutcome::Applied);
        assert_eq!(out2.unwrap(), PostDownloadReloadOutcome::Applied);

        assert_eq!(
            starter.max_concurrent.load(Ordering::SeqCst),
            1,
            "reload_mutex must serialize all pipeline reloads with zero overlap"
        );
        assert_eq!(starter.in_flight.load(Ordering::SeqCst), 0);

        let _ = fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn concurrent_devices_revoke_and_touch_last_seen_never_unrevokes() {
        let dir = temp_test_dir("revoke-touch-race");
        let devices_path = dir.join("devices.json");
        let cp = ControlPlane::for_selftest(&dir, "host".to_string(), "ep".to_string());
        let shared_lock = cp.devices_lock();

        for iter in 0..25usize {
            let dev_identity = HostIdentity::generate(Some(format!("dev-{iter}"))).unwrap();
            let remote_id = dev_identity.endpoint_id();
            let dev_id = {
                let _g = shared_lock.lock().await;
                let mut reg = DeviceRegistry::load(&devices_path).unwrap();
                let dev =
                    reg.upsert_device(&remote_id, format!("Pixel {iter}"), DevicePlatform::Android);
                reg.save_0600(&devices_path).unwrap();
                dev.device_id
            };

            let revoke_cp = Arc::clone(&cp);
            let revoke_id = dev_id.clone();
            let revoke_task = tokio::spawn(async move {
                revoke_cp
                    .handle_request(
                        "dev_caller",
                        rpc("rev", "devices.revoke", json!({ "device_id": revoke_id })),
                    )
                    .await
            });

            let mut touch_tasks = Vec::new();
            for _ in 0..4 {
                let p = devices_path.clone();
                let l = Arc::clone(&shared_lock);
                touch_tasks.push(tokio::spawn(async move {
                    for _ in 0..8 {
                        let _ = crate::transport::iroh_app::touch_device_last_seen_locked(
                            &p, &l, &remote_id,
                        )
                        .await;
                        tokio::task::yield_now().await;
                    }
                }));
            }

            let rev_resp = revoke_task.await.unwrap();
            assert!(
                rev_resp.ok,
                "revoke failed on iter {iter}: {:?}",
                rev_resp.error
            );
            for t in touch_tasks {
                t.await.unwrap();
            }

            let final_reg = {
                let _g = shared_lock.lock().await;
                DeviceRegistry::load(&devices_path).unwrap()
            };
            assert!(
                final_reg.is_endpoint_active(&remote_id).is_none(),
                "iter {iter}: revoked device must never be un-revoked by concurrent touch_last_seen"
            );
            assert!(
                final_reg
                    .devices
                    .iter()
                    .any(|d| d.device_id == dev_id && d.revoked_at_unix.is_some()),
                "iter {iter}: expected revoked_at_unix to be persisted"
            );
        }

        let _ = fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn boot_initial_pipeline_racing_with_config_apply_never_drops_config() {
        struct RecordingConfigStarter {
            delay: Duration,
            handle: ActivePipelineHandle,
            applied_speech_voices: Mutex<Vec<Option<String>>>,
            applied_harnesses: Mutex<Vec<String>>,
        }

        #[async_trait]
        impl PipelineStarter for RecordingConfigStarter {
            async fn start_or_reload_speech(
                &self,
                cfg: &AppConfig,
                _secrets: &HashMap<String, String>,
                _assets: &AssetPaths,
                _current: Option<&ActivePipelineHandle>,
            ) -> Result<Option<ActivePipelineHandle>> {
                tokio::time::sleep(self.delay).await;
                self.applied_speech_voices
                    .lock()
                    .unwrap()
                    .push(cfg.speech.tts.voice.clone());
                Ok(Some(self.handle.clone()))
            }

            async fn start_or_reload_backend(
                &self,
                cfg: &AppConfig,
                _secrets: &HashMap<String, String>,
                _assets: &AssetPaths,
                _current: Option<&ActivePipelineHandle>,
            ) -> Result<Option<ActivePipelineHandle>> {
                tokio::time::sleep(self.delay).await;
                self.applied_harnesses
                    .lock()
                    .unwrap()
                    .push(cfg.coordinator.harness.clone());
                Ok(Some(self.handle.clone()))
            }
        }

        let dir = temp_test_dir("boot-race");
        let data_dir = dir.join("data");
        populate_all_dummy_assets(&data_dir);

        let backend = MockBackend::new();
        let (control_tx, _control_rx) = mpsc::unbounded_channel();
        let starter = Arc::new(RecordingConfigStarter {
            delay: Duration::from_millis(50),
            handle: ActivePipelineHandle {
                control_tx,
                backend,
            },
            applied_speech_voices: Mutex::new(Vec::new()),
            applied_harnesses: Mutex::new(Vec::new()),
        });

        let mut initial_cfg = AppConfig::default();
        initial_cfg.transport.mode = "app".to_string();
        initial_cfg.speech.tts.voice = Some("michael".to_string());
        initial_cfg.listening.speaker_verif.voiceprint_path = Some(dir.join("voiceprint.json"));

        let cp = ControlPlane::new(ControlPlaneInit {
            host_name: "desk-linux".to_string(),
            host_endpoint_id: "ep_boot_race".to_string(),
            config_path: dir.join("pace.json"),
            secrets_path: dir.join("secrets.json"),
            devices_path: dir.join("devices.json"),
            devices_lock: Arc::new(tokio::sync::Mutex::new(())),
            data_dir: data_dir.clone(),
            cfg: initial_cfg,
            secrets: HashMap::new(),
            assets_paths: AssetPaths::resolve(Some(&data_dir), None, None, None, None, None),
            pipeline_handle: None,
            pipeline_starter: starter.clone(),
            validation_base_urls: HashMap::new(),
        });

        let boot_cp = Arc::clone(&cp);
        let boot_task = tokio::spawn(async move { boot_cp.boot_initial_pipeline().await });

        // Yield so boot_initial_pipeline enters its slow boot while config.apply arrives.
        tokio::time::sleep(Duration::from_millis(10)).await;
        let apply_resp = cp
            .handle_request(
                "dev_1",
                rpc(
                    "cfg_race",
                    "config.apply",
                    json!({
                        "tts": { "mode": "local", "provider": "pocket", "voice": "eve" },
                        "coordinator": { "harness": "codex", "workspace_dir": dir.to_string_lossy() },
                        "listening_mode": "wake-window"
                    }),
                ),
            )
            .await;
        assert!(apply_resp.ok, "config.apply failed: {:?}", apply_resp.error);
        let boot_res = boot_task.await.unwrap();
        assert!(
            boot_res.is_ok(),
            "boot_initial_pipeline failed: {boot_res:?}"
        );

        // The last speech reload and backend reload MUST reflect the config.apply values.
        let voices = starter.applied_speech_voices.lock().unwrap().clone();
        let harnesses = starter.applied_harnesses.lock().unwrap().clone();
        assert_eq!(
            voices.last().cloned().flatten().as_deref(),
            Some("eve"),
            "expected final applied TTS voice 'eve', got {voices:?}"
        );
        assert_eq!(
            harnesses.last().map(String::as_str),
            Some("codex"),
            "expected final applied harness 'codex', got {harnesses:?}"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn voice_enroll_reset_sends_live_update_voiceprint_clear() {
        let dir = temp_test_dir("vp-reset");
        let cp = ControlPlane::for_selftest(&dir, "host".to_string(), "ep".to_string());
        let vp_path = dir.join("voiceprint.json");

        let mut store = VoiceprintStore::default();
        store.profiles.insert(
            "default".to_string(),
            crate::speech::speaker::VoiceprintProfile {
                name: "default".to_string(),
                model_sha256: "abc123".to_string(),
                centroid: vec![1.0, 0.0],
                loo_min: 0.7,
                loo_mean: 0.8,
                loo_max: 0.9,
                t_base: 0.55,
                t_strict: 0.65,
                clip_count: 5,
                enrolled_at_unix: 1_700_000_000,
            },
        );
        store.save_0600(&vp_path).unwrap();

        let backend = MockBackend::new();
        let (control_tx, mut control_rx) = mpsc::unbounded_channel();
        cp.set_pipeline_handle(ActivePipelineHandle {
            control_tx,
            backend,
        })
        .await;

        let resp = cp
            .handle_request("dev_1", rpc("vr1", "voice.enroll.reset", json!({})))
            .await;
        assert!(resp.ok, "unexpected error: {:?}", resp.error);
        assert_eq!(resp.result.unwrap()["enrolled"], false);

        let ctrl = control_rx
            .try_recv()
            .expect("voice.enroll.reset must notify live pipeline");
        assert!(
            matches!(ctrl, PipelineControl::UpdateVoiceprint(None)),
            "expected UpdateVoiceprint(None)"
        );
        assert!(
            !vp_path.exists(),
            "voice.enroll.reset must delete empty voiceprint.json file"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn voice_set_mode_persists_to_disk_and_publishes_config_updated() {
        let dir = temp_test_dir("voice-set-mode");
        let cp = ControlPlane::for_selftest(&dir, "host".to_string(), "ep".to_string());
        let mut events = cp.subscribe_events();

        let backend = MockBackend::new();
        let (control_tx, mut control_rx) = mpsc::unbounded_channel();
        cp.set_pipeline_handle(ActivePipelineHandle {
            control_tx,
            backend,
        })
        .await;

        let resp = cp
            .handle_request(
                "dev_1",
                rpc("vsm1", "voice.set_mode", json!({ "mode": "wake-window" })),
            )
            .await;
        assert!(resp.ok, "voice.set_mode failed: {:?}", resp.error);

        let ctrl = control_rx.try_recv().expect("expected SetMode control msg");
        assert!(matches!(
            ctrl,
            PipelineControl::SetMode(ListeningMode::WakeWindow)
        ));

        let persisted: AppConfig =
            serde_json::from_str(&fs::read_to_string(dir.join("pace.json")).unwrap()).unwrap();
        assert_eq!(persisted.listening.mode, ListeningMode::WakeWindow);

        let ev = tokio::time::timeout(Duration::from_secs(1), events.recv())
            .await
            .expect("expected config.updated event")
            .unwrap();
        assert_eq!(ev.event, "config.updated");
        assert_eq!(ev.data["active_config"]["listening"]["mode"], "wake-window");

        let _ = fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn voice_enroll_completion_persists_voiceprint_mode_and_publishes_profiles() {
        let dir = temp_test_dir("vp-enroll-complete");
        let cp = ControlPlane::for_selftest(&dir, "host".to_string(), "ep".to_string());
        let vp_path = dir.join("voiceprint.json");

        // Pre-seed a "default" profile so we verify custom active_profile wins after reload.
        let mut initial_store = VoiceprintStore::default();
        initial_store.upsert_active(VoiceprintProfile {
            name: "default".to_string(),
            model_sha256: "sha_default".to_string(),
            centroid: vec![0.0, 1.0],
            loo_min: 0.7,
            loo_mean: 0.8,
            loo_max: 0.9,
            t_base: 0.50,
            t_strict: 0.55,
            clip_count: 5,
            enrolled_at_unix: 1_700_000_000,
        });
        initial_store.save_0600(&vp_path).unwrap();

        let backend = MockBackend::new();
        let (control_tx, mut control_rx) = mpsc::unbounded_channel();
        cp.set_pipeline_handle(ActivePipelineHandle {
            control_tx,
            backend,
        })
        .await;

        // Put host into wake-window first so we verify enrollment flips and persists voiceprint-smart.
        let mode_resp = cp
            .handle_request(
                "dev_1",
                rpc("m1", "voice.set_mode", json!({ "mode": "wake-window" })),
            )
            .await;
        assert!(mode_resp.ok);
        let _ = control_rx.try_recv();

        let mut events = cp.subscribe_events();

        // Simulate pipeline completing enrollment asynchronously (> 50ms timeout path).
        let responder = tokio::spawn(async move {
            let cmd = control_rx.recv().await.expect("expected StartEnrollment");
            match cmd {
                PipelineControl::StartEnrollment { profile, reply_tx } => {
                    assert_eq!(profile, "owner");
                    tokio::time::sleep(Duration::from_millis(80)).await;
                    let _ = reply_tx.send(Ok(VoiceprintProfile {
                        name: profile,
                        model_sha256: "sha_owner".to_string(),
                        centroid: vec![1.0, 0.0],
                        loo_min: 0.72,
                        loo_mean: 0.81,
                        loo_max: 0.88,
                        t_base: 0.52,
                        t_strict: 0.57,
                        clip_count: 5,
                        enrolled_at_unix: 1_735_200_000,
                    }));
                }
                _ => panic!("expected StartEnrollment"),
            }
        });

        let start_resp = cp
            .handle_request(
                "dev_1",
                rpc("e1", "voice.enroll.start", json!({ "profile": "owner" })),
            )
            .await;
        assert!(
            start_resp.ok,
            "voice.enroll.start failed: {:?}",
            start_resp.error
        );
        responder.await.unwrap();

        let mut saw_config_updated = false;
        let mut saw_vp_updated = false;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        while !(saw_config_updated && saw_vp_updated) {
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            let ev = tokio::time::timeout(remaining, events.recv())
                .await
                .expect("timed out waiting for enrollment persistence events")
                .unwrap();
            if ev.event == "config.updated" {
                assert_eq!(
                    ev.data["active_config"]["listening"]["mode"],
                    "voiceprint-smart"
                );
                saw_config_updated = true;
            } else if ev.event == "voice.voiceprint.updated" {
                assert_eq!(ev.data["enrolled"], true);
                assert_eq!(ev.data["active_profile"], "owner");
                let profiles = ev.data["profiles"]
                    .as_array()
                    .expect("voice.voiceprint.updated must include full profiles array");
                assert_eq!(profiles.len(), 2);
                let owner = profiles
                    .iter()
                    .find(|p| p["name"] == "owner")
                    .expect("expected owner profile metadata");
                assert_eq!(owner["clip_count"], 5);
                saw_vp_updated = true;
            }
        }

        let persisted_cfg: AppConfig =
            serde_json::from_str(&fs::read_to_string(dir.join("pace.json")).unwrap()).unwrap();
        assert_eq!(persisted_cfg.listening.mode, ListeningMode::VoiceprintSmart);

        let persisted_store = VoiceprintStore::load(&vp_path).unwrap();
        assert_eq!(persisted_store.active_profile.as_deref(), Some("owner"));
        assert_eq!(persisted_store.active_voiceprint().unwrap().name, "owner");

        let _ = fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn config_apply_updates_and_validates_speaker_verif() {
        let dir = temp_test_dir("cfg-speaker-verif");
        let cp = ControlPlane::for_selftest(&dir, "host".to_string(), "ep".to_string());

        let resp = cp
            .handle_request(
                "dev_1",
                rpc(
                    "sv1",
                    "config.apply",
                    json!({
                        "speaker_verif": {
                            "enabled": false,
                            "min_score_floor": 0.40,
                            "strict_floor": 0.55
                        }
                    }),
                ),
            )
            .await;
        assert!(
            resp.ok,
            "config.apply speaker_verif failed: {:?}",
            resp.error
        );

        let persisted: AppConfig =
            serde_json::from_str(&fs::read_to_string(dir.join("pace.json")).unwrap()).unwrap();
        assert!(!persisted.listening.speaker_verif.enabled);
        assert!((persisted.listening.speaker_verif.min_score_floor - 0.40).abs() < 1e-6);
        assert!((persisted.listening.speaker_verif.strict_floor - 0.55).abs() < 1e-6);

        let bad_resp = cp
            .handle_request(
                "dev_1",
                rpc(
                    "sv2",
                    "config.apply",
                    json!({
                        "speaker_verif": {
                            "strict_floor": 0.99
                        }
                    }),
                ),
            )
            .await;
        assert!(!bad_resp.ok);
        assert_eq!(bad_resp.error.unwrap().code, "INVALID_CONFIG");

        let _ = fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn concurrent_keys_and_config_mutations_preserve_all_updates() {
        let dir = temp_test_dir("concurrent-rmw");
        let data_dir = dir.join("data");
        populate_all_dummy_assets(&data_dir);

        let cp = ControlPlane::new(ControlPlaneInit {
            host_name: "desk-linux".to_string(),
            host_endpoint_id: "ep_rmw".to_string(),
            config_path: dir.join("pace.json"),
            secrets_path: dir.join("secrets.json"),
            devices_path: dir.join("devices.json"),
            devices_lock: Arc::new(tokio::sync::Mutex::new(())),
            data_dir: data_dir.clone(),
            cfg: AppConfig::default(),
            secrets: HashMap::new(),
            assets_paths: AssetPaths::resolve(Some(&data_dir), None, None, None, None, None),
            pipeline_handle: None,
            pipeline_starter: Arc::new(NoopPipelineStarter),
            validation_base_urls: HashMap::new(),
        });

        let k1 = cp.handle_request(
            "dev_1",
            rpc(
                "k1",
                "keys.set",
                json!({ "provider": "inworld", "api_key": "inworld-key-1234567890", "validate": false }),
            ),
        );
        let k2 = cp.handle_request(
            "dev_2",
            rpc(
                "k2",
                "keys.set",
                json!({ "provider": "fish", "api_key": "fish-key-0987654321", "validate": false }),
            ),
        );
        let c1 = cp.handle_request(
            "dev_1",
            rpc("c1", "config.apply", json!({ "ack_policy": "none" })),
        );
        let c2 = cp.handle_request(
            "dev_2",
            rpc("c2", "config.apply", json!({ "host_denoiser": "off" })),
        );

        let (rk1, rk2, rc1, rc2) = tokio::join!(k1, k2, c1, c2);
        assert!(rk1.ok, "rk1={:?}", rk1.error);
        assert!(rk2.ok, "rk2={:?}", rk2.error);
        assert!(rc1.ok, "rc1={:?}", rc1.error);
        assert!(rc2.ok, "rc2={:?}", rc2.error);

        let stored_secrets: HashMap<String, String> =
            serde_json::from_str(&fs::read_to_string(dir.join("secrets.json")).unwrap()).unwrap();
        assert_eq!(
            stored_secrets.get("INWORLD_API_KEY").map(String::as_str),
            Some("inworld-key-1234567890")
        );
        assert_eq!(
            stored_secrets.get("FISH_API_KEY").map(String::as_str),
            Some("fish-key-0987654321")
        );

        let persisted_cfg: AppConfig =
            serde_json::from_str(&fs::read_to_string(dir.join("pace.json")).unwrap()).unwrap();
        assert_eq!(persisted_cfg.ack_policy, AckPolicy::None);
        assert_eq!(persisted_cfg.audio.host_denoiser, HostDenoiserMode::Off);

        let _ = fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    #[ignore = "hits live external HTTPS provider validation endpoints"]
    async fn live_https_provider_key_validation_rejects_dummy_keys() {
        let dir = temp_test_dir("live-https-keys");
        let cp = ControlPlane::for_selftest(&dir, "host".to_string(), "ep".to_string());
        let dummy_key = "pace-invalid-selftest-key-0000000000";
        let providers = [
            "openrouter",
            "deepgram",
            "openai",
            "anthropic",
            "groq",
            "mistral",
        ];

        for provider in providers {
            let resp = cp
                .handle_request(
                    "dev_selftest",
                    rpc(
                        &format!("live_{provider}"),
                        "keys.set",
                        json!({
                            "provider": provider,
                            "api_key": dummy_key,
                            "validate": true,
                        }),
                    ),
                )
                .await;
            println!("live_https_probe provider={provider} resp={resp:?}");

            assert!(
                !resp.ok,
                "provider '{provider}' unexpectedly accepted dummy key: {resp:?}"
            );
            let err = resp
                .error
                .as_ref()
                .expect("rejected keys.set response must carry error details");
            assert_eq!(
                err.code, "INVALID_KEY",
                "provider '{provider}' returned unexpected error code: {err:?}"
            );
            assert!(
                !err.message.contains("pace-invalid-selftest-key"),
                "provider '{provider}' leaked dummy key in error message: {}",
                err.message
            );
            assert!(
                err.message.contains("rejected API key (HTTP 401)")
                    || err.message.contains("rejected API key (HTTP 403)"),
                "provider '{provider}' returned non-401/403 validation error: {}",
                err.message
            );
        }

        let _ = fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn models_catalog_returns_live_t3_provider_and_reasoning_options() {
        use futures_util::{SinkExt, StreamExt};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio_tungstenite::tungstenite::Message;

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                let mut peek = [0u8; 4];
                if stream.peek(&mut peek).await.unwrap_or(0) < 4 {
                    continue;
                }
                if &peek == b"POST" {
                    let mut buf = [0u8; 1024];
                    let _ = stream.read(&mut buf).await;
                    let _ = stream
                        .write_all(
                            b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                        )
                        .await;
                    continue;
                }
                tokio::spawn(async move {
                    let Ok(mut ws) = tokio_tungstenite::accept_async(stream).await else {
                        return;
                    };
                    while let Some(Ok(msg)) = ws.next().await {
                        let Message::Text(txt) = msg else { continue };
                        let Ok(req) = serde_json::from_str::<Value>(&txt) else {
                            continue;
                        };
                        if req.get("_tag").and_then(Value::as_str) != Some("Request") {
                            continue;
                        }
                        if req["tag"].as_str() == Some("server.getConfig") {
                            let rid = req["id"].as_str().unwrap_or("");
                            let exit = json!({
                                "_tag": "Exit",
                                "requestId": rid,
                                "exit": {
                                    "_tag": "Success",
                                    "value": {
                                        "providers": [
                                            {
                                                "instanceId": "antigravity",
                                                "label": "Antigravity",
                                                "enabled": true,
                                                "status": "ready",
                                                "auth": { "status": "authenticated" },
                                                "models": [
                                                    {
                                                        "slug": "gemini-4-neon",
                                                        "name": "Gemini Neon",
                                                        "isDefault": true,
                                                        "capabilities": {
                                                            "optionDescriptors": [
                                                                {
                                                                    "id": "thought_level",
                                                                    "label": "Thinking Level",
                                                                    "type": "select",
                                                                    "currentValue": "high",
                                                                    "role": "reasoning",
                                                                    "options": [
                                                                        { "id": "low", "label": "Low" },
                                                                        { "id": "medium", "label": "Medium" },
                                                                        { "id": "high", "label": "High" },
                                                                        { "id": "xhigh", "label": "Extra" }
                                                                    ]
                                                                }
                                                            ]
                                                        }
                                                    }
                                                ]
                                            },
                                            {
                                                "instanceId": "claudeAgent",
                                                "label": "Claude",
                                                "enabled": true,
                                                "status": "error",
                                                "auth": { "status": "unauthenticated" },
                                                "models": [
                                                    { "slug": "claude-opus-5-6", "name": "Claude Opus 5.6" }
                                                ]
                                            }
                                        ]
                                    }
                                }
                            });
                            let _ = ws.send(Message::Text(exit.to_string().into())).await;
                        }
                    }
                });
            }
        });

        let dir = temp_test_dir("live-t3-catalog");
        let mut cfg = AppConfig::default();
        cfg.transport.mode = "app".to_string();
        cfg.backends = vec![crate::config::BackendEndpointConfig {
            id: "t3code".to_string(),
            url: format!("http://{addr}"),
            token: None,
            token_env: Some("PACE_T3_TOKEN_TEST_UNUSED".to_string()),
            cli_path: None,
        }];
        let cp = ControlPlane::new(ControlPlaneInit {
            host_name: "test-host".to_string(),
            host_endpoint_id: "ep_t3_cat".to_string(),
            config_path: dir.join("pace.json"),
            secrets_path: dir.join("secrets.json"),
            devices_path: dir.join("devices.json"),
            devices_lock: Arc::new(tokio::sync::Mutex::new(())),
            data_dir: dir.join("data"),
            cfg,
            secrets: HashMap::new(),
            assets_paths: AssetPaths::resolve(
                Some(&dir.join("data")),
                None,
                None,
                None,
                None,
                None,
            ),
            pipeline_handle: None,
            pipeline_starter: Arc::new(NoopPipelineStarter),
            validation_base_urls: HashMap::new(),
        });

        let resp = cp
            .handle_request("dev_1", rpc("cat_1", "models.catalog", json!({})))
            .await;
        assert!(resp.ok, "models.catalog failed: {:?}", resp.error);
        let result = resp.result.unwrap();
        let t3 = result["agent"]
            .as_array()
            .unwrap()
            .iter()
            .find(|h| h["id"] == "t3code")
            .expect("missing t3code harness");
        assert_eq!(t3["available"], true);
        let models = t3["models"].as_array().unwrap();
        assert_eq!(
            models.len(),
            1,
            "unauthenticated providers must be excluded: {models:?}"
        );
        let neon = &models[0];
        assert_eq!(neon["id"], "gemini-4-neon");
        assert_eq!(neon["provider_instance_id"], "antigravity");
        assert_eq!(neon["reasoning_option"]["id"], "thought_level");
        assert_eq!(neon["reasoning_option"]["default_value"], "high");

        server.abort();
        let _ = fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn config_apply_returns_reloading_before_client_rpc_timeout_when_boot_is_slow() {
        struct SlowStarter {
            finished: Arc<std::sync::atomic::AtomicBool>,
        }

        #[async_trait]
        impl PipelineStarter for SlowStarter {
            async fn start_or_reload_speech(
                &self,
                _cfg: &AppConfig,
                _secrets: &HashMap<String, String>,
                _assets: &AssetPaths,
                _current: Option<&ActivePipelineHandle>,
            ) -> Result<Option<ActivePipelineHandle>> {
                tokio::time::sleep(Duration::from_millis(250)).await;
                self.finished.store(true, Ordering::SeqCst);
                Ok(None)
            }

            async fn start_or_reload_backend(
                &self,
                _cfg: &AppConfig,
                _secrets: &HashMap<String, String>,
                _assets: &AssetPaths,
                _current: Option<&ActivePipelineHandle>,
            ) -> Result<Option<ActivePipelineHandle>> {
                Ok(None)
            }
        }

        let dir = temp_test_dir("slow-config-apply");
        let data_dir = dir.join("data");
        populate_all_dummy_assets(&data_dir);
        let finished = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let mut cfg = AppConfig::default();
        cfg.transport.mode = "app".to_string();
        cfg.listening.speaker_verif.voiceprint_path = Some(dir.join("voiceprint.json"));

        let cp = ControlPlane::new(ControlPlaneInit {
            host_name: "desk".to_string(),
            host_endpoint_id: "ep_slow".to_string(),
            config_path: dir.join("pace.json"),
            secrets_path: dir.join("secrets.json"),
            devices_path: dir.join("devices.json"),
            devices_lock: Arc::new(tokio::sync::Mutex::new(())),
            data_dir: data_dir.clone(),
            cfg,
            secrets: HashMap::new(),
            assets_paths: AssetPaths::resolve(Some(&data_dir), None, None, None, None, None),
            pipeline_handle: None,
            pipeline_starter: Arc::new(SlowStarter {
                finished: Arc::clone(&finished),
            }),
            validation_base_urls: HashMap::new(),
        });
        cp.set_config_apply_inline_timeout_ms(50);

        let started = std::time::Instant::now();
        let resp = cp
            .handle_request(
                "dev_1",
                rpc(
                    "cfg_slow",
                    "config.apply",
                    json!({
                        "coordinator": {
                            "harness": "t3code",
                            "model": "gemini-4-neon",
                            "model_selection": {
                                "instanceId": "antigravity",
                                "model": "gemini-4-neon",
                                "options": { "thought_level": "high" }
                            }
                        }
                    }),
                ),
            )
            .await;
        assert!(
            started.elapsed() < Duration::from_millis(200),
            "config.apply must not block past inline timeout: {:?}",
            started.elapsed()
        );
        assert!(resp.ok, "slow config.apply failed: {:?}", resp.error);
        let res = resp.result.unwrap();
        assert_eq!(res["applied"], true);
        assert_eq!(res["reloading"], true);
        assert_eq!(
            res["active_config"]["coordinator"]["model_selection"]["options"]["thought_level"],
            "high"
        );

        tokio::time::sleep(Duration::from_millis(280)).await;
        assert!(
            finished.load(Ordering::SeqCst),
            "background reload task must still run to completion"
        );

        let _ = fs::remove_dir_all(&dir);
    }
}
