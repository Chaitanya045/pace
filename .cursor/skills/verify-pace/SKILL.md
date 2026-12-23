---
name: verify-pace
description: "Verify PACE (pace-voice / pace CLI) end to end: launch the isolated simulator, run read-only doctor checks, drive init, SIP loopback, thread orchestration, approval gates, and local/cloud speech modes, capture proof artifacts, and tear down cleanly. Use when modifying PACE CLI, speech pipelines, approval rules, backends, or SIP transport."
---

# Verify PACE

PACE is a single-binary Rust CLI and daemon (`pace`, built from crate `pace-voice` v0.2.0). Primary user surfaces are the `pace` subcommands (`setup`, `init`, `doctor`, `start`, `repl`, `sim`, `sip-selftest`), Discord Voice DAVE E2EE (`songbird 0.6.1` + `davey`), and its embedded RFC 3261 SIP/RTP listener over UDP.

## Launch

Build the release binary once if missing, then launch an isolated simulator instance on a disposable loopback port (`18790` by default) with its own state directory (`/tmp/pace-verify-<run-id>`). Ready means `GET /sim/state` returns HTTP `200` with valid JSON, not merely that Python spawned.

```sh
.cursor/skills/verify-pace/scripts/control-pace.sh launch --run-id dev1 --port 18790 --proof-dir /tmp/pace-verify-proof
```

External runtime assets are not stored in git. Pass or export these variables before driving local speech verification.

- `PACE_MODELS_DIR` pointing at `silero_vad.onnx`, `smart-turn-v3.2-cpu.onnx`, `moonshine-tiny-en-int8/`, and `hf-pocket-tts/`
- `PACE_BIN_DIR` pointing at `pocket-tts`
- `PACE_LIB_DIR` pointing at `libonnxruntime.so`
- `PACE_FIXTURES_DIR` pointing at the 6 PCM16 WAV fixtures (`s1_multi_intent.wav` through `s5_barge_in.wav`)

Isolation rule: run each verification with a unique `--run-id` and `--port`. Do not drive a simulator started by another run or point `pace sim` at live T3 Code `:3773`.

## Doctor

Run the read-only health check first whenever starting a run or investigating a failure. It confirms the recorded simulator PID is alive, `/sim/state` answers, the release binary reports its version, and `pace doctor --json` validates config and asset paths without modifying state or printing secret values.

```sh
.cursor/skills/verify-pace/scripts/control-pace.sh doctor --run-id dev1
```

## Drive

Read [features/README.md](./features/README.md) first, then follow the matching feature recipe verbatim.

- Invoke `pace` through `control-pace.sh cli -- <args>` so stdout, stderr, and exit codes are captured cleanly when `PACE_CAPTURE_NAME` is set.
- Read simulator side effects through `control-pace.sh sim-state --run-id <run-id>`.
- Do not bypass the CLI by calling internal setters or mutating simulator JSON directly outside `/sim/reset` and `/sim/trigger`.

```sh
.cursor/skills/verify-pace/scripts/control-pace.sh cli -- sip-selftest
.cursor/skills/verify-pace/scripts/control-pace.sh cli -- setup --non-interactive --transport discord --preset hybrid-opencode-go --skip-download --config /tmp/pace-verify-dev1/pace.json
.cursor/skills/verify-pace/scripts/control-pace.sh cli -- doctor --config /tmp/pace-verify-dev1/pace.json --json
.cursor/skills/verify-pace/scripts/control-pace.sh cli -- sim --sim-port 18790 --speech-mode local --brain-mode local --out /tmp/pace-verify-proof/sim-local.json
.cursor/skills/verify-pace/scripts/control-pace.sh cli -- sim --sim-port 18790 --config configs/hybrid.example.json --out /tmp/pace-verify-proof/sim-hybrid-groq.json
.cursor/skills/verify-pace/scripts/control-pace.sh cli -- sim --sim-port 18790 --config configs/hybrid-opencode-go.example.json --out /tmp/pace-verify-proof/sim-hybrid-opencode-go.json
.cursor/skills/verify-pace/scripts/control-pace.sh cli -- sim --sim-port 18790 --config configs/cloud.example.json --out /tmp/pace-verify-proof/sim-cloud.json
```

## Evidence

Store proof artifacts under `--proof-dir` (`/tmp/pace-verify-proof` by default).

- Capture both the command output (stdout, stderr, exit code) and the resulting second-view state (`sim-state` JSON, generated config file, or `pace sim` output JSON).
- For approval safety and thread mutations, inspect `/sim/state` (`launched_threads`, `commands_log`, `runtime_responses`, `threads`) alongside the spoken `reply_text`.
- For cloud mode runs in `pace sim`, verify `simulated_cloud` is `true` so mock endpoints are never mistaken for live provider calls.
- Label any gap where a local stand-in substituted for a live phone, Tailscale peer, cloud API key, or live T3 Code `:3773`.

## Cleanup

Tear down only the simulator PID recorded in `/tmp/pace-verify-<run-id>/state.env`. Never kill by process name (`pkill` or `killall`). Cleanup removes `/tmp/pace-verify-<run-id>` scratch files and never removes `--proof-dir`.

```sh
.cursor/skills/verify-pace/scripts/control-pace.sh cleanup --run-id dev1
```

After cleanup, verify that proof files still exist in `/tmp/pace-verify-proof` and that the recorded PID has exited.

## Helpers

- [.cursor/skills/verify-pace/scripts/control-pace.sh](./scripts/control-pace.sh) is executable and provides five subcommands.
  - `launch [--run-id ID] [--port PORT] [--proof-dir DIR]` starts `tests/harness/sim_server.py` and waits for `/sim/state` readiness.
  - `doctor [--run-id ID]` runs read-only checks on the simulator PID, `/sim/state`, and `pace doctor --json`.
  - `cli -- <pace args>` executes `target/release/pace` (optionally saving output under `$PACE_PROOF_DIR/$PACE_CAPTURE_NAME.{stdout,stderr,exit}`).
  - `sim-state [--run-id ID]` prints `GET http://127.0.0.1:<port>/sim/state`.
  - `cleanup [--run-id ID]` stops only the recorded simulator PID and removes the scratch run dir while keeping proof artifacts intact.
