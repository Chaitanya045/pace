# Init and doctor

Init writes a starter JSON configuration (including the `"listening"` block) for one of the 6 speech presets (`local-pocket`, `local-phonon`, `hybrid-openrouter`, `hybrid-deepgram`, `featherweight-cloud`, or `t3-audio-cpp`, plus aliases `local`, `openrouter`, and `cloud`). Doctor runs a read-only check covering config validity, `0600` secret permissions, CPU AVX2 detection, intentional-voice `listening` state and fallback `effective_mode`, multi-harness coordinator settings and `pace-voice` skill installation, 14 external runtime asset flags, 11 secret presence flags (without values), honest transport readiness, and T3 Code WebSocket and voice reachability. See [Intentional-voice gating](./intentional-voice-gating.md) for `pace enroll`.

## Sub-features

- `init-preset` creates a valid JSON config for all 6 canonical speech presets and the `local`, `openrouter`, and `cloud` aliases.
- `init-refuse-overwrite` refuses to clobber an existing config unless `--force` is passed.
- `doctor-coordinator-and-assets` reports `listening` (`mode`, `effective_mode`, `voiceprint_enrolled`, `voiceprint_path`, `ddsd_enabled`, `ddsd_model`, `ddsd_openrouter_ready`), `coordinator` (`harness`, `workspace_dir`, `model`, `title`, `thread_id`, `project_id`, `state_file`, `approval_policy`, `ack_policy`, `skill_installed`, `skill_path`, `cli_binary`, `harness_ready`, `t3_ws_probe`), `cpu_avx2`, `speech_mode`, `speech_backend_label`, and 14 boolean asset flags under `assets` (`ort_dylib`, `silero_vad_onnx`, `silero_vad_16k_op15_onnx`, `campplus_sv_onnx`, `backchannel_fp32_onnx`, `kws_zipformer_zh_en`, `smart_turn_v3_2_onnx`, `moonshine_tiny_en_int8`, `moonshine_v2_small`, `parakeet_tdt_0_6b_v2_int8`, `cohere_transcribe_2_0_nano_int8`, `pocket_tts_bin`, `pocket_wer_rl`, and `phonon_31m`).
- `doctor-secrets-and-permissions` enforces `0600` on inline `sip.password`, inline `discord.bot_token`, `backends[].token`, and `secrets_file`, and reports 11 booleans under `secrets_present` without values.
- `doctor-readiness-and-probes` reports `transports.discord_dave_ready` (`true` in default builds, `false` only under `--no-default-features`), checks `cli_binary` / `harness_ready` for CLI harnesses, and probes `coordinator.t3_ws_probe` (when `harness == "t3code"` or `--t3-url` is passed) and `t3_voice_probe`.

## How to get to it (user POV)

- Run `pace init --preset <preset> --path <file> [--force]` in a terminal.
- Run `pace doctor [--config <file>] [--assets-dir <dir>] [--models-dir <dir>] [--bin-dir <dir>] [--lib-dir <dir>] [--t3-url <url>] --json` in a terminal.
- Run `.cursor/skills/verify-pace/scripts/control-pace.sh doctor --run-id <id> [--config <file>] [--assets-dir <dir>] [--t3-url <url>]` against an active simulator run.

## Driving it with control-pace

Preconditions:

- Release binary exists at `target/release/pace` (built with default features).
- Disposable proof dir exists at `/tmp/pace-verify-proof`.

