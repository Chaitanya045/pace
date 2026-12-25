# Intentional-voice gating

PACE v0.0.1 filters background noise, TV/podcast audio, bystander voices, owner side-talk, and prompt-injection audio through a four-stage pre-dispatch cascade (`Silero VAD v6.3 op15` + hardened DSP, `3D-Speaker CAM++` voiceprint verification, streaming `backchannel-fp32.onnx` barge-in detection, optional `Zipformer2Kws` `wake-window`, and pre-dispatch DDSD fast-path + OpenRouter ZDR micro-gate) before canceling playback, emitting earcons/reflex acks, or calling the coding agent.

## Sub-features

- `iv-stage1-dsp`: Hardened Stage-1 DSP fixes the 480-to-512 FIFO stale-probability bug, applies an 80 Hz HPF and 3400 Hz LPF before autocorrelation pitch (`80–400 Hz`), ignores DTX synthetic silence zero runs in the adaptive noise floor, rejects narrowband siren tones (`peak_bin_conc > 0.82`), enforces 5-of-7 onset hysteresis, and caps STT normalization at `4x` (`+12 dB`, skipped below `8 dB` SNR).
- `iv-speaker-enroll`: `pace enroll` (`--from-wavs`, `--test`, `--reset`) and Discord `/enroll` enroll a `0600` multi-profile `voiceprint.json` using `3dspeaker_speech_campplus_sv_en_voxceleb_16k.onnx` with leave-one-out calibration and strict zero-relaxation thresholds (`profile.t_strict.max(strict_floor).max(0.48)`, validated `0.48..=0.95`) on `pending_approval` and `VoiceStrict` turns (applied only when CAM++ is loaded).
- `iv-backchannel`: Streaming pure-FP32 `backchannel-fp32.onnx` (`BSD-2-Clause`, zero protobuf patching) caches its 40 ms verdict across 32 ms steps, suppresses continuer nods during playback while resetting duck state and restoring volume, and triggers barge-in hard-stops on floor-takes alongside adaptive `DuckAndVerifyGuard`.
- `iv-wake-window`: `listening.mode = "wake-window"` runs pure-Rust `ort` `Zipformer2Kws` (`zh-en-3M` `chunk-8`, CMU ARPAbet phonemes) in Standby with a 20 s post-TTS Active Window (30 s for pending approvals), smart wake-earcon suppression, and unified vocative-aware wake-prefix stripping (`ddsd::strip_wake_word_prefix`).
- `iv-listening-modes`: `voiceprint-smart` (default once enrolled; degrades to `wake-window` or `open-filtered` when un-enrolled), `wake-window`, and `open-filtered` switch via `listening.mode`, `--listening-mode`, and Discord `/mode`, `/listen`, `/standby` (plus opt-in `unmute_opens_window`).
- `iv-ddsd-gate`: Pre-dispatch `DdsdGate` runs strictly before `spawn_outbound_turn()`, handling `RejectedBystander`, STT confidence/hallucination filtering (guarded by wake hit/prefix), standby phrases via whole-token matching before wake fast-pass (`ps_08`), tight `pending_approval` grammar honoring `ALWAYS_BAN_RE` (`pi_03`/`pi_12` blocked), whole-word filler and social-vocative rejection (skipped inside active window), XML-escaped OpenRouter ZDR `openai/gpt-oss-20b` (with `nvidia/nemotron-3.5-lightning` fallback and remaining-budget HTTP body timeout), and 100% local offline fallback.
- `iv-s6-sim`: `pace sim` reports `intentional_voice_checks` (`S6`) verifying 32 ms spike rejection, DTX noise-floor preservation, bystander approval blocking, owner side-talk and pause handling, prompt-injection / `ALWAYS_BAN_RE` enforcement, and zero false drops on `"Enough, just say pass or fail."` and `"Check the Cargo manifest and curl logs."`.

## How to get to it (user POV)

