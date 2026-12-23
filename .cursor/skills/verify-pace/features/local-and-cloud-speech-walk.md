# Local and cloud speech walk

PACE runs Silero VAD v6 and two-stage Smart Turn v3.2 locally in-process while letting users switch STT, TTS, and brain independently between `local`, `cloud`, and T3 `audio.cpp` backends.

## Sub-features

- `speech-local` runs Moonshine Tiny EN INT8 STT and supervised Kyutai Pocket TTS v4.0.1 locally at `$0`.
- `speech-pause-tolerance` survives the `1.10 s` mid-sentence walking pause in `s2_pause_mid_sentence.wav` with zero premature cutoffs.
- `speech-barge-in` cancels active TTS playout in under `500 ms` after Silero detects incoming speech.
- `speech-cloud-switch` switches STT/TTS/brain to cloud endpoints (`simulated_cloud: true` under `sim_server.py`) without altering CLI defaults in `--config`.
- `speech-t3-audio-cpp` exercises 30-bit LE framing and single-slot queuing against `/api/voice/*` when `--speech-backend t3` is selected.

## How to get to it (user POV)

- Pass a preset JSON via `pace sim --config configs/local.example.json` (or `hybrid`, `cloud`, `t3-audio-cpp`).
- Override modes explicitly with `--speech-mode`, `--brain-mode`, or `--speech-backend t3`.

## Driving it with control-pace

Preconditions:

- Simulator is healthy via `control-pace.sh launch --run-id dev1 --port 18790` and `control-pace.sh doctor --run-id dev1`.
- `PACE_MODELS_DIR`, `PACE_BIN_DIR`, `PACE_LIB_DIR`, and `PACE_FIXTURES_DIR` point to valid local assets.

- **Local walk run.** Run `.cursor/skills/verify-pace/scripts/control-pace.sh cli -- sim --sim-port 18790 --speech-mode local --brain-mode local --out /tmp/pace-verify-proof/sim-local.json`. Verify `simulated_cloud` is `false`, `errors` is empty, `checks` are all `true`, `device_actual` is `"cpu"`, and every scenario `tts_audio_bytes` exceeds `44`.
- **Cloud-sim walk run.** Run `.cursor/skills/verify-pace/scripts/control-pace.sh cli -- sim --sim-port 18790 --speech-mode cloud --brain-mode cloud --out /tmp/pace-verify-proof/sim-cloud.json`. Verify `simulated_cloud` is `true`, `measured_sim_cloud_run_usd` is greater than `0`, `errors` is empty, and all six `checks` are `true`.
- **T3 `audio.cpp` contract run.** Run `.cursor/skills/verify-pace/scripts/control-pace.sh cli -- sim --sim-port 18790 --speech-backend t3 --out /tmp/pace-verify-proof/sim-t3-audio.json`. Verify `speech_mode` is `"t3-local"`, `t3_audio_cpp_queue` is populated, and all six `checks` are `true`.
- **Honest CUDA fallback check.** Pass `--device cuda` on a CPU-only host and confirm `device_actual` reports `"cpu"` with a non-null `device_fallback_reason`.

## Gotchas

- `sim_server.py` cloud endpoints (`/cloud-sim/*`) are stand-ins. Live Deepgram, OpenAI, Fish Audio, Groq, and Gemini Live requests require real API keys and network access and remain unverified in offline runs.
- `sim_server.py` `/api/voice/*` stands in for T3 Code `0.1.17`/`:3773` because live `:3773` requires an authenticated session token.
- First local Pocket TTS run may take several seconds to warm up if model weights are cold on disk.
