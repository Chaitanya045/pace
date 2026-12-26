# App transport and pairing

The PACE Android app connects directly to the daemon over Iroh 1.7 QUIC (`pace/app/1`). On startup (`pace`, `pace start`, or `pace pair`), the daemon binds its Iroh endpoint and prints a compact terminal QR code (`pace://p1?e=...&t=...`) before loading ONNX models or speech sidecars, so pairing and mobile onboarding stay responsive even when local assets are missing (`setup_pending`). One encrypted connection multiplexes length-prefixed JSON-RPC control frames (17 methods across 9 namespace families for host snapshot, paired device revocation, write-only API key validation, model catalog and hot-reload, asset download streaming, live voice controls, and `accept`/`decline` approval cards) with 20 ms mono Opus voice datagrams backed by dual-tap GTCRN host noise suppression.

## Sub-features

- `app-qr-first-boot` starts `ControlPlane` and `spawn_iroh_app_daemon` before ONNX model loading (`boot_pipeline` runs asynchronously under `boot_lock` only when assets are present), prints a compact Unicode QR code and manual fallback code when zero devices are paired or `pace pair` runs, and degrades cleanly to `setup_pending` when assets or backend fail.
- `app-identity-and-devices` writes the host Ed25519 identity (`identity.json`) and paired Android device registry (`devices.json`, `DevicePlatform::Android` only) atomically with Unix mode `0600`, enforces `(mode & 0o077) == 0` on load via `check_secret_file_mode`, and exposes `pace devices list`, `pace devices revoke <device_id>`, and `pace devices revoke-all`.
- `app-selftest-loopback` runs a deterministic 6-check loopback test over real `iroh::Endpoint`s (`RelayMode::Disabled`), real `ControlPlane`, and real `opus2` encode/decode covering `unauthorized_rejected`, `qr_pairing_ok`, `token_replay_rejected`, `paired_reconnect_and_rpc_ok`, `opus_datagram_roundtrip_ok`, and `revoked_device_rejected`.
- `app-control-plane-rpc` serves 17 JSON-RPC methods across 9 families (`host.get_snapshot`, `devices.{list,revoke}`, `keys.{list,set,delete}`, `models.catalog`, `workspaces.browse`, `config.apply`, `assets.{ensure,cancel}`, `voice.{set_state,set_mode,enroll.start,enroll.cancel,enroll.reset}`, `approval.respond`), enforces write-only API key masking and live read-only validation, bans `acceptAlways`/`acceptForSession`, and serializes downloads and reloads with `download_mutex`, `reload_mutex`, and `config_generation`.
- `app-dual-tap-gtcrn` routes raw 80 Hz HPF audio (Tap A) to CAM++ speaker verification, enrollment, and `AdaptiveNoiseFloor`, and routes GTCRN-denoised audio (Tap B, `models/gtcrn_simple.onnx`, 16 kHz native) to Silero VAD v6, backchannel, Zipformer2 KWS, Smart Turn v3.2, and STT, supporting `client_ns_active` bypass from the Android app.

## How to get to it (user POV)

- Run bare `pace` or `pace start [--config <file>] [--transport app] [--harness <name>] [--workspace <dir>] [--model <slug>] [--thread-id <id>] [--project <id-or-title>] [--approval-policy notify-only|voice-strict] [--ack-policy earcon|reflex-ack|none] [--listening-mode voiceprint-smart|wake-window|open-filtered] [--assets-dir <dir>] [--models-dir <dir>] [--bin-dir <dir>] [--lib-dir <dir>] [--verbose]` in a terminal.
- Run `pace pair [--config <file>] [--assets-dir <dir>] [--models-dir <dir>] [--bin-dir <dir>] [--lib-dir <dir>] [--verbose]` to force pairing mode and print a fresh QR code even when devices are already paired.
- Run `pace devices [--config <file>] list [--json]`, `pace devices [--config <file>] revoke <device_id>`, or `pace devices [--config <file>] revoke-all`.
- Run `pace app-selftest [--json]` (defaults to `--json=true`; pass `--json=false` for a 1-line summary).

## Driving it with control-pace

Preconditions:

- Release binary exists at `target/release/pace`.
- Disposable proof dir exists at `/tmp/pace-verify-proof`.

