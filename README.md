# PACE

PACE (Pocket Agent Control Engine) is a single-binary Rust voice bridge for coding agents. Keep your phone locked in a pocket with Bluetooth earbuds over Discord Voice DAVE E2EE or SIP/RTP over Tailscale to talk to T3 Code v2, OpenCode CLI, Claude Code CLI, Codex CLI, or any custom CLI coding agent in the workspace directory you choose.

PACE runs zero custom LLM brain. Your chosen coding agent handles all reasoning and tools, guided by a portable `pace-voice` Agent Skill (`skills/pace-voice/SKILL.md`) that PACE installs globally without modifying `AGENTS.md` in any workspace.

## Highlights

- Multi-harness `ConversationBackend` support: `t3code` (T3 Code v2 `@effect/rpc` WebSocket coordinator thread), `opencode` (`opencode run --format json`), `claude` (`claude -p --output-format stream-json`), `codex` (`codex exec --json`), and `custom-cli`.
- Portable `pace-voice` Agent Skill (`skills/pace-voice/SKILL.md`) installed automatically by `pace setup` or on demand with `pace install-skill` into `~/.agents/skills/pace-voice/SKILL.md` and existing harness skill directories, primed once on turn 1 of a new session.
- User-chosen workspace directory (`coordinator.workspace_dir` or `--workspace`) on your machine with zero dummy projects and zero `AGENTS.md` edits.
- Six speech presets covering local ONNX and Pocket TTS, local Phonon 31M Q8, hybrid OpenRouter STT (`deepgram/nova-3` or `openai/whisper-large-v3-turbo`), hybrid Deepgram STT, featherweight cloud speech, and T3 `audio.cpp`.
- Two-mode `ApprovalPolicy` for T3 Code (`notify-only` default, opt-in `voice-strict`) with `orchestration.getThreadProjection` command hydration and automatic `notify-only` downgrade for commands over 160 characters.
- Configurable `AckPolicy` (`earcon` default warm 90 ms chime, plus opt-in `none` and `reflex-ack`), paired with immediate pre-tool clause flushing so agent progress sentences speak before slow tools finish.

## Quickstart

Install PACE on Linux `x86_64`, Linux `aarch64`, or macOS Apple Silicon.

```sh
cargo binstall pace-voice
# Or build from source with Discord Voice DAVE enabled (requires cmake and a C compiler, or libopus-dev):
cargo build --release --features discord-dave-bundled-opus
```

Run the 5-step interactive setup wizard. It configures Discord Voice or SIP over Tailscale, chooses local or cloud speech (including OpenRouter), selects your coding agent harness and workspace directory, installs the global `pace-voice` skill, downloads SHA-256-verified speech assets into `~/.local/share/pace`, and runs local smoke checks.

```sh
pace setup
```

If you choose T3 Code, issue a scoped orchestration token and register your chosen workspace directory if `pace setup` could not invoke the `t3` CLI.

```sh
export PACE_T3_TOKEN="$(t3 auth session issue --scope orchestration:read --scope orchestration:operate --ttl 30d --label pace-voice --token-only)"
t3 project add /path/to/your/workspace
```

Start PACE and join your Discord voice channel, or call over Tailscale with Linphone in SIP mode.

```sh
MALLOC_ARENA_MAX=2 pace start --config ~/.config/pace/pace.json
```

## Architecture

```text
Phone in pocket (Bluetooth earbuds)
  |  Discord Voice DAVE E2EE (48 kHz Opus + Krisp)   OR   Linphone SIP/RTP over Tailscale
  v
PACE single binary (Rust)
  - Silero VAD v6.3 + 2-tier Smart Turn v3.2 (240 ms probe, 600 ms fast commit, 1450 ms walking hold)
  - Duck-and-Verify barge-in + CancelAwarePcmPipe (<25 ms cutoff) + SmartClauseChunker
  - STT: Local (Moonshine v2 Small, Parakeet TDT v2, Cohere Nano, Moonshine Tiny, T3 audio.cpp)
         OR Cloud (OpenRouter Deepgram Nova-3 / Whisper, Deepgram Nova-3, Groq, OpenCode Go, Mistral, OpenAI)
  - TTS: Local (Kyutai Pocket 100M wer_rl, Phonon 31M Q8, T3 audio.cpp)
         OR Cloud (Inworld TTS-2 Flash WS, Deepgram Aura-2 WS, OpenRouter, Fish, OpenAI)
  - Host safety: getThreadProjection approval hydration, 160-char voice cap,
                 negation-first classifier, acceptAlways and acceptForSession ban, owner allowlist
  - AckPolicy (earcon default, none, reflex-ack) + portable pace-voice skill priming
  v
Coding agent harness (in your chosen workspace directory)
  - T3 Code v2 (:3773, @effect/rpc WebSocket coordinator thread)
  - OpenCode CLI (opencode run --format json)
  - Claude Code CLI (claude -p --output-format stream-json)
  - Codex CLI (codex exec --json)
  - Custom CLI (configured command and args)
```

