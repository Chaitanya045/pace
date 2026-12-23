# Init and doctor

Init writes a starter configuration file for a chosen mode (`local`, `hybrid`, `cloud`, or `t3-audio-cpp`). Doctor runs a read-only check covering config validity, external runtime asset presence, secret env var presence (without values), honest transport readiness, and optional T3 Code voice reachability.

## Sub-features

- `init-preset` creates a valid JSON config for `local`, `hybrid`, `cloud`, or `t3-audio-cpp`.
- `init-refuse-overwrite` refuses to clobber an existing config unless `--force` is passed.
- `doctor-assets` reports boolean presence of `libonnxruntime.so`, ONNX models, and `pocket-tts`.
- `doctor-secrets-and-honesty` reports secret presence booleans without values and returns `discord_dave_ready: false`.

## How to get to it (user POV)

- Run `pace init --preset <preset> --path <file>` in a terminal.
- Run `pace doctor --config <file> --assets-dir <dir> --json` in a terminal.

## Driving it with control-pace

Preconditions:

- Release binary exists at `target/release/pace`.
- A disposable proof dir exists at `/tmp/pace-verify-proof`.

- **Generate local config.** Run `PACE_CAPTURE_NAME=init-local .cursor/skills/verify-pace/scripts/control-pace.sh cli -- init --preset local --path /tmp/pace-verify-proof/pace.local.json --force`. Exit code is `0` and stdout prints `Wrote local config`.
- **Confirm overwrite protection.** Re-run without `--force`: `.cursor/skills/verify-pace/scripts/control-pace.sh cli -- init --preset hybrid --path /tmp/pace-verify-proof/pace.local.json`. Exit code is non-zero and stderr mentions `--force`.
- **Inspect with doctor.** Run `PACE_CAPTURE_NAME=doctor-local .cursor/skills/verify-pace/scripts/control-pace.sh cli -- doctor --config /tmp/pace-verify-proof/pace.local.json --json`. Exit code is `0`, `config_valid` is `true`, `discord_dave_ready` is `false`, and no secret values appear in output.
- **Check invalid secret permissions.** Create a temp JSON file with mode `0644` containing `"sip": {"password": "test"}`, pass it to `pace doctor --config <file> --json`, and confirm exit code is non-zero citing `chmod 600`.

## Gotchas

- `pace doctor` probes `http://127.0.0.1:3773/api/voice/status` unless `--t3-url` overrides it. A `401` status still confirms the local daemon is reachable.
- Missing external models do not make `doctor` fail so users can run it before downloading assets. Check the boolean fields under `assets` directly.
- Never print env vars in proof logs. `doctor` only emits booleans under `secrets_present`.
