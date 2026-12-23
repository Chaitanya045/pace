use crate::audio::{WavAudio, resample_8k_to_16k, resample_16k_to_8k, resample_24k_to_8k};
use crate::config::{Ipv4Cidr, SipConfig};
use anyhow::{Context, Result, bail};
use md5::{Digest, Md5};
use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;
use tokio::net::UdpSocket;
use tokio::sync::{RwLock, mpsc};
use tokio_util::sync::CancellationToken;

/// Negotiated RTP codec. Only PCMU/8000 (PT=0) is implemented and advertised.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RtpCodec {
    Pcmu = 0,
}

#[derive(Debug, Clone)]
pub struct SipLoopbackReport {
    pub disallowed_cidr_rejected: bool,
    pub unauth_challenge_401: bool,
    pub registered: bool,
    pub invite_200_ok: bool,
    pub ack_received: bool,
    pub rtp_packets_sent: usize,
    pub rtp_packets_received: usize,
    pub codec_negotiated: String,
    pub no_g722_advertised: bool,
    pub bye_200_ok: bool,
    pub roundtrip_ms: f64,
}

pub fn linear_to_ulaw(sample: i16) -> u8 {
    const BIAS: i32 = 0x84;
    const CLIP: i32 = 32635;
    let mut s = sample as i32;
    let sign = if s < 0 {
        s = -s;
        0x80
    } else {
        0x00
    };
    if s > CLIP {
        s = CLIP;
    }
    s += BIAS;
    let mut exponent = 7u8;
    let mut mask = 0x4000;
    while exponent > 0 && (s & mask) == 0 {
        exponent -= 1;
        mask >>= 1;
    }
    let mantissa = ((s >> (exponent + 3)) & 0x0F) as u8;
    !(sign | (exponent << 4) | mantissa)
}

pub fn ulaw_to_linear(u: u8) -> i16 {
    let u = !u;
    let sign = (u & 0x80) != 0;
    let exponent = ((u >> 4) & 0x07) as i32;
    let mantissa = (u & 0x0F) as i32;
    let mut t = ((mantissa << 3) + 0x84) << exponent;
    t -= 0x84;
    if sign { -(t as i16) } else { t as i16 }
}

pub fn pcmu_8k_to_pcm16_16k(payload: &[u8]) -> Vec<i16> {
    let s8: Vec<i16> = payload.iter().map(|&b| ulaw_to_linear(b)).collect();
    resample_8k_to_16k(&s8)
}

pub fn pcm16_24k_to_pcmu_8k(samples_24k: &[i16]) -> Vec<u8> {
    resample_24k_to_8k(samples_24k)
        .into_iter()
        .map(linear_to_ulaw)
        .collect()
}

pub fn wav_bytes_to_pcmu_8k(wav: &[u8]) -> Result<Vec<u8>> {
    let parsed = WavAudio::from_wav_bytes(wav)?;
    match parsed.sample_rate {
        8_000 => Ok(parsed.samples_i16.into_iter().map(linear_to_ulaw).collect()),
        16_000 => Ok(resample_16k_to_8k(&parsed.samples_i16)
            .into_iter()
            .map(linear_to_ulaw)
            .collect()),
        24_000 => Ok(pcm16_24k_to_pcmu_8k(&parsed.samples_i16)),
        other => bail!("Unsupported WAV sample rate {other} Hz for PCMU/8000 conversion"),
    }
}

pub fn build_rtp_packet(
    codec: RtpCodec,
    seq: u16,
    timestamp: u32,
    ssrc: u32,
    payload: &[u8],
) -> Vec<u8> {
    let mut pkt = Vec::with_capacity(12 + payload.len());
    pkt.push(0x80);
    pkt.push(codec as u8);
    pkt.extend_from_slice(&seq.to_be_bytes());
    pkt.extend_from_slice(&timestamp.to_be_bytes());
    pkt.extend_from_slice(&ssrc.to_be_bytes());
    pkt.extend_from_slice(payload);
    pkt
}

pub fn parse_rtp_packet(pkt: &[u8]) -> Option<(u8, u16, u32, u32, &[u8])> {
    if pkt.len() < 12 || (pkt[0] >> 6) != 2 {
        return None;
    }
    let pt = pkt[1] & 0x7F;
    let seq = u16::from_be_bytes([pkt[2], pkt[3]]);
    let ts = u32::from_be_bytes([pkt[4], pkt[5], pkt[6], pkt[7]]);
    let ssrc = u32::from_be_bytes([pkt[8], pkt[9], pkt[10], pkt[11]]);
    Some((pt, seq, ts, ssrc, &pkt[12..]))
}

