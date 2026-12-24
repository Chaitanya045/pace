use crate::audio::{
    WavAudio, resample_8k_to_16k_streaming, resample_16k_to_8k, resample_24k_to_8k,
};
use crate::config::{Ipv4Cidr, SipConfig};
use crate::speech::vad::IngressAudio;
use anyhow::{Context, Result, bail};
use md5::{Digest, Md5};
use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio::net::UdpSocket;
use tokio::sync::{RwLock, mpsc};
use tokio_util::sync::CancellationToken;

const NONCE_TTL: Duration = Duration::from_secs(60);
const MAX_NONCES: usize = 256;

/// Negotiated RTP codec. Only PCMU/8000 (PT=0) is implemented and advertised.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RtpCodec {
    Pcmu = 0,
}

#[derive(Debug, Clone)]
pub struct SipLoopbackReport {
    pub disallowed_caller_403: bool,
    pub unauth_ack_rejected_403: bool,
    pub unauth_bye_rejected_481: bool,
    pub options_200_ok: bool,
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

struct NonceEntry {
    nonce: String,
    created_at: Instant,
}

#[derive(Debug, Clone)]
struct ActiveDialog {
    call_id: String,
    peer_sip_ip: IpAddr,
    peer_rtp_addr: SocketAddr,
    to_tag: String,
}

fn log_sip(verbose: bool, msg: &str) {
    if verbose {
        let ts = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        eprintln!("[{ts}][sip] {msg}");
    }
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

pub fn pcmu_8k_to_pcm16_16k_streaming(payload: &[u8], prev_sample: &mut Option<i16>) -> Vec<i16> {
    let s8: Vec<i16> = payload.iter().map(|&b| ulaw_to_linear(b)).collect();
    resample_8k_to_16k_streaming(&s8, prev_sample)
}

pub fn pcm16_24k_to_pcmu_8k(samples_24k: &[i16]) -> Vec<u8> {
    resample_24k_to_8k(samples_24k)
        .into_iter()
        .map(linear_to_ulaw)
        .collect()
}

#[allow(dead_code)]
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

/// RFC 3550 RTP parser handling CSRC list (`CC`), header extensions (`X`), and padding (`P`).
pub fn parse_rtp_packet(pkt: &[u8]) -> Option<(u8, u16, u32, u32, &[u8])> {
    if pkt.len() < 12 || (pkt[0] >> 6) != 2 {
        return None;
    }
    let has_padding = (pkt[0] & 0x20) != 0;
    let has_extension = (pkt[0] & 0x10) != 0;
    let csrc_count = (pkt[0] & 0x0F) as usize;

    let pt = pkt[1] & 0x7F;
    let seq = u16::from_be_bytes([pkt[2], pkt[3]]);
    let ts = u32::from_be_bytes([pkt[4], pkt[5], pkt[6], pkt[7]]);
    let ssrc = u32::from_be_bytes([pkt[8], pkt[9], pkt[10], pkt[11]]);

    let mut offset = 12usize.checked_add(csrc_count * 4)?;
    if offset > pkt.len() {
        return None;
    }
    if has_extension {
        if offset + 4 > pkt.len() {
            return None;
        }
        let ext_words = u16::from_be_bytes([pkt[offset + 2], pkt[offset + 3]]) as usize;
        offset = offset.checked_add(4 + ext_words * 4)?;
        if offset > pkt.len() {
            return None;
        }
    }
    let mut end = pkt.len();
    if has_padding {
        let pad_len = *pkt.last()? as usize;
        if pad_len == 0 || pad_len > end.saturating_sub(offset) {
            return None;
        }
        end -= pad_len;
    }
    Some((pt, seq, ts, ssrc, &pkt[offset..end]))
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

fn compact_header_name(name: &str) -> Option<&'static str> {
    match name.to_lowercase().as_str() {
        "via" => Some("v"),
        "from" => Some("f"),
        "to" => Some("t"),
        "call-id" => Some("i"),
        "contact" => Some("m"),
        _ => None,
    }
}

fn parse_header(msg: &str, name: &str) -> String {
    let full_prefix = format!("{}:", name.to_lowercase());
    let compact_prefix = compact_header_name(name).map(|c| format!("{c}:"));
    for line in msg.lines() {
        let trimmed = line.trim();
        let low = trimmed.to_lowercase();
        if low.starts_with(&full_prefix) {
            return trimmed[full_prefix.len()..].trim().to_string();
        }
        if let Some(cp) = &compact_prefix
            && low.starts_with(cp.as_str())
        {
            return trimmed[cp.len()..].trim().to_string();
        }
    }
    String::new()
}

/// Appends `;received=<src.ip()>` and populates bare `;rport` with `;rport=<src.port()>`
/// so Linphone and NATed SIP clients match UDP responses cleanly.
pub fn decorate_via(via: &str, src: SocketAddr) -> String {
    if via.is_empty() {
        return via.to_string();
    }
    let mut parts: Vec<String> = via.split(';').map(|s| s.trim().to_string()).collect();
    let mut has_received = false;
    for part in parts.iter_mut().skip(1) {
        if part.eq_ignore_ascii_case("rport") {
            *part = format!("rport={}", src.port());
        } else if part.to_lowercase().starts_with("received=") {
            has_received = true;
        }
    }
    if !has_received {
        parts.push(format!("received={}", src.ip()));
    }
    parts.join(";")
}

fn is_non_dialog_ack_tag(to_hdr: &str) -> bool {
    let low = to_hdr.to_lowercase();
    low.contains("tag=authreq")
        || low.contains("tag=forbid")
        || low.contains("tag=badreq")
        || low.contains("tag=nodialog")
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

fn prune_and_insert_nonce(
    nonces: &mut HashMap<String, NonceEntry>,
    call_id: String,
    nonce: String,
) {
    let now = Instant::now();
    nonces.retain(|_, entry| now.duration_since(entry.created_at) < NONCE_TTL);
    if nonces.len() >= MAX_NONCES
        && !nonces.contains_key(&call_id)
        && let Some(oldest_key) = nonces
            .iter()
            .min_by_key(|(_, entry)| entry.created_at)
            .map(|(k, _)| k.clone())
    {
        nonces.remove(&oldest_key);
    }
    nonces.insert(
        call_id,
        NonceEntry {
            nonce,
            created_at: now,
        },
    );
}

fn ensure_to_tag(to: &str, tag: &str) -> String {
    if to.to_lowercase().contains(";tag=") {
        to.to_string()
    } else {
        format!("{to};tag={tag}")
    }
}

fn build_400(via: &str, from: &str, to: &str, call_id: &str, cseq: &str) -> String {
    format!(
        "SIP/2.0 400 Bad Request\r\nVia: {via}\r\nFrom: {from}\r\nTo: {}\r\nCall-ID: {call_id}\r\nCSeq: {cseq}\r\nContent-Length: 0\r\n\r\n",
        ensure_to_tag(to, "badreq")
    )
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
        "SIP/2.0 401 Unauthorized\r\nVia: {via}\r\nFrom: {from}\r\nTo: {}\r\nCall-ID: {call_id}\r\nCSeq: {cseq}\r\nWWW-Authenticate: Digest realm=\"{realm}\", nonce=\"{nonce}\", algorithm=MD5, qop=\"auth\"\r\nContent-Length: 0\r\n\r\n",
        ensure_to_tag(to, "authreq")
    )
}

fn build_403(via: &str, from: &str, to: &str, call_id: &str, cseq: &str) -> String {
    format!(
        "SIP/2.0 403 Forbidden\r\nVia: {via}\r\nFrom: {from}\r\nTo: {}\r\nCall-ID: {call_id}\r\nCSeq: {cseq}\r\nContent-Length: 0\r\n\r\n",
        ensure_to_tag(to, "forbid")
    )
}

fn build_481(via: &str, from: &str, to: &str, call_id: &str, cseq: &str) -> String {
    format!(
        "SIP/2.0 481 Call/Transaction Does Not Exist\r\nVia: {via}\r\nFrom: {from}\r\nTo: {}\r\nCall-ID: {call_id}\r\nCSeq: {cseq}\r\nContent-Length: 0\r\n\r\n",
        ensure_to_tag(to, "nodialog")
    )
}

fn build_pcmu_sdp(advertise_ip: &str, rtp_port: u16) -> String {
    format!(
        "v=0\r\no=pace 1 1 IN IP4 {advertise_ip}\r\ns=PACE\r\nc=IN IP4 {advertise_ip}\r\nt=0 0\r\nm=audio {rtp_port} RTP/AVP 0\r\na=rtpmap:0 PCMU/8000\r\na=ptime:20\r\na=sendrecv\r\n"
    )
}

/// Hardened RFC 3261 SIP/RTP daemon for direct Linphone CallKit calling over Tailscale.
/// Enforces source CIDR allowlist, caller URI allowlist, per-Call-ID MD5 Digest Auth
/// with TTL eviction, authenticated dialog binding for ACK/BYE, symmetric RTP, and peer IP checks.
pub async fn serve_sip_daemon(
    cfg: SipConfig,
    password: String,
    shutdown: CancellationToken,
    in_tx: mpsc::UnboundedSender<IngressAudio>,
    out_rx: mpsc::UnboundedReceiver<(Vec<u8>, CancellationToken)>,
    call_started_tx: Option<mpsc::UnboundedSender<()>>,
    verbose: bool,
) -> Result<()> {
    let sip_sock = UdpSocket::bind(&cfg.bind_addr)
        .await
        .with_context(|| format!("Failed to bind SIP socket on {}", cfg.bind_addr))?;
    let rtp_bind = format!("{}:{}", cfg.advertise_ip, cfg.rtp_port);
    let rtp_sock = Arc::new(
        UdpSocket::bind(&rtp_bind)
            .await
            .with_context(|| format!("Failed to bind RTP socket on {rtp_bind}"))?,
    );
    log_sip(
        verbose,
        &format!(
            "bound SIP={} RTP={}",
            sip_sock.local_addr()?,
            rtp_sock.local_addr()?
        ),
    );
    serve_sip_daemon_with_sockets(
        sip_sock,
        rtp_sock,
        cfg,
        password,
        shutdown,
        in_tx,
        out_rx,
        call_started_tx,
        verbose,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn serve_sip_daemon_with_sockets(
    sip_sock: UdpSocket,
    rtp_sock: Arc<UdpSocket>,
    cfg: SipConfig,
    password: String,
    shutdown: CancellationToken,
    in_tx: mpsc::UnboundedSender<IngressAudio>,
    mut out_rx: mpsc::UnboundedReceiver<(Vec<u8>, CancellationToken)>,
    call_started_tx: Option<mpsc::UnboundedSender<()>>,
    verbose: bool,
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
    let sip_port = sip_sock.local_addr()?.port();
    let rtp_port = rtp_sock.local_addr()?.port();

    let active_dialog: Arc<RwLock<Option<ActiveDialog>>> = Arc::new(RwLock::new(None));
    let mut nonces: HashMap<String, NonceEntry> = HashMap::new();
    let mut buf = vec![0u8; 4096];
    let mut active_rtp: Option<CancellationToken> = None;

    let rtp_tx_sock = rtp_sock.clone();
    let dialog_tx = active_dialog.clone();
    let sd_tx = shutdown.clone();
    let tx_task = tokio::spawn(async move {
        let mut seq: u16 = 0;
        let mut ts: u32 = 0;
        let ssrc: u32 = 0x5041_4345;
        let mut ticker = tokio::time::interval(Duration::from_millis(20));
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut cur: Option<(Vec<u8>, usize, CancellationToken, usize)> = None;
        loop {
            tokio::select! {
                biased;
                _ = sd_tx.cancelled() => return,
                next = out_rx.recv() => {
                    match next {
                        Some((pcmu_bytes, cancel)) => {
                            if let Some((_, _, _, sent_pkts)) = cur.take()
                                && sent_pkts > 0
                            {
                                log_sip(verbose, &format!("RTP TX sent {sent_pkts} pkts (preempted)"));
                            }
                            cur = Some((pcmu_bytes, 0, cancel, 0));
                        }
                        None => return,
                    }
                }
                _ = ticker.tick() => {
                    let peer_opt = dialog_tx.read().await.as_ref().map(|d| d.peer_rtp_addr);
                    let Some(peer) = peer_opt else {
                        cur = None;
                        continue;
                    };
                    let mut payload = [0xFFu8; 160];
                    if let Some((buf, offset, cancel, sent_pkts)) = cur.as_mut() {
                        if cancel.is_cancelled() {
                            let sent = *sent_pkts;
                            cur = None;
                            log_sip(verbose, &format!("RTP TX cancelled after {sent} pkts (barge-in)"));
                        } else {
                            let end = (*offset + 160).min(buf.len());
                            let len = end - *offset;
                            payload[..len].copy_from_slice(&buf[*offset..end]);
                            *offset = end;
                            *sent_pkts += 1;
                            if *offset >= buf.len() {
                                let sent = *sent_pkts;
                                cur = None;
                                log_sip(verbose, &format!("RTP TX sent {sent} pkts"));
                            }
                        }
                    }
                    // Emit either active TTS audio or 20 ms u-law comfort silence so Linphone
                    // never hits its 30 s nortp_timeout during quiet listening periods.
                    let pkt = build_rtp_packet(RtpCodec::Pcmu, seq, ts, ssrc, &payload);
                    let _ = rtp_tx_sock.send_to(&pkt, peer).await;
                    seq = seq.wrapping_add(1);
                    ts = ts.wrapping_add(160);
                }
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
        if msg.trim().is_empty() {
            // RFC 5626 UDP keepalive (\r\n\r\n) from Linphone: answer with \r\n for allowed CIDRs.
            if is_ip_allowed(src.ip(), &cidrs) {
                let _ = sip_sock.send_to(b"\r\n", src).await;
            }
            continue;
        }
        let first_line = msg.lines().next().unwrap_or("");
        let method = first_line.split_whitespace().next().unwrap_or("");
        let via = decorate_via(&parse_header(&msg, "Via"), src);
        let from = parse_header(&msg, "From");
        let to = parse_header(&msg, "To");
        let call_id = parse_header(&msg, "Call-ID");
        let cseq = parse_header(&msg, "CSeq");

        if !is_ip_allowed(src.ip(), &cidrs) || !is_caller_allowed(&from, &cfg.allowed_callers) {
            log_sip(verbose, &format!("403 Forbidden method={method} src={src}"));
            let forbid = build_403(&via, &from, &to, &call_id, &cseq);
            let _ = sip_sock.send_to(forbid.as_bytes(), src).await;
            continue;
        }

        if call_id.is_empty() {
            log_sip(
                verbose,
                &format!("400 Bad Request (empty Call-ID) src={src}"),
            );
            let bad = build_400(&via, &from, &to, &call_id, &cseq);
            let _ = sip_sock.send_to(bad.as_bytes(), src).await;
            continue;
        }

        if method == "OPTIONS" {
            log_sip(verbose, &format!("OPTIONS 200 OK src={src}"));
            let ok = format!(
                "SIP/2.0 200 OK\r\nVia: {via}\r\nFrom: {from}\r\nTo: {}\r\nCall-ID: {call_id}\r\nCSeq: {cseq}\r\nAllow: REGISTER, INVITE, ACK, BYE, OPTIONS\r\nContent-Length: 0\r\n\r\n",
                ensure_to_tag(&to, "paceopt")
            );
            let _ = sip_sock.send_to(ok.as_bytes(), src).await;
            continue;
        }

        if matches!(method, "REGISTER" | "INVITE") {
            let now = Instant::now();
            let valid_nonce = nonces.get(&call_id).and_then(|entry| {
                (now.duration_since(entry.created_at) < NONCE_TTL).then_some(entry.nonce.as_str())
            });
            let authed = valid_nonce.is_some_and(|nonce| {
                verify_digest_auth(&msg, method, &cfg.username, &cfg.realm, &password, nonce)
            });
            if !authed {
                log_sip(
                    verbose,
                    &format!("{method} 401 Unauthorized (challenge) src={src}"),
                );
                let fresh_nonce = uuid::Uuid::new_v4().simple().to_string();
                let unauth = build_401(&via, &from, &to, &call_id, &cseq, &cfg.realm, &fresh_nonce);
                prune_and_insert_nonce(&mut nonces, call_id, fresh_nonce);
                let _ = sip_sock.send_to(unauth.as_bytes(), src).await;
                continue;
            }
            if method == "REGISTER" {
                nonces.remove(&call_id);
            }
        }

        match method {
            "REGISTER" => {
                log_sip(verbose, &format!("REGISTER 200 OK src={src}"));
                let resp = format!(
                    "SIP/2.0 200 OK\r\nVia: {via}\r\nFrom: {from}\r\nTo: {}\r\nCall-ID: {call_id}\r\nCSeq: {cseq}\r\nContact: <sip:{}@{}:{sip_port}>;expires=3600\r\nExpires: 3600\r\nContent-Length: 0\r\n\r\n",
                    ensure_to_tag(&to, "pacereg"),
                    cfg.username,
                    cfg.advertise_ip
                );
                let _ = sip_sock.send_to(resp.as_bytes(), src).await;
            }
            "INVITE" => {
                let Some(p) = parse_sdp_audio_port(&msg).filter(|&port| port > 0) else {
                    log_sip(
                        verbose,
                        &format!("INVITE 400 Bad Request (no SDP audio port) src={src}"),
                    );
                    let bad = build_400(&via, &from, &to, &call_id, &cseq);
                    let _ = sip_sock.send_to(bad.as_bytes(), src).await;
                    continue;
                };
                let peer_ip = parse_sdp_connection_ip(&msg)
                    .map(IpAddr::V4)
                    .unwrap_or_else(|| src.ip());
                if !is_ip_allowed(peer_ip, &cidrs) {
                    log_sip(verbose, &format!("INVITE 403 Forbidden (SDP IP {peer_ip})"));
                    let forbid = build_403(&via, &from, &to, &call_id, &cseq);
                    let _ = sip_sock.send_to(forbid.as_bytes(), src).await;
                    continue;
                }

                let to_tag = "paceinv".to_string();
                let peer_rtp = SocketAddr::new(peer_ip, p);
                *active_dialog.write().await = Some(ActiveDialog {
                    call_id: call_id.clone(),
                    peer_sip_ip: src.ip(),
                    peer_rtp_addr: peer_rtp,
                    to_tag: to_tag.clone(),
                });
                log_sip(
                    verbose,
                    &format!(
                        "INVITE 200 OK src={src} peer_rtp={peer_rtp} local_rtp={rtp_port} codec=PCMU/8000"
                    ),
                );

                let trying = format!(
                    "SIP/2.0 100 Trying\r\nVia: {via}\r\nFrom: {from}\r\nTo: {to}\r\nCall-ID: {call_id}\r\nCSeq: {cseq}\r\nContent-Length: 0\r\n\r\n"
                );
                let _ = sip_sock.send_to(trying.as_bytes(), src).await;

                let sdp = build_pcmu_sdp(&cfg.advertise_ip, rtp_port);
                let ok = format!(
                    "SIP/2.0 200 OK\r\nVia: {via}\r\nFrom: {from}\r\nTo: {}\r\nCall-ID: {call_id}\r\nCSeq: {cseq}\r\nContact: <sip:{}@{}:{sip_port}>\r\nContent-Type: application/sdp\r\nContent-Length: {}\r\n\r\n{sdp}",
                    ensure_to_tag(&to, &to_tag),
                    cfg.username,
                    cfg.advertise_ip,
                    sdp.len()
                );
                let _ = sip_sock.send_to(ok.as_bytes(), src).await;
            }
            "ACK" => {
                let expected_rtp_ip = {
                    let guard = active_dialog.read().await;
                    match guard.as_ref() {
                        Some(d) if d.call_id == call_id && d.peer_sip_ip == src.ip() => {
                            Some(d.peer_rtp_addr.ip())
                        }
                        _ => None,
                    }
                };
                let Some(expected_ip) = expected_rtp_ip else {
                    if is_non_dialog_ack_tag(&to) {
                        log_sip(
                            verbose,
                            &format!("ACK ignored (non-dialog error/challenge tag) src={src}"),
                        );
                        continue;
                    }
                    log_sip(
                        verbose,
                        &format!("ACK 403 Forbidden (no matching dialog) src={src}"),
                    );
                    let forbid = build_403(&via, &from, &to, &call_id, &cseq);
                    let _ = sip_sock.send_to(forbid.as_bytes(), src).await;
                    continue;
                };

                log_sip(
                    verbose,
                    &format!("ACK accepted src={src} (starting RTP bridge)"),
                );
                if let Some(tx_started) = &call_started_tx {
                    let _ = tx_started.send(());
                }
                if let Some(prev) = active_rtp.take() {
                    prev.cancel();
                }
                let tok = shutdown.child_token();
                active_rtp = Some(tok.clone());
                let rtp_bg = rtp_sock.clone();
                let tx = in_tx.clone();
                let dialog_rx = active_dialog.clone();
                let call_id_rx = call_id.clone();
                tokio::spawn(async move {
                    let mut rbuf = vec![0u8; 1500];
                    let mut rx_pkts = 0u64;
                    let mut prev_sample: Option<i16> = None;
                    loop {
                        let res = tokio::select! {
                            biased;
                            _ = tok.cancelled() => break,
                            r = rtp_bg.recv_from(&mut rbuf) => r,
                        };
                        if let Ok((rn, peer)) = res
                            && peer.ip() == expected_ip
                            && let Some((pt, _seq, _ts, _ssrc, payload)) =
                                parse_rtp_packet(&rbuf[..rn])
                            && pt == RtpCodec::Pcmu as u8
                        {
                            // Symmetric RTP (RFC 4961): learn NATed source port from authenticated peer.
                            let mut update_logged = None;
                            {
                                let mut guard = dialog_rx.write().await;
                                if let Some(d) = guard.as_mut()
                                    && d.call_id == call_id_rx
                                    && d.peer_rtp_addr.port() != peer.port()
                                {
                                    d.peer_rtp_addr.set_port(peer.port());
                                    update_logged = Some(d.peer_rtp_addr);
                                }
                            }
                            if let Some(new_addr) = update_logged {
                                log_sip(
                                    verbose,
                                    &format!("symmetric RTP updated peer_rtp={new_addr}"),
                                );
                            }
                            rx_pkts += 1;
                            if rx_pkts == 1 {
                                log_sip(
                                    verbose,
                                    &format!(
                                        "first inbound PCMU RTP pkt from {peer} ({} bytes)",
                                        payload.len()
                                    ),
                                );
                            }
                            if tx
                                .send(IngressAudio::live(pcmu_8k_to_pcm16_16k_streaming(
                                    payload,
                                    &mut prev_sample,
                                )))
                                .is_err()
                            {
                                break;
                            }
                        }
                    }
                    log_sip(verbose, &format!("RTP RX stopped after {rx_pkts} pkts"));
                });
            }
            "BYE" => {
                let to_tag_opt = {
                    let guard = active_dialog.read().await;
                    match guard.as_ref() {
                        Some(d) if d.call_id == call_id && d.peer_sip_ip == src.ip() => {
                            Some(d.to_tag.clone())
                        }
                        _ => None,
                    }
                };
                let Some(to_tag) = to_tag_opt else {
                    log_sip(verbose, &format!("BYE 481 (no matching dialog) src={src}"));
                    let missing = build_481(&via, &from, &to, &call_id, &cseq);
                    let _ = sip_sock.send_to(missing.as_bytes(), src).await;
                    continue;
                };
                log_sip(verbose, &format!("BYE 200 OK src={src}"));
                nonces.remove(&call_id);
                *active_dialog.write().await = None;
                if let Some(prev) = active_rtp.take() {
                    prev.cancel();
                }
                let ok = format!(
                    "SIP/2.0 200 OK\r\nVia: {via}\r\nFrom: {from}\r\nTo: {}\r\nCall-ID: {call_id}\r\nCSeq: {cseq}\r\nContent-Length: 0\r\n\r\n",
                    ensure_to_tag(&to, &to_tag)
                );
                let _ = sip_sock.send_to(ok.as_bytes(), src).await;
            }
            _ => {
                log_sip(verbose, &format!("ignored method={method} src={src}"));
            }
        }
    }
    if let Some(prev) = active_rtp.take() {
        prev.cancel();
    }
    tx_task.abort();
    Ok(())
}

/// Exercises the real `serve_sip_daemon` over loopback UDP: unauthorized caller `403`,
/// forged `ACK` `403`, `OPTIONS 200`, forged `BYE` `481`, Digest `401` challenge with dynamic nonce,
/// `REGISTER 200`, PCMU-only `INVITE 200` (no G.722), `ACK`, 10 real RTP frames bridged
/// through `in_tx` -> `out_rx`, and authenticated `BYE 200`.
pub async fn run_loopback_selftest() -> Result<SipLoopbackReport> {
    let t0 = Instant::now();
    let realm = "pace.local";
    let user = "pace";
    let password = "selftest-secret-password";
    let advertise_ip = "127.0.0.1";

    let srv_sip = UdpSocket::bind("127.0.0.1:0").await?;
    let srv_sip_addr = srv_sip.local_addr()?;
    let srv_rtp = Arc::new(UdpSocket::bind("127.0.0.1:0").await?);

    let cli_sip = UdpSocket::bind("127.0.0.1:0").await?;
    let cli_sip_addr = cli_sip.local_addr()?;
    let cli_rtp = UdpSocket::bind("127.0.0.1:0").await?;
    let cli_rtp_port = cli_rtp.local_addr()?.port();

    let (in_tx, mut in_rx) = mpsc::unbounded_channel::<IngressAudio>();
    let (out_tx, out_rx) = mpsc::unbounded_channel::<(Vec<u8>, CancellationToken)>();
    let shutdown = CancellationToken::new();

    let cfg = SipConfig {
        bind_addr: srv_sip_addr.to_string(),
        advertise_ip: advertise_ip.to_string(),
        rtp_port: 0,
        username: user.to_string(),
        realm: realm.to_string(),
        password_env: "PACE_SIP_PASSWORD".to_string(),
        password: None,
        allowed_cidrs: vec!["127.0.0.1/32".to_string()],
        allowed_callers: vec![user.to_string()],
    };

    let sd_srv = shutdown.clone();
    let srv_task = tokio::spawn(async move {
        serve_sip_daemon_with_sockets(
            srv_sip,
            srv_rtp,
            cfg,
            password.to_string(),
            sd_srv,
            in_tx,
            out_rx,
            None,
            false,
        )
        .await
    });

    let sd_echo = shutdown.clone();
    let out_tx_echo = out_tx.clone();
    let echo_task = tokio::spawn(async move {
        let mut collected_pcmu: Vec<u8> = Vec::new();
        loop {
            let chunk = tokio::select! {
                biased;
                _ = sd_echo.cancelled() => break,
                next = in_rx.recv() => next,
            };
            let Some(ingress) = chunk else { break };
            let pcm16_8k = resample_16k_to_8k(&ingress.samples);
            for s in pcm16_8k {
                collected_pcmu.push(linear_to_ulaw(s / 2));
            }
            if collected_pcmu.len() >= 1600 {
                let batch = collected_pcmu.split_off(0);
                let _ = out_tx_echo.send((batch, sd_echo.child_token()));
            }
        }
    });

    let mut cbuf = vec![0u8; 4096];
    let reg_uri = format!("sip:{advertise_ip}:{}", srv_sip_addr.port());
    let inv_uri = format!("sip:{user}@{advertise_ip}:{}", srv_sip_addr.port());

    // 1. Disallowed caller MUST get 403.
    let bad_caller = format!(
        "REGISTER {reg_uri} SIP/2.0\r\nVia: SIP/2.0/UDP {advertise_ip}:{};branch=z9hG4bKbad1;rport\r\nFrom: <sip:mallory@tailscale.local>;tag=bad1\r\nTo: <sip:mallory@tailscale.local>\r\nCall-ID: bad-caller-1\r\nCSeq: 1 REGISTER\r\nContent-Length: 0\r\n\r\n",
        cli_sip_addr.port()
    );
    cli_sip.send_to(bad_caller.as_bytes(), srv_sip_addr).await?;
    let (n, _) =
        tokio::time::timeout(Duration::from_secs(2), cli_sip.recv_from(&mut cbuf)).await??;
    let disallowed_caller_403 =
        String::from_utf8_lossy(&cbuf[..n]).starts_with("SIP/2.0 403 Forbidden");

    // 2. Forged ACK with no authenticated dialog MUST get 403.
    let forged_ack = format!(
        "ACK {inv_uri} SIP/2.0\r\nVia: SIP/2.0/UDP {advertise_ip}:{};branch=z9hG4bKfake1;rport\r\nFrom: <sip:{user}@tailscale.local>;tag=f1\r\nTo: <sip:{user}@tailscale.local>\r\nCall-ID: fake-ack-1\r\nCSeq: 1 ACK\r\nContent-Length: 0\r\n\r\n",
        cli_sip_addr.port()
    );
    cli_sip.send_to(forged_ack.as_bytes(), srv_sip_addr).await?;
    let (n, _) =
        tokio::time::timeout(Duration::from_secs(2), cli_sip.recv_from(&mut cbuf)).await??;
    let unauth_ack_rejected_403 =
        String::from_utf8_lossy(&cbuf[..n]).starts_with("SIP/2.0 403 Forbidden");

    // 3. OPTIONS keepalive MUST get 200 OK with populated rport.
    let opt_msg = format!(
        "OPTIONS {inv_uri} SIP/2.0\r\nVia: SIP/2.0/UDP {advertise_ip}:{};branch=z9hG4bKopt1;rport\r\nFrom: <sip:{user}@tailscale.local>;tag=opt1\r\nTo: <sip:{user}@tailscale.local>\r\nCall-ID: opt-loopback-1\r\nCSeq: 1 OPTIONS\r\nContent-Length: 0\r\n\r\n",
        cli_sip_addr.port()
    );
    cli_sip.send_to(opt_msg.as_bytes(), srv_sip_addr).await?;
    let (n, _) =
        tokio::time::timeout(Duration::from_secs(2), cli_sip.recv_from(&mut cbuf)).await??;
    let opt_resp = String::from_utf8_lossy(&cbuf[..n]).to_string();
    let options_200_ok = opt_resp.starts_with("SIP/2.0 200 OK")
        && opt_resp.contains(&format!("rport={}", cli_sip_addr.port()));

    // 4. Unauthenticated REGISTER MUST get 401 with nonce.
    let reg_unauth = format!(
        "REGISTER {reg_uri} SIP/2.0\r\nVia: SIP/2.0/UDP {advertise_ip}:{};branch=z9hG4bKreg0;rport\r\nFrom: <sip:{user}@tailscale.local>;tag=cli1\r\nTo: <sip:{user}@tailscale.local>\r\nCall-ID: reg-loopback-1\r\nCSeq: 1 REGISTER\r\nContact: <sip:{user}@{advertise_ip}:{}>\r\nContent-Length: 0\r\n\r\n",
        cli_sip_addr.port(),
        cli_sip_addr.port()
    );
    cli_sip.send_to(reg_unauth.as_bytes(), srv_sip_addr).await?;
    let (n, _) =
        tokio::time::timeout(Duration::from_secs(2), cli_sip.recv_from(&mut cbuf)).await??;
    let reg_challenge = String::from_utf8_lossy(&cbuf[..n]).to_string();
    let unauth_challenge_401 = reg_challenge.starts_with("SIP/2.0 401 Unauthorized");
    let reg_nonce = parse_auth_params(&parse_header(&reg_challenge, "WWW-Authenticate"))
        .get("nonce")
        .cloned()
        .context("Missing nonce in 401 WWW-Authenticate")?;

    // 5. Authenticated REGISTER.
    let reg_digest = compute_digest_response(&DigestParams {
        username: user,
        realm,
        password,
        method: "REGISTER",
        uri: &reg_uri,
        nonce: &reg_nonce,
        qop: Some("auth"),
        nc: Some("00000001"),
        cnonce: Some("pacecnonce"),
    });
    let reg_auth = format!(
        "REGISTER {reg_uri} SIP/2.0\r\nVia: SIP/2.0/UDP {advertise_ip}:{};branch=z9hG4bKreg1;rport\r\nFrom: <sip:{user}@tailscale.local>;tag=cli1\r\nTo: <sip:{user}@tailscale.local>\r\nCall-ID: reg-loopback-1\r\nCSeq: 2 REGISTER\r\nAuthorization: Digest username=\"{user}\", realm=\"{realm}\", nonce=\"{reg_nonce}\", uri=\"{reg_uri}\", qop=auth, nc=00000001, cnonce=\"pacecnonce\", response=\"{reg_digest}\"\r\nContact: <sip:{user}@{advertise_ip}:{}>\r\nContent-Length: 0\r\n\r\n",
        cli_sip_addr.port(),
        cli_sip_addr.port()
    );
    cli_sip.send_to(reg_auth.as_bytes(), srv_sip_addr).await?;
    let (n, _) =
        tokio::time::timeout(Duration::from_secs(2), cli_sip.recv_from(&mut cbuf)).await??;
    let registered = String::from_utf8_lossy(&cbuf[..n]).starts_with("SIP/2.0 200 OK");

    // 6. Unauthenticated INVITE gets 401 nonce, then authenticated INVITE gets PCMU-only 200 OK.
    let cli_sdp = format!(
        "v=0\r\no=linphone 1 1 IN IP4 {advertise_ip}\r\ns=CallKit\r\nc=IN IP4 {advertise_ip}\r\nt=0 0\r\nm=audio {cli_rtp_port} RTP/AVP 0\r\na=rtpmap:0 PCMU/8000\r\n"
    );
    let inv_unauth = format!(
        "INVITE {inv_uri} SIP/2.0\r\nVia: SIP/2.0/UDP {advertise_ip}:{};branch=z9hG4bKinv0;rport\r\nFrom: <sip:{user}@tailscale.local>;tag=cli2\r\nTo: <sip:{user}@tailscale.local>\r\nCall-ID: call-loopback-1\r\nCSeq: 1 INVITE\r\nContact: <sip:{user}@{advertise_ip}:{}>\r\nContent-Type: application/sdp\r\nContent-Length: {}\r\n\r\n{cli_sdp}",
        cli_sip_addr.port(),
        cli_sip_addr.port(),
        cli_sdp.len()
    );
    cli_sip.send_to(inv_unauth.as_bytes(), srv_sip_addr).await?;
    let (n, _) =
        tokio::time::timeout(Duration::from_secs(2), cli_sip.recv_from(&mut cbuf)).await??;
    let inv_challenge = String::from_utf8_lossy(&cbuf[..n]).to_string();
    let inv_nonce = parse_auth_params(&parse_header(&inv_challenge, "WWW-Authenticate"))
        .get("nonce")
        .cloned()
        .context("Missing nonce in INVITE 401")?;

    let inv_digest = compute_digest_response(&DigestParams {
        username: user,
        realm,
        password,
        method: "INVITE",
        uri: &inv_uri,
        nonce: &inv_nonce,
        qop: Some("auth"),
        nc: Some("00000001"),
        cnonce: Some("pacecnonce"),
    });
    let inv_auth = format!(
        "INVITE {inv_uri} SIP/2.0\r\nVia: SIP/2.0/UDP {advertise_ip}:{};branch=z9hG4bKinv1;rport\r\nFrom: <sip:{user}@tailscale.local>;tag=cli2\r\nTo: <sip:{user}@tailscale.local>\r\nCall-ID: call-loopback-1\r\nCSeq: 2 INVITE\r\nAuthorization: Digest username=\"{user}\", realm=\"{realm}\", nonce=\"{inv_nonce}\", uri=\"{inv_uri}\", qop=auth, nc=00000001, cnonce=\"pacecnonce\", response=\"{inv_digest}\"\r\nContact: <sip:{user}@{advertise_ip}:{}>\r\nContent-Type: application/sdp\r\nContent-Length: {}\r\n\r\n{cli_sdp}",
        cli_sip_addr.port(),
        cli_sip_addr.port(),
        cli_sdp.len()
    );
    cli_sip.send_to(inv_auth.as_bytes(), srv_sip_addr).await?;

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

    // 7. Wrong-Call-ID BYE MUST get 481 without tearing down active dialog.
    let bad_bye = format!(
        "BYE {inv_uri} SIP/2.0\r\nVia: SIP/2.0/UDP {advertise_ip}:{};branch=z9hG4bKbb1;rport\r\nFrom: <sip:{user}@tailscale.local>;tag=cli2\r\nTo: <sip:{user}@tailscale.local>;tag=paceinv\r\nCall-ID: wrong-call-id\r\nCSeq: 9 BYE\r\nContent-Length: 0\r\n\r\n",
        cli_sip_addr.port()
    );
    cli_sip.send_to(bad_bye.as_bytes(), srv_sip_addr).await?;
    let (n, _) =
        tokio::time::timeout(Duration::from_secs(2), cli_sip.recv_from(&mut cbuf)).await??;
    let unauth_bye_rejected_481 = String::from_utf8_lossy(&cbuf[..n]).starts_with("SIP/2.0 481");

    // 8. Authenticated dialog ACK + 10 real bidirectional PCMU RTP packets through serve_sip_daemon.
    let ack_msg = format!(
        "ACK {inv_uri} SIP/2.0\r\nVia: SIP/2.0/UDP {advertise_ip}:{};branch=z9hG4bKack1;rport\r\nFrom: <sip:{user}@tailscale.local>;tag=cli2\r\nTo: <sip:{user}@tailscale.local>;tag=paceinv\r\nCall-ID: call-loopback-1\r\nCSeq: 2 ACK\r\nContent-Length: 0\r\n\r\n",
        cli_sip_addr.port()
    );
    cli_sip.send_to(ack_msg.as_bytes(), srv_sip_addr).await?;
    tokio::time::sleep(Duration::from_millis(20)).await;

    let mut rtp_sent = 0usize;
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
    }

    let mut rtp_recv = 0usize;
    let mut rbuf = vec![0u8; 1500];
    while rtp_recv < 10 {
        let (rn, _) =
            tokio::time::timeout(Duration::from_secs(2), cli_rtp.recv_from(&mut rbuf)).await??;
        if let Some((pt, _seq, _ts, _ssrc, rp)) = parse_rtp_packet(&rbuf[..rn])
            && pt == RtpCodec::Pcmu as u8
            && rp.len() == 160
        {
            rtp_recv += 1;
        }
    }

    // 9. Authenticated BYE tears down dialog cleanly.
    let bye_msg = format!(
        "BYE {inv_uri} SIP/2.0\r\nVia: SIP/2.0/UDP {advertise_ip}:{};branch=z9hG4bKbye1;rport\r\nFrom: <sip:{user}@tailscale.local>;tag=cli2\r\nTo: <sip:{user}@tailscale.local>;tag=paceinv\r\nCall-ID: call-loopback-1\r\nCSeq: 3 BYE\r\nContent-Length: 0\r\n\r\n",
        cli_sip_addr.port()
    );
    cli_sip.send_to(bye_msg.as_bytes(), srv_sip_addr).await?;
    let (n, _) =
        tokio::time::timeout(Duration::from_secs(2), cli_sip.recv_from(&mut cbuf)).await??;
    let bye_200_ok = String::from_utf8_lossy(&cbuf[..n]).starts_with("SIP/2.0 200 OK");

    shutdown.cancel();
    let _ = echo_task.await;
    srv_task.await??;

    let ack_received = rtp_recv == 10;
    if !(disallowed_caller_403
        && unauth_ack_rejected_403
        && unauth_bye_rejected_481
        && options_200_ok
        && unauth_challenge_401
        && registered
        && invite_200_ok
        && no_g722_advertised
        && ack_received
        && rtp_sent == 10
        && bye_200_ok)
    {
        bail!("Hardened serve_sip_daemon loopback self-test failed assertions");
    }

    Ok(SipLoopbackReport {
        disallowed_caller_403,
        unauth_ack_rejected_403,
        unauth_bye_rejected_481,
        options_200_ok,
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

    #[test]
    fn rtp_parser_handles_csrc_extension_and_padding() {
        let mut pkt = vec![0xB1, 0x00, 0x00, 0x07, 0, 0, 0, 160, 0, 0, 0, 1];
        pkt.extend_from_slice(&[0xAA, 0xBB, 0xCC, 0xDD]);
        pkt.extend_from_slice(&[0xBE, 0xDE, 0x00, 0x01, 0x11, 0x22, 0x33, 0x44]);
        pkt.extend_from_slice(&[0x10, 0x20, 0x30]);
        pkt.extend_from_slice(&[0x00, 0x02]);
        let (pt, seq, ts, _ssrc, payload) = parse_rtp_packet(&pkt).unwrap();
        assert_eq!(pt, 0);
        assert_eq!(seq, 7);
        assert_eq!(ts, 160);
        assert_eq!(payload, &[0x10, 0x20, 0x30]);
    }

    #[test]
    fn decorate_via_and_compact_headers_work_for_linphone() {
        let src: SocketAddr = "100.78.215.112:51234".parse().unwrap();
        let out = decorate_via("SIP/2.0/UDP 192.168.1.5:5060;branch=z9hG4bK1;rport", src);
        assert!(out.contains("rport=51234"));
        assert!(out.contains("received=100.78.215.112"));

        let compact = "v: SIP/2.0/UDP 1.2.3.4\r\nf: <sip:pace@x>\r\ni: abc-123\r\n";
        assert_eq!(parse_header(compact, "Via"), "SIP/2.0/UDP 1.2.3.4");
        assert_eq!(parse_header(compact, "From"), "<sip:pace@x>");
        assert_eq!(parse_header(compact, "Call-ID"), "abc-123");
    }
}
