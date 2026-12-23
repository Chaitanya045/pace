# Local and cloud speech walk

PACE runs Silero VAD v6 and two-stage Smart Turn v3.2 locally in-process while letting users mix STT, TTS, and brain independently across local ONNX engines (`parakeet-v2` with `TurboBiasTrie`, `cohere-nano`, `moonshine-tiny`), local Kyutai Pocket TTS v4.0.1, hybrid cloud/local stacks (Groq, Deepgram Nova-3, OpenCode Go), full cloud, Gemini Live native-audio bypass, and T3 `audio.cpp`.

## Sub-features

- `speech-local` runs local ONNX INT8 STT (`moonshine-tiny` under `--speech-mode local`, or `parakeet-v2`/`cohere-nano` via config) and supervised Kyutai Pocket TTS v4.0.1 at `$0`.
- `speech-hybrid-groq-and-opencode-go` routes cloud STT and brain through `/cloud-sim/groq/*` (USD > 0) or `/cloud-sim/opencode-go/*` (subscription-covered USD = 0) while keeping Pocket TTS local.
- `speech-cloud-and-gemini-live` exercises full cloud (`configs/cloud.example.json`: Deepgram Nova-3 + Aura-2 + Groq) and Gemini Live `BidiGenerateContent` native audio bypass (`simulated_cloud: true`).
- `speech-pause-and-barge-in` survives the `1.10 s` mid-sentence pause in `s2_pause_mid_sentence.wav` and cancels active TTS in under `500 ms` on `s5_barge_in.wav`.
- `speech-t3-audio-cpp-and-cpu-fallback` exercises 30-bit LE framing and single-slot queuing on `/api/voice/*` (`--speech-backend t3`), and reports honest build-time CPU fallback on `--device cuda`.

## How to get to it (user POV)

- Pass any preset JSON in `configs/`: `local.example.json`, `local-smart.example.json`, `hybrid.example.json`, `hybrid-deepgram.example.json`, `hybrid-opencode-go.example.json`, `cloud.example.json`, or `t3-audio-cpp.example.json`.
- Override modes on `pace sim` with `--speech-mode`, `--brain-mode`, `--speech-backend t3`, `--device`, `--cloud-base-url`, `--coalesce-ms`, or asset-dir flags.

## Driving it with control-pace

Preconditions:

- Simulator is healthy via `control-pace.sh launch --run-id dev1 --port 18790 --proof-dir /tmp/pace-verify-proof` and `control-pace.sh doctor --run-id dev1 --assets-dir "$PACE_ASSETS_DIR"`.
- Assets resolve via `PACE_ASSETS_DIR` (or `PACE_MODELS_DIR`, `PACE_BIN_DIR`, `PACE_LIB_DIR`), `./models/silero_vad.onnx`, or XDG `~/.local/share/pace`; `PACE_FIXTURES_DIR` points at `s1_multi_intent.wav` through `s5_barge_in.wav`.

- **Local walk.** Run `.cursor/skills/verify-pace/scripts/control-pace.sh cli -- sim --sim-port 18790 --speech-mode local --brain-mode local --out /tmp/pace-verify-proof/sim-local.json`. Verify `simulated_cloud: false`, `speech_mode: "local"`, `speech_backend_used: "silero-v6+smart-turn-v3.2+moonshine-tiny-int8+pocket"`, `brain_backend_used: "local-deterministic-router"`, `measured_sim_cloud_run_usd: 0`, `device_actual: "cpu"`, `device_fallback_reason: null`.
- **Hybrid Groq walk.** Run `.cursor/skills/verify-pace/scripts/control-pace.sh cli -- sim --sim-port 18790 --config configs/hybrid.example.json --out /tmp/pace-verify-proof/sim-hybrid-groq.json`. Verify `simulated_cloud: true`, `speech_mode: "hybrid"`, `brain_backend_used: "cloud-groq"`, and `measured_sim_cloud_run_usd > 0`.
- **Hybrid OpenCode Go walk.** Run `.cursor/skills/verify-pace/scripts/control-pace.sh cli -- sim --sim-port 18790 --config configs/hybrid-opencode-go.example.json --out /tmp/pace-verify-proof/sim-hybrid-opencode-go.json`. Verify `simulated_cloud: true`, `speech_mode: "hybrid"`, `brain_backend_used: "cloud-opencode-go"`, and `measured_sim_cloud_run_usd: 0`.
- **Full Cloud walk.** Run `.cursor/skills/verify-pace/scripts/control-pace.sh cli -- sim --sim-port 18790 --config configs/cloud.example.json --out /tmp/pace-verify-proof/sim-cloud.json`. Verify `simulated_cloud: true`, `speech_mode: "cloud"`, `speech_backend_used: "silero-v6+smart-turn-v3.2+cloud-deepgram+cloud-deepgram"`, and `measured_sim_cloud_run_usd > 0`.
- **T3 `audio.cpp` walk.** Run `.cursor/skills/verify-pace/scripts/control-pace.sh cli -- sim --sim-port 18790 --speech-backend t3 --out /tmp/pace-verify-proof/sim-t3-audio.json`. Verify `simulated_cloud: false`, `speech_mode: "t3-local"`, `t3_audio_cpp_queue.max_queue_depth >= 1`, and `t3_audio_cpp_queue.busy_retries: 0`.
- **Gemini Live sim walk.** Write a temp config with `"brain":{"mode":"cloud","provider":"gemini-live","model":"models/gemini-live-1"}` and run `.cursor/skills/verify-pace/scripts/control-pace.sh cli -- sim --sim-port 18790 --config <tmp> --out /tmp/pace-verify-proof/sim-gemini-live.json`. Verify `simulated_cloud: true` and `brain_backend_used: "cloud-gemini-live"`.
- **Honest CUDA fallback.** Run `.cursor/skills/verify-pace/scripts/control-pace.sh cli -- sim --sim-port 18790 --config configs/cloud.example.json --device cuda --out /tmp/pace-verify-proof/sim-cuda-fallback.json`. Verify `device_requested: "cuda"`, `device_actual: "cpu"`, and non-null `device_fallback_reason`.
- **Common assertions on all JSON outputs.** Exit code is `0`, `errors` is `[]`, all six `checks.*` are `true`, `opencode_backend_ok` is `true`, `transport_ready.sip` is `true`, `transport_ready.discord_dave` is `true`, `scenarios.s5.barge_in_cutoff_ms < 500`, and every `tts_audio_bytes > 44`.

## Gotchas

- **Verified-unreachable live provider paths:** `sim_server.py` stands in for all 8 `/cloud-sim/*` routes (`/groq/chat`, `/groq/stt`, `/opencode-go/stt`, `/opencode-go/chat`, `/deepgram-stt`, `/deepgram-tts`, `/openai-tts`, `/gemini-live`) and `/api/voice/*`. Live OpenCode Go, Groq, Deepgram, Inworld, Fish Audio, Mistral, Cerebras, OpenRouter, OpenAI, Gemini Live, local Ollama (`qwen3:1.7b`), `llama-server`, Parakeet/Cohere ONNX downloads, and live T3 `:3773` are not verified in offline simulator runs.
- Omitted CLI flags preserve `--config` modes, while `--speech-mode local` overrides `stt.provider` to `"moonshine"` even if `--config` selects `"parakeet-v2"`.
- The current `ort` `load-dynamic` build enables only `CPUExecutionProvider`, so any non-`"cpu"` `--device` value falls back to `"cpu"` regardless of host GPU hardware.
