---
name: verify-pace
description: "Verify PACE (pace-voice / pace CLI) end to end: launch the isolated simulator, run read-only doctor checks, drive setup, init, Discord Voice DAVE guards, SIP loopback, thread orchestration, approval gates, and local/hybrid/cloud/Gemini Live/T3 audio.cpp speech modes, capture proof artifacts, and tear down cleanly. Use when modifying PACE CLI, setup, assets, speech pipelines, approval rules, backends, Discord voice, or SIP transport."
---

# Verify PACE

PACE is a single-binary Rust CLI and daemon (`pace`, built from crate `pace-voice` v0.2.0). Primary user surfaces are the `pace` subcommands (`setup`, `init`, `doctor`, `start`, `repl`, `sim`, `sip-selftest`), Discord Voice DAVE E2EE (`songbird 0.6.1` + `davey` + `serenity 0.12.5`, enabled by default), and its embedded RFC 3261 SIP/RTP listener over UDP.

## Launch

Build the release binary once if missing, then launch an isolated simulator instance on a disposable loopback port (`18790` by default) with its own state directory (`/tmp/pace-verify-<run-id>`). Ready means `GET /sim/state` returns HTTP `200` with valid JSON, not merely that Python spawned.

```sh
.cursor/skills/verify-pace/scripts/control-pace.sh launch --run-id dev1 --port 18790 --proof-dir /tmp/pace-verify-proof
```

External runtime assets are not stored in git. Export `SIM_PYTHON` when system `python3` lacks `aiohttp`, and provide runtime assets either via the XDG default data directory (`$XDG_DATA_HOME/pace` or `~/.local/share/pace`), `./models/silero_vad.onnx`, `PACE_ASSETS_DIR`, or the individual overrides below.

- `SIM_PYTHON` pointing at a Python interpreter with `aiohttp` installed for `tests/harness/sim_server.py`
- `PACE_ASSETS_DIR` pointing at a root containing `models/`, `bin/`, and `lib/` (or override individually with `PACE_MODELS_DIR`, `PACE_BIN_DIR`, `PACE_LIB_DIR`)
- `PACE_MODELS_DIR` containing `silero_vad.onnx`, `smart-turn-v3.2-cpu.onnx`, `hf-pocket-tts/`, and at least one local STT folder (`moonshine-tiny-en-int8/`, `parakeet-tdt-0.6b-v2-int8/`, or `cohere-transcribe-2.0-nano-int8/`)
- `PACE_BIN_DIR` pointing at `pocket-tts`
- `PACE_LIB_DIR` pointing at `libonnxruntime.so` (Linux), `libonnxruntime.dylib` (macOS), or `onnxruntime.dll` (Windows)
- `PACE_FIXTURES_DIR` pointing at the 6 PCM16 WAV fixtures (`s1_multi_intent.wav` through `s5_barge_in.wav`)

Isolation rule: run each verification with a unique `--run-id` and `--port`. Do not drive a simulator started by another run or point verification mutations at live T3 Code `:3773`. In shells that reap background processes when a command exits, run `launch`, `doctor`, drives, and `cleanup` inside one command session with `trap ... EXIT`.

## Doctor

Run the read-only health check first whenever starting a run or investigating a failure. It confirms the recorded simulator PID is alive, `/sim/state` answers, the release binary reports its version, and `pace doctor --json` validates config and asset paths without modifying state or printing secret values. By default it probes `http://127.0.0.1:<sim_port>/api/voice/status` instead of live `:3773`.

```sh
.cursor/skills/verify-pace/scripts/control-pace.sh doctor --run-id dev1 --assets-dir "$PACE_ASSETS_DIR"
```

Pass optional `--config FILE` or `--t3-url URL` to override the config file or T3 voice probe target.

## Drive

Read [features/README.md](./features/README.md) first, then follow the matching feature recipe verbatim.

- Invoke `pace` through `control-pace.sh cli -- <args>` so stdout, stderr, and exit codes are captured cleanly when `PACE_CAPTURE_NAME` is set.
- Read simulator side effects through `control-pace.sh sim-state --run-id <run-id>`.
- Reset simulator state cleanly through `control-pace.sh sim-reset --run-id <run-id>` before REPL checks.
- Do not bypass the CLI by calling internal setters or mutating simulator JSON directly outside `sim-reset` (`/sim/reset`) and `/sim/trigger`.