- **Generate all 6 starter presets.** Run `for p in local-pocket local-phonon hybrid-openrouter hybrid-deepgram featherweight-cloud t3-audio-cpp; do PACE_CAPTURE_NAME="init-$p" .cursor/skills/verify-pace/scripts/control-pace.sh cli -- init --preset "$p" --path "/tmp/pace-verify-proof/pace.$p.json" --force; done`. Every exit code is `0` and stdout prints `Wrote <preset> config to ...`.
- **Confirm overwrite protection.** Run `PACE_CAPTURE_NAME=init-overwrite .cursor/skills/verify-pace/scripts/control-pace.sh cli -- init --preset hybrid-deepgram --path /tmp/pace-verify-proof/pace.local-pocket.json`. Exit code is `1` and stderr cites `already exists; pass --force to overwrite`.
- **Inspect empty assets and probe failure.** Run `XDG_DATA_HOME=/tmp/pace-verify-proof/empty-xdg PACE_CAPTURE_NAME=doctor-empty-assets .cursor/skills/verify-pace/scripts/control-pace.sh cli -- doctor --config /tmp/pace-verify-proof/pace.local-pocket.json --assets-dir /tmp/pace-verify-proof/empty-assets --t3-url http://127.0.0.1:1 --json`. Exit code is `0`, `version` is `"0.5.0"`, `config_valid` is `true`, `cpu_avx2` is boolean, `listening` contains `mode`, `effective_mode`, `voiceprint_enrolled`, `voiceprint_path`, `ddsd_enabled`, `ddsd_model`, and `ddsd_openrouter_ready`, `coordinator.harness` is `"t3code"`, `coordinator.title` is `"PACE Voice"`, `coordinator.approval_policy` is `"notify-only"`, `coordinator.ack_policy` is `"earcon"`, `coordinator.t3_ws_probe.reachable` is `false`, `assets.ort_dylib` is `false`, all 14 asset booleans exist, `secrets_present` has 11 boolean keys (`DEEPGRAM_API_KEY`, `INWORLD_API_KEY`, `OPENROUTER_API_KEY`, `OPENCODE_API_KEY`, `GROQ_API_KEY`, `OPENAI_API_KEY`, `FISH_API_KEY`, `MISTRAL_API_KEY`, `DISCORD_BOT_TOKEN`, `PACE_T3_TOKEN`, `PACE_SIP_PASSWORD`) with zero secret values, `transports.discord_dave_ready` is `true`, and `t3_voice_probe.reachable` is `false`.
- **Enforce `0600` secret file permissions.** Create `0644` JSON files containing `{"sip":{"password":"test"}}`, `{"discord":{"bot_token":"test"}}`, and an external `secrets_file` referenced by a config containing `{"DEEPGRAM_API_KEY":"dg_secret_test_value"}`. Run `control-pace.sh cli -- doctor --config <file> --json` on each. Every exit code is `1` and stderr cites `chmod 600`. After `chmod 600` on the `secrets_file` and inline Discord config, `doctor` exits `0`, sets `secrets_present.DEEPGRAM_API_KEY` and `secrets_present.DISCORD_BOT_TOKEN` to `true`, and never prints `dg_secret_test_value`.
- **Check harness wrapper.** After `control-pace.sh launch --run-id dev1 --port 18790 --proof-dir /tmp/pace-verify-proof`, run `PACE_T3_TOKEN=test-token .cursor/skills/verify-pace/scripts/control-pace.sh doctor --run-id dev1 --assets-dir "$PACE_ASSETS_DIR"`. Exit code is `0`, `sim_pid_alive`, `sim_http_ok`, `doctor_ok`, and `doctor.config_valid` are `true`, `doctor.coordinator.t3_ws_probe.reachable` is `true`, `doctor.transports.discord_dave_ready` is `true`, and `doctor.t3_voice_probe.http_status` is `200` (or `401` if `PACE_T3_TOKEN` is unset).

## Gotchas

- `transports.discord_dave_ready` is nested under `transports`, not top-level, and is `true` in default v0.5.0 builds (`default = ["discord-dave"]`). It is `false` only when compiled with `--no-default-features`.
- Asset lookup checks `--assets-dir`, then `PACE_ASSETS_DIR`, then `.` (only if `models/silero_vad_16k_op15.onnx` or `models/silero_vad.onnx` exists in CWD), then `$XDG_DATA_HOME/pace` (`~/.local/share/pace`). Subdirs default to `<base>/{models,bin,lib}` unless overridden.
- Missing external models do not make `doctor` fail so users can run it before downloading assets. Check the booleans under `assets` directly.
- `t3_voice_probe` treats any HTTP response (including `401`) as `reachable: true`, while `coordinator.t3_ws_probe` requires a valid WebSocket ticket handshake (`PACE_T3_TOKEN=test-token` against the simulator) and reports `skipped: true` for non-`t3code` configs when `--t3-url` is omitted (see [CLI harnesses and voice skill](./cli-harnesses-and-skill.md)). `control-pace.sh doctor` defaults `--t3-url` to the simulator port only when `--config` is omitted or uses `harness: "t3code"`.
