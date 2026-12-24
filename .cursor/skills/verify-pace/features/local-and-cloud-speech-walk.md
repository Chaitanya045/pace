# Local and cloud speech walk

PACE runs Silero VAD v6.3 and calibrated 2-tier Smart Turn v3.2 (`240 ms` probe, `600 ms` fast commit at `p >= 0.96`, `1450 ms` walking hold) locally in-process while letting you mix STT and TTS independently across local ONNX engines (`moonshine-v2-small` default, `parakeet-v2`, `cohere-nano`, `moonshine-tiny`), local Kyutai Pocket TTS 100M `english_2026-10_wer_rl` (`michael` and `eve`, `MALLOC_ARENA_MAX=2`), optional AVX2+FMA-gated Gradium Phonon 31M Q8 (`Easton` and `Zoey`), hybrid Deepgram STT, featherweight cloud speech (Deepgram Nova-3 STT and Inworld TTS-2 Flash WS), and T3 `audio.cpp`. In `pace sim`, every speech preset routes turns to the single `PACE Voice` coordinator thread in T3 Code v2 with zero custom LLM brain (while `pace start` and `pace repl` route to any configured harness via `build_conversation_backend`).

## Sub-features

- `speech-local-pocket` runs local ONNX INT8 STT (`moonshine-v2-small` under `--speech-mode local` or `configs/local-pocket.example.json`) and supervised Kyutai Pocket TTS 100M `wer_rl` at `$0`.
- `speech-local-phonon` pairs local `moonshine-v2-small` STT with the optional AVX2+FMA Gradium Phonon 31M Q8 (`ptts`) TTS sidecar (`configs/local-phonon.example.json`) at `$0`.
- `speech-hybrid-and-cloud` routes cloud STT and optional cloud TTS through `/cloud-sim/openrouter/audio/transcriptions`, `/cloud-sim/deepgram-stt`, `/cloud-sim/inworld/tts/ws`, or `/cloud-sim/deepgram/v1/speak` (`configs/hybrid-openrouter.example.json`, `configs/hybrid-deepgram.example.json`, and `configs/featherweight-cloud.example.json`, `simulated_cloud: true`).
- `speech-pause-and-barge-in` survives the `1.10 s` mid-sentence pause in `s2_pause_mid_sentence.wav` and cuts off `CancelAwarePcmPipe` playout in under `25 ms` on `s5_barge_in.wav`.
- `speech-t3-audio-cpp-and-cpu-fallback` exercises 30-bit LE framing and single-slot queuing on `/api/voice/*` (`--speech-backend t3` or `configs/t3-audio-cpp.example.json`), and reports honest build-time CPU fallback on `--device cuda`.

## How to get to it (user POV)

- Pass any of the 6 preset configs in `configs/`: `local-pocket.example.json`, `local-phonon.example.json`, `hybrid-openrouter.example.json`, `hybrid-deepgram.example.json`, `featherweight-cloud.example.json`, or `t3-audio-cpp.example.json`.
- Override speech and policy flags on `pace sim` with `--speech-mode`, `--speech-backend t3`, `--approval-policy`, `--ack-policy`, `--device`, `--cloud-base-url`, `--coalesce-ms`, or asset-dir flags.

## Driving it with control-pace

Preconditions:

- Simulator is healthy via `control-pace.sh launch --run-id dev1 --port 18790 --proof-dir /tmp/pace-verify-proof` and `control-pace.sh doctor --run-id dev1 --assets-dir "$PACE_ASSETS_DIR"`.
- Assets resolve via `PACE_ASSETS_DIR` (or `PACE_MODELS_DIR`, `PACE_BIN_DIR`, `PACE_LIB_DIR`), `./models/silero_vad.onnx`, or XDG `~/.local/share/pace`, and `PACE_FIXTURES_DIR` points at `s1_multi_intent.wav` through `s5_barge_in.wav`.

