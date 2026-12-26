# Third-party notices

PACE source code is licensed under MIT (`LICENSE`). Runtime binaries and model weights are not committed to this repository. `pace setup` and the PACE Android app onboarding flow download them separately from upstream releases, and each upstream license applies.

## Kyutai Pocket TTS v4.0.1

- CLI binary (`pocket-tts`) is MIT licensed by Kyutai.
- Default voice weights (`kyutai/pocket-tts-without-voice-cloning`, `english_2026-10_wer_rl` and `embeddings_v3/{michael,eve}.safetensors`) are licensed under **CC-BY-4.0**.
- Non-commercial voices (`cosette`, `jean`) are blocked in code.
- Attribution is required when redistributing weights or generated audio samples.
- Anti-impersonation terms apply. Do not use voice synthesis to impersonate real individuals or bypass consent.

## Optional Gradium Phonon 31M Q8

- `gradium/phonon-31m-en` (`model.q8.gguf`) and `gradium/phonon-voices` (`Easton`, `Zoey`) are licensed under **Apache-2.0**.
- `xn-ptts` (`ptts` external sidecar) is licensed under **MIT OR Apache-2.0**.
- Non-commercial `phonon-40m-*` models are blocked in code.
- `pace` never embeds `xn`/`ptts` with `-C target-cpu=native`; the external sidecar is gated on runtime AVX2+FMA detection on `x86_64`.

## Speech and turn models

- Moonshine v2 Small Streaming INT8 (`moonshine-ai/moonshine-voice-assets`, `quantized_26_11_07`) is **MIT** licensed by Moonshine AI.
- Moonshine Tiny EN INT8 ONNX (`moonshine-tiny-en-int8`) is **MIT** licensed by Moonshine AI (formerly Useful Sensors).
- NVIDIA Parakeet TDT 0.6B v2 INT8 ONNX (`istupakov/parakeet-tdt-0.6b-v2-onnx`) is **CC-BY-4.0** licensed by NVIDIA. Attribution required on redistribution.
- Cohere Transcribe 2.0 Nano INT8 ONNX (`istupakov/cohere-transcribe-2.0-nano-onnx`) is **Apache-2.0** licensed by Cohere Labs.
- Silero VAD v6.3 (`silero_vad_16k_op15.onnx` / `silero_vad.onnx`) is **MIT** licensed by Silero Team.
- Smart Turn v3.2 (`smart-turn-v3.2-cpu.onnx`) is **BSD-2-Clause** licensed by Pipecat / Daily.
- GTCRN streaming neural speech denoiser (`gtcrn_simple.onnx`, distributed via `k2-fsa/sherpa-onnx`) is **MIT / Apache-2.0** licensed.
- 3D-Speaker CAM++ (`3dspeaker_speech_campplus_sv_en_voxceleb_16k.onnx`, distributed via `k2-fsa/sherpa-onnx`) and Zipformer2 zh-en-3M KWS (`kws-zh-en-3m`) are **Apache-2.0** licensed.
- Pipecat streaming backchannel detector (`backchannel-fp32.onnx`) is **BSD-2-Clause** licensed.
- ONNX Runtime (`libonnxruntime.so` / `libonnxruntime.dylib`) is **MIT** licensed by Microsoft.

## Transport, pairing, and audio dependencies

- `iroh` (1.7.0) is **MIT OR Apache-2.0** licensed.
- `qrcode` (0.15.0) is **MIT OR Apache-2.0** licensed.
- `ring` (0.17.14) is **Apache-2.0 AND ISC** licensed (incorporating OpenSSL-style / BoringSSL cryptographic primitives; see upstream `ring` `LICENSE`).
- `opus2` (0.4.0) is **MIT OR Apache-2.0** licensed. Vendored Xiph `libopus` (1.5.2) is **BSD-3-Clause** licensed.
- `sonora` (0.3.0) is **BSD-3-Clause** licensed.
- `uniffi` (0.33.0) is **MPL-2.0** licensed.
- `rubato` (0.16.2) is **MIT** licensed.
- `rustfft` (6.4.1) is **MIT OR Apache-2.0** licensed.
- `cliclack` (0.5.8), `indicatif` (0.18), `directories` (6.0), `sha2` (0.10), `flate2` (1.0), and `tar` (0.4) are **MIT** or **MIT OR Apache-2.0** licensed.

## Android app dependencies and fonts

- `IBM Plex Sans` (`ibm_plex_sans_{regular,medium,semibold}.ttf`) is **SIL OFL 1.1** licensed by IBM Corp.
- `JetBrains Mono` (`jetbrains_mono_{regular,medium}.ttf`) is **SIL OFL 1.1** licensed by JetBrains.
- `com.google.zxing:core` (3.5.3), AndroidX Jetpack Compose, CameraX, Lifecycle, Media, `kotlinx-serialization-json`, and `kotlinx-coroutines-android` are **Apache-2.0** licensed.
- `net.java.dev.jna:jna` (5.15.0) is **Apache-2.0 OR LGPL-2.1-or-later** licensed (used under the Apache-2.0 option).

## GPL hygiene

PACE has zero GPL-only, LGPL-only, or CC-BY-NC dependencies in `Cargo.toml` or `Cargo.lock`. It avoids `espeak-ng` and `phonemizer` completely by using Kyutai Pocket TTS v4.0.1, optional Gradium Phonon 31M Q8, or cloud studio TTS.