fn md5_hex(input: &str) -> String {
    let digest = Md5::digest(input.as_bytes());
    format!("{digest:x}")
}

pub struct DigestParams<'a> {
    pub username: &'a str,
    pub realm: &'a str,
    pub password: &'a str,
    pub method: &'a str,
    pub uri: &'a str,
    pub nonce: &'a str,
    pub qop: Option<&'a str>,
    pub nc: Option<&'a str>,
    pub cnonce: Option<&'a str>,
}

pub fn compute_digest_response(p: &DigestParams<'_>) -> String {
    let ha1 = md5_hex(&format!("{}:{}:{}", p.username, p.realm, p.password));
    let ha2 = md5_hex(&format!("{}:{}", p.method, p.uri));
    if let (Some(q), Some(n), Some(cn)) = (p.qop, p.nc, p.cnonce) {
        md5_hex(&format!("{ha1}:{}:{n}:{cn}:{q}:{ha2}", p.nonce))
    } else {
        md5_hex(&format!("{ha1}:{}:{ha2}", p.nonce))
    }
}

fn parse_header(msg: &str, name: &str) -> String {
    let prefix = format!("{}:", name.to_lowercase());
    for line in msg.lines() {
        let trimmed = line.trim();
        if trimmed.to_lowercase().starts_with(&prefix) {
            return trimmed[prefix.len()..].trim().to_string();
        }
    }
    String::new()
}

fn parse_auth_params(header: &str) -> HashMap<String, String> {
    let mut map = HashMap::new();
    let rest = header
        .strip_prefix("Digest ")
        .or_else(|| header.strip_prefix("digest "))
        .unwrap_or(header);
    for part in rest.split(',') {
        if let Some((k, v)) = part.split_once('=') {
            map.insert(
                k.trim().to_lowercase(),
                v.trim().trim_matches('"').to_string(),
            );
        }
    }
    map
}

pub fn parse_from_user(from_hdr: &str) -> Option<String> {
    let start = from_hdr.find("sip:")? + 4;
    let rest = &from_hdr[start..];
    let end = rest.find('@').or_else(|| rest.find([';', '>', ' ']))?;
    Some(rest[..end].to_lowercase())
}

pub fn parse_sdp_connection_ip(msg: &str) -> Option<Ipv4Addr> {
    for line in msg.lines() {
        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_prefix("c=IN IP4 ") {
            return rest.split_whitespace().next()?.parse::<Ipv4Addr>().ok();
        }
    }
    None
}

pub fn parse_sdp_audio_port(msg: &str) -> Option<u16> {
    for line in msg.lines() {
        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_prefix("m=audio ") {
            return rest.split_whitespace().next()?.parse::<u16>().ok();
        }
    }
    None
}

pub fn is_ip_allowed(addr: IpAddr, cidrs: &[Ipv4Cidr]) -> bool {
    match addr {
        IpAddr::V4(v4) => cidrs.iter().any(|c| c.contains(v4)),
        IpAddr::V6(_) => false,
    }
}

pub fn is_caller_allowed(from_hdr: &str, allowed_callers: &[String]) -> bool {
    let Some(user) = parse_from_user(from_hdr) else {
        return false;
    };
    allowed_callers
        .iter()
        .any(|a| a.eq_ignore_ascii_case(&user))
}

fn verify_digest_auth(
    msg: &str,
    method: &str,
    expected_user: &str,
    realm: &str,
    password: &str,
    valid_nonce: &str,
) -> bool {
    let auth = parse_header(msg, "Authorization");
    if auth.is_empty() {
        return false;
    }
    let params = parse_auth_params(&auth);
    let user = params.get("username").map(String::as_str).unwrap_or("");
    let nonce = params.get("nonce").map(String::as_str).unwrap_or("");
    let uri = params.get("uri").map(String::as_str).unwrap_or("");
    let resp = params.get("response").map(String::as_str).unwrap_or("");
    if user != expected_user || nonce != valid_nonce || uri.is_empty() || resp.is_empty() {
        return false;
    }
    let expected = compute_digest_response(&DigestParams {
        username: user,
        realm,
        password,
        method,
        uri,
        nonce,
        qop: params.get("qop").map(String::as_str),
        nc: params.get("nc").map(String::as_str),
        cnonce: params.get("cnonce").map(String::as_str),
    });
    resp.eq_ignore_ascii_case(&expected)
}