## Speech presets

Choose a preset in `pace setup` or `pace init --preset <name>`.

| Preset | Alias | STT | TTS | Speech keys | Notes |
|---|---|---|---|---|---|
| `local-pocket` | `local` | Local `moonshine-v2-small` (`en`) | Local Pocket 100M `wer_rl` (`michael`) | 0 | Recommended default, 100% offline, `$0` |
| `local-phonon` | | Local `moonshine-v2-small` (`en`) | Local Phonon 31M Q8 (`Easton`) | 0 | Offline, AVX2+FMA `ptts` sidecar, `$0` |
| `hybrid-openrouter` | `openrouter` | OpenRouter `deepgram/nova-3` (`en-IN`) | Local Pocket 100M `wer_rl` (`michael`) | 1 | `OPENROUTER_API_KEY`, switchable to `openai/whisper-large-v3-turbo` |
| `hybrid-deepgram` | | Deepgram `nova-3` (`en-IN`) | Local Pocket 100M `wer_rl` (`michael`) | 1 | `DEEPGRAM_API_KEY`, accent-tuned STT |
| `featherweight-cloud` | `cloud` | Deepgram `nova-3` (`en-IN`) | Inworld `inworld-tts-2-flash` WS (`Dennis`) | 2 | `DEEPGRAM_API_KEY` + `INWORLD_API_KEY`, ~75 MB RAM |
| `t3-audio-cpp` | | T3 Code `/api/voice` local STT | T3 Code `/api/voice` local TTS | 0 | Reuses T3 Code's built-in `audio.cpp` endpoints |

Starter examples for all 6 presets live in `configs/`.

## Coding agent harnesses and the `pace-voice` skill

Set `coordinator.harness` in config (or pass `--harness <name> --workspace <dir> [--model <slug>]`) to pick any supported harness:

- `t3code` (default): Connects over `@effect/rpc` WebSocket to one persistent coordinator thread. Resolves binding via `--thread-id`, `coordinator-state.json`, active `PACE Voice` title lookup (matching `coordinator.workspace_dir` or `coordinator.project_id` when set), or a fresh `orchestration.launchThread` call. Fails loudly with an actionable `t3 project add` hint if `workspace_dir` is not yet registered in T3 Code.
- `opencode`: Spawns `opencode run --format json --dir <workspace>` and resumes the saved `session_id` across turns (works with OpenRouter, OpenCode Go, or local Ollama models).
- `claude`: Spawns `claude -p --output-format stream-json --verbose --include-partial-messages` in `<workspace>` and resumes with `--resume <session_id>`.
- `codex`: Spawns `codex exec --json --skip-git-repo-check` in `<workspace>` and resumes with `codex exec resume --json --skip-git-repo-check <session_id> -` (without `-C`).
- `custom-cli`: Spawns `coordinator.command` with `coordinator.args` (supporting `{prompt}`, `{workspace}`, `{session_id}`, `{model}` placeholders and `PACE_WORKSPACE`, `PACE_SESSION_ID`, `PACE_MODEL` env vars).

`pace setup` and `pace install-skill` write `skills/pace-voice/SKILL.md` atomically to `~/.agents/skills/pace-voice/SKILL.md` and mirror it into existing harness skill folders (`~/.claude/skills`, `~/.codex/skills`, `~/.config/opencode/skills`, `~/.cursor/skills`, `~/.gemini/config/skills`, and `~/.t3/userdata/providers/antigravity/*/config/skills`, deduplicating symlinks). On turn 1 of a new thread or CLI session, PACE prepends a one-line skill directive once and persists `skill_primed: true` in `coordinator-state.json`. PACE never creates or modifies `AGENTS.md` in any workspace.

## Approval and acknowledgment policies

### Approval policy (`approval_policy`)

For `t3code`, shell events omit command details on pending runtime requests. PACE calls `orchestration.getThreadProjection` to hydrate the exact `requestId` prompt before announcing anything aloud.

- `notify-only` (default): PACE speaks the hydrated command aloud, posts Discord `Approve Once` and `Decline` buttons in the companion channel, and refuses spoken approval locally without sending a wire decision. CLI harnesses always run in `notify-only` mode and manage command approvals themselves.
- `voice-strict` (opt-in for `t3code` via `--approval-policy voice-strict` or config): Allows spoken `approve once` (sends `decision: "accept"`) or `decline` (sends `decision: "decline"`) for the exact FIFO `requestId`. Any command longer than 160 characters or missing a hydrated prompt automatically downgrades to `notify-only`.

The host-side classifier intercepts approval utterances before the coordinator sees them, rejects filler (`yeah`, `okay`, `uh-huh`) and mixed filler (`yeah approve once`), bans `acceptAlways`, `accept_always`, `acceptForSession`, and `accept_for_session` at both classifier and wire boundaries, and gives negation strict precedence over `approve once`.

### Acknowledgment policy (`ack_policy`)

