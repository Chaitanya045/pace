# PACE

PACE (Pocket Agent Control Engine) is a single-binary Rust voice coordinator for coding agents. Keep your phone locked in a pocket with Bluetooth earbuds to check threads, launch worktree tasks, send follow-ups, and approve pending commands safely while walking.

## What changed in v0.3.0

- True streaming audio pipeline (`CancelAwarePcmPipe` + Songbird `RawAdapter` at native 48 kHz and 24 kHz) with cancel-aware backpressure so fast TTS never drops unplayed audio.
- Non-blocking real-time VAD loop with calibrated 2-tier Smart Turn v3.2 timing (`240 ms` probe, `600 ms` fast commit at `p >= 0.96`, `1450 ms` walking hold) and Duck-and-Verify barge-in (`180 ms` duck to 12%, `300 ms` hard stop with `played_ms` history truncation, `700 ms` resume).
- Asymmetric `SmartClauseChunker`, `LocalPhonetic` and `CloudSmart` developer-term normalizers, and cached `90 ms` warm acknowledgment earcon during slower read tools.
- Pure-Rust `MoonshineV2StreamingStt` (`quantized_26_11_07`, MIT, prefix-trie keyterm biasing) plus Kyutai Pocket TTS 100M `english_2026-10_wer_rl` (`michael` / `eve`) with `MALLOC_ARENA_MAX=2` and a 10-minute idle reaper.
- Optional external AVX2+FMA-gated Gradium Phonon 31M Q8 (`ptts`) sidecar with Apache-2.0 voices (`Easton`, `Zoey`).
- Streaming SSE `VoiceBrain` with immutable 6-turn tool memory, model-aware OpenRouter reasoning policy, sticky KV prompt caching, `deepseek-v4.1-flash-fast` OpenCode Go default, `deepseek/deepseek-v4.1-flash-1214` OpenRouter default, and abort-on-truncation (`finish_reason == "length"`).
- Deepgram Flux WS (`Configure`, `KeepAlive`) and Nova-3 WS (`en-IN`, `mip_opt_out=true`) loopback-tested client adapters, Deepgram Aura-2 48 kHz WS and Inworld 24 kHz WS TTS, OpenRouter `/audio/transcriptions` and `/audio/speech`, and persistent call-scoped Gemini Live WS with `ApprovalEgressHold`.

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
MALLOC_ARENA_MAX=2 pace start --config ~/.config/pace/pace.json
```

## Architecture

```text
Phone in pocket (Bluetooth earbuds)
  |  Discord Voice DAVE E2EE (48 kHz Opus + Krisp)   OR   Linphone SIP/RTP over Tailscale
  v
PACE single binary (Rust)
  - Non-blocking Silero VAD v6.3 + 3-tier Smart Turn v3.2 + Duck-and-Verify barge-in
  - SmartClauseChunker + LocalPhonetic / CloudSmart developer-term normalizer
  - CancelAwarePcmPipe (native 48 kHz Aura-2 or 24 kHz Pocket/Phonon/Inworld/OpenRouter)
  - STT: Local (Moonshine v2 Small, Parakeet TDT v2, Cohere Nano, Moonshine Tiny)
         OR Cloud (Deepgram Flux/Nova-3 WS, Groq Whisper, OpenRouter, OpenCode Go, Mistral)
  - Brain: Local (deterministic router, Ollama, llama-server)
           OR Cloud (OpenCode Go SSE, OpenRouter latency-sorted SSE, Groq, persistent Gemini Live WS)
  - TTS: Local (Kyutai Pocket 100M wer_rl, optional Phonon 31M Q8)
         OR Cloud (Deepgram Aura-2 48 kHz WS, Inworld 24 kHz WS, OpenRouter /audio/speech, Fish)
  - Safety: negation-first approval classifier, case-insensitive acceptAlways/accept_always ban,
            truncated tool-call abort, ApprovalEgressHold, owner allowlist
  v