- **Run the 6-check Iroh and Opus loopback self-test.** Run `PACE_CAPTURE_NAME=app-selftest .cursor/skills/verify-pace/scripts/control-pace.sh cli -- app-selftest`. Exit code is `0` and stdout JSON reports `unauthorized_rejected: true`, `qr_pairing_ok: true`, `token_replay_rejected: true`, `paired_reconnect_and_rpc_ok: true`, `opus_datagram_roundtrip_ok: true`, `revoked_device_rejected: true`, and finite `roundtrip_ms`.
- **Verify compact `app-selftest` text mode.** Run `PACE_CAPTURE_NAME=app-selftest-text .cursor/skills/verify-pace/scripts/control-pace.sh cli -- app-selftest --json=false`. Exit code is `0` and stdout prints `PACE app-selftest: passed=true unauthorized_rejected=true qr_pairing_ok=true token_replay_rejected=true paired_reconnect_and_rpc_ok=true opus_datagram_roundtrip_ok=true revoked_device_rejected=true roundtrip_ms=...`.
- **Inspect paired devices in isolated XDG config.** Run `XDG_CONFIG_HOME=/tmp/pace-verify-proof/xdg-app-empty PACE_CAPTURE_NAME=devices-empty .cursor/skills/verify-pace/scripts/control-pace.sh cli -- devices list --json`. Exit code is `0`, `active_count` is `0`, `devices` is `[]`, and `devices_path` resolves under `/tmp/pace-verify-proof/xdg-app-empty/pace/devices.json`.
- **Confirm `devices revoke` fails loudly on unknown ID.** Run `XDG_CONFIG_HOME=/tmp/pace-verify-proof/xdg-app-empty PACE_CAPTURE_NAME=devices-revoke-missing .cursor/skills/verify-pace/scripts/control-pace.sh cli -- devices revoke dev_missing`. Exit code is `1`.
- **Verify QR-first `pace pair` binds and prints QR with empty assets.** Run `mkdir -p /tmp/pace-verify-proof/empty-assets && (timeout 3 env -u PACE_ASSETS_DIR -u PACE_MODELS_DIR -u PACE_BIN_DIR -u PACE_LIB_DIR XDG_CONFIG_HOME=/tmp/pace-verify-proof/xdg-pair XDG_DATA_HOME=/tmp/pace-verify-proof/xdg-pair-data PACE_CAPTURE_NAME=pair-qr .cursor/skills/verify-pace/scripts/control-pace.sh cli -- pair --assets-dir /tmp/pace-verify-proof/empty-assets; test $? -eq 124)`. Because `timeout` terminates `control-pace.sh` before its capture echo step runs, inspect `/tmp/pace-verify-proof/pair-qr.stdout` (contains Unicode QR blocks `▄`/`▀`/`█` and `Manual pairing code:`) and `/tmp/pace-verify-proof/pair-qr.stderr` (contains `pair_mode=true` and `setup_pending`), and confirm `stat -c %a /tmp/pace-verify-proof/xdg-pair/pace/identity.json` prints `600`.

## Gotchas

- **Verified-unreachable live Android device walking session:** Pairing from a physical Android phone over cellular/Wi-Fi handoffs, Bluetooth HFP/LE Audio hardware AEC, and locked-screen background persistence require the Phase 2/3 Android client app and a real phone. `pace app-selftest` covers the real daemon-side Iroh QUIC transport, QR URI parsing, fail-closed auth, replay blocking, `ControlPlane` RPC, Opus datagrams, and device revocation over loopback only.
- **Verified-unreachable live provider API key checks:** `keys.set` live validation hits external HTTPS provider endpoints (`openrouter`, `deepgram`, `openai`, `groq`, `anthropic`, `mistral`). Unit tests (`control_plane::tests`) cover 200/401 validation, write-only masking, and smart defaults against loopback mock HTTP servers.
- `pace pair` stays running until interrupted; when wrapping `control-pace.sh cli` in `timeout` with `PACE_CAPTURE_NAME`, read results from `$PROOF_DIR/$PACE_CAPTURE_NAME.{stdout,stderr}` because `timeout` stops the wrapper before it echoes those files and writes `.exit`.
- Always isolate `XDG_CONFIG_HOME` and `XDG_DATA_HOME` during pairing tests so test runs never touch the user's real `~/.config/pace/identity.json` or `devices.json`.
- `pace app-selftest` creates a temporary directory under `std::env::temp_dir()` and deletes it before exiting.
