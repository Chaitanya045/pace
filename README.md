# PACE

PACE (Pocket Agent Control Engine) is a single-binary Rust voice bridge for T3 Code v2. Keep your phone locked in a pocket with Bluetooth earbuds over Discord Voice DAVE E2EE or SIP/RTP over Tailscale to talk to one `PACE Voice` coordinator thread in T3 Code.

PACE v0.4.0 removes the custom LLM brain and extra LLM API keys. T3 Code's coordinator thread runs all reasoning and cross-project orchestration, and the full conversation stays visible in the T3 Code UI.

## What changed in v0.4.0

- Single-coordinator-thread T3 Code v2 bridge (`T3CoordinatorBackend`) over `@effect/rpc` WebSocket with ticket auth, strict 1-to-1 `Ack` framing, and `ConversationBackend` isolation.
- Zero custom LLM brain and zero extra LLM API keys. The `PACE Voice` thread uses T3 Code's own orchestration tools (`t3_thread_list`, `t3_thread_search`, `t3_thread_read`, `t3_thread_send`, `t3_thread_launch`, `t3_thread_interrupt`, and `t3_pending_request`).
- Four-step idempotent coordinator binding (`--thread-id`, `~/.config/pace/coordinator-state.json`, active `PACE Voice` title lookup, or deterministic `orchestration.launchThread` with `reuseExistingThread: true`) plus a seeded voice skill at `~/.local/share/pace/voice-coordinator/AGENTS.md`.
- Stream filtering (`ThreadStreamFilter`) with UTF-16 offset validation that blocks `plan`, `reasoning`, and `proposed_plan` from speech output and suppresses stale deltas on barge-in.
- Five speech presets covering local ONNX and Pocket TTS, local Phonon 31M Q8, hybrid Deepgram STT, featherweight cloud speech, and T3 `audio.cpp`.
- Two-mode `ApprovalPolicy` (`notify-only` default, opt-in `voice-strict`) with `orchestration.getThreadProjection` command hydration and automatic `notify-only` downgrade for commands over 160 characters.
- Configurable `AckPolicy` (`none` default so the coordinator agent narrates what it is doing directly, plus opt-in `earcon` and `reflex-ack`).

## Quickstart

Install PACE on Linux `x86_64`, Linux `aarch64`, or macOS Apple Silicon.

```sh
cargo binstall pace-voice
# Or build from source with Discord Voice DAVE enabled (requires cmake and a C compiler, or libopus-dev):
cargo build --release --features discord-dave-bundled-opus
```

Run the 4-step interactive setup wizard. It configures Discord Voice or SIP over Tailscale, selects one of the 5 speech presets, seeds `~/.local/share/pace/voice-coordinator/AGENTS.md`, downloads SHA-256-verified speech assets into `~/.local/share/pace`, and runs local smoke checks.

```sh
pace setup
```

Connect to your local T3 Code server by issuing a scoped orchestration token and registering the coordinator workspace if `pace setup` could not reach the `t3` CLI.

```sh
export PACE_T3_TOKEN="$(t3 auth session issue --scope orchestration:read --scope orchestration:operate --ttl 30d --label pace-voice --token-only)"
t3 project add --title "PACE Voice" ~/.local/share/pace/voice-coordinator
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
         OR Cloud (Deepgram Nova-3, Groq, OpenRouter, OpenCode Go, Mistral, OpenAI)
  - TTS: Local (Kyutai Pocket 100M wer_rl, Phonon 31M Q8, T3 audio.cpp)
         OR Cloud (Inworld TTS-2 Flash WS, Deepgram Aura-2 WS, OpenRouter, Fish, OpenAI)
  - Host safety: getThreadProjection approval hydration, 160-char voice cap,
                 negation-first classifier, acceptAlways and acceptForSession ban, owner allowlist
  - Proactive burst coalescer (zero coordinator dispatches) + AckPolicy (earcon, reflex-ack, none)
  v
T3 Code v2 server (:3773, @effect/rpc WebSocket)
  - One "PACE Voice" coordinator thread (visible in T3 Code UI)
  - Cross-project orchestration tools manage all worker threads across projects
```

## Speech presets

Every preset uses T3 Code's coordinator thread for reasoning, so zero LLM brain keys are needed. Choose a preset in `pace setup` or `pace init --preset <name>`.

| Preset | Alias | STT | TTS | Speech keys | Notes |
|---|---|---|---|---|---|
| `local-pocket` | `local` | Local `moonshine-v2-small` (`en`) | Local Pocket 100M `wer_rl` (`michael`) | 0 | Recommended default, 100% offline, `$0` |
| `local-phonon` | | Local `moonshine-v2-small` (`en`) | Local Phonon 31M Q8 (`Easton`) | 0 | Offline, AVX2+FMA `ptts` sidecar, `$0` |
| `hybrid-deepgram` | | Deepgram `nova-3` (`en-IN`) | Local Pocket 100M `wer_rl` (`michael`) | 1 | `DEEPGRAM_API_KEY`, accent-tuned STT |
| `featherweight-cloud` | `cloud` | Deepgram `nova-3` (`en-IN`) | Inworld `inworld-tts-2-flash` WS (`Dennis`) | 2 | `DEEPGRAM_API_KEY` + `INWORLD_API_KEY`, ~75 MB RAM |
| `t3-audio-cpp` | | T3 Code `/api/voice` local STT | T3 Code `/api/voice` local TTS | 0 | Reuses T3 Code's built-in `audio.cpp` endpoints |