```sh
.cursor/skills/verify-pace/scripts/control-pace.sh cli -- sip-selftest
.cursor/skills/verify-pace/scripts/control-pace.sh cli -- setup --non-interactive --transport discord --preset hybrid-opencode-go --skip-download --config /tmp/pace-verify-proof/setup-discord.json --assets-dir /tmp/pace-verify-proof/assets
.cursor/skills/verify-pace/scripts/control-pace.sh cli -- doctor --config /tmp/pace-verify-proof/setup-discord.json --json
.cursor/skills/verify-pace/scripts/control-pace.sh cli -- sim --sim-port 18790 --speech-mode local --brain-mode local --out /tmp/pace-verify-proof/sim-local.json
.cursor/skills/verify-pace/scripts/control-pace.sh cli -- sim --sim-port 18790 --config configs/hybrid.example.json --out /tmp/pace-verify-proof/sim-hybrid-groq.json
.cursor/skills/verify-pace/scripts/control-pace.sh cli -- sim --sim-port 18790 --config configs/hybrid-opencode-go.example.json --out /tmp/pace-verify-proof/sim-hybrid-opencode-go.json
.cursor/skills/verify-pace/scripts/control-pace.sh cli -- sim --sim-port 18790 --config configs/cloud.example.json --out /tmp/pace-verify-proof/sim-cloud.json
.cursor/skills/verify-pace/scripts/control-pace.sh cli -- sim --sim-port 18790 --speech-backend t3 --out /tmp/pace-verify-proof/sim-t3-audio.json
```

## Evidence

Store proof artifacts under `--proof-dir` (`/tmp/pace-verify-proof` by default).

- Capture both the command output (stdout, stderr, exit code) and the resulting second-view state (`sim-state` JSON, generated config or `0600` `secrets.json` mode, or `pace sim` output JSON).
- For approval safety and thread mutations, inspect `/sim/state` (`launched_threads`, `commands_log`, `runtime_responses`) alongside the spoken `reply_text`.
- For cloud mode runs in `pace sim`, verify `simulated_cloud` is `true` so mock endpoints are never mistaken for live provider calls.
- Label any gap where a local stand-in substituted for a live phone/Linphone CallKit call, live Discord Voice DAVE session (bot token, guild, mobile client), external asset downloads (GitHub Releases and HuggingFace), cloud API key, local Ollama daemon, or live T3 Code `:3773`.

## Cleanup

Tear down only the simulator PID recorded in `/tmp/pace-verify-<run-id>/state.env`. Never kill by process name (`pkill` or `killall`). Cleanup removes `/tmp/pace-verify-<run-id>` scratch files and never removes `--proof-dir`.

```sh
.cursor/skills/verify-pace/scripts/control-pace.sh cleanup --run-id dev1 --proof-dir /tmp/pace-verify-proof
```

After cleanup, verify that proof files still exist in `/tmp/pace-verify-proof` and that the recorded PID has exited.

## Helpers

- [.cursor/skills/verify-pace/scripts/control-pace.sh](./scripts/control-pace.sh) is executable and provides six subcommands.
  - `launch [--run-id ID] [--port PORT] [--proof-dir DIR]` verifies `aiohttp` in `SIM_PYTHON`, starts `tests/harness/sim_server.py`, cleans up scratch state on early exit/timeout, and waits for `/sim/state` readiness.
  - `doctor [--run-id ID] [--config FILE] [--assets-dir DIR] [--t3-url URL]` runs read-only checks on the simulator PID, `/sim/state`, and `pace doctor --json` (capturing stderr separately and defaulting `--t3-url` to the simulator port).
  - `cli -- <pace args>` executes `target/release/pace` (optionally saving output under `$PROOF_DIR/$PACE_CAPTURE_NAME.{stdout,stderr,exit}`, resolving `PROOF_DIR` from `PACE_PROOF_DIR` or `state.env` when `PACE_RUN_ID` is set).
  - `sim-state [--run-id ID]` prints `GET http://127.0.0.1:<port>/sim/state`.
  - `sim-reset [--run-id ID]` sends `POST http://127.0.0.1:<port>/sim/reset`.
  - `cleanup [--run-id ID] [--proof-dir DIR]` stops only the recorded simulator PID and removes the scratch run dir while keeping proof artifacts intact.
