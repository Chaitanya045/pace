use anyhow::{Context, Result, bail};
use iroh::{EndpointAddr, EndpointId, RelayUrl, SecretKey, TransportAddr};
use ring::rand::{SecureRandom, SystemRandom};
use serde::{Deserialize, Serialize};
use std::fmt::Write as _;
use std::net::SocketAddr;
use std::str::FromStr;

const PAIRING_URI_PREFIX: &str = "pace://p1?";

#[derive(Debug, Clone)]
pub struct ClientIdentity {
    secret_key: SecretKey,
}

impl ClientIdentity {
    pub fn generate() -> Result<Self> {
        let rng = SystemRandom::new();
        let mut seed = [0u8; 32];
        rng.fill(&mut seed)
            .map_err(|_| anyhow::anyhow!("CSPRNG failed while generating client identity"))?;
        let secret_key = SecretKey::from_bytes(&seed);
        seed.fill(0);
        Ok(Self { secret_key })
    }

    pub fn from_secret_key_bytes(mut bytes: [u8; 32]) -> Self {
        let secret_key = SecretKey::from_bytes(&bytes);
        bytes.fill(0);
        Self { secret_key }
    }

    pub fn from_secret_key_hex(hex: &str) -> Result<Self> {
        let trimmed = hex.trim();
        if trimmed.len() != 64 {
            bail!(
                "Invalid secret key hex length {} (expected 64 hex chars)",
                trimmed.len()
            );
        }
        let (pairs, _) = trimmed.as_bytes().as_chunks::<2>();
        let mut seed = [0u8; 32];
        for (dst, &[hi, lo]) in seed.iter_mut().zip(pairs.iter()) {
            let hi_nibble = decode_hex_nibble(hi)?;
            let lo_nibble = decode_hex_nibble(lo)?;
            *dst = (hi_nibble << 4) | lo_nibble;
        }
        let secret_key = SecretKey::from_bytes(&seed);
        seed.fill(0);
        Ok(Self { secret_key })
    }

    pub fn secret_key_bytes(&self) -> [u8; 32] {
        self.secret_key.to_bytes()
    }

    pub fn secret_key_hex(&self) -> String {
        let mut bytes = self.secret_key.to_bytes();
        let mut out = String::with_capacity(64);
        for &b in &bytes {
            let _ = write!(out, "{b:02x}");
        }
        bytes.fill(0);
        out
    }

    pub fn endpoint_id(&self) -> EndpointId {
        self.secret_key.public()
    }

    pub fn endpoint_id_string(&self) -> String {
        self.endpoint_id().to_string()
    }

