use crate::assets::{default_config_dir, write_bytes_0600};
use crate::config::check_secret_file_mode;
use anyhow::{Context, Result, bail};
use base64::Engine as _;
use base64::engine::general_purpose::{STANDARD as BASE64_STANDARD, URL_SAFE_NO_PAD};
use iroh::{EndpointId, SecretKey};
use qrcode::{Color, EcLevel, QrCode};
use ring::rand::{SecureRandom, SystemRandom};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::fmt;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const IDENTITY_SCHEMA_VERSION: u32 = 1;
const REGISTRY_SCHEMA_VERSION: u32 = 1;
const MAX_DISPLAY_NAME_LEN: usize = 64;
const PAIRING_URI_PREFIX: &str = "pace://p1?";

/// Unambiguous 32-character alphabet (omits 0/O, 1/I) so uniform indexing via `byte & 0x1F` has zero bias.
const MANUAL_CODE_ALPHABET: &[u8; 32] = b"ABCDEFGHJKLMNPQRSTUVWXYZ23456789";

pub const DEFAULT_PAIRING_TTL: Duration = Duration::from_secs(300);
pub const DEFAULT_MAX_PAIRING_ATTEMPTS: u32 = 5;

pub fn default_identity_path() -> PathBuf {
    default_config_dir().join("identity.json")
}

pub fn default_devices_path() -> PathBuf {
    default_config_dir().join("devices.json")
}

#[derive(Debug, Clone)]
pub struct HostIdentity {
    pub secret_key: SecretKey,
    pub host_name: String,
}

#[derive(Debug, Serialize, Deserialize)]
struct IdentityFile {
    version: u32,
    secret_key_b64: String,
    endpoint_id: String,
    host_name: String,
    #[serde(default)]
    created_at_unix: u64,
}

impl HostIdentity {
    pub fn generate(host_name: Option<String>) -> Result<Self> {
        let rng = SystemRandom::new();
        let mut seed = [0u8; 32];
        rng.fill(&mut seed)
            .map_err(|_| anyhow::anyhow!("CSPRNG failed while generating host identity"))?;
        let secret_key = SecretKey::from_bytes(&seed);
        seed.fill(0);

        let resolved_name = host_name
            .as_deref()
            .and_then(|n| sanitize_name(n, MAX_DISPLAY_NAME_LEN))
            .unwrap_or_else(default_host_name);

        Ok(Self {
            secret_key,
            host_name: resolved_name,
        })
    }

    pub fn load_or_create(path: &Path) -> Result<Self> {
        match std::fs::symlink_metadata(path) {
            Ok(_) => Self::load(path),
            Err(e) if e.kind() == ErrorKind::NotFound => {
                let identity = Self::generate(None)?;
                identity.save_0600(path)?;
                Ok(identity)
            }
            Err(e) => Err(e).with_context(|| format!("Failed to inspect {}", path.display())),
        }
    }

    pub fn load(path: &Path) -> Result<Self> {
        check_secret_file_mode(path)?;
        let raw = std::fs::read_to_string(path)
            .with_context(|| format!("Failed to read host identity {}", path.display()))?;
        let file: IdentityFile = serde_json::from_str(&raw)
            .with_context(|| format!("Invalid JSON in host identity {}", path.display()))?;
        if file.version != IDENTITY_SCHEMA_VERSION {
            bail!(
                "Unsupported host identity version {} in {} (expected {})",
                file.version,
                path.display(),
                IDENTITY_SCHEMA_VERSION
            );
        }

        let mut key_bytes = BASE64_STANDARD
            .decode(file.secret_key_b64.trim())
            .with_context(|| format!("Invalid secret_key_b64 in {}", path.display()))?;
        if key_bytes.len() != 32 {
            key_bytes.fill(0);
            bail!(
                "Invalid secret_key_b64 length {} in {} (expected 32 bytes)",
                key_bytes.len(),
                path.display()
            );
        }
        let mut seed = [0u8; 32];
        seed.copy_from_slice(&key_bytes);
        key_bytes.fill(0);
        let secret_key = SecretKey::from_bytes(&seed);
        seed.fill(0);

        let expected_id = secret_key.public();
        let stored_id = EndpointId::from_str(file.endpoint_id.trim())
            .with_context(|| format!("Invalid endpoint_id in {}", path.display()))?;
        if stored_id != expected_id {
            bail!(
                "Host identity {} endpoint_id mismatch: stored {} != derived {}",
                path.display(),
                stored_id,
                expected_id
            );
        }

        let host_name =
            sanitize_name(&file.host_name, MAX_DISPLAY_NAME_LEN).unwrap_or_else(default_host_name);

        Ok(Self {
            secret_key,
            host_name,
        })
    }

