# Third-party notices

PACE source code is licensed under MIT (`LICENSE`). Runtime binaries and model weights are not committed to this repository. `pace setup` downloads them separately from upstream releases, and each upstream license applies.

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
- Silero VAD v6.3 (`silero_vad.onnx`) is **MIT** licensed by Silero Team.
- Smart Turn v3.2 (`smart-turn-v3.2-cpu.onnx`) is **BSD-2-Clause** licensed by Pipecat / Daily.
- ONNX Runtime (`libonnxruntime.so` / `libonnxruntime.dylib`) is **MIT** licensed by Microsoft.

## Discord Voice and audio dependencies

- `songbird` (0.6.1) and `serenity` (0.12.5) are **ISC** licensed.
- `davey` (0.1.5, pure-Rust OpenMLS DAVE E2EE) is **MIT** licensed.
- `opus2` (0.4.0) is **MIT OR Apache-2.0** licensed. Vendored Xiph `libopus` (1.5.2) is **BSD-3-Clause** licensed.
- `rubato` (0.16.2) is **MIT** licensed.
- `symphonia` / `symphonia-core` / `symphonia-metadata` / `symphonia-codec-pcm` (0.5.5), `hpke-rs` (0.6.1), and `option-ext` (0.2.0) are **MPL-2.0** licensed (weak file-level copyleft, compatible with MIT binaries when unmodified).
- `cliclack` (0.5.8), `indicatif` (0.18), `directories` (6.0), `sha2` (0.10), `flate2` (1.0), and `tar` (0.4) are **MIT** or **MIT OR Apache-2.0** licensed.

## GPL hygiene

PACE has zero GPL-only, LGPL-only, or CC-BY-NC dependencies in `Cargo.toml` or `Cargo.lock`. It avoids `espeak-ng` and `phonemizer` completely by using Kyutai Pocket TTS v4.0.1, optional Gradium Phonon 31M Q8, or cloud studio TTS.