    pub fn secret_key(&self) -> &SecretKey {
        &self.secret_key
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedPairingUri {
    pub endpoint_id: EndpointId,
    pub token: String,
    pub relay_url: Option<RelayUrl>,
    pub direct_addrs: Vec<SocketAddr>,
}

impl ParsedPairingUri {
    pub fn parse(uri: &str) -> Result<Self> {
        parse_pairing_uri(uri)
    }

    pub fn to_endpoint_addr(&self) -> EndpointAddr {
        let mut addrs =
            Vec::with_capacity(self.direct_addrs.len() + usize::from(self.relay_url.is_some()));
        if let Some(relay) = &self.relay_url {
            addrs.push(TransportAddr::Relay(relay.clone()));
        }
        for &ip in &self.direct_addrs {
            addrs.push(TransportAddr::Ip(ip));
        }
        EndpointAddr::from_parts(self.endpoint_id, addrs)
    }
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
    let mut relay_url: Option<RelayUrl> = None;
    let mut direct_addrs: Vec<SocketAddr> = Vec::new();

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
                let parsed_relay = parse_relay_url(&decoded)?;
                if relay_url.replace(parsed_relay).is_some() {
                    bail!("Duplicate 'r' parameter in pairing URI");
                }
            }
            "a" => {
                let sock = SocketAddr::from_str(&decoded).with_context(|| {
                    format!("Invalid direct socket address '{decoded}' in pairing URI")
                })?;
                direct_addrs.push(sock);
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
        direct_addrs,
    })
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct PairedHostRecord {
    pub host_endpoint_id: String,
    pub device_id: String,
    pub host_name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub relay_url: Option<String>,
    #[serde(default)]
    pub direct_addrs: Vec<String>,
    pub paired_at_ms: i64,
}

impl PairedHostRecord {
    pub fn to_endpoint_addr(&self) -> Result<EndpointAddr> {
        let endpoint_id =
            EndpointId::from_str(self.host_endpoint_id.trim()).with_context(|| {
                format!(
                    "Invalid host_endpoint_id '{}' in PairedHostRecord",
                    self.host_endpoint_id
                )
            })?;

        let mut addrs =
            Vec::with_capacity(self.direct_addrs.len() + usize::from(self.relay_url.is_some()));
        if let Some(raw_relay) = self.relay_url.as_deref().map(str::trim)
            && !raw_relay.is_empty()
        {
            addrs.push(TransportAddr::Relay(parse_relay_url(raw_relay)?));
        }
        for raw_addr in &self.direct_addrs {
            let trimmed = raw_addr.trim();
            if trimmed.is_empty() {
                bail!("Blank direct_addr entry in PairedHostRecord");
            }
            let sock = SocketAddr::from_str(trimmed)
                .with_context(|| format!("Invalid direct_addr '{trimmed}' in PairedHostRecord"))?;
            addrs.push(TransportAddr::Ip(sock));
        }
        Ok(EndpointAddr::from_parts(endpoint_id, addrs))
    }
}

fn parse_relay_url(raw: &str) -> Result<RelayUrl> {
    let relay = RelayUrl::from_str(raw).with_context(|| format!("Invalid relay URL '{raw}'"))?;
    if !relay.has_host() || !matches!(relay.scheme(), "http" | "https") {
        bail!("Unsupported relay URL '{raw}': expected http(s) URL with host");
    }
    Ok(relay)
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
        _ => bail!("Invalid hex digit '{}' in encoded value", b as char),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pct_encode(input: &str) -> String {
        let mut out = String::with_capacity(input.len());
        for b in input.bytes() {
            if matches!(
                b,
                b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~'
            ) {
                out.push(b as char);
            } else {
                let _ = write!(out, "%{b:02X}");
            }
        }
        out
    }

    #[test]
    fn client_identity_roundtrip_bytes_and_hex() {
        let id = ClientIdentity::generate().unwrap();
        let bytes = id.secret_key_bytes();
        let hex = id.secret_key_hex();
        assert_eq!(hex.len(), 64);

        let from_bytes = ClientIdentity::from_secret_key_bytes(bytes);
        assert_eq!(from_bytes.endpoint_id(), id.endpoint_id());
        assert_eq!(from_bytes.endpoint_id_string(), id.endpoint_id_string());
        assert_eq!(from_bytes.secret_key_bytes(), bytes);
        assert_eq!(from_bytes.secret_key().public(), id.endpoint_id());

        let from_hex = ClientIdentity::from_secret_key_hex(&hex).unwrap();
        assert_eq!(from_hex.endpoint_id(), id.endpoint_id());

        let from_upper_hex =
            ClientIdentity::from_secret_key_hex(&format!("  {}  ", hex.to_ascii_uppercase()))
                .unwrap();
        assert_eq!(from_upper_hex.endpoint_id(), id.endpoint_id());

        assert!(ClientIdentity::from_secret_key_hex("abcd").is_err());
        assert!(ClientIdentity::from_secret_key_hex(&"z".repeat(64)).is_err());
    }

    #[test]
    fn pairing_uri_valid_variants_and_endpoint_addr() {
        let ep = ClientIdentity::generate().unwrap().endpoint_id();
        let token = "AbCdEfGhIjKlMnOpQrStUv";

        let minimal_uri = format!("pace://p1?e={ep}&t={token}");
        let minimal = ParsedPairingUri::parse(&minimal_uri).unwrap();
        assert_eq!(minimal.endpoint_id, ep);
        assert_eq!(minimal.token, token);
        assert_eq!(minimal.relay_url, None);
        assert!(minimal.direct_addrs.is_empty());
        let minimal_addr = minimal.to_endpoint_addr();
        assert_eq!(minimal_addr.id, ep);
        assert!(minimal_addr.is_empty());

        let manual_uri = format!("pace://p1?e={ep}&t=ABCD-23");
        let manual = ParsedPairingUri::parse(&manual_uri).unwrap();
        assert_eq!(manual.token, "ABCD-23");

        let relay = "https://relay.example.com:443/";
        let v4 = "192.168.1.42:51820";
        let v6 = "[2001:db8::1]:51820";
        let full_uri = format!(
            "pace://p1?e={ep}&t={token}&r={}&a={}&a={}",
            pct_encode(relay),
            pct_encode(v4),
            pct_encode(v6),
        );
        let full = ParsedPairingUri::parse(&full_uri).unwrap();
        assert_eq!(full.endpoint_id, ep);
        assert_eq!(full.token, token);
        assert_eq!(
            full.relay_url.as_ref().map(ToString::to_string).as_deref(),
            Some("https://relay.example.com/")
        );
        let expected_v4: SocketAddr = v4.parse().unwrap();
        let expected_v6: SocketAddr = v6.parse().unwrap();
        assert_eq!(full.direct_addrs, vec![expected_v4, expected_v6]);

        let addr = full.to_endpoint_addr();
        assert_eq!(addr.id, ep);
        assert_eq!(addr.relay_urls().count(), 1);
        assert_eq!(
            addr.relay_urls().next().unwrap().to_string(),
            "https://relay.example.com/"
        );
        let ips: Vec<SocketAddr> = addr.ip_addrs().copied().collect();
        assert!(ips.contains(&expected_v4));
        assert!(ips.contains(&expected_v6));
        assert_eq!(ips.len(), 2);
    }

    #[test]
    fn pairing_uri_rejects_invalid_inputs() {
        let ep = ClientIdentity::generate().unwrap().endpoint_id();
        let token = "AbCdEfGhIjKlMnOpQrStUv";

        let bad_uris = [
            "".to_string(),
            format!("https://example.com/?e={ep}&t={token}"),
            format!("pace://p2?e={ep}&t={token}"),
            "pace://p1?".to_string(),
            format!("pace://p1?e={ep}"),
            format!("pace://p1?t={token}"),
            format!("pace://p1?e=not-an-endpoint-id&t={token}"),
            format!("pace://p1?e={ep}&t="),
            format!("pace://p1?e={ep}&e={ep}&t={token}"),
            format!("pace://p1?e={ep}&t={token}&t={token}"),
            format!(
                "pace://p1?e={ep}&t={token}&r={}&r={}",
                pct_encode("https://r1.example.com/"),
                pct_encode("https://r2.example.com/")
            ),
            format!("pace://p1?e={ep}&t={token}&r=%ZZ"),
            format!("pace://p1?e={ep}&t={token}&r=%2"),
            format!("pace://p1?e={ep}&t={token}&r={}", pct_encode("not-a-url")),
            format!(
                "pace://p1?e={ep}&t={token}&r={}",
                pct_encode("ftp://relay.example.com/")
            ),
            format!("pace://p1?e={ep}&t={token}&a={}", pct_encode("not-an-ip")),
            format!("pace://p1?e={ep}&t={token}&a=%FF%FE"),
            format!("pace://p1?e={ep}&t={token}&unknown=1"),
            format!("pace://p1?e={ep}&&t={token}"),
            format!("pace://p1?e={ep}&t={token}&malformed"),
            format!("pace://p1?e={ep}&t=bad%20space"),
            format!("pace://p1?e={ep}&t={token}#frag"),
        ];

        for bad in &bad_uris {
            assert!(
                ParsedPairingUri::parse(bad).is_err(),
                "expected invalid pairing URI to fail: {bad}"
            );
        }
    }

    #[test]
    fn paired_host_record_json_and_endpoint_addr_roundtrip() {
        let ep = ClientIdentity::generate().unwrap().endpoint_id();
        let rec = PairedHostRecord {
            host_endpoint_id: ep.to_string(),
            device_id: "dev_0123456789abcdef".to_string(),
            host_name: "workstation-01".to_string(),
            relay_url: Some("https://relay.example.com/".to_string()),
            direct_addrs: vec![
                "192.168.1.42:51820".to_string(),
                "[2001:db8::1]:51820".to_string(),
            ],
            paired_at_ms: 1_735_000_000_000,
        };

        let raw = serde_json::to_string(&rec).unwrap();
        let parsed: PairedHostRecord = serde_json::from_str(&raw).unwrap();
        assert_eq!(parsed, rec);

        let addr = parsed.to_endpoint_addr().unwrap();
        assert_eq!(addr.id, ep);
        assert_eq!(addr.relay_urls().count(), 1);
        assert_eq!(addr.ip_addrs().count(), 2);

        let bad_ep = PairedHostRecord {
            host_endpoint_id: "invalid".to_string(),
            ..rec.clone()
        };
        assert!(bad_ep.to_endpoint_addr().is_err());

        let bad_addr = PairedHostRecord {
            direct_addrs: vec!["not-a-socket-addr".to_string()],
            ..rec
        };
        assert!(bad_addr.to_endpoint_addr().is_err());
    }
}