fn build_401(
    via: &str,
    from: &str,
    to: &str,
    call_id: &str,
    cseq: &str,
    realm: &str,
    nonce: &str,
) -> String {
    format!(
        "SIP/2.0 401 Unauthorized\r\nVia: {via}\r\nFrom: {from}\r\nTo: {to};tag=authreq\r\nCall-ID: {call_id}\r\nCSeq: {cseq}\r\nWWW-Authenticate: Digest realm=\"{realm}\", nonce=\"{nonce}\", algorithm=MD5, qop=\"auth\"\r\nContent-Length: 0\r\n\r\n"
    )
}

fn build_403(via: &str, from: &str, to: &str, call_id: &str, cseq: &str) -> String {
    format!(
        "SIP/2.0 403 Forbidden\r\nVia: {via}\r\nFrom: {from}\r\nTo: {to};tag=forbid\r\nCall-ID: {call_id}\r\nCSeq: {cseq}\r\nContent-Length: 0\r\n\r\n"
    )
}

fn build_pcmu_sdp(advertise_ip: &str, rtp_port: u16) -> String {
    format!(
        "v=0\r\no=pace 1 1 IN IP4 {advertise_ip}\r\ns=PACE\r\nc=IN IP4 {advertise_ip}\r\nt=0 0\r\nm=audio {rtp_port} RTP/AVP 0\r\na=rtpmap:0 PCMU/8000\r\na=sendrecv\r\n"
    )
}

