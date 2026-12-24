# Thread orchestration and approvals

PACE routes spoken or typed turns to one persistent `PACE Voice` coordinator thread in T3 Code v2 over `@effect/rpc` WebSocket, using T3 Code's own cross-project orchestration tools while keeping host-side safety controls local. PACE verifies 4-step restart-idempotent coordinator binding with zero orphans, hard-blocks `reasoning`, `plan`, and `proposed_plan` deltas from speech, hydrates pending shell approvals through `orchestration.getThreadProjection`, enforces `notify-only` (default) vs opt-in `voice-strict` (160-char cap, negation-first classifier, strict `acceptAlways` and `acceptForSession` ban), and coalesces worker completion bursts with zero coordinator dispatches.

## Sub-features

- `coord-binding-and-idempotency` binds via `--thread-id`, `coordinator-state.json`, active `PACE Voice` title lookup (matching `workspace_dir` or `project_id` when set), or fresh `orchestration.launchThread`, priming the portable `pace-voice` skill strictly once on turn 1 (`skill_primed: true`), reconnecting to the same coordinator thread with zero orphan threads and zero `@effect/rpc` protocol violations.
- `coord-stream-filter-and-disambiguation` validates UTF-16 `text-delta` offsets, never speaks `reasoning`, `plan`, or `proposed_plan` (`spoke_reasoning_false: true`), emits a finalizing pre-tool `SpeakDelta { chunk: "", done: true }` flush on `message.updated` (`streaming: false`), strips `thr-`, `proj-`, `req-`, and UUID tokens, and handles multi-intent worktree launch and ID-free disambiguation.
- `appr-hydration-and-notify-only` hydrates the exact `requestId` command prompt from `orchestration.getThreadProjection` (`hydrated_approval_ok: true`), downgrades prompts longer than 160 characters or missing prompts to `notify-only`, and refuses spoken approval locally under `notify-only` (`notify_only_refused_voice: true`).
- `appr-voice-strict-fifo` under opt-in `voice-strict` rejects filler (`yeah`, `okay`, `uh-huh`), rejects `accept always` and `accept for session`, declines on negation (`don't approve once`), and sends `decision: "accept"` for the exact FIFO `requestId` only on explicit `approve once`.
- `orch-zero-dispatch-burst` coalesces simultaneous worker completions and failures locally into one spoken notice with zero `message.dispatch` calls to the coordinator, excludes the coordinator thread itself, and passes `[Recent voice notices: "..."]` on the next user turn.

## How to get to it (user POV)

- Speak commands over Discord Voice DAVE (`pace start --transport discord`, with companion `Approve Once` and `Decline` buttons) or SIP/RTP (`pace start --transport sip`), with optional `--harness`, `--workspace`, `--model`, `--thread-id`, `--project`, `--approval-policy notify-only|voice-strict`, and `--ack-policy earcon|reflex-ack|none`.
- Type commands into `pace repl [--config <file>] [--sim-port <port>] [--cloud-base-url <url>] [--harness <name>] [--workspace <dir>] [--model <slug>] [--thread-id <id>] [--project <id-or-title>] [--approval-policy notify-only|voice-strict] [--ack-policy earcon|reflex-ack|none]` (supports `/status`, `/interrupt`, `quit`, and `exit`).
- Run automated scenarios S1 to S5 and T3 v2 wire fidelity checks via `pace sim --sim-port <port>`.

## Driving it with control-pace

Preconditions:

- Simulator is launched and healthy via `control-pace.sh launch --run-id orch1 --port 18790 --proof-dir /tmp/pace-verify-proof` and `control-pace.sh doctor --run-id orch1 --assets-dir "$PACE_ASSETS_DIR"`.
- Assets and `PACE_FIXTURES_DIR` are available for audio-driven `pace sim` runs.

