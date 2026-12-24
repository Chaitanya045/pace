# Local and cloud speech walk

PACE runs Silero VAD v6 and calibrated 2-tier Smart Turn v3.2 (`240 ms` probe, `600 ms` fast commit at `p >= 0.96`, `1450 ms` walking hold) locally in-process while letting users mix STT, TTS, and brain independently across local ONNX engines (`moonshine-v2-small` default, `parakeet-v2` with `TurboBiasTrie`, `cohere-nano`, `moonshine-tiny`), local Kyutai Pocket TTS 100M `english_2026-10_wer_rl` (`michael` / `eve`, `MALLOC_ARENA_MAX=2`), optional AVX2+FMA-gated Gradium Phonon 31M Q8 (`Easton` / `Zoey`), hybrid cloud/local stacks (OpenCode Go, OpenRouter, Groq, Deepgram Nova-3), full cloud, persistent call-scoped Gemini Live WS with `ApprovalEgressHold`, and T3 `audio.cpp`.

## Sub-features

- `speech-local` runs local ONNX INT8 STT (`moonshine-v2-small` under `--speech-mode local`, or `parakeet-v2`/`cohere-nano`/`moonshine-tiny` via config) and supervised Kyutai Pocket TTS 100M `wer_rl` at `$0`.
- `speech-hybrid-groq-and-opencode-go` routes cloud brain and optional cloud STT through `/cloud-sim/groq/*` (USD > 0), `/cloud-sim/openrouter/*` (exact `usage.cost`), or `/cloud-sim/opencode-go/*` (subscription-covered USD = 0) while keeping Pocket TTS local.
- `speech-cloud-and-gemini-live` exercises full cloud (`configs/cloud.example.json`: Deepgram Nova-3 + Aura-2 + OpenRouter) and persistent 1-WS Gemini Live `BidiGenerateContent` native audio bypass (`configs/gemini-live.example.json`, `simulated_cloud: true`).
- `speech-pause-and-barge-in` survives the `1.10 s` mid-sentence pause in `s2_pause_mid_sentence.wav` and uses Duck-and-Verify barge-in (`180 ms` duck, `300 ms` hard stop with `played_ms` truncation, `700 ms` resume) on `s5_barge_in.wav`.
- `speech-t3-audio-cpp-and-cpu-fallback` exercises 30-bit LE framing and single-slot queuing on `/api/voice/*` (`--speech-backend t3`), and reports honest build-time CPU fallback on `--device cuda`.

## How to get to it (user POV)

- Pass any preset JSON in `configs/`: `featherweight-cloud.example.json`, `hybrid-openrouter.example.json`, `hybrid-opencode-go.example.json`, `local-phonon.example.json`, `local-pocket.example.json`, `gemini-live.example.json`, `local.example.json`, `local-smart.example.json`, `hybrid.example.json`, `hybrid-deepgram.example.json`, `cloud.example.json`, or `t3-audio-cpp.example.json`.
- Override modes on `pace sim` with `--speech-mode`, `--brain-mode`, `--speech-backend t3`, `--device`, `--cloud-base-url`, `--coalesce-ms`, or asset-dir flags.

## Driving it with control-pace

Preconditions:

- Simulator is healthy via `control-pace.sh launch --run-id dev1 --port 18790 --proof-dir /tmp/pace-verify-proof` and `control-pace.sh doctor --run-id dev1 --assets-dir "$PACE_ASSETS_DIR"`.
- Assets resolve via `PACE_ASSETS_DIR` (or `PACE_MODELS_DIR`, `PACE_BIN_DIR`, `PACE_LIB_DIR`), `./models/silero_vad.onnx`, or XDG `~/.local/share/pace`; `PACE_FIXTURES_DIR` points at `s1_multi_intent.wav` through `s5_barge_in.wav`.

- **Local walk.** Run `.cursor/skills/verify-pace/scripts/control-pace.sh cli -- sim --sim-port 18790 --speech-mode local --brain-mode local --out /tmp/pace-verify-proof/sim-local.json`. Verify `simulated_cloud: false`, `speech_mode: "local"`, `speech_backend_used: "silero-v6+smart-turn-v3.2+moonshine-v2-small-int8+pocket-tts-v4-100m-wer-rl-q8"`, `brain_backend_used: "local-deterministic-router"`, `measured_sim_cloud_run_usd: 0`, `device_actual: "cpu"`, `device_fallback_reason: null`.
- **Hybrid OpenCode Go walk.** Run `.cursor/skills/verify-pace/scripts/control-pace.sh cli -- sim --sim-port 18790 --config configs/hybrid-opencode-go.example.json --out /tmp/pace-verify-proof/sim-hybrid-opencode-go.json`. Verify `simulated_cloud: true`, `brain_backend_used: "cloud-opencode-go"`, and `measured_sim_cloud_run_usd: 0`.
- **Full Cloud walk.** Run `.cursor/skills/verify-pace/scripts/control-pace.sh cli -- sim --sim-port 18790 --config configs/cloud.example.json --out /tmp/pace-verify-proof/sim-cloud.json`. Verify `simulated_cloud: true`, `speech_mode: "cloud"`, `brain_backend_used: "cloud-openrouter"`, and `measured_sim_cloud_run_usd > 0`.
- **Gemini Live persistent WS walk.** Run `.cursor/skills/verify-pace/scripts/control-pace.sh cli -- sim --sim-port 18790 --config configs/gemini-live.example.json --out /tmp/pace-verify-proof/sim-gemini-live.json`. Verify `simulated_cloud: true` and `brain_backend_used: "cloud-gemini-live"`.
- **Common assertions on all JSON outputs.** Exit code is `0`, `errors` is `[]`, all six `checks.*` are `true`, `opencode_backend_ok` is `true`, `transport_ready.sip` is `true`, `transport_ready.discord_dave` is `true`, `scenarios.s5.barge_in_cutoff_ms < 500`, and every `tts_audio_bytes > 44`.

## Gotchas

- **Verified-unreachable live provider paths:** `sim_server.py` stands in for all `/cloud-sim/*` routes (`/groq/chat`, `/groq/stt`, `/opencode-go/stt`, `/opencode-go/chat`, `/openrouter/chat/completions`, `/openrouter/audio/transcriptions`, `/openrouter/audio/speech`, `/deepgram-stt`, `/deepgram-tts`, `/openai-tts`, `/gemini-live`) and `/api/voice/*`. Live `DeepgramFluxClient` and `DeepgramNova3WsClient` are loopback-unit-tested client adapters in `src/speech/cloud.rs` and are not yet switched into `run_voice_pipeline`.
- Omitted CLI flags preserve `--config` modes, while `--speech-mode local` overrides `stt.provider` to `"moonshine-v2-small"`.
- The current `ort` `load-dynamic` build enables only `CPUExecutionProvider`, so any non-`"cpu"` `--device` value falls back to `"cpu"` regardless of host GPU hardware.