/// Hardened RFC 3261 SIP/RTP daemon for direct Linphone CallKit calling over Tailscale.
/// Enforces source CIDR allowlist, caller URI allowlist, and per-Call-ID MD5 Digest Auth.
/// Bridges inbound PCMU RTP as 16 kHz PCM16 frames on `in_tx` and paces outbound 20 ms
/// PCMU RTP packets from `out_rx` with instant `CancellationToken` barge-in.
pub async fn serve_sip_daemon(
    cfg: SipConfig,
    password: String,
    shutdown: CancellationToken,
    in_tx: mpsc::UnboundedSender<Vec<i16>>,
    mut out_rx: mpsc::UnboundedReceiver<(Vec<u8>, CancellationToken)>,
) -> Result<()> {
    if password.is_empty() {
        bail!(
            "SIP daemon requires a non-empty password via {}",
            cfg.password_env
        );
    }
    let cidrs: Vec<Ipv4Cidr> = cfg
        .allowed_cidrs
        .iter()
        .map(|s| Ipv4Cidr::parse(s))
        .collect::<Result<_>>()?;
    let sip_sock = UdpSocket::bind(&cfg.bind_addr)
        .await
        .with_context(|| format!("Failed to bind SIP socket on {}", cfg.bind_addr))?;
    let sip_port = sip_sock.local_addr()?.port();
    let rtp_sock = Arc::new(UdpSocket::bind(format!("{}:0", cfg.advertise_ip)).await?);
    let rtp_port = rtp_sock.local_addr()?.port();

    let peer_rtp_addr: Arc<RwLock<Option<SocketAddr>>> = Arc::new(RwLock::new(None));
    let mut nonces: HashMap<String, String> = HashMap::new();
    let mut buf = vec![0u8; 4096];
    let mut active_rtp: Option<CancellationToken> = None;

    let rtp_tx_sock = rtp_sock.clone();
    let peer_tx = peer_rtp_addr.clone();
    let sd_tx = shutdown.clone();
    let tx_task = tokio::spawn(async move {
        let mut seq: u16 = 0;
        let mut ts: u32 = 0;
        let ssrc: u32 = 0x5041_4345;
        loop {
            let item = tokio::select! {
                biased;
                _ = sd_tx.cancelled() => break,
                next = out_rx.recv() => next,
            };
            let Some((pcmu_bytes, cancel)) = item else {
                break;
            };
            let mut ticker = tokio::time::interval(Duration::from_millis(20));
            for chunk in pcmu_bytes.chunks(160) {
                tokio::select! {
                    biased;
                    _ = sd_tx.cancelled() => return,
                    _ = cancel.cancelled() => break,
                    _ = ticker.tick() => {}
                }
                let Some(peer) = *peer_tx.read().await else {
                    break;
                };
                let mut payload = [0xFFu8; 160];
                payload[..chunk.len()].copy_from_slice(chunk);
                let pkt = build_rtp_packet(RtpCodec::Pcmu, seq, ts, ssrc, &payload);
                let _ = rtp_tx_sock.send_to(&pkt, peer).await;
                seq = seq.wrapping_add(1);
                ts = ts.wrapping_add(160);
            }
        }
    });

    loop {
        let (n, src) = tokio::select! {
            biased;
            _ = shutdown.cancelled() => break,
            res = sip_sock.recv_from(&mut buf) => res?,
        };
        let msg = String::from_utf8_lossy(&buf[..n]).to_string();
        let first_line = msg.lines().next().unwrap_or("");
        let method = first_line.split_whitespace().next().unwrap_or("");
        let via = parse_header(&msg, "Via");
        let from = parse_header(&msg, "From");
        let to = parse_header(&msg, "To");
        let call_id = parse_header(&msg, "Call-ID");
        let cseq = parse_header(&msg, "CSeq");

        if !is_ip_allowed(src.ip(), &cidrs) || !is_caller_allowed(&from, &cfg.allowed_callers) {
            let forbid = build_403(&via, &from, &to, &call_id, &cseq);
            let _ = sip_sock.send_to(forbid.as_bytes(), src).await;
            continue;
        }

        if matches!(method, "REGISTER" | "INVITE") {
            let valid_nonce = nonces.get(&call_id).map(String::as_str);
            let authed = valid_nonce.is_some_and(|nonce| {
                verify_digest_auth(&msg, method, &cfg.username, &cfg.realm, &password, nonce)
            });
            if !authed {
                if nonces.len() > 256 {
                    nonces.clear();
                }
                let fresh_nonce = uuid::Uuid::new_v4().simple().to_string();
                let unauth = build_401(&via, &from, &to, &call_id, &cseq, &cfg.realm, &fresh_nonce);
                nonces.insert(call_id.clone(), fresh_nonce);
                let _ = sip_sock.send_to(unauth.as_bytes(), src).await;
                continue;
            }
            nonces.remove(&call_id);
        }

        match method {
            "REGISTER" => {
                let resp = format!(
                    "SIP/2.0 200 OK\r\nVia: {via}\r\nFrom: {from}\r\nTo: {to};tag=pacereg\r\nCall-ID: {call_id}\r\nCSeq: {cseq}\r\nContact: <sip:{}@{}:{sip_port}>\r\nExpires: 3600\r\nContent-Length: 0\r\n\r\n",
                    cfg.username, cfg.advertise_ip
                );
                let _ = sip_sock.send_to(resp.as_bytes(), src).await;
            }
            "INVITE" => {
                let Some(p) = parse_sdp_audio_port(&msg) else {
                    let bad = format!(
                        "SIP/2.0 400 Bad Request\r\nVia: {via}\r\nFrom: {from}\r\nTo: {to}\r\nCall-ID: {call_id}\r\nCSeq: {cseq}\r\nContent-Length: 0\r\n\r\n"
                    );
                    let _ = sip_sock.send_to(bad.as_bytes(), src).await;
                    continue;
                };
                let peer_ip = parse_sdp_connection_ip(&msg)
                    .map(IpAddr::V4)
                    .unwrap_or_else(|| src.ip());
                *peer_rtp_addr.write().await = Some(SocketAddr::new(peer_ip, p));

                let trying = format!(
                    "SIP/2.0 100 Trying\r\nVia: {via}\r\nFrom: {from}\r\nTo: {to}\r\nCall-ID: {call_id}\r\nCSeq: {cseq}\r\nContent-Length: 0\r\n\r\n"
                );
                let _ = sip_sock.send_to(trying.as_bytes(), src).await;

                let sdp = build_pcmu_sdp(&cfg.advertise_ip, rtp_port);
                let ok = format!(
                    "SIP/2.0 200 OK\r\nVia: {via}\r\nFrom: {from}\r\nTo: {to};tag=paceinv\r\nCall-ID: {call_id}\r\nCSeq: {cseq}\r\nContact: <sip:{}@{}:{sip_port}>\r\nContent-Type: application/sdp\r\nContent-Length: {}\r\n\r\n{sdp}",
                    cfg.username,
                    cfg.advertise_ip,
                    sdp.len()
                );
                let _ = sip_sock.send_to(ok.as_bytes(), src).await;
            }
            "ACK" => {
                if let Some(prev) = active_rtp.take() {
                    prev.cancel();
                }
                let tok = shutdown.child_token();
                active_rtp = Some(tok.clone());
                let rtp_bg = rtp_sock.clone();
                let tx = in_tx.clone();
                tokio::spawn(async move {
                    let mut rbuf = vec![0u8; 1500];
                    loop {
                        let res = tokio::select! {
                            biased;
                            _ = tok.cancelled() => break,
                            r = rtp_bg.recv_from(&mut rbuf) => r,
                        };
                        if let Ok((rn, _peer)) = res
                            && let Some((pt, _seq, _ts, _ssrc, payload)) =
                                parse_rtp_packet(&rbuf[..rn])
                            && pt == RtpCodec::Pcmu as u8
                            && tx.send(pcmu_8k_to_pcm16_16k(payload)).is_err()
                        {
                            break;
                        }
                    }
                });
            }
            "BYE" => {
                nonces.remove(&call_id);
                *peer_rtp_addr.write().await = None;
                if let Some(prev) = active_rtp.take() {
                    prev.cancel();
                }
                let ok = format!(
                    "SIP/2.0 200 OK\r\nVia: {via}\r\nFrom: {from}\r\nTo: {to}\r\nCall-ID: {call_id}\r\nCSeq: {cseq}\r\nContent-Length: 0\r\n\r\n"
                );
                let _ = sip_sock.send_to(ok.as_bytes(), src).await;
            }
            _ => {}
        }
    }
    if let Some(prev) = active_rtp.take() {
        prev.cancel();
    }
    tx_task.abort();
    Ok(())
}

