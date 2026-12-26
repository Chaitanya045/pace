---
name: verify-pace
description: "Verify PACE v0.0.6 (pace-voice / pace CLI and native Android app) end to end: launch the isolated T3 Code v2 simulator, run read-only doctor checks, drive setup, enroll, install-skill, init, QR-first Iroh Android app transport (`app-selftest`, `pair`, `devices`), Android Jetpack Compose client build/lint/unit tests and isolated emulator verification, multi-harness backend checks, coordinator thread binding, approval hydration and policies, intentional-voice gating (S6) with dual-tap GTCRN denoising, and local/hybrid/cloud/T3 audio.cpp speech modes, capture proof artifacts, and tear down cleanly. Use when modifying PACE CLI, Android app (`android/`), `crates/pace-client-core`, setup, skills, assets, speech pipelines, intentional-voice gating, enrollment, approval rules, coordinator or CLI harness backends, pairing, control plane, or Iroh app transport."
---

# Verify PACE

PACE is a single-binary Rust CLI and voice bridge (`pace`, built from crate `pace-voice` v0.0.6) that connects hands-free audio from the PACE Android app over Iroh 1.7 QUIC (`pace/app/1`) to T3 Code v2, OpenCode CLI, Claude Code CLI, Codex CLI, or a custom CLI coding agent, guided by the portable `pace-voice` Agent Skill, dual-tap GTCRN host noise suppression, and a four-stage intentional-voice gating pipeline. Primary user surfaces are `pace` (defaults to `start`), `pace setup`, `pace pair`, `pace devices`, `pace enroll`, `pace install-skill`, `pace init`, `pace doctor`, `pace start`, `pace repl`, `pace sim`, and `pace app-selftest`.

## Launch

Build the release binary once if missing, then launch an isolated simulator instance on a disposable loopback port (`18790` by default) with its own state directory (`/tmp/pace-verify-<run-id>`). Ready means `GET /sim/state` returns HTTP `200` with valid JSON, not merely that Python spawned.

```sh
.cursor/skills/verify-pace/scripts/control-pace.sh launch --run-id dev1 --port 18790 --proof-dir /tmp/pace-verify-proof
```

External runtime assets are not stored in git. Export `SIM_PYTHON` when system `python3` lacks `aiohttp`, and provide runtime assets via the XDG default data directory (`$XDG_DATA_HOME/pace` or `~/.local/share/pace`), `./models/silero_vad_16k_op15.onnx` (or legacy `./models/silero_vad.onnx`), `PACE_ASSETS_DIR`, or the individual overrides below.

- `SIM_PYTHON` pointing at a Python interpreter with `aiohttp` installed for `tests/harness/sim_server.py`.
- `PACE_ASSETS_DIR` pointing at a root containing `models/`, `bin/`, and `lib/` (or override individually with `PACE_MODELS_DIR`, `PACE_BIN_DIR`, and `PACE_LIB_DIR`).
- `PACE_MODELS_DIR` containing `silero_vad_16k_op15.onnx` (or legacy `silero_vad.onnx`), `smart-turn-v3.2-cpu.onnx`, `3dspeaker_speech_campplus_sv_en_voxceleb_16k.onnx`, `backchannel-fp32.onnx`, `gtcrn_simple.onnx`, `kws-zh-en-3m/`, `hf-pocket-tts/`, `pocket-tts/english_2026-10_wer_rl.yaml`, and at least one local STT folder (`moonshine-v2-small/`, `parakeet-tdt-0.6b-v2-int8/`, `cohere-transcribe-2.0-nano-int8/`, or `moonshine-tiny-en-int8/`).
- `PACE_BIN_DIR` pointing at `pocket-tts` (and optional `ptts` for Phonon 31M).
- `PACE_LIB_DIR` pointing at `libonnxruntime.so` (Linux), `libonnxruntime.dylib` (macOS), or `onnxruntime.dll` (Windows).
- `PACE_FIXTURES_DIR` pointing at the PCM16 WAV fixtures (`s1_multi_intent.wav` through `s5_barge_in.wav`).