Coding agents: T3 Code (:3773) and OpenCode (:4096)
```

## Speech and brain presets

Every layer (`speech.stt.mode`, `brain.mode`, and `speech.tts.mode`) switches independently between `local` and `cloud`. Local LLM RAM defaults to `0 MB`.

| Preset | STT | Brain | TTS | Keys | Notes |
|---|---|---|---|---|---|
| `featherweight-cloud` | Deepgram `nova-3` (`en-IN`) | OpenRouter `deepseek/deepseek-v4.1-flash-1214` (ZDR) | Inworld `inworld-tts-2-flash` WS | 3 | ~75 MB RAM, `<800 ms` simulated E2E |
| `hybrid-openrouter` | OpenRouter Whisper Turbo | OpenRouter `deepseek/deepseek-v4.1-flash-1214` (ZDR) | OpenRouter `/audio/speech` | 1 | Single API key, ~76 MB RAM |
| `hybrid-opencode-go` | Local `moonshine-v2-small` | OpenCode Go `deepseek-v4.1-flash-fast` | Local Pocket 100M `wer_rl` (`michael`) | 1 | Uses Go subscription allowance, `MALLOC_ARENA_MAX=2` |
| `local-phonon` | Local `moonshine-v2-small` | OpenRouter `deepseek/deepseek-v4.1-flash-1214` (ZDR) | Local Phonon 31M Q8 (`Easton`) | 1 | AVX2+FMA sidecar, ~$0.0009/walk |
| `local-pocket` | Local `moonshine-v2-small` | Deterministic router | Local Pocket 100M `wer_rl` (`michael`) | 0 | 100% offline, `$0.00` |
| `gemini-live` | Gemini Live native audio | Gemini Live `models/gemini-live-1` (1 WS) | Gemini Live native audio | 1 | ~81 MB RAM, `ApprovalEgressHold` |
| `hybrid-groq` | Groq `whisper-large-v3-turbo` | Groq `openai/gpt-oss-20b` | Local Pocket 100M `wer_rl` (`michael`) | 1 | Free-tier friendly |
| `hybrid-deepgram` | Deepgram `nova-3` (`en-IN`) | Groq `openai/gpt-oss-20b` | Local Pocket 100M `wer_rl` (`michael`) | 2 | Accent-tuned STT |
| `local-lightweight` | Parakeet TDT 0.6B v2 INT8 | Deterministic router | Local Pocket 100M `wer_rl` (`michael`) | 0 | Alias `local`, 100% offline |
| `local-smart` | Parakeet TDT 0.6B v2 INT8 | Ollama `qwen3:1.7b` | Local Pocket 100M `wer_rl` (`michael`) | 0 | Optional local LLM |
| `cloud` | Deepgram `nova-3` (`en-IN`) | OpenRouter `deepseek/deepseek-v4.1-flash-1214` (ZDR) | Deepgram Aura-2 48 kHz WS | 2 | Zero resampling for Discord Opus |

## Safety rules

- Negation-first approval classifier rejects filler (`yeah`, `okay`, `uh-huh`), rejects `approve always` / `accept always`, and gives negation (`don't`, `do not`, `never`, `no`, `cancel`, `decline`) strict precedence over `approve once`.
- Case-insensitive `acceptAlways` and `accept_always` ban blocks permanent approvals in the classifier, tool gate, egress hold, and backend adapters.
- Cloud tool calls require dual agreement between the local classifier and the LLM before forwarding any approval decision.
- Truncated SSE tool calls (`finish_reason == "length"`) and unparseable JSON arguments abort cleanly with zero RPC dispatch.
- Discord Voice maps each SSRC to a Discord user ID and drops packets, slash commands, and button clicks from anyone outside `discord.allowed_user_ids`.
- Secret files are created atomically with Unix `0600` permissions (`mode & 0o077 == 0`). Environment variables are checked first.
- Deepgram requests always pass `mip_opt_out=true`.
- Spoken responses strip internal IDs (`thr-`, `proj-`, `req-`) and UUIDs.

## Useful commands

```sh
pace setup [--non-interactive] [--transport discord|sip] [--preset <name>] [--skip-download]
pace init --preset <name> --path pace.json
pace doctor --config ~/.config/pace/pace.json --json
pace sip-selftest
pace start --config ~/.config/pace/pace.json
pace repl --sim-port 18770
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

The offline simulator lives in `tests/harness/` (`sim_server.py`, `t3-sim`, `scenarios.json`). Repository agents can run the full verification checklist via [.cursor/skills/verify-pace/SKILL.md](./.cursor/skills/verify-pace/SKILL.md).

## License

MIT. See [LICENSE](./LICENSE).