    pub fn save_0600(&self, path: &Path) -> Result<()> {
        let mut raw_key = self.secret_key.to_bytes();
        let secret_key_b64 = BASE64_STANDARD.encode(raw_key);
        raw_key.fill(0);

        let file = IdentityFile {
            version: IDENTITY_SCHEMA_VERSION,
            secret_key_b64,
            endpoint_id: self.endpoint_id().to_string(),
            host_name: self.host_name.clone(),
            created_at_unix: now_unix_secs(),
        };
        let body = serde_json::to_vec_pretty(&file)?;
        write_bytes_0600(path, &body)
    }

    pub fn endpoint_id(&self) -> EndpointId {
        self.secret_key.public()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum DevicePlatform {
    Android,
}

impl fmt::Display for DevicePlatform {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Android => f.write_str("android"),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PairedDevice {
    pub device_id: String,
    pub endpoint_id: String,
    pub name: String,
    pub platform: DevicePlatform,
    pub paired_at_unix: u64,
    pub last_seen_unix: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revoked_at_unix: Option<u64>,
}

pub fn device_id_for_endpoint(endpoint_id: &EndpointId) -> String {
    let digest = Sha256::digest(endpoint_id.as_bytes());
    let mut id = String::with_capacity(4 + 16);
    id.push_str("dev_");
    for b in &digest[..8] {
        use std::fmt::Write as _;
        let _ = write!(id, "{b:02x}");
    }
    id
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeviceRegistry {
    #[serde(default = "default_registry_version")]
    pub version: u32,
    #[serde(default)]
    pub devices: Vec<PairedDevice>,
}

impl Default for DeviceRegistry {
    fn default() -> Self {
        Self {
            version: REGISTRY_SCHEMA_VERSION,
            devices: Vec::new(),
        }
    }
}

fn default_registry_version() -> u32 {
    REGISTRY_SCHEMA_VERSION
}

impl DeviceRegistry {
    pub fn load(path: &Path) -> Result<Self> {
        match std::fs::symlink_metadata(path) {
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(Self::default()),
            Err(e) => {
                return Err(e).with_context(|| format!("Failed to inspect {}", path.display()));
            }
            Ok(_) => {}
        }

        check_secret_file_mode(path)?;
        let raw = std::fs::read_to_string(path)
            .with_context(|| format!("Failed to read device registry {}", path.display()))?;
        let registry: Self = serde_json::from_str(&raw)
            .with_context(|| format!("Invalid JSON in device registry {}", path.display()))?;
        if registry.version != REGISTRY_SCHEMA_VERSION {
            bail!(
                "Unsupported device registry version {} in {} (expected {})",
                registry.version,
                path.display(),
                REGISTRY_SCHEMA_VERSION
            );
        }
        for dev in &registry.devices {
            EndpointId::from_str(&dev.endpoint_id).with_context(|| {
                format!(
                    "Invalid endpoint_id '{}' for device '{}' in {}",
                    dev.endpoint_id,
                    dev.device_id,
                    path.display()
                )
            })?;
        }
        Ok(registry)
    }

    pub fn save_0600(&self, path: &Path) -> Result<()> {
        let body = serde_json::to_vec_pretty(self)?;
        write_bytes_0600(path, &body)
    }

    pub fn is_endpoint_active(&self, endpoint_id: &EndpointId) -> Option<&PairedDevice> {
        self.devices
            .iter()
            .find(|d| d.revoked_at_unix.is_none() && endpoint_matches(&d.endpoint_id, endpoint_id))
    }

    pub fn upsert_device(
        &mut self,
        endpoint_id: &EndpointId,
        name: String,
        platform: DevicePlatform,
    ) -> PairedDevice {
        let now = now_unix_secs();
        let device_id = device_id_for_endpoint(endpoint_id);
        let endpoint_str = endpoint_id.to_string();
        let clean_name = sanitize_name(&name, MAX_DISPLAY_NAME_LEN)
            .unwrap_or_else(|| "Android Device".to_string());

        if let Some(existing) = self
            .devices
            .iter_mut()
            .find(|d| endpoint_matches(&d.endpoint_id, endpoint_id))
        {
            existing.device_id = device_id;
            existing.endpoint_id = endpoint_str;
            existing.name = clean_name;
            existing.platform = platform;
            existing.paired_at_unix = now;
            existing.last_seen_unix = now;
            existing.revoked_at_unix = None;
            return existing.clone();
        }

        let created = PairedDevice {
            device_id,
            endpoint_id: endpoint_str,
            name: clean_name,
            platform,
            paired_at_unix: now,
            last_seen_unix: now,
            revoked_at_unix: None,
        };
        self.devices.push(created.clone());
        created
    }

    pub fn touch_last_seen(&mut self, endpoint_id: &EndpointId) {
        let now = now_unix_secs();
        if let Some(dev) = self
            .devices
            .iter_mut()
            .find(|d| d.revoked_at_unix.is_none() && endpoint_matches(&d.endpoint_id, endpoint_id))
        {
            dev.last_seen_unix = now;
        }
    }

    pub fn revoke(&mut self, device_id: &str) -> bool {
        let now = now_unix_secs();
        if let Some(dev) = self
            .devices
            .iter_mut()
            .find(|d| d.device_id == device_id && d.revoked_at_unix.is_none())
        {
            dev.revoked_at_unix = Some(now);
            return true;
        }
        false
    }

    pub fn revoke_all(&mut self) -> usize {
        let now = now_unix_secs();
        let mut count = 0usize;
        for dev in &mut self.devices {
            if dev.revoked_at_unix.is_none() {
                dev.revoked_at_unix = Some(now);
                count += 1;
            }
        }
        count
    }

    pub fn active_devices(&self) -> Vec<&PairedDevice> {
        self.devices
            .iter()
            .filter(|d| d.revoked_at_unix.is_none())
            .collect()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PairingError {
    NoActiveToken,
    Expired,
    TooManyAttempts,
    InvalidToken,
}

impl fmt::Display for PairingError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NoActiveToken => f.write_str("no active pairing token"),
            Self::Expired => f.write_str("pairing token expired"),
            Self::TooManyAttempts => f.write_str("too many failed pairing attempts"),
            Self::InvalidToken => f.write_str("invalid pairing token"),
        }
    }
}

impl std::error::Error for PairingError {}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PairingTokenInfo {
    pub token: String,
    pub manual_code: String,
    pub expires_in_secs: u64,
}

#[derive(Debug, Clone)]
struct ActivePairingToken {
    token: String,
    manual_code: String,
    manual_code_normalized: String,
    expires_at: Instant,
    failed_attempts: u32,
}

#[derive(Debug, Clone)]
pub struct PairingManager {
    ttl: Duration,
    max_attempts: u32,
    active: Option<ActivePairingToken>,
}

impl Default for PairingManager {
    fn default() -> Self {
        Self::new()
    }
}

impl PairingManager {
    pub fn new() -> Self {
        Self::with_limits(DEFAULT_PAIRING_TTL, DEFAULT_MAX_PAIRING_ATTEMPTS)
    }

    pub fn with_limits(ttl: Duration, max_attempts: u32) -> Self {
        Self {
            ttl,
            max_attempts: max_attempts.max(1),
            active: None,
        }
    }

    pub fn issue_token(&mut self, now: Instant) -> Result<PairingTokenInfo> {
        let rng = SystemRandom::new();
        let mut token_bytes = [0u8; 16];
        rng.fill(&mut token_bytes)
            .map_err(|_| anyhow::anyhow!("CSPRNG failed while issuing pairing token"))?;
        let token = URL_SAFE_NO_PAD.encode(token_bytes);
        token_bytes.fill(0);

        let mut code_bytes = [0u8; 6];
        rng.fill(&mut code_bytes)
            .map_err(|_| anyhow::anyhow!("CSPRNG failed while issuing manual pairing code"))?;
        let mut manual_code = String::with_capacity(7);
        for (idx, b) in code_bytes.iter().enumerate() {
            if idx == 4 {
                manual_code.push('-');
            }
            manual_code.push(MANUAL_CODE_ALPHABET[(b & 0x1F) as usize] as char);
        }
        code_bytes.fill(0);

        let manual_code_normalized = normalize_manual_code(&manual_code);
        self.active = Some(ActivePairingToken {
            token: token.clone(),
            manual_code: manual_code.clone(),
            manual_code_normalized,
            expires_at: now + self.ttl,
            failed_attempts: 0,
        });

        Ok(PairingTokenInfo {
            token,
            manual_code,
            expires_in_secs: self.ttl.as_secs(),
        })
    }

    pub fn active_token(&self, now: Instant) -> Option<PairingTokenInfo> {
        let active = self.active.as_ref()?;
        if now >= active.expires_at || active.failed_attempts >= self.max_attempts {
            return None;
        }
        let remaining = active.expires_at.saturating_duration_since(now).as_secs();
        Some(PairingTokenInfo {
            token: active.token.clone(),
            manual_code: active.manual_code.clone(),
            expires_in_secs: remaining,
        })
    }

    pub fn has_active_token(&self, now: Instant) -> bool {
        self.active_token(now).is_some()
    }

    pub fn verify_and_consume(
        &mut self,
        candidate_token: &str,
        now: Instant,
    ) -> std::result::Result<(), PairingError> {
        let Some(active) = self.active.as_mut() else {
            return Err(PairingError::NoActiveToken);
        };

        if now >= active.expires_at {
            self.active = None;
            return Err(PairingError::Expired);
        }
        if active.failed_attempts >= self.max_attempts {
            self.active = None;
            return Err(PairingError::TooManyAttempts);
        }

        let normalized_candidate = normalize_manual_code(candidate_token);
        let token_matches = ct_eq(active.token.as_bytes(), candidate_token.as_bytes());
        let manual_matches = ct_eq(
            active.manual_code_normalized.as_bytes(),
            normalized_candidate.as_bytes(),
        );
        if token_matches | manual_matches {
            self.active = None;
            return Ok(());
        }

        active.failed_attempts = active.failed_attempts.saturating_add(1);
        if active.failed_attempts >= self.max_attempts {
            self.active = None;
            Err(PairingError::TooManyAttempts)
        } else {
            Err(PairingError::InvalidToken)
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedPairingUri {
    pub endpoint_id: EndpointId,
    pub token: String,
    pub relay_url: Option<String>,
    pub addr_hint: Option<String>,
}

pub fn build_pairing_uri(
    endpoint_id: &EndpointId,
    token: &str,
    relay_url: Option<&str>,
    addr_hint: Option<&str>,
) -> String {
    let mut uri = format!(
        "{PAIRING_URI_PREFIX}e={endpoint_id}&t={}",
        percent_encode_query_value(token)
    );
    if let Some(relay) = relay_url.map(str::trim).filter(|s| !s.is_empty()) {
        uri.push_str("&r=");
        uri.push_str(&percent_encode_query_value(relay));
    }
    if let Some(addr) = addr_hint.map(str::trim).filter(|s| !s.is_empty()) {
        uri.push_str("&a=");
        uri.push_str(&percent_encode_query_value(addr));
    }
    uri
}

pub fn parse_pairing_uri(uri: &str) -> Result<ParsedPairingUri> {
    let Some(query) = uri.strip_prefix(PAIRING_URI_PREFIX) else {
        bail!("Pairing URI must start with '{PAIRING_URI_PREFIX}'");
    };
    if query.is_empty() {
        bail!("Pairing URI query is empty");
    }

    let mut endpoint_raw: Option<String> = None;
    let mut token: Option<String> = None;
    let mut relay_url: Option<String> = None;
    let mut addr_hint: Option<String> = None;

    for pair in query.split('&') {
        if pair.is_empty() {
            bail!("Pairing URI contains an empty query segment");
        }
        let Some((key, raw_val)) = pair.split_once('=') else {
            bail!("Malformed pairing URI parameter '{pair}': missing '='");
        };
        if raw_val.is_empty() {
            bail!("Pairing URI parameter '{key}' must not be empty");
        }
        if raw_val.bytes().any(|b| b <= 0x20 || b == 0x7F || b == b'#') {
            bail!("Pairing URI parameter '{key}' contains illegal raw characters");
        }
        let decoded = percent_decode_query_value(raw_val)
            .with_context(|| format!("Invalid percent-encoding in parameter '{key}'"))?;
        if decoded.trim().is_empty() || decoded.chars().any(char::is_control) {
            bail!("Pairing URI parameter '{key}' is blank or contains control characters");
        }

        match key {
            "e" => {
                if endpoint_raw.replace(decoded).is_some() {
                    bail!("Duplicate 'e' parameter in pairing URI");
                }
            }
            "t" => {
                if token.replace(decoded).is_some() {
                    bail!("Duplicate 't' parameter in pairing URI");
                }
            }
            "r" => {
                if relay_url.replace(decoded).is_some() {
                    bail!("Duplicate 'r' parameter in pairing URI");
                }
            }
            "a" => {
                if addr_hint.replace(decoded).is_some() {
                    bail!("Duplicate 'a' parameter in pairing URI");
                }
            }
            other => bail!("Unknown pairing URI parameter '{other}'"),
        }
    }

    let endpoint_str = endpoint_raw.context("Pairing URI missing required 'e' parameter")?;
    let endpoint_id = EndpointId::from_str(&endpoint_str)
        .with_context(|| format!("Invalid endpoint id '{endpoint_str}' in pairing URI"))?;
    let token = token.context("Pairing URI missing required 't' parameter")?;
    if token.chars().any(char::is_whitespace) {
        bail!("Pairing URI token must not contain whitespace");
    }

    Ok(ParsedPairingUri {
        endpoint_id,
        token,
        relay_url,
        addr_hint,
    })
}

pub fn render_terminal_qr(uri: &str) -> Result<String> {
    if uri.is_empty() {
        bail!("Cannot render QR code for empty URI");
    }
    let code = QrCode::with_error_correction_level(uri.as_bytes(), EcLevel::M)
        .map_err(|e| anyhow::anyhow!("Failed to encode pairing URI as QR code: {e}"))?;
    let width = code.width();
    let quiet = 1usize;
    let total = width + 2 * quiet;

    let is_dark = |x: usize, y: usize| -> bool {
        if x < quiet || y < quiet || x >= quiet + width || y >= quiet + width {
            return false;
        }
        code[(x - quiet, y - quiet)] == Color::Dark
    };

    let rows = total.div_ceil(2);
    let mut out = String::with_capacity(rows * (total * 3 + 1));
    for row_idx in 0..rows {
        if row_idx > 0 {
            out.push('\n');
        }
        let y_top = row_idx * 2;
        let y_bot = y_top + 1;
        for x in 0..total {
            let top = is_dark(x, y_top);
            let bot = y_bot < total && is_dark(x, y_bot);
            let ch = match (top, bot) {
                (false, false) => ' ',
                (true, false) => '▀',
                (false, true) => '▄',
                (true, true) => '█',
            };
            out.push(ch);
        }
    }
    Ok(out)
}

#[allow(deprecated)]
fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    ring::constant_time::verify_slices_are_equal(a, b).is_ok()
}

fn normalize_manual_code(input: &str) -> String {
    input
        .chars()
        .filter(|c| *c != '-' && !c.is_whitespace())
        .map(|c| c.to_ascii_uppercase())
        .collect()
}

fn endpoint_matches(stored: &str, target: &EndpointId) -> bool {
    if stored == target.to_string() {
        return true;
    }
    EndpointId::from_str(stored)
        .map(|parsed| parsed == *target)
        .unwrap_or(false)
}

fn default_host_name() -> String {
    if let Ok(env_name) = std::env::var("HOSTNAME")
        && let Some(clean) = sanitize_name(&env_name, MAX_DISPLAY_NAME_LEN)
    {
        return clean;
    }
    if let Ok(etc_name) = std::fs::read_to_string("/etc/hostname")
        && let Some(clean) = sanitize_name(&etc_name, MAX_DISPLAY_NAME_LEN)
    {
        return clean;
    }
    "pace-host".to_string()
}

fn sanitize_name(raw: &str, max_chars: usize) -> Option<String> {
    let mut out = String::new();
    let mut prev_space = true;
    for ch in raw.chars() {
        if ch.is_control() {
            continue;
        }
        if ch.is_whitespace() {
            if !prev_space {
                out.push(' ');
                prev_space = true;
            }
        } else {
            out.push(ch);
            prev_space = false;
        }
        if out.chars().count() >= max_chars {
            break;
        }
    }
    let trimmed = out.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_string())
    }
}

fn now_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

fn percent_encode_query_value(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for b in input.bytes() {
        if matches!(
            b,
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~'
        ) {
            out.push(b as char);
        } else {
            use std::fmt::Write as _;
            let _ = write!(out, "%{b:02X}");
        }
    }
    out
}

fn percent_decode_query_value(input: &str) -> Result<String> {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            if i + 2 >= bytes.len() {
                bail!("Truncated percent-escape");
            }
            let hi = decode_hex_nibble(bytes[i + 1])?;
            let lo = decode_hex_nibble(bytes[i + 2])?;
            out.push((hi << 4) | lo);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).context("Percent-decoded value is not valid UTF-8")
}

fn decode_hex_nibble(b: u8) -> Result<u8> {
    match b {
        b'0'..=b'9' => Ok(b - b'0'),
        b'a'..=b'f' => Ok(b - b'a' + 10),
        b'A'..=b'F' => Ok(b - b'A' + 10),
        _ => bail!("Invalid hex digit '{}' in percent-escape", b as char),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn unique_temp_dir(prefix: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "pace-pairing-test-{prefix}-{}-{nanos}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn identity_save_load_0600_and_bad_mode_refused() {
        let dir = unique_temp_dir("identity");
        let path = dir.join("identity.json");

        let created = HostIdentity::load_or_create(&path).unwrap();
        assert!(path.is_file());
        assert!(!created.host_name.is_empty());

        let reloaded = HostIdentity::load_or_create(&path).unwrap();
        assert_eq!(created.endpoint_id(), reloaded.endpoint_id());
        assert_eq!(
            created.secret_key.to_bytes(),
            reloaded.secret_key.to_bytes()
        );
        assert_eq!(created.host_name, reloaded.host_name);

        let custom = HostIdentity::generate(Some("  workstation-01  ".to_string())).unwrap();
        assert_eq!(custom.host_name, "workstation-01");
        custom.save_0600(&path).unwrap();
        let loaded_custom = HostIdentity::load(&path).unwrap();
        assert_eq!(loaded_custom.endpoint_id(), custom.endpoint_id());
        assert_eq!(loaded_custom.host_name, "workstation-01");

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);

            fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
            let err = HostIdentity::load(&path).unwrap_err();
            assert!(
                err.to_string().contains("chmod 600"),
                "unexpected error: {err}"
            );
        }

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn device_registry_upsert_lookup_revoke_and_repair() {
        let dir = unique_temp_dir("devices");
        let path = dir.join("devices.json");

        let mut reg = DeviceRegistry::load(&path).unwrap();
        assert_eq!(reg.version, 1);
        assert!(reg.devices.is_empty());

        let dev1_id = HostIdentity::generate(None).unwrap().endpoint_id();
        let dev2_id = HostIdentity::generate(None).unwrap().endpoint_id();

        let expected_dev1 = device_id_for_endpoint(&dev1_id);
        assert!(expected_dev1.starts_with("dev_"));
        assert_eq!(expected_dev1.len(), 20);

        let d1 = reg.upsert_device(&dev1_id, "Pixel 9 Pro".to_string(), DevicePlatform::Android);
        assert_eq!(d1.device_id, expected_dev1);
        assert_eq!(d1.platform, DevicePlatform::Android);
        assert_eq!(d1.name, "Pixel 9 Pro");
        assert!(d1.revoked_at_unix.is_none());

        let long_name = format!("   {}\x07   ", "A".repeat(120));
        let d2 = reg.upsert_device(&dev2_id, long_name, DevicePlatform::Android);
        assert_eq!(d2.name.chars().count(), MAX_DISPLAY_NAME_LEN);
        assert_eq!(reg.active_devices().len(), 2);
        assert_eq!(
            reg.is_endpoint_active(&dev1_id)
                .map(|d| d.device_id.as_str()),
            Some(d1.device_id.as_str())
        );

        reg.touch_last_seen(&dev1_id);
        reg.save_0600(&path).unwrap();
        let mut loaded = DeviceRegistry::load(&path).unwrap();
        assert_eq!(loaded.devices.len(), 2);

        assert!(loaded.revoke(&d1.device_id));
        assert!(!loaded.revoke(&d1.device_id));
        assert!(loaded.is_endpoint_active(&dev1_id).is_none());
        assert_eq!(loaded.active_devices().len(), 1);

        // Re-pairing the revoked endpoint clears revoked_at_unix and updates the name.
        let repaired = loaded.upsert_device(&dev1_id, "   ".to_string(), DevicePlatform::Android);
        assert_eq!(repaired.device_id, d1.device_id);
        assert_eq!(repaired.name, "Android Device");
        assert!(repaired.revoked_at_unix.is_none());
        assert!(loaded.is_endpoint_active(&dev1_id).is_some());
        assert_eq!(loaded.devices.len(), 2);

        assert_eq!(loaded.revoke_all(), 2);
        assert_eq!(loaded.revoke_all(), 0);
        assert!(loaded.active_devices().is_empty());

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            loaded.save_0600(&path).unwrap();
            fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
            assert!(DeviceRegistry::load(&path).is_err());
        }

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn pairing_manager_single_use_ttl_and_lockout() {
        let mut mgr = PairingManager::with_limits(Duration::from_secs(60), 3);
        let t0 = Instant::now();

        assert!(!mgr.has_active_token(t0));
        assert_eq!(
            mgr.verify_and_consume("anything", t0),
            Err(PairingError::NoActiveToken)
        );

        // Single-use success.
        let info = mgr.issue_token(t0).unwrap();
        assert_eq!(info.token.len(), 22);
        assert_eq!(info.manual_code.len(), 7);
        assert_eq!(info.expires_in_secs, 60);
        assert!(mgr.has_active_token(t0));
        assert_eq!(
            mgr.active_token(t0 + Duration::from_secs(15))
                .unwrap()
                .expires_in_secs,
            45
        );

        assert_eq!(
            mgr.verify_and_consume(&info.token, t0 + Duration::from_secs(10)),
            Ok(())
        );
        assert!(!mgr.has_active_token(t0 + Duration::from_secs(10)));
        assert_eq!(
            mgr.verify_and_consume(&info.token, t0 + Duration::from_secs(11)),
            Err(PairingError::NoActiveToken)
        );

        // TTL expiry clears active token.
        let info2 = mgr.issue_token(t0).unwrap();
        assert!(!mgr.has_active_token(t0 + Duration::from_secs(60)));
        assert_eq!(
            mgr.verify_and_consume(&info2.token, t0 + Duration::from_secs(60)),
            Err(PairingError::Expired)
        );
        assert_eq!(
            mgr.verify_and_consume(&info2.token, t0 + Duration::from_secs(61)),
            Err(PairingError::NoActiveToken)
        );

        // Rate-limit lockout invalidates token on max_attempts failure.
        let info3 = mgr.issue_token(t0).unwrap();
        assert_eq!(
            mgr.verify_and_consume("wrong-1", t0),
            Err(PairingError::InvalidToken)
        );
        assert_eq!(
            mgr.verify_and_consume("wrong-2", t0),
            Err(PairingError::InvalidToken)
        );
        assert!(mgr.has_active_token(t0));
        assert_eq!(
            mgr.verify_and_consume("wrong-3", t0),
            Err(PairingError::TooManyAttempts)
        );
        assert!(!mgr.has_active_token(t0));
        assert_eq!(
            mgr.verify_and_consume(&info3.token, t0),
            Err(PairingError::NoActiveToken)
        );
    }

    #[test]
    fn pairing_manager_manual_code_normalization_lockout_and_replay() {
        let mut mgr = PairingManager::with_limits(Duration::from_secs(300), 5);
        let t0 = Instant::now();

        // Exact manual code (with dash) succeeds and rejects replay of both manual code and token.
        let info1 = mgr.issue_token(t0).unwrap();
        assert_eq!(
            mgr.verify_and_consume(&info1.manual_code, t0 + Duration::from_secs(5)),
            Ok(())
        );
        assert_eq!(
            mgr.verify_and_consume(&info1.manual_code, t0 + Duration::from_secs(6)),
            Err(PairingError::NoActiveToken)
        );
        assert_eq!(
            mgr.verify_and_consume(&info1.token, t0 + Duration::from_secs(6)),
            Err(PairingError::NoActiveToken)
        );

        // Case-insensitive without dash succeeds and consumes token.
        let info2 = mgr.issue_token(t0).unwrap();
        let lower_no_dash = info2.manual_code.replace('-', "").to_ascii_lowercase();
        assert_eq!(lower_no_dash.len(), 6);
        assert_eq!(
            mgr.verify_and_consume(&lower_no_dash, t0 + Duration::from_secs(10)),
            Ok(())
        );
        assert_eq!(
            mgr.verify_and_consume(&lower_no_dash, t0 + Duration::from_secs(11)),
            Err(PairingError::NoActiveToken)
        );

        // Mixed case with surrounding/internal whitespace and extra dashes succeeds.
        let info3 = mgr.issue_token(t0).unwrap();
        let chars: Vec<char> = info3.manual_code.replace('-', "").chars().collect();
        let messy = format!(
            "  {}{}-{} {} - {}{}\t",
            chars[0].to_ascii_lowercase(),
            chars[1],
            chars[2].to_ascii_lowercase(),
            chars[3],
            chars[4].to_ascii_lowercase(),
            chars[5]
        );
        assert_eq!(
            mgr.verify_and_consume(&messy, t0 + Duration::from_secs(20)),
            Ok(())
        );
        assert_eq!(
            mgr.verify_and_consume(&info3.manual_code, t0 + Duration::from_secs(21)),
            Err(PairingError::NoActiveToken)
        );

        // Expired manual code fails with Expired.
        let info4 = mgr.issue_token(t0).unwrap();
        assert_eq!(
            mgr.verify_and_consume(&info4.manual_code, t0 + Duration::from_secs(300)),
            Err(PairingError::Expired)
        );

        // Wrong manual codes consume attempt budget and trigger 5-attempt lockout.
        let info5 = mgr.issue_token(t0).unwrap();
        let wrong_code = if info5.manual_code.starts_with('A') {
            "BBBB-BB"
        } else {
            "AAAA-AA"
        };
        for _ in 0..4 {
            assert_eq!(
                mgr.verify_and_consume(wrong_code, t0 + Duration::from_secs(1)),
                Err(PairingError::InvalidToken)
            );
        }
        assert!(mgr.has_active_token(t0 + Duration::from_secs(1)));
        assert_eq!(
            mgr.verify_and_consume(wrong_code, t0 + Duration::from_secs(1)),
            Err(PairingError::TooManyAttempts)
        );
        assert!(!mgr.has_active_token(t0 + Duration::from_secs(1)));
        assert_eq!(
            mgr.verify_and_consume(&info5.manual_code, t0 + Duration::from_secs(2)),
            Err(PairingError::NoActiveToken)
        );
        assert_eq!(
            mgr.verify_and_consume(&info5.token, t0 + Duration::from_secs(2)),
            Err(PairingError::NoActiveToken)
        );
    }

    #[test]
    fn pairing_uri_roundtrip_and_malformed_rejected() {
        let ep = HostIdentity::generate(None).unwrap().endpoint_id();
        let mut mgr = PairingManager::new();
        let token = mgr.issue_token(Instant::now()).unwrap().token;

        let compact = build_pairing_uri(&ep, &token, None, None);
        assert!(
            compact.len() <= 140,
            "compact URI too long ({} bytes): {compact}",
            compact.len()
        );
        let parsed_compact = parse_pairing_uri(&compact).unwrap();
        assert_eq!(parsed_compact.endpoint_id, ep);
        assert_eq!(parsed_compact.token, token);
        assert_eq!(parsed_compact.relay_url, None);
        assert_eq!(parsed_compact.addr_hint, None);

        let full = build_pairing_uri(
            &ep,
            &token,
            Some("https://relay.example.com:443/v1?x=1&y=2"),
            Some("192.168.1.42:51820"),
        );
        let parsed_full = parse_pairing_uri(&full).unwrap();
        assert_eq!(parsed_full.endpoint_id, ep);
        assert_eq!(parsed_full.token, token);
        assert_eq!(
            parsed_full.relay_url.as_deref(),
            Some("https://relay.example.com:443/v1?x=1&y=2")
        );
        assert_eq!(parsed_full.addr_hint.as_deref(), Some("192.168.1.42:51820"));

        let bad_uris = [
            "",
            "https://example.com/?e=abc&t=def",
            "pace://p2?e=abc&t=def",
            "pace://p1?",
            &format!("pace://p1?e={ep}"),
            &format!("pace://p1?t={token}"),
            &format!("pace://p1?e=not-an-endpoint-id&t={token}"),
            &format!("pace://p1?e={ep}&t="),
            &format!("pace://p1?e={ep}&t={token}&t={token}"),
            &format!("pace://p1?e={ep}&e={ep}&t={token}"),
            &format!("pace://p1?e={ep}&t={token}&r=%ZZ"),
            &format!("pace://p1?e={ep}&t={token}&r=%2"),
            &format!("pace://p1?e={ep}&t={token}&unknown=1"),
            &format!("pace://p1?e={ep}&&t={token}"),
            &format!("pace://p1?e={ep}&t={token}&malformed"),
            &format!("pace://p1?e={ep}&t=bad%20space"),
        ];
        for bad in bad_uris {
            assert!(
                parse_pairing_uri(bad).is_err(),
                "expected malformed URI to fail: {bad}"
            );
        }
    }

    #[test]
    fn terminal_qr_renders_compact_unicode_blocks() {
        let ep = HostIdentity::generate(None).unwrap().endpoint_id();
        let mut mgr = PairingManager::new();
        let token = mgr.issue_token(Instant::now()).unwrap().token;
        let uri = build_pairing_uri(&ep, &token, None, None);

        let qr = render_terminal_qr(&uri).unwrap();
        let lines: Vec<&str> = qr.lines().collect();
        assert!(!lines.is_empty());

        let expected_cols = lines[0].chars().count();
        assert!(
            expected_cols <= 80,
            "QR width {expected_cols} exceeds 80 columns"
        );
        for line in &lines {
            assert_eq!(line.chars().count(), expected_cols);
            assert!(
                line.chars().all(|c| matches!(c, ' ' | '▀' | '▄' | '█')),
                "unexpected character in QR line: {line}"
            );
        }
        // Compact half-block height is roughly half the module width.
        assert_eq!(lines.len(), expected_cols.div_ceil(2));
        // Left and right 1-module quiet zone columns must be light (' ').
        for line in &lines {
            assert_eq!(line.chars().next(), Some(' '));
            assert_eq!(line.chars().last(), Some(' '));
        }

        assert!(render_terminal_qr("").is_err());
    }
}
