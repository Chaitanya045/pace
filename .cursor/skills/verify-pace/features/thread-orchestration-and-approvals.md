# Thread orchestration and approvals

PACE routes spoken or typed commands to coding agent threads using a deterministic local router or multi-provider LLM brains (Ollama, `llama-server`, Groq, OpenCode Go, Mistral, Cerebras, OpenRouter, OpenAI, Gemini Live), with STT hotword biasing, phonetic/fuzzy matching, `list_threads`, ID-free disambiguation, spoken tool-call confirmation fallback, burst coalescing, and a negation-first approval gate (dual-agreement for LLM brains, companion buttons in Discord) that never issues `acceptAlways`.

## Sub-features

- `orch-list-and-phonetic` lists tracked threads without internal IDs (`list_threads`) and rescues phonetic STT typos (Metaphone, Jaro-Winkler `>= 0.84`, bigram collapse, `"oth"` -> `"auth"`).
- `orch-multi-intent-and-disambiguate` answers status and launches a worktree thread in one turn, and asks short candidate questions without leaking `thr-`, `proj-`, `req-`, or UUID tokens.
- `appr-negation-filler-and-dual-gate` ignores filler (`yeah`, `okay`, `uh-huh`), bans `accept always`, declines on negation (`don't approve once`), and requires LLM + local classifier agreement before `decision: "accept"`.
- `appr-approve-once-fifo` sends `decision: "accept"` for the exact FIFO `requestId` only on explicit `approve once` (or exact `request_id` on Discord `Approve Once` / `Decline` buttons).
- `orch-burst-coalesce` batches simultaneous thread completions into one spoken announcement in `voice_loop` and `pace sim`.

## How to get to it (user POV)

- Speak commands over Discord Voice DAVE (`pace start --transport discord`, with companion `Approve Once` / `Decline` buttons) or SIP/RTP (`pace start --transport sip`).
- Type commands into `pace repl [--config <file>] [--sim-port <port>] [--cloud-base-url <url>]`.
- Run automated scenarios S1 to S5 via `pace sim --sim-port <port>`.

## Driving it with control-pace

Preconditions:

- Simulator is launched and healthy via `control-pace.sh launch --run-id orch1 --port 18790 --proof-dir /tmp/pace-verify-proof` and `control-pace.sh doctor --run-id orch1 --assets-dir "$PACE_ASSETS_DIR"`.
- Assets and `PACE_FIXTURES_DIR` are available for audio-driven `pace sim` runs.

- **Run full orchestration suite.** Run `.cursor/skills/verify-pace/scripts/control-pace.sh cli -- sim --sim-port 18790 --speech-mode local --brain-mode local --out /tmp/pace-verify-proof/sim-local.json`. Verify `errors: []`, all six `checks.*: true`, `opencode_backend_ok: true`, and `transport_ready.sip: true`.
- **Inspect simulator side effects.** Run `.cursor/skills/verify-pace/scripts/control-pace.sh sim-state --run-id orch1`. Confirm `launched_threads` contains `projectId: "proj-api"` with `workspaceStrategy.type: "worktree"`, `commands_log` contains an entry with `payload.type: "message.dispatch"` and `payload.threadId: "thr-frontend"`, and `runtime_responses` contains `decision: "accept"` for `req-appr-1` with zero `acceptAlways` entries.
- **Reset and test `list_threads`, phonetic rescue, and disambiguation in REPL.** Run `.cursor/skills/verify-pace/scripts/control-pace.sh sim-reset --run-id orch1`, then pipe `"list threads\nCheck the oth middlewear.\nCheck the auth thread.\nquit\n"` into `.cursor/skills/verify-pace/scripts/control-pace.sh cli -- repl --sim-port 18790`. Verify Turn 1 lists all 5 seeded threads with zero `thr-`/`proj-` tokens, Turn 2 resolves to `Auth Middleware in api-server`, and Turn 3 asks between `Auth Middleware in api-server` and `Auth Refresh in web-app` with zero IDs.
- **Test filler, `accept always`, and negation-first decline in REPL.** Trigger an approval with `curl -fsS -X POST http://127.0.0.1:18790/sim/trigger -H 'Content-Type: application/json' -d '{"event":"approval","threadId":"thr-deploy","requestId":"req-repl-1","command":"rm -rf dist && pnpm build"}'`, pipe `"Yeah, okay, uh-huh.\naccept always\ndon't approve once\nquit\n"` into `.cursor/skills/verify-pace/scripts/control-pace.sh cli -- repl --sim-port 18790`, then inspect `control-pace.sh sim-state --run-id orch1`. Confirm turns 1 and 2 reply `Still waiting on Deploy Script in web-app`, turn 3 replies `Declined the pending command`, and `runtime_responses` records `decision: "decline"` for `req-repl-1` with zero `acceptAlways`.

## Gotchas

- `sim_server.py` seeds `web-app`, `api-server`, and `docs` projects. Live T3 Code `:3773` uses real credentials and is never mutated by this skill.
- Always run `control-pace.sh sim-reset --run-id <id>` before `pace repl` checks so prior `pace sim` runs do not pollute thread state.
- `pace repl` omits `--brain-mode` and does not run the 250 ms proactive burst/approval ticker used by `voice_loop`. `T3CodeDualBackend::respond_runtime_request` is WebSocket-only (no CLI fallback), and `OpenCodeBackend` is exercised only as a smoke check in `pace sim`.
- Always confirm `acceptAlways` absence in `/sim/state` `runtime_responses`, not just in `reply_text`.