Starter examples for all 5 presets live in `configs/`.

## Coordinator thread binding

PACE binds to one active `"PACE Voice"` coordinator thread on startup and reconnects to the same thread across restarts without spawning orphans. Resolution follows 4 steps in order.

1. Explicit override via `--thread-id`, `PACE_COORDINATOR_THREAD_ID`, or `coordinator.thread_id`. Startup fails closed if that thread is not active.
2. Persisted binding in `~/.config/pace/coordinator-state.json` (override with `coordinator.state_file`), verified against both `server_url` and the active T3 shell snapshot.
3. Most recently updated active thread titled `PACE Voice` (or `coordinator.title`) in the target project. Select a project with `--project` or `coordinator.project_id` using its ID, title, or workspace root.
4. Deterministic `orchestration.launchThread` with `threadId: "thr-pace-voice-<projectId>"`, `reuseExistingThread: true`, and the voice skill from `configs/coordinator-agents.md` as the initial message.

`pace setup` writes the voice skill to `~/.local/share/pace/voice-coordinator/AGENTS.md` and registers that directory as the `PACE Voice` project when the `t3` CLI is available. By default, PACE launches the coordinator thread with a fast, low-reasoning model selection (`antigravity` / `gemini-4-neon` with `thought_level: "low"`), which you can override via `coordinator.model_selection`.

## Approval and acknowledgment policies

### Approval policy (`approval_policy`)

Real T3 Code shell events omit command details on pending runtime requests. When a worker thread requests command approval, PACE calls `orchestration.getThreadProjection` to hydrate the exact `requestId` prompt before announcing anything aloud.

- `notify-only` (default): PACE speaks the hydrated command aloud, posts Discord `Approve Once` and `Decline` buttons in the companion channel, and refuses spoken approval locally without sending a wire decision. Approve or decline from Discord buttons or the T3 Code UI.
- `voice-strict` (opt-in via `--approval-policy voice-strict` or config): Allows spoken `approve once` (sends `decision: "accept"`) or `decline` (sends `decision: "decline"`) for the exact FIFO `requestId`. Any command longer than 160 characters or missing a hydrated prompt automatically downgrades to `notify-only`.

The host-side classifier intercepts approval utterances before the coordinator thread sees them. It rejects filler (`yeah`, `okay`, `uh-huh`), rejects mixed filler (`yeah approve once`), bans `acceptAlways`, `accept_always`, `acceptForSession`, and `accept_for_session` in both the classifier and the wire validator, and gives negation (`don't`, `do not`, `never`, `no`, `cancel`, `decline`) strict precedence over `approve once`. Normal follow-up questions pass through to the coordinator.

### Acknowledgment policy (`ack_policy`)

- `none` (default): No canned chime or filler. The coordinator thread itself emits a brief, specific spoken sentence describing what it is doing before calling tools, and PACE flushes that sentence to TTS immediately.
- `earcon` (opt-in via `--ack-policy earcon` or config): Plays a cached 90 ms warm earcon if the coordinator stays silent for 350 ms after turn commit.
- `reflex-ack` (opt-in via `--ack-policy reflex-ack` or config): Speaks a short local acknowledgment immediately for substantive requests, prepends `[Already told user: "..."]` to the coordinator turn, and suppresses coordinator `commentary` deltas so you do not hear duplicate progress cues. Skips greetings, stop words, pending approvals, and barge-in pivots.

## Safety rules

- Spoken output strips raw internal IDs (`thr-`, `proj-`, `req-`) and UUIDs.
- `ThreadStreamFilter` drops `plan`, `reasoning`, and `proposed_plan` items so internal chain-of-thought is never spoken aloud.
- Discord Voice maps each SSRC to a Discord user ID and drops audio packets, slash commands, and button clicks from anyone outside `discord.allowed_user_ids`.
- Secret files are written atomically with Unix `0600` permissions (`mode & 0o077 == 0`). Environment variables override `secrets_file`, which overrides inline config fields.
- Deepgram STT requests always send `mip_opt_out=true`.
- Proactive worker completions and failures coalesce locally (`coalesce_ms`, default `2500 ms`) with zero coordinator dispatches, exclude the coordinator thread itself, and attach `[Recent voice notices: "..."]` to your next turn.

## Useful commands

```sh
pace setup [--non-interactive] [--transport discord|sip] [--preset <name>] [--skip-download]
pace init --preset <name> --path pace.json [--force]
pace doctor --config ~/.config/pace/pace.json --json
pace sip-selftest
pace start --config ~/.config/pace/pace.json [--transport discord|sip] [--thread-id <id>] [--project <id-or-title>] [--approval-policy notify-only|voice-strict] [--ack-policy earcon|reflex-ack|none]
pace repl [--config ~/.config/pace/pace.json] [--sim-port 18770] [--thread-id <id>] [--project <id-or-title>] [--approval-policy notify-only|voice-strict]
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

## License

MIT. See [LICENSE](./LICENSE).
