#![allow(dead_code)]

use crate::pairing::DevicePlatform;
use anyhow::{Result, bail};
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::sync::broadcast;

pub const PACE_APP_ALPN: &[u8] = b"pace/app/1";
pub const PROTOCOL_VERSION: u32 = 1;
pub const AUDIO_DATAGRAM_MAGIC: u8 = 0x50;
pub const AUDIO_HEADER_LEN: usize = 12;
pub const MAX_CONTROL_FRAME_BYTES: usize = 1_048_576;

pub const AUDIO_FLAG_DOWNLINK: u8 = 1 << 0;
pub const AUDIO_FLAG_END_OF_TURN: u8 = 1 << 1;
pub const AUDIO_FLAG_CLIENT_NS_ACTIVE: u8 = 1 << 2;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct RpcRequest {
    pub v: u32,
    pub id: String,
    pub method: String,
    #[serde(default)]
    pub params: Value,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct RpcError {
    pub code: String,
    pub message: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct RpcResponse {
    pub v: u32,
    pub id: String,
    pub ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub result: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<RpcError>,
}

impl RpcResponse {
    pub fn ok(id: impl Into<String>, result: Value) -> Self {
        Self {
            v: PROTOCOL_VERSION,
            id: id.into(),
            ok: true,
            result: Some(result),
            error: None,
        }
    }

    pub fn err(id: impl Into<String>, code: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            v: PROTOCOL_VERSION,
            id: id.into(),
            ok: false,
            result: None,
            error: Some(RpcError {
                code: code.into(),
                message: message.into(),
            }),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct RpcEvent {
    pub v: u32,
    pub event: String,
    #[serde(default)]
    pub data: Value,
}

impl RpcEvent {
    pub fn new(event: impl Into<String>, data: Value) -> Self {
        Self {
            v: PROTOCOL_VERSION,
            event: event.into(),
            data,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ControlFrame {
    PairComplete {
        pair_token: String,
        device_name: String,
        platform: DevicePlatform,
    },
    PairOk {
        device_id: String,
        host_name: String,
    },
    AuthHello {
        protocol_version: u32,
        #[serde(default)]
        client_ns_active: bool,
    },
    AuthOk {
        device_id: String,
        host_name: String,
    },
    Error {
        code: String,
        message: String,
    },
    Request(RpcRequest),
    Response(RpcResponse),
    Event(RpcEvent),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AudioDatagramHeader {
    pub flags: u8,
    pub sample_rate_khz: u8,
    pub seq: u32,
    pub timestamp_ms: u32,
}

impl AudioDatagramHeader {
    pub fn encode(&self) -> Result<[u8; AUDIO_HEADER_LEN]> {
        if !matches!(self.sample_rate_khz, 16 | 24 | 48) {
            bail!(
                "Unsupported audio datagram sample_rate_khz={}: expected 16, 24, or 48",
                self.sample_rate_khz
            );
        }
        let mut out = [0u8; AUDIO_HEADER_LEN];
        out[0] = AUDIO_DATAGRAM_MAGIC;
        out[1] = self.flags;
        out[2] = self.sample_rate_khz;
        out[3] = 0;
        out[4..8].copy_from_slice(&self.seq.to_be_bytes());
        out[8..12].copy_from_slice(&self.timestamp_ms.to_be_bytes());
        Ok(out)
    }

    pub fn decode(buf: &[u8]) -> Result<(Self, &[u8])> {
        if buf.len() < AUDIO_HEADER_LEN {
            bail!(
                "Audio datagram too short: {} bytes (expected >= {AUDIO_HEADER_LEN})",
                buf.len()
            );
        }
        if buf[0] != AUDIO_DATAGRAM_MAGIC {
            bail!("Invalid audio datagram magic: 0x{:02x}", buf[0]);
        }
        let sample_rate_khz = buf[2];
        if !matches!(sample_rate_khz, 16 | 24 | 48) {
            bail!(
                "Unsupported audio datagram sample_rate_khz={sample_rate_khz}: expected 16, 24, or 48"
            );
        }
        let header = Self {
            flags: buf[1],
            sample_rate_khz,
            seq: u32::from_be_bytes([buf[4], buf[5], buf[6], buf[7]]),
            timestamp_ms: u32::from_be_bytes([buf[8], buf[9], buf[10], buf[11]]),
        };
        Ok((header, &buf[AUDIO_HEADER_LEN..]))
    }
}

#[async_trait]
pub trait ControlDispatcher: Send + Sync {
    async fn handle_request(&self, device_id: &str, req: RpcRequest) -> RpcResponse;
    fn subscribe_events(&self) -> broadcast::Receiver<RpcEvent>;
    fn subscribe_revocations(&self) -> broadcast::Receiver<String>;
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn audio_datagram_header_roundtrips_and_rejects_invalid() {
        let hdr = AudioDatagramHeader {
            flags: AUDIO_FLAG_DOWNLINK | AUDIO_FLAG_CLIENT_NS_ACTIVE,
            sample_rate_khz: 24,
            seq: 42,
            timestamp_ms: 123_456,
        };
        let encoded = hdr.encode().unwrap();
        let mut packet = encoded.to_vec();
        packet.extend_from_slice(&[1, 2, 3, 4]);
        let (decoded, payload) = AudioDatagramHeader::decode(&packet).unwrap();
        assert_eq!(decoded, hdr);
        assert_eq!(payload, &[1, 2, 3, 4]);

        let mut bad_magic = packet.clone();
        bad_magic[0] = 0x00;
        assert!(AudioDatagramHeader::decode(&bad_magic).is_err());

        let mut bad_rate = packet.clone();
        bad_rate[2] = 8;
        assert!(AudioDatagramHeader::decode(&bad_rate).is_err());

        assert!(AudioDatagramHeader::decode(&packet[..4]).is_err());
    }

    #[test]
    fn control_frame_serde_roundtrip() {
        let frame = ControlFrame::Request(RpcRequest {
            v: PROTOCOL_VERSION,
            id: "req_1".to_string(),
            method: "host.get_snapshot".to_string(),
            params: json!({}),
        });
        let raw = serde_json::to_string(&frame).unwrap();
        let parsed: ControlFrame = serde_json::from_str(&raw).unwrap();
        assert_eq!(parsed, frame);

        let pair = ControlFrame::PairComplete {
            pair_token: "abc".to_string(),
            device_name: "Pixel".to_string(),
            platform: DevicePlatform::Android,
        };
        let raw_pair = serde_json::to_string(&pair).unwrap();
        assert!(raw_pair.contains("\"android\""));
        assert_eq!(
            serde_json::from_str::<ControlFrame>(&raw_pair).unwrap(),
            pair
        );
    }
}