- Configure `"listening"` in `pace.json` or pick a mode in `pace setup --listening-mode <voiceprint-smart|wake-window|open-filtered>`.
- Override at launch with `pace start --listening-mode <mode>` or `pace sim --listening-mode <mode>`.
- Manage local voiceprints with `pace enroll --from-wavs <wavs...>`, `pace enroll --test <wav>`, and `pace enroll --reset`, or inspect readiness in `pace doctor --json` (`assets` + `listening`).
- Control live Discord sessions with `/enroll`, `/mode <voiceprint-smart|wake-window|open-filtered>`, `/listen`, and `/standby`.

## Driving it with control-pace

Preconditions: Simulator launched via `control-pace.sh launch --run-id <run-id> --port <port> --proof-dir <proof-dir>`, `PACE_ASSETS_DIR` contains `models/silero_vad_16k_op15.onnx`, `models/3dspeaker_speech_campplus_sv_en_voxceleb_16k.onnx`, `models/backchannel-fp32.onnx`, and `models/kws-zh-en-3m/`, and isolated `XDG_CONFIG_HOME` is used for enrollment checks.

- Verify v0.0.1 asset and listening diagnostics: run `control-pace.sh doctor --run-id <run-id> --assets-dir "$PACE_ASSETS_DIR"`; confirm `doctor.version == "0.0.1"`, `doctor.assets.{silero_vad_16k_op15_onnx,campplus_sv_onnx,backchannel_fp32_onnx,kws_zipformer_zh_en} == true`, and `doctor.listening.{mode,effective_mode,voiceprint_enrolled,ddsd_model}` are present.
- Verify CLI enrollment and scoring (`0600` file, owner vs bystander separation): run `XDG_CONFIG_HOME="$PROOF_DIR/xdg" .cursor/skills/verify-pace/scripts/control-pace.sh cli -- enroll --from-wavs <5 owner wavs> --assets-dir "$PACE_ASSETS_DIR"`, confirm Unix mode `600` on `$PROOF_DIR/xdg/pace/voiceprint.json`, then run `enroll --test <owner.wav>` (`verified_owner`) and `enroll --test <bystander.wav>` (`rejected_bystander` under both normal and `strict_security`), then `enroll --reset`.
- Verify `S6` intentional-voice checks in `pace sim`: run `control-pace.sh cli -- sim --sim-port <port> --assets-dir "$PACE_ASSETS_DIR" --config configs/local-pocket.example.json --out "$PROOF_DIR/sim-local-v05.json"`; confirm `checks.s6_intentional_voice_ok == true` and all 6 booleans inside `intentional_voice_checks` (plus `passed`) are `true`.
- Verify `--listening-mode` persistence in isolated setup: run `HOME="$PROOF_DIR/home" control-pace.sh cli -- setup --non-interactive --skip-download --transport discord --preset hybrid-openrouter --harness claude --workspace "$PROOF_DIR/ws" --listening-mode voiceprint-smart --config "$PROOF_DIR/setup-v05.json" --assets-dir "$PACE_ASSETS_DIR"` and confirm `listening.mode == "voiceprint-smart"`.

## Gotchas

- `Zipformer2Kws` loads lazily only when starting in `wake-window` or unenrolled `voiceprint-smart` to keep enrolled `voiceprint-smart` RAM low; switching live via `/mode wake-window` when started enrolled logs a notice and uses DDSD wake-prefix fallback until restarted with KWS loaded.
- Live OpenRouter ZDR micro-gate calls (`openai/gpt-oss-20b` / `nvidia/nemotron-3.5-lightning`) require `OPENROUTER_API_KEY`; without a key, `DdsdGate` cleanly uses the offline fallback (`ddsd_openrouter_ready: false`).
- Discord `/enroll`, `/mode`, `/listen`, `/standby`, real Bluetooth HFP earbud audio, and live Krisp/AGC ingress cannot be exercised by the offline simulator and must be reported honestly as stand-in gaps.
- `pace sim` defaults to `open-filtered` unless `--listening-mode` is passed so `S1–S5` regressions remain deterministic.
