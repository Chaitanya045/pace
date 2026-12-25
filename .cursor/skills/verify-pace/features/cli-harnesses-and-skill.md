# CLI harnesses and voice skill

PACE routes `pace start` and `pace repl` through `build_conversation_backend` to any configured coding-agent harness (`t3code`, `opencode`, `claude`, `codex`, or `custom-cli`), paired with a portable `pace-voice` Agent Skill installed globally via `pace setup` or `pace install-skill` without touching any workspace `AGENTS.md`. Non-`t3code` harnesses run in the user's chosen `coordinator.workspace_dir` via `CliAgentBackend`, stream assistant output while filtering thinking/reasoning blocks, persist session state and one-time turn-1 skill priming atomically, kill the active child process on `/interrupt` or barge-in, and skip `t3_ws_probe` in `pace doctor` when `--t3-url` is omitted.

## Sub-features

- `install-skill-multi-root` installs the embedded `skills/pace-voice/SKILL.md` atomically to `$HOME/.agents/skills/pace-voice/SKILL.md`, discovered existing harness config directories (including `.cursor` and Antigravity), the explicitly named `--harness` directory for `claude` (`.claude/skills`), `codex` (`.codex/skills`), `opencode` (`.config/opencode/skills`), or `t3code` (`.gemini/config/skills`), and optional `--dir <path>`, deduplicating symlinks without creating workspace `AGENTS.md` (`custom-cli` adds no extra harness dir).
- `cli-harness-doctor-skip` reports `coordinator.harness`, `coordinator.cli_binary`, `coordinator.harness_ready`, `coordinator.skill_installed`, and `coordinator.t3_ws_probe.skipped: true` for non-`t3code` configs when `--t3-url` is omitted.
- `cli-harness-command-guard` rejects `coordinator.harness = "custom-cli"` when `coordinator.command` is missing or empty.
- `cli-harness-repl-streaming-and-prime` drives `custom-cli` via `pace repl`, responds to `/status` and `/interrupt`, streams stdout lines across multiple turns, prepends `[Use the pace-voice skill ...]` strictly once on turn 1, and persists `skill_primed: true` in `state_file`.

## How to get to it (user POV)

- Run `pace install-skill [--harness <t3code|claude|codex|opencode|custom-cli>] [--dir <path>]` in a terminal.
- Set `coordinator.harness`, `coordinator.workspace_dir`, `coordinator.model`, and optional `coordinator.command` and `coordinator.args` (required for `custom-cli`; also supported as binary/arg overrides for `claude`, `codex`, and `opencode`) in `pace.json`, or override via `--harness`, `--workspace`, and `--model` on `pace setup`, `pace start`, and `pace repl`.
- Run `pace doctor --config <file> --json` or `control-pace.sh doctor --run-id <id> --config <file>` to inspect `cli_binary`, `harness_ready`, `skill_installed`, and `t3_ws_probe.skipped`.
- Run `pace repl --config <file>` to exercise `/status`, `/interrupt`, and multi-turn streaming directly against the configured CLI harness.

## Driving it with control-pace

Preconditions:

- Release binary exists at `target/release/pace`.
- Disposable proof dir exists at `/tmp/pace-verify-proof` with isolated `HOME=/tmp/pace-verify-proof/cli-home` and workspace `/tmp/pace-verify-proof/cli-ws`.
- Simulator launched via `control-pace.sh launch --run-id <id> --port <port> --proof-dir /tmp/pace-verify-proof` for the `control-pace.sh doctor` check (or use `control-pace.sh cli -- doctor --config ... --json` if running without a simulator).