- `earcon` (default): Plays a cached 90 ms warm chime if the agent stays silent for 350 ms after turn commit.
- `none` (opt-in via `--ack-policy none` or config): Silent until the agent emits its own spoken narration sentence before running tools.
- `reflex-ack` (opt-in via `--ack-policy reflex-ack` or config): Speaks a short local acknowledgment immediately for substantive requests, prepends `[Already told user: "..."]`, and suppresses coordinator `commentary` deltas.

## Safety rules

- Spoken output strips raw internal IDs (`thr-`, `proj-`, `req-`) and UUIDs.
- Stream parsers drop `plan`, `reasoning`, `thinking`, and `proposed_plan` items so internal chain-of-thought is never spoken aloud.
- Discord Voice maps each SSRC to a Discord user ID and drops audio packets, slash commands, and button clicks from anyone outside `discord.allowed_user_ids`.
- Secret files are written atomically with Unix `0600` permissions (`mode & 0o077 == 0`). Environment variables override `secrets_file`, which overrides inline config fields.
- Deepgram STT requests always send `mip_opt_out=true`.
- CLI harnesses only receive explicit provider env keys when unset in the parent environment, and barge-in kills the active child immediately.

## Useful commands

```sh
pace setup [--non-interactive] [--transport discord|sip] [--preset <name>] [--harness <name>] [--workspace <dir>] [--model <slug>] [--skip-download]
pace install-skill [--harness <name>] [--dir <path>]
pace init --preset <name> --path pace.json [--force]
pace doctor --config ~/.config/pace/pace.json --json
pace sip-selftest
pace start --config ~/.config/pace/pace.json [--transport discord|sip] [--harness <name>] [--workspace <dir>] [--model <slug>] [--thread-id <id>] [--project <id-or-title>] [--approval-policy notify-only|voice-strict] [--ack-policy earcon|reflex-ack|none]
pace repl [--config ~/.config/pace/pace.json] [--sim-port 18770] [--harness <name>] [--workspace <dir>] [--model <slug>] [--thread-id <id>] [--project <id-or-title>] [--approval-policy notify-only|voice-strict]
pace sim --sim-port 18770 [--config <file>] [--speech-mode local|cloud] [--speech-backend t3] [--out <file>]
```

## Runtime assets (not in git)

`pace setup` downloads assets into `${XDG_DATA_HOME:-~/.local/share}/pace/`. Override locations with `--assets-dir`, `--models-dir`, `--bin-dir`, `--lib-dir`, or `PACE_*_DIR` environment variables.

- `lib/libonnxruntime.so` (or `.dylib` on macOS, ONNX Runtime v1.24.1)
- `bin/pocket-tts` (Kyutai Pocket TTS v4.0.1)
- `models/pocket-tts/english_2026-10_wer_rl.yaml` and `models/pocket-tts/voices/{michael,eve}.safetensors`
- `models/silero_vad.onnx` (Silero VAD v6.3)
- `models/smart-turn-v3.2-cpu.onnx` (Smart Turn v3.2)
- `models/moonshine-v2-small/` (`quantized_26_11_07`), `models/parakeet-tdt-0.6b-v2-int8/`, or `models/cohere-transcribe-2.0-nano-int8/` (only for local STT presets)
- `models/hf-pocket-tts/` (ungated Kyutai Pocket TTS weights)
- Optional: `bin/ptts`, `models/phonon-31m-en/model.q8.gguf`, and `models/phonon-voices/{Easton,Zoey}.safetensors` (Apache-2.0, AVX2+FMA only)

See [THIRD_PARTY_NOTICES.md](./THIRD_PARTY_NOTICES.md) for license terms, including Kyutai and NVIDIA CC-BY-4.0 attribution.

## Verification

```sh
cargo fmt --check
cargo clippy --locked --all-targets -- -D warnings
cargo clippy --locked --no-default-features --all-targets -- -D warnings
cargo test --locked
cargo test --locked --no-default-features
```

The offline T3 Code v2 and speech simulator lives in `tests/harness/` (`sim_server.py`, `scenarios.json`, `t3-sim`). Repository agents can run the full verification checklist via [.cursor/skills/verify-pace/SKILL.md](./.cursor/skills/verify-pace/SKILL.md).

## Releases and verification

Pushing a semver tag matching `Cargo.toml` (for example `git tag v0.4.0 && git push origin v0.4.0`) triggers [.github/workflows/release.yml](./.github/workflows/release.yml). It runs the full verification suite, builds bundled Linux (`x86_64`, `aarch64`) and macOS (`aarch64`) binaries, smoke-tests each native binary, generates `SHA256SUMS.txt`, signs every archive with GitHub Artifact Attestations (keyless Sigstore SLSA build provenance), publishes the GitHub Release, and publishes `pace-voice` to crates.io when Trusted Publishing or `CARGO_REGISTRY_TOKEN` is configured.

Verify downloaded release archives before extracting:

```sh
sha256sum -c SHA256SUMS.txt
gh attestation verify pace-<target>.tar.xz -R Chaitanya045/pace
```

## License

MIT. See [LICENSE](./LICENSE).