Run each verification with a unique `--run-id` and `--port`. Do not drive a simulator started by another run or point verification mutations at live T3 Code `:3773`. In shells that reap background processes when a command exits, run `launch`, `doctor`, drives, and `cleanup` inside one command session with `trap ... EXIT`.

## Doctor

Run the read-only health check first whenever starting a run or investigating a failure. It confirms the recorded simulator PID is alive, `/sim/state` answers, the release binary reports `0.0.6`, and `pace doctor --json` validates config, `audio.host_denoiser`, `listening` state, coordinator settings, secrets, asset paths (including `gtcrn_simple_onnx`), and Iroh transport metadata without modifying state or printing secret values. By default `control-pace.sh doctor` probes `http://127.0.0.1:<sim_port>` instead of live `:3773`.

```sh
.cursor/skills/verify-pace/scripts/control-pace.sh doctor --run-id dev1 --assets-dir "$PACE_ASSETS_DIR"
# Pass PACE_T3_TOKEN=test-token for t3_ws_probe.reachable=true and t3_voice_probe.http_status=200:
PACE_T3_TOKEN=test-token .cursor/skills/verify-pace/scripts/control-pace.sh doctor --run-id dev1 --assets-dir "$PACE_ASSETS_DIR"
```

Pass optional `--config FILE` or `--t3-url URL` to override the config file or T3 probe target.

## Drive

Read [features/README.md](./features/README.md) first, then follow the matching feature recipe verbatim.

- Invoke `pace` through `control-pace.sh cli -- <args>` so stdout, stderr, and exit codes are captured cleanly when `PACE_CAPTURE_NAME` is set.
- Read simulator side effects through `control-pace.sh sim-state --run-id <run-id>`.
- Reset simulator state cleanly through `control-pace.sh sim-reset --run-id <run-id>` before REPL checks.
- Do not bypass the CLI by calling internal setters or mutating simulator JSON directly outside `sim-reset` (`/sim/reset`) and `/sim/trigger`.

```sh
.cursor/skills/verify-pace/scripts/control-pace.sh cli -- app-selftest
XDG_CONFIG_HOME=/tmp/pace-verify-proof/xdg-app .cursor/skills/verify-pace/scripts/control-pace.sh cli -- devices list --json
HOME=/tmp/pace-verify-proof/home .cursor/skills/verify-pace/scripts/control-pace.sh cli -- install-skill --harness opencode --dir /tmp/pace-verify-proof/home/extra-skills
HOME=/tmp/pace-verify-proof/home .cursor/skills/verify-pace/scripts/control-pace.sh cli -- setup --non-interactive --transport app --preset hybrid-openrouter --harness opencode --workspace /tmp/pace-verify-proof/ws --listening-mode voiceprint-smart --skip-download --config /tmp/pace-verify-proof/setup-app.json --assets-dir /tmp/pace-verify-proof/assets
XDG_CONFIG_HOME=/tmp/pace-verify-proof/xdg .cursor/skills/verify-pace/scripts/control-pace.sh cli -- enroll --from-wavs <clip1.wav> <clip2.wav> <clip3.wav> <clip4.wav> <clip5.wav> --assets-dir "$PACE_ASSETS_DIR"
HOME=/tmp/pace-verify-proof/home .cursor/skills/verify-pace/scripts/control-pace.sh cli -- doctor --config /tmp/pace-verify-proof/setup-app.json --t3-url http://127.0.0.1:1 --json
printf '/status\nFirst turn\nquit\n' | HOME=/tmp/pace-verify-proof/home .cursor/skills/verify-pace/scripts/control-pace.sh cli -- repl --config /tmp/pace-verify-proof/custom-cli.json
.cursor/skills/verify-pace/scripts/control-pace.sh cli -- sim --sim-port 18790 --speech-mode local --out /tmp/pace-verify-proof/sim-local.json
.cursor/skills/verify-pace/scripts/control-pace.sh cli -- sim --sim-port 18790 --config configs/hybrid-openrouter.example.json --out /tmp/pace-verify-proof/sim-hybrid-openrouter.json
.cursor/skills/verify-pace/scripts/control-pace.sh cli -- sim --sim-port 18790 --config configs/hybrid-deepgram.example.json --out /tmp/pace-verify-proof/sim-hybrid-deepgram.json
.cursor/skills/verify-pace/scripts/control-pace.sh cli -- sim --sim-port 18790 --config configs/featherweight-cloud.example.json --out /tmp/pace-verify-proof/sim-featherweight-cloud.json
.cursor/skills/verify-pace/scripts/control-pace.sh cli -- sim --sim-port 18790 --speech-backend t3 --out /tmp/pace-verify-proof/sim-t3-audio.json
```

