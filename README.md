# PACE

PACE (Pocket Agent Control Engine) is a single-binary Rust voice coordinator for coding agents. Keep your phone locked in a pocket with Bluetooth earbuds to check threads, launch worktree tasks, send follow-ups, and approve pending commands safely while walking.

## Quickstart

Install PACE (Linux `x86_64`, Linux `aarch64`, or macOS Apple Silicon).

```sh
cargo binstall pace-voice
# or build from source with Discord Voice DAVE enabled (requires cmake + C compiler or libopus-dev)
cargo build --release --features discord-dave-bundled-opus
```

Run the interactive setup wizard. It asks for your transport, speech and brain preset, and keys, probes local coding agents, downloads only the runtime assets your preset needs with SHA-256 verification into `~/.local/share/pace`, and runs live smoke checks.

```sh
pace setup
```

Start PACE and join your voice channel on Discord (or call over Tailscale with Linphone for SIP mode).

```sh
pace start --config ~/.config/pace/pace.json
```

## Architecture

```text
Phone in pocket (Bluetooth earbuds)
  |  Discord Voice DAVE E2EE (48 kHz Opus + Krisp)   OR   Linphone SIP/RTP over Tailscale
  v
PACE single binary (Rust)
  - Silero VAD v6.3 + Smart Turn v3.2 (in-process ONNX Runtime, zero Python)
  - Dynamic thread and project vocabulary biasing
  - STT: Local (Parakeet TDT v2, Cohere Nano, Moonshine Tiny) OR Cloud (OpenCode Go, Groq, Deepgram Nova-3, Mistral)
  - Brain: Local (deterministic router, Ollama, llama-server) OR Cloud (OpenCode Go, Groq, Gemini Live)
  - TTS: Local (Kyutai Pocket TTS v4.0.1, ~50 ms TTFA) OR Cloud (Deepgram Aura-2, Inworld, Fish Audio)
  - Safety: negation-first approval classifier, three-layer acceptAlways ban, owner allowlist
  v
Coding agents: T3 Code (:3773) and OpenCode (:4096)
```

## Transports

- **Discord Voice DAVE E2EE (default).** Runs on both Android and iOS at `$0` with built-in Krisp noise cancellation, 48 kHz Opus FEC, zero Tailscale or firewall rules, auto-join when the allowlisted owner enters a voice channel, `/join`, `/leave`, and `/status` slash commands, and companion text cards with `Approve Once` and `Decline` buttons. Uses only non-privileged intents (`GUILDS` and `GUILD_VOICE_STATES`, bitmask `129`).
- **RFC 3261 SIP/RTP over Tailscale (secondary).** Uses `PCMU/8000` with source CIDR allowlist, caller URI allowlist, and MD5 Digest Auth for self-hosted Linphone CallKit calling. Compile without Discord using `--no-default-features`.

## Speech and brain presets

Every layer (`speech.stt.mode`, `brain.mode`, and `speech.tts.mode`) switches independently between `local` and `cloud`.

| Preset | STT | Brain | TTS | Keys | Paid 30-min walk | Free-tier limit |
|---|---|---|---|---:|---|---|
| `hybrid-opencode-go` | OpenCode Go `mimo-v2.6-flash` audio input | OpenCode Go `glm-5.3-flash` | Local Pocket TTS v4 | 1 (`OPENCODE_API_KEY`) | Included in Go | Subscription allowance |
| `hybrid-groq` | Groq `whisper-large-v3-turbo` | Groq `openai/gpt-oss-20b` | Local Pocket TTS v4 | 1 (`GROQ_API_KEY`) | ~$0.0095 (inferred) | 3 walks/day (100 RPD) |
| `hybrid-deepgram` | Deepgram `nova-3` (`en-IN`, `keyterm`, `mip_opt_out=true`) | Groq `openai/gpt-oss-20b` | Local Pocket TTS v4 | 2 | ~$0.0367 (inferred) | $200 credit = 6,557 walks |
| `local-lightweight` | Parakeet TDT 0.6B v2 INT8 (TurboBias) | Deterministic router (`list_threads` + phonetic match) | Local Pocket TTS v4 | 0 | $0.00 (measured) | Unlimited offline |
| `local-smart` | Parakeet TDT 0.6B v2 INT8 or Cohere Nano INT8 | Ollama `qwen3:1.7b` (`think: false`) or `llama-server` `qwen3-4b-instruct-2507` | Local Pocket TTS v4 | 0 | $0.00 (measured) | Unlimited offline |
| `cloud` | Deepgram `nova-3` (`en-IN`, `mip_opt_out=true`) | Groq `openai/gpt-oss-20b` | Deepgram `aura-2-thalia-en` | 2 | ~$0.172 (inferred) | $200 credit = 1,208 walks |