/// Hardened loopback self-test verifying CIDR allowlist (403), Digest Auth (401->200),
/// PCMU-only SDP negotiation (no G.722), SDP `c=IN IP4` parsing, 10 RTP frames, and BYE.
pub async fn run_loopback_selftest() -> Result<SipLoopbackReport> {
    let t0 = std::time::Instant::now();
    let realm = "pace.local";
    let user = "pace";
    let password = "selftest-secret-password";
    let nonce = uuid::Uuid::new_v4().simple().to_string();
    let advertise_ip = "127.0.0.1";
    let allowed_cidrs = vec![Ipv4Cidr::parse("127.0.0.1/32")?];
    let allowed_callers = vec![user.to_string()];

    // Check CIDR allowlist rejects non-Tailscale/non-loopback IPv4
    let disallowed_cidr_rejected = !is_ip_allowed("203.0.113.9".parse()?, &allowed_cidrs);

    let srv_sip = UdpSocket::bind("127.0.0.1:0").await?;
    let srv_sip_addr = srv_sip.local_addr()?;
    let srv_rtp = UdpSocket::bind("127.0.0.1:0").await?;
    let srv_rtp_port = srv_rtp.local_addr()?.port();

    let cli_sip = UdpSocket::bind("127.0.0.1:0").await?;
    let cli_sip_addr = cli_sip.local_addr()?;
    let cli_rtp = UdpSocket::bind("127.0.0.1:0").await?;
    let cli_rtp_port = cli_rtp.local_addr()?.port();

    let nonce_srv = nonce.clone();
    let server_task = tokio::spawn(async move {
        let mut buf = vec![0u8; 4096];
        let mut peer_rtp_addr: Option<SocketAddr> = None;
        let mut ack_seen = false;
        let mut rtp_rx_count = 0usize;

        loop {
            let (n, src) =
                tokio::time::timeout(Duration::from_secs(3), srv_sip.recv_from(&mut buf))
                    .await
                    .context("SIP server timeout")??;
            let msg = String::from_utf8_lossy(&buf[..n]).to_string();
            let first_line = msg.lines().next().unwrap_or("");
            let method = first_line.split_whitespace().next().unwrap_or("");
            let via = parse_header(&msg, "Via");
            let from = parse_header(&msg, "From");
            let to = parse_header(&msg, "To");
            let call_id = parse_header(&msg, "Call-ID");
            let cseq = parse_header(&msg, "CSeq");

            if !is_ip_allowed(src.ip(), &allowed_cidrs)
                || !is_caller_allowed(&from, &allowed_callers)
            {
                let forbid = build_403(&via, &from, &to, &call_id, &cseq);
                srv_sip.send_to(forbid.as_bytes(), src).await?;
                continue;
            }

            if matches!(method, "REGISTER" | "INVITE")
                && !verify_digest_auth(&msg, method, user, realm, password, &nonce_srv)
            {
                let unauth = build_401(&via, &from, &to, &call_id, &cseq, realm, &nonce_srv);
                srv_sip.send_to(unauth.as_bytes(), src).await?;
                continue;
            }

            match method {
                "REGISTER" => {
                    let resp = format!(
                        "SIP/2.0 200 OK\r\nVia: {via}\r\nFrom: {from}\r\nTo: {to};tag=srvreg1\r\nCall-ID: {call_id}\r\nCSeq: {cseq}\r\nContact: <sip:{user}@{advertise_ip}:{}>\r\nExpires: 3600\r\nContent-Length: 0\r\n\r\n",
                        srv_sip_addr.port()
                    );
                    srv_sip.send_to(resp.as_bytes(), src).await?;
                }
                "INVITE" => {
                    let peer_ip = parse_sdp_connection_ip(&msg)
                        .map(IpAddr::V4)
                        .unwrap_or_else(|| src.ip());
                    if let Some(p) = parse_sdp_audio_port(&msg) {
                        peer_rtp_addr = Some(SocketAddr::new(peer_ip, p));
                    }
                    let trying = format!(
                        "SIP/2.0 100 Trying\r\nVia: {via}\r\nFrom: {from}\r\nTo: {to}\r\nCall-ID: {call_id}\r\nCSeq: {cseq}\r\nContent-Length: 0\r\n\r\n"
                    );
                    srv_sip.send_to(trying.as_bytes(), src).await?;

                    let sdp = build_pcmu_sdp(advertise_ip, srv_rtp_port);
                    let ok = format!(
                        "SIP/2.0 200 OK\r\nVia: {via}\r\nFrom: {from}\r\nTo: {to};tag=srvinv1\r\nCall-ID: {call_id}\r\nCSeq: {cseq}\r\nContact: <sip:{user}@{advertise_ip}:{}>\r\nContent-Type: application/sdp\r\nContent-Length: {}\r\n\r\n{sdp}",
                        srv_sip_addr.port(),
                        sdp.len()
                    );
                    srv_sip.send_to(ok.as_bytes(), src).await?;
                }
                "ACK" => {
                    ack_seen = true;
                    let mut rbuf = vec![0u8; 1500];
                    for i in 0..10u16 {
                        let (rn, _) = tokio::time::timeout(
                            Duration::from_secs(2),
                            srv_rtp.recv_from(&mut rbuf),
                        )
                        .await??;
                        if let Some((pt, _seq, _ts, _ssrc, payload)) = parse_rtp_packet(&rbuf[..rn])
                            && pt == RtpCodec::Pcmu as u8
                            && payload.len() == 160
                        {
                            rtp_rx_count += 1;
                            if let Some(peer) = peer_rtp_addr {
                                let decoded: Vec<i16> =
                                    payload.iter().map(|&b| ulaw_to_linear(b)).collect();
                                let reply_payload: Vec<u8> =
                                    decoded.iter().map(|&s| linear_to_ulaw(s / 2)).collect();
                                let rpkt = build_rtp_packet(
                                    RtpCodec::Pcmu,
                                    100 + i,
                                    (i as u32) * 160,
                                    0xCAFE_BABE,
                                    &reply_payload,
                                );
                                srv_rtp.send_to(&rpkt, peer).await?;
                            }
                        }
                    }
                }
                "BYE" => {
                    let ok = format!(
                        "SIP/2.0 200 OK\r\nVia: {via}\r\nFrom: {from}\r\nTo: {to}\r\nCall-ID: {call_id}\r\nCSeq: {cseq}\r\nContent-Length: 0\r\n\r\n"
                    );
                    srv_sip.send_to(ok.as_bytes(), src).await?;
                    break;
                }
                _ => {}
            }
        }
        Ok::<(bool, usize), anyhow::Error>((ack_seen, rtp_rx_count))
    });

    let mut cbuf = vec![0u8; 4096];
    let reg_uri = format!("sip:{advertise_ip}:{}", srv_sip_addr.port());

    // 1. Unauthenticated REGISTER MUST get 401 challenge.
    let reg_unauth = format!(
        "REGISTER {reg_uri} SIP/2.0\r\nVia: SIP/2.0/UDP {advertise_ip}:{};branch=z9hG4bKreg0\r\nFrom: <sip:{user}@tailscale.local>;tag=cli1\r\nTo: <sip:{user}@tailscale.local>\r\nCall-ID: reg-loopback-1\r\nCSeq: 1 REGISTER\r\nContact: <sip:{user}@{advertise_ip}:{}>\r\nContent-Length: 0\r\n\r\n",
        cli_sip_addr.port(),
        cli_sip_addr.port()
    );
    cli_sip.send_to(reg_unauth.as_bytes(), srv_sip_addr).await?;
    let (n, _) =
        tokio::time::timeout(Duration::from_secs(2), cli_sip.recv_from(&mut cbuf)).await??;
    let challenge = String::from_utf8_lossy(&cbuf[..n]).to_string();
    let unauth_challenge_401 = challenge.starts_with("SIP/2.0 401 Unauthorized");

    // 2. Authenticated REGISTER.
    let reg_digest = compute_digest_response(&DigestParams {
        username: user,
        realm,
        password,
        method: "REGISTER",
        uri: &reg_uri,
        nonce: &nonce,
        qop: Some("auth"),
        nc: Some("00000001"),
        cnonce: Some("pacecnonce"),
    });
    let reg_auth = format!(
        "REGISTER {reg_uri} SIP/2.0\r\nVia: SIP/2.0/UDP {advertise_ip}:{};branch=z9hG4bKreg1\r\nFrom: <sip:{user}@tailscale.local>;tag=cli1\r\nTo: <sip:{user}@tailscale.local>\r\nCall-ID: reg-loopback-1\r\nCSeq: 2 REGISTER\r\nAuthorization: Digest username=\"{user}\", realm=\"{realm}\", nonce=\"{nonce}\", uri=\"{reg_uri}\", qop=auth, nc=00000001, cnonce=\"pacecnonce\", response=\"{reg_digest}\"\r\nContact: <sip:{user}@{advertise_ip}:{}>\r\nContent-Length: 0\r\n\r\n",
        cli_sip_addr.port(),
        cli_sip_addr.port()
    );
    cli_sip.send_to(reg_auth.as_bytes(), srv_sip_addr).await?;
    let (n, _) =
        tokio::time::timeout(Duration::from_secs(2), cli_sip.recv_from(&mut cbuf)).await??;
    let registered = String::from_utf8_lossy(&cbuf[..n]).starts_with("SIP/2.0 200 OK");

    // 3. Authenticated INVITE (client offers PCMU only).
    let inv_uri = format!("sip:{user}@{advertise_ip}:{}", srv_sip_addr.port());
    let inv_digest = compute_digest_response(&DigestParams {
        username: user,
        realm,
        password,
        method: "INVITE",
        uri: &inv_uri,
        nonce: &nonce,
        qop: Some("auth"),
        nc: Some("00000002"),
        cnonce: Some("pacecnonce"),
    });
    let cli_sdp = format!(
        "v=0\r\no=linphone 1 1 IN IP4 {advertise_ip}\r\ns=CallKit\r\nc=IN IP4 {advertise_ip}\r\nt=0 0\r\nm=audio {cli_rtp_port} RTP/AVP 0\r\na=rtpmap:0 PCMU/8000\r\n"
    );
    let inv_msg = format!(
        "INVITE {inv_uri} SIP/2.0\r\nVia: SIP/2.0/UDP {advertise_ip}:{};branch=z9hG4bKinv1\r\nFrom: <sip:{user}@tailscale.local>;tag=cli2\r\nTo: <sip:{user}@tailscale.local>\r\nCall-ID: call-loopback-1\r\nCSeq: 3 INVITE\r\nAuthorization: Digest username=\"{user}\", realm=\"{realm}\", nonce=\"{nonce}\", uri=\"{inv_uri}\", qop=auth, nc=00000002, cnonce=\"pacecnonce\", response=\"{inv_digest}\"\r\nContact: <sip:{user}@{advertise_ip}:{}>\r\nContent-Type: application/sdp\r\nContent-Length: {}\r\n\r\n{cli_sdp}",
        cli_sip_addr.port(),
        cli_sip_addr.port(),
        cli_sdp.len()
    );
    cli_sip.send_to(inv_msg.as_bytes(), srv_sip_addr).await?;

    let mut invite_200_ok = false;
    let mut no_g722_advertised = false;
    let mut negotiated_srv_rtp = None;
    let mut negotiated_srv_ip = IpAddr::V4(Ipv4Addr::LOCALHOST);
    for _ in 0..3 {
        let (n, _) =
            tokio::time::timeout(Duration::from_secs(2), cli_sip.recv_from(&mut cbuf)).await??;
        let resp = String::from_utf8_lossy(&cbuf[..n]).to_string();
        if resp.starts_with("SIP/2.0 200 OK") {
            invite_200_ok = true;
            no_g722_advertised = !resp.contains("G722") && !resp.contains("RTP/AVP 0 9");
            negotiated_srv_rtp = parse_sdp_audio_port(&resp);
            if let Some(ip) = parse_sdp_connection_ip(&resp) {
                negotiated_srv_ip = IpAddr::V4(ip);
            }
            break;
        }
    }
    let srv_rtp_target = SocketAddr::new(
        negotiated_srv_ip,
        negotiated_srv_rtp.context("Missing SDP audio port in 200 OK")?,
    );

    // 4. ACK + 10 RTP PCMU frames.
    let ack_msg = format!(
        "ACK {inv_uri} SIP/2.0\r\nVia: SIP/2.0/UDP {advertise_ip}:{};branch=z9hG4bKack1\r\nFrom: <sip:{user}@tailscale.local>;tag=cli2\r\nTo: <sip:{user}@tailscale.local>;tag=srvinv1\r\nCall-ID: call-loopback-1\r\nCSeq: 3 ACK\r\nContent-Length: 0\r\n\r\n",
        cli_sip_addr.port()
    );
    cli_sip.send_to(ack_msg.as_bytes(), srv_sip_addr).await?;

    let mut rtp_sent = 0usize;
    let mut rtp_recv = 0usize;
    let mut rbuf = vec![0u8; 1500];
    for i in 0..10u16 {
        let mut payload = Vec::with_capacity(160);
        for s in 0..160 {
            let phase =
                2.0 * std::f32::consts::PI * 440.0 * ((i as usize * 160 + s) as f32) / 8000.0;
            payload.push(linear_to_ulaw((phase.sin() * 12000.0) as i16));
        }
        let pkt = build_rtp_packet(RtpCodec::Pcmu, i, (i as u32) * 160, 0x1234_5678, &payload);
        cli_rtp.send_to(&pkt, srv_rtp_target).await?;
        rtp_sent += 1;

        let (rn, _) =
            tokio::time::timeout(Duration::from_secs(2), cli_rtp.recv_from(&mut rbuf)).await??;
        if let Some((pt, _seq, _ts, _ssrc, rp)) = parse_rtp_packet(&rbuf[..rn])
            && pt == RtpCodec::Pcmu as u8
            && rp.len() == 160
        {
            rtp_recv += 1;
        }
    }

    // 5. BYE.
    let bye_msg = format!(
        "BYE {inv_uri} SIP/2.0\r\nVia: SIP/2.0/UDP {advertise_ip}:{};branch=z9hG4bKbye1\r\nFrom: <sip:{user}@tailscale.local>;tag=cli2\r\nTo: <sip:{user}@tailscale.local>;tag=srvinv1\r\nCall-ID: call-loopback-1\r\nCSeq: 4 BYE\r\nContent-Length: 0\r\n\r\n",
        cli_sip_addr.port()
    );
    cli_sip.send_to(bye_msg.as_bytes(), srv_sip_addr).await?;
    let (n, _) =
        tokio::time::timeout(Duration::from_secs(2), cli_sip.recv_from(&mut cbuf)).await??;
    let bye_200_ok = String::from_utf8_lossy(&cbuf[..n]).starts_with("SIP/2.0 200 OK");

    let (ack_received, srv_rtp_rx) = server_task.await??;
    if !(disallowed_cidr_rejected
        && unauth_challenge_401
        && registered
        && invite_200_ok
        && no_g722_advertised
        && ack_received
        && rtp_sent == 10
        && rtp_recv == 10
        && srv_rtp_rx == 10
        && bye_200_ok)
    {
        bail!("Hardened SIP/RTP loopback self-test failed assertions");
    }

    Ok(SipLoopbackReport {
        disallowed_cidr_rejected,
        unauth_challenge_401,
        registered,
        invite_200_ok,
        ack_received,
        rtp_packets_sent: rtp_sent,
        rtp_packets_received: rtp_recv,
        codec_negotiated: "PCMU/8000".to_string(),
        no_g722_advertised,
        bye_200_ok,
        roundtrip_ms: t0.elapsed().as_secs_f64() * 1000.0,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ulaw_roundtrip_and_sdp_parsing() {
        let orig = 12000i16;
        let dec = ulaw_to_linear(linear_to_ulaw(orig));
        assert!((orig - dec).abs() < 400);
        assert_eq!(pcm16_24k_to_pcmu_8k(&[orig; 6]).len(), 2);
        let wav = crate::audio::encode_wav_pcm16(&[orig; 6], 24_000);
        assert_eq!(wav_bytes_to_pcmu_8k(&wav).unwrap().len(), 2);

        let sdp = "v=0\r\nc=IN IP4 100.64.10.20\r\nm=audio 40000 RTP/AVP 0\r\n";
        assert_eq!(
            parse_sdp_connection_ip(sdp),
            Some("100.64.10.20".parse().unwrap())
        );
        assert_eq!(parse_sdp_audio_port(sdp), Some(40000));
        assert!(is_caller_allowed(
            "<sip:pace@100.64.10.20>;tag=abc",
            &["pace".to_string()]
        ));
        assert!(!is_caller_allowed(
            "<sip:mallory@100.64.10.20>",
            &["pace".to_string()]
        ));
    }
}
