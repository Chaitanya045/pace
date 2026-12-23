# PACE verification map

This directory is the maintained source for verifying user-facing behavior of PACE. Read this index before driving the app, then open the matching feature file as the recipe.

## Baseline preconditions

- Release binary is built at `target/release/pace`.
- Each verification run picks a unique `--run-id` and loopback `--port` (default `18790`).
- `control-pace.sh launch` has returned HTTP `200` readiness from `GET /sim/state`.
- `control-pace.sh doctor` reports `sim_pid_alive: true`, `sim_http_ok: true`, and `config_valid: true`.
- For local speech runs, `PACE_MODELS_DIR`, `PACE_BIN_DIR`, `PACE_LIB_DIR`, and `PACE_FIXTURES_DIR` point at valid external runtime assets.
- Never drive an instance started by another run or point verification mutations at live T3 Code `:3773`.

## Driving conventions

- Start every recipe from the baseline state unless its preconditions specify otherwise.
- Treat commands as literal and keep flags unchanged.
- Run PACE actions through `.cursor/skills/verify-pace/scripts/control-pace.sh cli -- <args>`.
- Read simulator side effects through `.cursor/skills/verify-pace/scripts/control-pace.sh sim-state --run-id <run-id>`.
- Do not delete proof artifacts during cleanup.

## Proof and skip reporting

- Capture command stdout, stderr, and exit code alongside the resulting state file or JSON response.
- Verify mutations from `/sim/state` (`launched_threads`, `commands_log`, `runtime_responses`) instead of trusting `reply_text` alone.
- Record `simulated_cloud` honestly whenever cloud modes hit `sim_server.py`.
- Report any unreachable path with the attempted command and the unmet precondition.
- Do not claim a skipped live path (Linphone CallKit, live cloud API key, or live T3 `:3773`) as verified through a stand-in.

## Feature entry contract

Each feature file starts with an H1 title and one paragraph describing the user-visible behavior, followed by exactly four H2 sections in this order.

1. `Sub-features` lists short IDs with one line per behavior.
2. `How to get to it (user POV)` lists every user entry point.
3. `Driving it with control-pace` starts with `Preconditions:` and pairs each user action with an exact command and observable result.
4. `Gotchas` lists traps and stand-in gaps.

## Features

- [Init and doctor](./init-and-doctor.md) covers starter config generation, overwrite refusal, asset checks, secret presence flags, and honest readiness reporting.
- [Thread orchestration and approvals](./thread-orchestration-and-approvals.md) covers multi-intent launch, disambiguation without IDs, filler/negation approval safety, and burst coalescing.
- [Local and cloud speech walk](./local-and-cloud-speech-walk.md) covers end-to-end walking audio turns across local, hybrid, cloud-sim, and T3 `audio.cpp` modes.
- [SIP call transport](./sip-call-transport.md) covers CIDR allowlist rejection, MD5 Digest Auth, PCMU-only SDP negotiation, RTP round-trip, and daemon password enforcement.
