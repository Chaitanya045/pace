use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::fmt;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

pub const PACE_APP_ALPN: &[u8] = b"pace/app/1";
pub const PROTOCOL_VERSION: u32 = 1;
pub const AUDIO_DATAGRAM_MAGIC: u8 = 0x50;
pub const AUDIO_HEADER_LEN: usize = 12;
pub const MAX_CONTROL_FRAME_BYTES: usize = 1_048_576;

pub const AUDIO_FLAG_DOWNLINK: u8 = 1 << 0;
pub const AUDIO_FLAG_END_OF_TURN: u8 = 1 << 1;
pub const AUDIO_FLAG_CLIENT_NS_ACTIVE: u8 = 1 << 2;

pub const CLOSE_UNAUTHORIZED: u32 = 1;
pub const CLOSE_PAIR_OR_AUTH_FAILED: u32 = 2;
pub const CLOSE_REVOKED: u32 = 3;
pub const CLOSE_REPLACED: u32 = 4;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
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

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct RpcRequest {
    pub v: u32,
    pub id: String,
    pub method: String,
    #[serde(default)]
    pub params: Value,
}

impl RpcRequest {
    pub fn new(id: impl Into<String>, method: impl Into<String>, params: Value) -> Self {
        Self {
            v: PROTOCOL_VERSION,
            id: id.into(),
            method: method.into(),
            params,
        }
    }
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

pub async fn write_control_frame<W: AsyncWrite + Unpin>(
    writer: &mut W,
    frame: &ControlFrame,
) -> Result<()> {
    let payload = serde_json::to_vec(frame).context("Failed to serialize ControlFrame")?;
    if payload.is_empty() {
        bail!("Cannot write empty ControlFrame payload");
    }
    if payload.len() > MAX_CONTROL_FRAME_BYTES {
        bail!(
            "Serialized ControlFrame length {} exceeds MAX_CONTROL_FRAME_BYTES ({MAX_CONTROL_FRAME_BYTES})",
            payload.len()
        );
    }

    let mut framed = Vec::with_capacity(4 + payload.len());
    framed.extend_from_slice(&(payload.len() as u32).to_be_bytes());
    framed.extend_from_slice(&payload);
    writer
        .write_all(&framed)
        .await
        .context("Failed to write ControlFrame")?;
    writer
        .flush()
        .await
        .context("Failed to flush ControlFrame")?;
    Ok(())
}

pub async fn read_control_frame<R: AsyncRead + Unpin>(reader: &mut R) -> Result<ControlFrame> {
    let mut len_buf = [0u8; 4];
    reader
        .read_exact(&mut len_buf)
        .await
        .context("Failed to read ControlFrame length header")?;

    let frame_len = u32::from_be_bytes(len_buf) as usize;
    if frame_len == 0 {
        bail!("Invalid ControlFrame length: 0");
    }
    if frame_len > MAX_CONTROL_FRAME_BYTES {
        bail!(
            "ControlFrame length {frame_len} exceeds MAX_CONTROL_FRAME_BYTES ({MAX_CONTROL_FRAME_BYTES})"
        );
    }

    let mut body = vec![0u8; frame_len];
    reader
        .read_exact(&mut body)
        .await
        .with_context(|| format!("Unexpected EOF while reading {frame_len}-byte ControlFrame"))?;
    let frame: ControlFrame =
        serde_json::from_slice(&body).context("Invalid JSON in ControlFrame")?;
    Ok(frame)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn audio_datagram_header_roundtrips_and_rejects_invalid() {
        for rate in [16u8, 24, 48] {
            let hdr = AudioDatagramHeader {
                flags: AUDIO_FLAG_DOWNLINK | AUDIO_FLAG_END_OF_TURN | AUDIO_FLAG_CLIENT_NS_ACTIVE,
                sample_rate_khz: rate,
                seq: 0x0102_0304,
                timestamp_ms: 0x0506_0708,
            };
            let encoded = hdr.encode().unwrap();
            assert_eq!(encoded[0], AUDIO_DATAGRAM_MAGIC);
            assert_eq!(encoded[1], hdr.flags);
            assert_eq!(encoded[2], rate);
            assert_eq!(encoded[3], 0);
            assert_eq!(&encoded[4..8], &[0x01, 0x02, 0x03, 0x04]);
            assert_eq!(&encoded[8..12], &[0x05, 0x06, 0x07, 0x08]);

            let mut packet = encoded.to_vec();
            packet.extend_from_slice(&[0xAA, 0xBB, 0xCC]);
            let (decoded, payload) = AudioDatagramHeader::decode(&packet).unwrap();
            assert_eq!(decoded, hdr);
            assert_eq!(payload, &[0xAA, 0xBB, 0xCC]);
        }

        let bad_enc = AudioDatagramHeader {
            flags: 0,
            sample_rate_khz: 8,
            seq: 1,
            timestamp_ms: 20,
        };
        assert!(bad_enc.encode().is_err());

        let valid = AudioDatagramHeader {
            flags: AUDIO_FLAG_CLIENT_NS_ACTIVE,
            sample_rate_khz: 16,
            seq: 7,
            timestamp_ms: 140,
        }
        .encode()
        .unwrap();

        let mut bad_magic = valid;
        bad_magic[0] = 0x51;
        assert!(AudioDatagramHeader::decode(&bad_magic).is_err());

        let mut bad_rate = valid;
        bad_rate[2] = 32;
        assert!(AudioDatagramHeader::decode(&bad_rate).is_err());

        assert!(AudioDatagramHeader::decode(&valid[..AUDIO_HEADER_LEN - 1]).is_err());
        assert!(AudioDatagramHeader::decode(&[]).is_err());
    }

    #[test]
    fn control_frame_serde_matches_host_wire_shapes() {
        let frames = [
            ControlFrame::PairComplete {
                pair_token: "tok_123".to_string(),
                device_name: "Pixel 9".to_string(),
                platform: DevicePlatform::Android,
            },
            ControlFrame::PairOk {
                device_id: "dev_0123456789abcdef".to_string(),
                host_name: "workstation".to_string(),
            },
            ControlFrame::AuthHello {
                protocol_version: PROTOCOL_VERSION,
                client_ns_active: true,
            },
            ControlFrame::AuthOk {
                device_id: "dev_0123456789abcdef".to_string(),
                host_name: "workstation".to_string(),
            },
            ControlFrame::Error {
                code: "PAIR_FAILED".to_string(),
                message: "invalid token".to_string(),
            },
            ControlFrame::Request(RpcRequest::new(
                "req_1",
                "host.get_snapshot",
                json!({ "verbose": false }),
            )),
            ControlFrame::Response(RpcResponse::ok("req_1", json!({ "status": "ok" }))),
            ControlFrame::Response(RpcResponse::err("req_2", "NOT_FOUND", "missing")),
            ControlFrame::Event(RpcEvent::new("session.state", json!({ "speaking": true }))),
        ];

        for frame in &frames {
            let raw = serde_json::to_string(frame).unwrap();
            let parsed: ControlFrame = serde_json::from_str(&raw).unwrap();
            assert_eq!(&parsed, frame);
        }

        let pair_json: Value = serde_json::to_value(&frames[0]).unwrap();
        assert_eq!(pair_json["kind"], "pair_complete");
        assert_eq!(pair_json["platform"], "android");

        let auth_default: ControlFrame =
            serde_json::from_str(r#"{"kind":"auth_hello","protocol_version":1}"#).unwrap();
        assert_eq!(
            auth_default,
            ControlFrame::AuthHello {
                protocol_version: 1,
                client_ns_active: false,
            }
        );

        let ok_json: Value = serde_json::to_value(&frames[6]).unwrap();
        assert_eq!(ok_json["kind"], "response");
        assert!(ok_json.get("error").is_none());

        let err_json: Value = serde_json::to_value(&frames[7]).unwrap();
        assert_eq!(err_json["kind"], "response");
        assert!(err_json.get("result").is_none());

        assert!(serde_json::from_str::<DevicePlatform>("\"unknown\"").is_err());
        assert_eq!(DevicePlatform::Android.to_string(), "android");
    }

    #[tokio::test]
    async fn control_frame_io_roundtrip_and_bounds_checks() {
        let (mut writer, mut reader) = tokio::io::duplex(64 * 1024);

        let req = ControlFrame::Request(RpcRequest::new(
            "req_42",
            "host.get_snapshot",
            json!({ "verbose": true }),
        ));
        write_control_frame(&mut writer, &req).await.unwrap();
        let read_back = read_control_frame(&mut reader).await.unwrap();
        assert_eq!(read_back, req);

        writer.write_all(&0u32.to_be_bytes()).await.unwrap();
        let zero_err = read_control_frame(&mut reader).await.unwrap_err();
        assert!(
            zero_err.to_string().contains("length: 0"),
            "unexpected error: {zero_err}"
        );

        let too_large = (MAX_CONTROL_FRAME_BYTES as u32) + 1;
        writer.write_all(&too_large.to_be_bytes()).await.unwrap();
        let big_err = read_control_frame(&mut reader).await.unwrap_err();
        assert!(
            big_err.to_string().contains("MAX_CONTROL_FRAME_BYTES"),
            "unexpected error: {big_err}"
        );

        let oversized_frame = ControlFrame::Error {
            code: "TOO_BIG".to_string(),
            message: "x".repeat(MAX_CONTROL_FRAME_BYTES),
        };
        assert!(
            write_control_frame(&mut writer, &oversized_frame)
                .await
                .is_err()
        );

        drop(writer);
        assert!(read_control_frame(&mut reader).await.is_err());
    }
}
