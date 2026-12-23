# Thread orchestration and approvals

PACE routes spoken or typed commands to coding agent threads, asks short disambiguating questions without speaking internal IDs, coalesces bursts of completed threads, and enforces a negation-first approval gate that never issues `acceptAlways`.

## Sub-features

- `orch-multi-intent` answers status for one thread and launches a worktree thread on another project in a single turn.
- `orch-disambiguate` names matching candidates without leaking `thr-`, `proj-`, `req-`, or UUID tokens.
- `appr-reject-filler-and-negation` keeps pending approvals untouched on filler (`yeah`, `okay`, `uh-huh`) and declines on negation (`don't approve once`).
- `appr-approve-once-fifo` sends `decision: "accept"` for the exact FIFO `requestId` only on explicit `approve once`.
- `orch-burst-coalesce` batches simultaneous thread completions into one spoken announcement.

## How to get to it (user POV)

- Speak commands over a walking SIP call handled by `pace start --transport sip`.
- Type commands into `pace repl --sim-port <port>`.
- Run automated scenarios S1 to S5 via `pace sim --sim-port <port>`.

## Driving it with control-pace

Preconditions:

- Simulator is launched and healthy via `control-pace.sh launch` and `control-pace.sh doctor`.
- For audio-driven checks, `PACE_MODELS_DIR`, `PACE_BIN_DIR`, `PACE_LIB_DIR`, and `PACE_FIXTURES_DIR` are set.

- **Run full orchestration suite.** Run `.cursor/skills/verify-pace/scripts/control-pace.sh cli -- sim --sim-port 18790 --speech-mode local --brain-mode local --out /tmp/pace-verify-proof/sim-local.json`. All six keys under `checks` are `true` and `opencode_backend_ok` is `true`.
- **Inspect simulator side effects.** Run `.cursor/skills/verify-pace/scripts/control-pace.sh sim-state --run-id dev1`. Confirm `launched_threads` contains a `worktree` entry on `proj-api`, `commands_log` contains `message.dispatch` for `thr-frontend`, and `runtime_responses` contains `accept` for `req-appr-1` with zero `acceptAlways` entries.
- **Interactive REPL spot check.** Pipe `"Check the auth thread.\nquit\n"` into `.cursor/skills/verify-pace/scripts/control-pace.sh cli -- repl --sim-port 18790`. Stdout names both `Auth Refresh` and `Auth Middleware` with no `thr-` ID.

## Gotchas

- `sim_server.py` seeds `web-app`, `api-server`, and `docs` projects. Live T3 Code `:3773` uses real credentials and is never mutated by this skill.
- Running `pace repl` without resetting the simulator first sees any threads created by a prior `pace sim` run.
- Always confirm `acceptAlways` absence in `/sim/state` `runtime_responses`, not just in `reply_text`.
