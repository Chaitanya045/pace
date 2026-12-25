# SIP call transport

PACE includes an embedded RFC 3261 SIP/RTP UA server as a secondary self-hosted transport for hands-free mobile walking calls via free Linphone CallKit over Tailscale with zero Docker or Asterisk sidecars. It enforces source CIDR allowlists, caller URI allowlists, MD5 Digest Auth, `OPTIONS` and RFC 5626 keepalives, `Via` `rport` and `received` decoration, compact SIP headers, symmetric RTP on a fixed RTP port (`5062` default), continuous 20 ms u-law comfort silence, and `PCMU/8000` only SDP negotiation.

## Sub-features

- `sip-cidr-and-caller-guard` rejects disallowed IPv4 addresses and callers with `403 Forbidden`.
- `sip-options-and-digest-auth` answers `OPTIONS` with `200 OK` (populating `rport`) and challenges unauthenticated `REGISTER` and `INVITE` requests with `401 Unauthorized` before allowing `200 OK`.
- `sip-dialog-and-pcmu-sdp` rejects forged `ACK` (`403`) and wrong-dialog `BYE` (`481`), and negotiates `PCMU/8000` (`PT=0`) exclusively while omitting unimplemented `G.722`.
- `sip-rtp-echo` exchanges 10 real 20 ms PCMU RTP frames cleanly and closes with `BYE` `200 OK`.
- `sip-daemon-secret-and-default-guard` refuses `pace start --transport sip` without a password and refuses bare `pace start` (default transport `"sim"`).

## How to get to it (user POV)

- Run `pace setup --transport sip` to auto-detect Tailscale IPv4 and generate a `0600` `secrets.json`, or export `PACE_SIP_PASSWORD` and run `pace start --config pace.json --transport sip [--listening-mode voiceprint-smart|wake-window|open-filtered] [--harness <name>] [--workspace <dir>] [--model <slug>] [--thread-id <id>] [--project <id-or-title>] [--approval-policy notify-only|voice-strict] [--ack-policy earcon|reflex-ack|none] [--assets-dir <dir>] [--models-dir <dir>] [--bin-dir <dir>] [--lib-dir <dir>] [--verbose]`.
- Run `pace sip-selftest` in a terminal.

## Driving it with control-pace

Preconditions:

- Release binary exists at `target/release/pace`.

- **Run hardened loopback self-test.** Run `PACE_CAPTURE_NAME=sip-selftest .cursor/skills/verify-pace/scripts/control-pace.sh cli -- sip-selftest`. Exit code is `0` and JSON output has `sip_selftest_ok`, `disallowed_caller_403`, `unauth_ack_rejected_403`, `unauth_bye_rejected_481`, `options_200_ok`, `unauth_challenge_401`, `registered`, `invite_200_ok`, `ack_received`, `no_g722_advertised`, and `bye_200_ok` all `true`, with `rtp_packets_sent: 10`, `rtp_packets_received: 10`, `codec_negotiated: "PCMU/8000"`, and `roundtrip_ms > 0`.
- **Confirm missing password refusal.** Run `env -u PACE_SIP_PASSWORD PACE_CAPTURE_NAME=sip-no-pw .cursor/skills/verify-pace/scripts/control-pace.sh cli -- start --transport sip`. Exit code is `1` and stderr cites `Set PACE_SIP_PASSWORD before starting the SIP/RTP daemon`.
- **Confirm default transport refusal.** Run `PACE_CAPTURE_NAME=start-default-sim .cursor/skills/verify-pace/scripts/control-pace.sh cli -- start`. Exit code is `1` and stderr cites `pace sim --sim-port <port>`.
- **Confirm SIP defaults in doctor.** Run `PACE_CAPTURE_NAME=sip-doctor .cursor/skills/verify-pace/scripts/control-pace.sh cli -- doctor --t3-url http://127.0.0.1:1 --json`. Exit code is `0` with `transports.sip_bind_addr: "127.0.0.1:5060"` and `transports.sip_allowed_cidrs: ["100.64.0.0/10", "127.0.0.1/32"]`.

## Gotchas

- **Verified-unreachable real phone and Tailscale path:** `pace sip-selftest` runs over ephemeral `127.0.0.1` UDP sockets. Real Tailscale `100.64.0.0/10` routing, host firewall rules for UDP `5060` and `sip.rtp_port` (`5062`), iOS CallKit background audio, Android foreground service audio, RFC 5626 keepalives, 30 s+ `nortp_timeout` comfort-silence behavior, and Bluetooth HFP/SCO routing require a physical phone and Tailscale mesh.
- `pace start --transport discord` is no longer refused with `discord_dave_ready=false` in default builds. See [Discord Voice DAVE](./discord-voice-dave.md).
- `pace start --transport sip` rejects passwords missing from env (`PACE_SIP_PASSWORD`), `secrets_file`, and a `0600` config file.
- Inbound PCMU audio is wrapped as `IngressAudio::live` into the v0.0.4 pipeline, and `control_tx` (`PipelineControl`) is currently a no-op on SIP (configure `listening.mode` in `pace.json` or via `--listening-mode`).
