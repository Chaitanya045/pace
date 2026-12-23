# PACE

PACE (Pocket Agent Control Engine) is a single-binary Rust voice coordinator for coding agents. It keeps your phone locked in a pocket with Bluetooth earbuds, lets you check threads, launch worktree tasks, send follow-ups, and approve pending commands safely while walking.

## Architecture

- Core binary (`pace`, crate `pace-voice`) runs in Rust with zero Python runtime dependency.
- Voice activity and turn detection run in-process through ONNX Runtime (`libonnxruntime.so`) using Silero VAD v6 (512-sample FIFO ring buffer) and two-stage Smart Turn v3.2 (`300 ms` probe, `600 ms` fast commit, `1500 ms` walking hold) with `210 ms` pre-roll and `360 ms` post-roll padding.
- Speech-to-text, text-to-speech, and brain modes switch independently between `local` and `cloud` in JSON config or CLI flags.
- Local speech uses Moonshine Tiny EN INT8 for STT and Kyutai Pocket TTS v4.0.1 (`english_18m_refl_2026-10`, quantized) under a crash-restarting supervisor for TTS.
- Optional T3 Code `audio.cpp` adapter (`--speech-backend t3`) speaks 30-bit LE binary framing with a single-slot busy lock queue.
- Agent backends implement one `AgentBackend` trait (`T3CodeDualBackend` over `/ws` RPC with version-matched `t3` CLI fallback, plus `OpenCodeBackend`).
- Mobile transport uses an embedded RFC 3261 SIP/RTP UA server (`PCMU/8000` only) with source CIDR allowlist, caller URI allowlist, and MD5 Digest Auth for free Linphone CallKit calling over Tailscale. Optional Discord DAVE support stays honestly disabled (`discord_dave_ready: false`) until real `songbird` and `davey` crates are compiled and verified.

## Safety rules

- Negation-first approval classifier rejects filler (`yeah`, `okay`, `uh-huh`), rejects `approve always` / `accept always`, and gives negation (`don't`, `do not`, `never`, `no`, `cancel`, `decline`) strict precedence over `approve once`.
- Three-layer `acceptAlways` ban blocks permanent approvals in the classifier, tool gate, and backend adapters.
- Cloud tool calls require dual agreement between the local classifier and the LLM before forwarding any approval decision.
- Secret files enforce Unix `0600` permissions (`mode & 0o077 == 0`). Environment variables (`GROQ_API_KEY`, `DEEPGRAM_API_KEY`, `OPENAI_API_KEY`, `FISH_API_KEY`, `GEMINI_API_KEY`, `PACE_T3_TOKEN`, `PACE_SIP_PASSWORD`) are checked first.
- Spoken responses strip internal IDs (`thr-`, `proj-`, `req-`) and UUIDs.

## Quickstart

Build the release binary.

```sh
cargo build --release
```

Generate a starter configuration (`local`, `hybrid`, `cloud`, or `t3-audio-cpp`).

```sh
./target/release/pace init --preset local --path pace.json
```

Inspect assets, configuration, secret presence, and optional T3 Code reachability.

```sh
./target/release/pace doctor --config pace.json --assets-dir /path/to/pace-assets --json
```

Run the hardened RFC 3261 SIP/RTP loopback self-test.

```sh
./target/release/pace sip-selftest
```

Start the SIP/RTP daemon over Tailscale (`PACE_SIP_PASSWORD` must be set).

```sh
export PACE_SIP_PASSWORD="replace-with-strong-password"
./target/release/pace start --config pace.json --transport sip
```

## Runtime assets (not in git)

Keep model weights and external binaries outside the repo and point to them with flags or env vars (`PACE_MODELS_DIR`, `PACE_BIN_DIR`, `PACE_LIB_DIR`, `PACE_ASSETS_DIR`).

- `lib/libonnxruntime.so`
- `bin/pocket-tts` (Kyutai Pocket TTS v4.0.1)
- `models/silero_vad.onnx`
- `models/smart-turn-v3.2-cpu.onnx`
- `models/moonshine-tiny-en-int8/`
- `models/hf-pocket-tts/`

See [THIRD_PARTY_NOTICES.md](./THIRD_PARTY_NOTICES.md) for license terms, including Kyutai Pocket TTS CC-BY-4.0 attribution.

## Independent local and cloud switching

Edit `configs/*.example.json` or pass `--speech-mode`, `--brain-mode`, and `--speech-backend` to `pace sim`.

- `configs/local.example.json` runs Silero, Smart Turn, Moonshine, Pocket TTS, and the deterministic router locally at `$0`.
- `configs/hybrid.example.json` keeps Pocket TTS local and routes STT/brain to cloud APIs (`Deepgram` and `Groq`).
- `configs/cloud.example.json` routes STT, TTS, and brain to production cloud endpoints (`api.deepgram.com`, `api.openai.com` or `api.fish.audio`, `api.groq.com`, or Gemini Live WS).
- `configs/t3-audio-cpp.example.json` reuses T3 Code's local `audio.cpp` speech endpoints.

## Measured Arena benchmarks (i5-8300H CPU, 4c/8t)

The Arena bakeoff selected Rust + Pocket TTS over Python and Node 24 candidates (25/30 rubric).

- Local E2E turn median (5 interleaved runs) measured `215.5 ms` (`208-244 ms` range), `114.7 ms` STT, `48.8 ms` Pocket TTS TTFA, `12.50%` WER (56 words), and `290 MB` deploy disk.
- Cloud and hybrid 30-minute walk costs are calculated estimates from Dec 2026 rate cards (`$0.00` local, `~$0.0036` hybrid Groq + local Pocket TTS, `~$0.034` full cloud cascaded, `~$0.064` Gemini Live VAD-gated).

## Verification harness

The offline simulator lives in `tests/harness/` (`sim_server.py`, `t3-sim`, `scenarios.json`). Generate or supply 16 kHz mono PCM16 WAV fixtures via `PACE_FIXTURES_DIR` and run `pace sim --sim-port 18770`.

Repository agents can drive verification end to end using [.cursor/skills/verify-pace/SKILL.md](./.cursor/skills/verify-pace/SKILL.md).

## License

MIT. See [LICENSE](./LICENSE).