- **Run full coordinator and wire-fidelity suite.** Run `.cursor/skills/verify-pace/scripts/control-pace.sh cli -- sim --sim-port 18790 --speech-mode local --out /tmp/pace-verify-proof/sim-orch.json`. Verify `errors: []`, all 12 `checks.*` are `true` (including `hydrated_approval_ok`, `notify_only_refused_voice`, `s4a_rejected_filler`, `s4b_approved_exact_fifo`, `spoke_reasoning_false`, `zero_protocol_violations`, and `zero_orphan_coordinators`), `wire.protocol_violations: []`, `wire.orphan_coordinator_threads: 0`, `wire.restart_idempotent: true`, `wire.spoke_reasoning: false`, and `wire.ack_counts` has positive values.
- **Inspect simulator side effects.** Run `.cursor/skills/verify-pace/scripts/control-pace.sh sim-state --run-id orch1`. Confirm `orphan_coordinator_threads` is `0`, `protocol_violations` is `[]`, `hydrated_projections` contains `"thr-deploy"`, `launched_threads` contains `projectId: "proj-api"` with `workspaceStrategy.type: "worktree"`, and `runtime_responses` contains `decision: "accept"` for `req-appr-1` with zero `acceptAlways` or `acceptForSession` entries.
- **Reset and test `/status` and disambiguation in REPL.** Run `.cursor/skills/verify-pace/scripts/control-pace.sh sim-reset --run-id orch1`, then pipe `"/status\nCheck the auth thread.\nquit\n"` into `.cursor/skills/verify-pace/scripts/control-pace.sh cli -- repl --sim-port 18790`. Verify `/status` lists tracked threads with zero `thr-` or `proj-` tokens, and `"Check the auth thread."` asks between `Auth Refresh in web-app` and `Auth Middleware in api-server` with zero IDs and no leaked `INTERNAL_REASONING_DO_NOT_SPEAK`.
- **Test `notify-only` refusal and `voice-strict` negation-first decline in REPL.** Reset with `control-pace.sh sim-reset --run-id orch1`. Start `pace repl --sim-port 18790` (default `notify-only`) reading from a FIFO or delayed subshell, trigger `curl -fsS -X POST http://127.0.0.1:18790/sim/trigger -H 'Content-Type: application/json' -d '{"event":"approval","threadId":"thr-deploy","requestId":"req-repl-1","command":"rm -rf dist && pnpm build"}'` once `pace repl ready` appears, then send `"approve once\nquit\n"`. Verify stdout replies `Voice approval is disabled. Please review and approve Deploy Script in web-app on Discord or T3.` and `sim-state` `runtime_responses` remains `[]`. Repeat with `--approval-policy voice-strict` and send `"Yeah, okay, uh-huh.\naccept always\ndon't approve once\nquit\n"`. Confirm turns 1 and 2 reply `Please say approve once or decline explicitly for Deploy Script in web-app.`, turn 3 replies `Declined command for Deploy Script in web-app.`, and `sim-state` `runtime_responses` records `decision: "decline"` for `req-repl-1` with zero `acceptAlways` or `acceptForSession`.

## Gotchas

- `sim_server.py` seeds `web-app`, `api-server`, `docs`, and `PACE Voice` projects. Live T3 Code `:3773` uses real credentials (`PACE_T3_TOKEN`) and is never mutated by this skill.
- Always run `control-pace.sh sim-reset --run-id <id>` before `pace repl` checks so prior `pace sim` runs do not pollute thread or approval state.
- `pace repl` uses a temp binding state file (`/tmp/pace-repl-state-<port>.json`) when `--sim-port` is passed so `~/.config/pace/coordinator-state.json` is never touched during simulator runs.
- In `pace repl`, trigger `/sim/trigger` after `pace repl ready` prints so the background event task is subscribed before `ApprovalPending` arrives.
- Always confirm absence of `acceptAlways` and `acceptForSession` in `/sim/state` `runtime_responses`, not just in `reply_text`.