## Evidence

Store proof artifacts under `--proof-dir` (`/tmp/pace-verify-proof` by default).

- Capture both the command output (stdout, stderr, exit code) and the resulting second-view state (`sim-state` JSON, generated config or `0600` `secrets.json` / `identity.json` mode, or `pace sim` output JSON).
- For coordinator binding, approval hydration, and thread mutations, inspect `/sim/state` (`coordinator_threads_created`, `orphan_coordinator_threads`, `hydrated_projections`, `launched_threads`, `commands_log`, `runtime_responses`, `protocol_violations`, `ack_counts`) alongside the spoken `reply_text`, and confirm all `checks.*` booleans (including `app_transport_ready`) and `intentional_voice_checks` (`S6`) in `pace sim` outputs.
- For cloud speech runs in `pace sim`, verify `simulated_cloud` is `true` so mock endpoints are never mistaken for live provider calls.
- Label any gap where a local stand-in substituted for a live Android phone (cellular/Wi-Fi handoff, Bluetooth HFP/LE Audio, locked-screen walking), external asset downloads (GitHub Releases and HuggingFace), live cloud speech or provider API keys, missing `PACE_FIXTURES_DIR` WAVs, or live T3 Code `:3773`.

## Cleanup

Tear down only the simulator PID recorded in `/tmp/pace-verify-<run-id>/state.env`. Never kill by process name (`pkill` or `killall`). Cleanup removes `/tmp/pace-verify-<run-id>` scratch files and never removes `--proof-dir`.

```sh
.cursor/skills/verify-pace/scripts/control-pace.sh cleanup --run-id dev1 --proof-dir /tmp/pace-verify-proof
```

After cleanup, verify that proof files still exist in `/tmp/pace-verify-proof` and that the recorded PID has exited.

## Helpers

- [.cursor/skills/verify-pace/scripts/control-pace.sh](./scripts/control-pace.sh) is executable and provides 6 subcommands.
  - `launch [--run-id ID] [--port PORT] [--proof-dir DIR]` verifies `aiohttp` in `SIM_PYTHON`, starts `tests/harness/sim_server.py`, cleans up scratch state on early exit or timeout, and waits for `/sim/state` readiness.
  - `doctor [--run-id ID] [--config FILE] [--assets-dir DIR] [--t3-url URL]` runs read-only checks on the simulator PID, `/sim/state`, and `pace doctor --json` (capturing stderr separately, honoring `SIM_PYTHON`, defaulting `--t3-url` to the simulator port only when `--config` is omitted or uses `harness: "t3code"` so non-`t3code` configs keep `t3_ws_probe.skipped: true`). Note that `t3_voice_probe` always GETs `speech.t3_voice_url` unless `--t3-url` is passed.
  - `cli -- <pace args>` executes `target/release/pace` (optionally saving output under `$PROOF_DIR/$PACE_CAPTURE_NAME.{stdout,stderr,exit}`, resolving `PROOF_DIR` from `PACE_PROOF_DIR` or `state.env` when `PACE_RUN_ID` is set).
  - `sim-state [--run-id ID]` prints `GET http://127.0.0.1:<port>/sim/state`.
  - `sim-reset [--run-id ID]` sends `POST http://127.0.0.1:<port>/sim/reset`.
  - `cleanup [--run-id ID] [--proof-dir DIR]` stops only the recorded simulator PID and removes the scratch run dir while keeping proof artifacts intact.