The local ONNX exports pin post-December-23-2026 commits (`13288b3` for Parakeet v2 and `f9ea586` for Cohere Nano) that fix INT8 accuracy on x86 CPUs without AVX-512 VNNI.

## Safety rules

- Negation-first approval classifier rejects filler (`yeah`, `okay`, `uh-huh`), rejects `approve always` / `accept always`, and gives negation (`don't`, `do not`, `never`, `no`, `cancel`, `decline`) strict precedence over `approve once`.
- Three-layer `acceptAlways` ban blocks permanent approvals in the classifier, tool gate, and backend adapters.
- Cloud tool calls require dual agreement between the local classifier and the LLM before forwarding any approval decision.
- Discord Voice maps each SSRC to a Discord user ID and drops packets, slash commands, and button clicks from anyone outside `discord.allowed_user_ids`.
- Secret files are created atomically with Unix `0600` permissions (`mode & 0o077 == 0`). Environment variables are checked first.
- Deepgram requests always pass `mip_opt_out=true`.
- Spoken responses strip internal IDs (`thr-`, `proj-`, `req-`) and UUIDs.

## Useful commands

```sh
pace setup [--non-interactive] [--transport discord|sip] [--preset <name>] [--skip-download]
pace init --preset <local|local-smart|hybrid|hybrid-opencode-go|hybrid-deepgram|cloud|t3-audio-cpp> --path pace.json
pace doctor --config ~/.config/pace/pace.json --json
pace sip-selftest
pace start --config ~/.config/pace/pace.json
pace repl --sim-port 18770
```

## Runtime assets (not in git)

`pace setup` downloads assets into `${XDG_DATA_HOME:-~/.local/share}/pace/`. Override locations with `--assets-dir`, `--models-dir`, `--bin-dir`, `--lib-dir`, or `PACE_*_DIR` environment variables.

- `lib/libonnxruntime.so` (or `.dylib` on macOS, ONNX Runtime v1.24.1)
- `bin/pocket-tts` (Kyutai Pocket TTS v4.0.1)
- `models/silero_vad.onnx` (Silero VAD v6.3)
- `models/smart-turn-v3.2-cpu.onnx` (Smart Turn v3.2)
- `models/parakeet-tdt-0.6b-v2-int8/` or `models/cohere-transcribe-2.0-nano-int8/` (only for local STT presets)
- `models/hf-pocket-tts/` (ungated Kyutai Pocket TTS weights)

See [THIRD_PARTY_NOTICES.md](./THIRD_PARTY_NOTICES.md) for license terms, including Kyutai and NVIDIA CC-BY-4.0 attribution.

## Verification

```sh
cargo fmt --check
cargo clippy --locked --all-targets -- -D warnings
cargo clippy --locked --no-default-features --all-targets -- -D warnings
cargo test --locked
cargo test --locked --no-default-features
```

The offline simulator lives in `tests/harness/` (`sim_server.py`, `t3-sim`, `scenarios.json`). Repository agents can run the full verification checklist via [.cursor/skills/verify-pace/SKILL.md](./.cursor/skills/verify-pace/SKILL.md).

## License

MIT. See [LICENSE](./LICENSE).
