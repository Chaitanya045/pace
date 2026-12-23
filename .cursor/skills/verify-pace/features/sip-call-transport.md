# SIP call transport

PACE includes an embedded RFC 3261 SIP/RTP UA server for hands-free mobile walking calls via free Linphone CallKit over Tailscale with zero Docker or Asterisk sidecars. It enforces source CIDR allowlists, caller URI allowlists, MD5 Digest Auth, and `PCMU/8000` only SDP negotiation.

## Sub-features

- `sip-cidr-and-caller-guard` rejects disallowed IPv4 addresses and callers with `403 Forbidden`.
- `sip-digest-auth` challenges unauthenticated `REGISTER` and `INVITE` requests with `401 Unauthorized` before allowing `200 OK`.
- `sip-pcmu-only-sdp` negotiates `PCMU/8000` (`PT=0`) exclusively and omits unimplemented `G.722`.
- `sip-rtp-echo` exchanges 10 real 20 ms PCMU RTP frames cleanly and closes with `BYE` `200 OK`.
- `sip-daemon-secret-required` refuses to launch `pace start --transport sip` without a configured password.

## How to get to it (user POV)

- Run `pace sip-selftest` in a terminal.
- Export `PACE_SIP_PASSWORD` and run `pace start --config pace.json --transport sip`.

## Driving it with control-pace

Preconditions:

- Release binary exists at `target/release/pace`.

- **Run hardened loopback self-test.** Run `PACE_CAPTURE_NAME=sip-selftest .cursor/skills/verify-pace/scripts/control-pace.sh cli -- sip-selftest`. Exit code is `0` and JSON output has `sip_selftest_ok`, `disallowed_caller_403`, `unauth_ack_rejected_403`, `unauth_bye_rejected_481`, `unauth_challenge_401`, `registered`, `invite_200_ok`, `ack_received`, `no_g722_advertised`, and `bye_200_ok` all `true`, with `rtp_packets_sent: 10`, `rtp_packets_received: 10`, and `codec_negotiated: "PCMU/8000"`.
- **Confirm missing password refusal.** Run `env -u PACE_SIP_PASSWORD .cursor/skills/verify-pace/scripts/control-pace.sh cli -- start --transport sip`. Exit code is non-zero and stderr mentions `PACE_SIP_PASSWORD`.
- **Confirm honest Discord refusal.** Run `.cursor/skills/verify-pace/scripts/control-pace.sh cli -- start --transport discord`. Exit code is non-zero and stderr reports `discord_dave_ready=false`.

## Gotchas

- `pace sip-selftest` runs over ephemeral `127.0.0.1` UDP sockets. Real iOS CallKit background audio, Android foreground audio, Tailscale routing, and Bluetooth HFP/SCO behavior require a real phone and Tailscale mesh and stay unverified by loopback alone.
- `pace start --transport sip` rejects passwords missing from both env (`PACE_SIP_PASSWORD`) and a `0600` config/secrets file.
- `allowed_cidrs` defaults to `100.64.0.0/10` and `127.0.0.1/32` to block public exposure.
