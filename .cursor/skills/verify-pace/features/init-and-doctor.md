# Init and doctor

Init writes a starter JSON configuration for a chosen preset (`local`, `local-smart`, `hybrid`, `hybrid-opencode-go`, `hybrid-deepgram`, `cloud`, or `t3-audio-cpp`, plus aliases `local-lightweight` and `hybrid-groq`). Doctor runs a read-only check covering config validity, `0600` secret permissions, CPU AVX2 detection, external runtime asset presence, 11 secret presence flags (without values), honest transport readiness, and optional T3 Code voice reachability.

## Sub-features

- `init-preset` creates a valid JSON config for all 7 canonical presets and their aliases.
- `init-refuse-overwrite` refuses to clobber an existing config unless `--force` is passed.
- `doctor-assets-and-cpu` reports `cpu_avx2` plus boolean presence of the platform ORT dylib (`ort_dylib_name`), Silero VAD, Smart Turn v3.2, Moonshine Tiny, Parakeet TDT v2, Cohere Nano, and `pocket-tts`.
- `doctor-secrets-and-permissions` enforces `0600` on inline `sip.password`, inline `discord.bot_token`, `backends[].token`, and `secrets_file`, and reports 11 booleans under `secrets_present` without values.
- `doctor-readiness-and-probe` reports `transports.discord_dave_ready` (`true` in default builds, `false` only under `--no-default-features`) and probes `t3_voice_probe` (`--t3-url`, `cfg.speech.t3_voice_url`, or `http://127.0.0.1:3773`).

## How to get to it (user POV)

- Run `pace init --preset <preset> --path <file> [--force]` in a terminal.
- Run `pace doctor [--config <file>] [--assets-dir <dir>] [--models-dir <dir>] [--bin-dir <dir>] [--lib-dir <dir>] [--t3-url <url>] --json` in a terminal.
- Run `.cursor/skills/verify-pace/scripts/control-pace.sh doctor --run-id <id> [--config <file>] [--assets-dir <dir>] [--t3-url <url>]` against an active simulator run.

## Driving it with control-pace

Preconditions:

- Release binary exists at `target/release/pace` (built with default features).
- Disposable proof dir exists at `/tmp/pace-verify-proof`.

- **Generate all 7 starter presets.** Run `for p in local local-smart hybrid hybrid-opencode-go hybrid-deepgram cloud t3-audio-cpp; do PACE_CAPTURE_NAME="init-$p" .cursor/skills/verify-pace/scripts/control-pace.sh cli -- init --preset "$p" --path "/tmp/pace-verify-proof/pace.$p.json" --force; done`. Every exit code is `0` and stdout prints `Wrote <preset> config to ...`.
- **Confirm overwrite protection.** Run `PACE_CAPTURE_NAME=init-overwrite .cursor/skills/verify-pace/scripts/control-pace.sh cli -- init --preset hybrid --path /tmp/pace-verify-proof/pace.local.json`. Exit code is `1` and stderr cites `already exists; pass --force to overwrite`.
- **Inspect empty assets and probe failure.** Run `XDG_DATA_HOME=/tmp/pace-verify-proof/empty-xdg PACE_CAPTURE_NAME=doctor-empty-assets .cursor/skills/verify-pace/scripts/control-pace.sh cli -- doctor --config /tmp/pace-verify-proof/pace.local.json --assets-dir /tmp/pace-verify-proof/empty-assets --t3-url http://127.0.0.1:1 --json`. Exit code is `0`, `version` is `"0.2.0"`, `config_valid` is `true`, `cpu_avx2` is boolean, `assets.ort_dylib` is `false`, all 6 model/binary booleans exist, `secrets_present` has 11 boolean keys with zero secret values, `transports.discord_dave_ready` is `true`, and `t3_voice_probe.reachable` is `false`.
- **Enforce `0600` secret file permissions.** Create `0644` JSON files containing `{"sip":{"password":"test"}}`, `{"discord":{"bot_token":"test"}}`, and an external `secrets_file` referenced by a config containing `{"GROQ_API_KEY":"gsk_secret_test_value"}`. Run `control-pace.sh cli -- doctor --config <file> --json` on each. Every exit code is `1` and stderr cites `chmod 600`. After `chmod 600` on the `secrets_file` and inline Discord config, `doctor` exits `0`, sets `secrets_present.GROQ_API_KEY` and `secrets_present.DISCORD_BOT_TOKEN` to `true`, and never prints `gsk_secret_test_value`.
- **Check harness wrapper.** After `control-pace.sh launch --run-id dev1 --port 18790 --proof-dir /tmp/pace-verify-proof`, run `.cursor/skills/verify-pace/scripts/control-pace.sh doctor --run-id dev1 --assets-dir "$PACE_ASSETS_DIR"`. Exit code is `0`, `sim_pid_alive`, `sim_http_ok`, `doctor_ok`, and `doctor.config_valid` are `true`, `doctor.transports.discord_dave_ready` is `true`, and `doctor.t3_voice_probe.http_status` is `401` against the simulator port.

## Gotchas

- `transports.discord_dave_ready` is nested under `transports`, not top-level, and is `true` in default v0.2.0 builds (`default = ["discord-dave"]`). It is `false` only when compiled with `--no-default-features`.
- Asset lookup checks `--assets-dir`, then `PACE_ASSETS_DIR`, then `.` (only if `models/silero_vad.onnx` exists in CWD), then `$XDG_DATA_HOME/pace` (`~/.local/share/pace`). Subdirs default to `<base>/{models,bin,lib}` unless overridden.
- Missing external models do not make `doctor` fail so users can run it before downloading assets. Check the booleans under `assets` directly.
- `t3_voice_probe` treats any HTTP response (including `401`) as `reachable: true`. `control-pace.sh doctor` defaults `--t3-url` to the simulator port so it does not touch live `:3773`.