- **Install standalone skill with `--harness` and `--dir` (plus symlink dedupe).** Run `mkdir -p /tmp/pace-verify-proof/cli-home/.agents/skills && ln -sfn /tmp/pace-verify-proof/cli-home/.agents/skills /tmp/pace-verify-proof/cli-home/link-skills`, then run `HOME=/tmp/pace-verify-proof/cli-home PACE_CAPTURE_NAME=install-skill .cursor/skills/verify-pace/scripts/control-pace.sh cli -- install-skill --harness opencode --dir /tmp/pace-verify-proof/cli-home/link-skills`. Exit code is `0`, stdout prints `Installed pace-voice skill:` for `.agents/skills/pace-voice/SKILL.md` and `.config/opencode/skills/pace-voice/SKILL.md` while omitting `link-skills` (deduplicated against the canonicalized `.agents/skills` root), and no `AGENTS.md` exists under `/tmp/pace-verify-proof/cli-ws`.
- **Inspect CLI-harness `doctor` via `control-pace.sh`.** Write `/tmp/pace-verify-proof/custom-cli.json` with `"speech": {"t3_voice_url": "http://127.0.0.1:1"}` and `"coordinator": {"harness": "custom-cli", "workspace_dir": "/tmp/pace-verify-proof/cli-ws", "command": "/bin/sh", "args": ["-c", "cat >> /tmp/pace-verify-proof/cli-prompts.log && printf '\\n---\\n' >> /tmp/pace-verify-proof/cli-prompts.log && printf 'Checking workspace now.\\nAll checks passed.\\n'"], "state_file": "/tmp/pace-verify-proof/cli-state.json", "model": "demo-model"}`. Run `HOME=/tmp/pace-verify-proof/cli-home .cursor/skills/verify-pace/scripts/control-pace.sh doctor --run-id <id> --config /tmp/pace-verify-proof/custom-cli.json`. Exit code is `0`, `doctor.coordinator.harness` is `"custom-cli"`, `doctor.coordinator.cli_binary` is `"/bin/sh"`, `doctor.coordinator.harness_ready` is `true`, `doctor.coordinator.skill_installed` is `true`, `doctor.coordinator.t3_ws_probe.skipped` is `true`, and `doctor.t3_voice_probe.reachable` is `false` (never touching live `:3773`).
- **Refuse `custom-cli` without `coordinator.command`.** Run `PACE_CAPTURE_NAME=repl-custom-cli-no-cmd .cursor/skills/verify-pace/scripts/control-pace.sh cli -- repl --harness custom-cli`. Exit code is `1` and stderr cites `coordinator.command is required when coordinator.harness='custom-cli'`.
- **Drive `/status`, `/interrupt`, and two turns with once-only skill priming.** Run `printf '/status\nFirst turn\nSecond turn\n/interrupt\nquit\n' | HOME=/tmp/pace-verify-proof/cli-home PACE_CAPTURE_NAME=repl-custom-cli .cursor/skills/verify-pace/scripts/control-pace.sh cli -- repl --config /tmp/pace-verify-proof/custom-cli.json`. Exit code is `0`, stdout prints `pace repl ready (coordinator=custom-cli:/tmp/pace-verify-proof/cli-ws, ...)`, `/status` prints `pace> Connected to custom-cli in cli-ws (ready for a new session).`, both turns output `Checking workspace now.` and `All checks passed.`, `/interrupt` prints `pace> [interrupted]`, `/tmp/pace-verify-proof/cli-state.json` records `harness: "custom-cli"` and `skill_primed: true`, and `/tmp/pace-verify-proof/cli-prompts.log` contains `[Use the pace-voice skill` exactly once (turn 1 only) plus both `First turn` and `Second turn`.

## Gotchas

- **Verified-unreachable live `claude`, `codex`, and `opencode` LLM turns:** End-to-end execution against real `claude`, `codex`, and `opencode` CLIs requires active provider authentication/API keys and external network calls. Their JSON/JSONL event parsers and reasoning-block filters are unit-tested offline in `backend::cli_harness::tests` (`cargo test --locked`).
- Always isolate `HOME` during verification runs so `pace install-skill` does not overwrite the caller's real `~/.agents/skills` or provider skill directories.
- `pace doctor` always probes `speech.t3_voice_url` (default `http://127.0.0.1:3773`) for `t3_voice_probe` even when `coordinator.harness` is non-`t3code`. Point `speech.t3_voice_url` at `"http://127.0.0.1:1"` in disposable CLI-harness configs when testing without a simulator `--t3-url` override.
- Non-`t3code` harnesses do not support voice command approvals; `respond_approval` returns an error directing you to approve inside that harness, and `pace setup` forces `approval_policy: "notify-only"`.
