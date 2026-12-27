# PACE verification map

This directory is the maintained source for verifying user-facing behavior of PACE v0.1.4. Read this index before driving the app, then open the matching feature file as the recipe.

## Baseline preconditions

- Release binary is built at `target/release/pace` (default features `[]`; optional `bundled-opus` links static libopus).
- `SIM_PYTHON` points at a Python interpreter with `aiohttp` installed if system `python3` lacks it.
- Each verification run picks a unique `--run-id` and loopback `--port` (default `18790`).
- `control-pace.sh launch` has returned HTTP `200` readiness from `GET /sim/state`.
- `control-pace.sh doctor` reports `sim_pid_alive: true`, `sim_http_ok: true`, `doctor_ok: true`, and `doctor.config_valid: true`.
- For local speech runs, runtime assets resolve via `PACE_ASSETS_DIR` (or individual `PACE_MODELS_DIR`, `PACE_BIN_DIR`, `PACE_LIB_DIR`), `./models/silero_vad_16k_op15.onnx` (or legacy `./models/silero_vad.onnx`), or XDG `$XDG_DATA_HOME/pace` (`~/.local/share/pace`), and `PACE_FIXTURES_DIR` points at `s1_multi_intent.wav` through `s5_barge_in.wav`.
- Never drive an instance started by another run or point verification mutations at live T3 Code `:3773`.

## Driving conventions

- Start every recipe from the baseline state unless its preconditions specify otherwise.
- Treat commands as literal and keep flags unchanged.
- Run PACE actions through `.cursor/skills/verify-pace/scripts/control-pace.sh cli -- <args>`.
- Read simulator side effects through `.cursor/skills/verify-pace/scripts/control-pace.sh sim-state --run-id <run-id>`.
- Reset simulator state through `.cursor/skills/verify-pace/scripts/control-pace.sh sim-reset --run-id <run-id>` before REPL runs.
- Do not delete proof artifacts during cleanup.

## Proof and skip reporting

- Capture command stdout, stderr, and exit code alongside the resulting state file or JSON response.
- Verify mutations from `/sim/state` (`coordinator_threads_created`, `orphan_coordinator_threads`, `hydrated_projections`, `launched_threads`, `commands_log`, `runtime_responses`, `protocol_violations`) instead of trusting `reply_text` alone.
- Record `simulated_cloud` honestly whenever cloud speech modes hit `sim_server.py`.
- Report any unreachable path with the attempted command and the unmet precondition.
- Do not claim a skipped live path (real Android phone over cellular/Bluetooth, external asset downloads from GitHub or HuggingFace, live cloud speech/provider API keys, missing `PACE_FIXTURES_DIR` WAVs, or live T3 Code `:3773`) as verified through a stand-in.

## Feature entry contract

Each feature file starts with an H1 title and one paragraph describing the user-visible behavior, followed by exactly four H2 sections in this order.

1. `Sub-features` lists short IDs with one line per behavior.
2. `How to get to it (user POV)` lists every user entry point.
3. `Driving it with control-pace` starts with `Preconditions:` and pairs each user action with an exact command and observable result.
4. `Gotchas` lists traps and stand-in gaps.

## Features

- [Init and doctor](./init-and-doctor.md) covers starter config generation across the 6 speech presets, overwrite refusal, multi-harness coordinator and skill reporting, asset (including `gtcrn_simple_onnx`) and AVX2 checks, `audio.host_denoiser`, 9 secret presence flags, `0600` permission checks, Iroh transport readiness, and T3 WebSocket and voice probes.
- [Setup and assets](./setup-and-assets.md) covers the `pace setup` wizard, non-interactive `app`/`sim` presets, multi-harness and user-chosen workspace config, global `pace-voice` skill installation (`pace install-skill`), atomic `0600` `secrets.json` creation and preservation, unknown-preset refusal, XDG isolation, verified asset downloads (including `gtcrn-simple`), and streaming progress callbacks.
- [App transport and pairing](./app-transport-and-pairing.md) covers QR-first Iroh QUIC boot (`pace`, `pace start`, `pace pair`), Ed25519 host identity and Android-only `devices.json` (`0600`), `pace devices`, the 6-check `pace app-selftest` loopback test, the 17 JSON-RPC methods across 9 control-plane families, and dual-tap GTCRN host denoising.
- [Local and cloud speech walk](./local-and-cloud-speech-walk.md) covers end-to-end walking audio turns across local Pocket, local Phonon, hybrid OpenRouter, hybrid Deepgram, featherweight cloud, T3 `audio.cpp`, and CPU-fallback modes against the T3 Code v2 coordinator simulator.
- [Thread orchestration and approvals](./thread-orchestration-and-approvals.md) covers coordinator thread binding, first-turn `pace-voice` skill priming, restart idempotency, reasoning stream blocking, `getThreadProjection` approval hydration, `notify-only` vs `voice-strict` policies, negation-first approval gating, zero-dispatch burst coalescing, and REPL commands.
- [CLI harnesses and voice skill](./cli-harnesses-and-skill.md) covers standalone `pace install-skill` (multi-root mirroring, symlink dedupe, zero `AGENTS.md`), `CliAgentBackend` (`custom-cli` live REPL streaming, `coordinator.command` guard, turn-1-only skill priming), and non-`t3code` `doctor` readiness reporting.
- [Intentional-voice gating](./intentional-voice-gating.md) covers Stage-1 hardened DSP (with dual-tap GTCRN denoiser), `pace enroll` CAM++ voiceprint calibration (`0600`), streaming `backchannel-fp32.onnx`, `Zipformer2Kws` `wake-window`, listening modes (`voiceprint-smart`, `wake-window`, `open-filtered`), pre-dispatch `DdsdGate`, and `S6` `intentional_voice_checks`.
- [Android app](./android-app.md) covers building `crates/pace-client-core` for `arm64-v8a` and `x86_64`, UniFFI 0.33 Kotlin bindings, `gradlew testDebugUnitTest lintDebug assembleDebug`, isolated emulator cold-launch and preview screenshot checks (`-read-only -port <port>` / `adb -s emulator-<port>`), and zero standalone Command Approval UI.