- **Local Pocket walk.** Run `.cursor/skills/verify-pace/scripts/control-pace.sh cli -- sim --sim-port 18790 --speech-mode local --out /tmp/pace-verify-proof/sim-local.json`. Verify `version: "0.4.0"`, `simulated_cloud: false`, `speech_mode: "local"`, `speech_backend_used: "silero-v6+smart-turn-v3.2+moonshine-v2-small-streaming-int8+pocket"`, `coordinator_thread_id` is non-null, `measured_sim_cloud_run_usd: 0`, `device_actual: "cpu"`, and `device_fallback_reason: null`.
- **Hybrid OpenRouter walk.** Run `.cursor/skills/verify-pace/scripts/control-pace.sh cli -- sim --sim-port 18790 --config configs/hybrid-openrouter.example.json --out /tmp/pace-verify-proof/sim-hybrid-openrouter.json`. Verify `simulated_cloud: true`, `speech_mode: "hybrid"`, `speech_backend_used: "silero-v6+smart-turn-v3.2+cloud-openrouter+pocket-tts-v4-100m-wer-rl-q8"`, and `measured_sim_cloud_run_usd > 0` (accrued via `sim_server.py` aliasing `/cloud-sim/openrouter/audio/transcriptions` to `cloud_groq_stt`).
- **Hybrid Deepgram walk.** Run `.cursor/skills/verify-pace/scripts/control-pace.sh cli -- sim --sim-port 18790 --config configs/hybrid-deepgram.example.json --out /tmp/pace-verify-proof/sim-hybrid-deepgram.json`. Verify `simulated_cloud: true`, `speech_mode: "hybrid"`, `speech_backend_used: "silero-v6+smart-turn-v3.2+cloud-deepgram+pocket-tts-v4-100m-wer-rl-q8"`, and `measured_sim_cloud_run_usd > 0`.
- **Featherweight Cloud walk.** Run `.cursor/skills/verify-pace/scripts/control-pace.sh cli -- sim --sim-port 18790 --config configs/featherweight-cloud.example.json --out /tmp/pace-verify-proof/sim-featherweight-cloud.json`. Verify `simulated_cloud: true`, `speech_mode: "cloud"`, `speech_backend_used: "silero-v6+smart-turn-v3.2+cloud-deepgram+cloud-inworld-ws"`, and `measured_sim_cloud_run_usd > 0`.
- **T3 `audio.cpp` walk.** Run `.cursor/skills/verify-pace/scripts/control-pace.sh cli -- sim --sim-port 18790 --speech-backend t3 --out /tmp/pace-verify-proof/sim-t3-audio.json`. Verify `simulated_cloud: false`, `speech_mode: "t3-local"`, `speech_backend_used: "silero-v6+smart-turn-v3.2+t3-audio-cpp-stt+t3-audio-cpp-tts"`, and `t3_audio_cpp_queue` is non-null.
- **CPU fallback check.** Run `.cursor/skills/verify-pace/scripts/control-pace.sh cli -- sim --sim-port 18790 --speech-mode local --device cuda --out /tmp/pace-verify-proof/sim-cuda-fallback.json`. Verify `device_requested: "cuda"`, `device_actual: "cpu"`, and `device_fallback_reason` is a non-empty string.
- **Common assertions on all JSON outputs.** Exit code is `0`, `errors` is `[]`, all 12 `checks.*` booleans (`s1_launched_worktree`, `s2_no_premature_cutoff`, `s3_disambiguated_no_uuid`, `hydrated_approval_ok`, `notify_only_refused_voice`, `s4a_rejected_filler`, `s4b_approved_exact_fifo`, `s5_batched_three_and_barged_in`, `spoke_reasoning_false`, `zero_protocol_violations`, `zero_orphan_coordinators`, `sip_ready`) are `true`, `wire.protocol_violations` is `[]`, `wire.orphan_coordinator_threads` is `0`, `wire.restart_idempotent` is `true`, `wire.spoke_reasoning` is `false`, `transport_ready.sip` and `transport_ready.discord_dave` are `true`, `scenarios.s5.barge_in_cutoff_ms < 25`, and `scenarios.{s1,s2,s3,s5}.tts_audio_bytes > 0`.

## Gotchas

- **Verified-unreachable live provider paths:** `sim_server.py` stands in for all `/cloud-sim/*` speech routes (`/deepgram-stt`, `/deepgram-tts`, `/deepgram/v1/speak`, `/inworld/tts/ws`, `/groq/stt`, `/opencode-go/stt`, `/openrouter/audio/transcriptions`, `/openrouter/audio/speech`, `/openai-tts`) and `/api/voice/*`.
- `s4a` and `s4b` are host-side approval gate checks in `pace sim` that do not synthesize TTS, so their `tts_audio_bytes` is `0` by design.
- Omitted CLI flags preserve `--config` modes, while `--speech-mode local` overrides `stt.provider` to `"moonshine-v2-small"` and `tts.provider` to `"pocket"`.
- The current `ort` `load-dynamic` build enables only `CPUExecutionProvider`, so any non-`"cpu"` `--device` value falls back to `"cpu"` regardless of host GPU hardware.
