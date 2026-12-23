# Third-party notices

PACE source code is licensed under MIT (`LICENSE`). Runtime binaries and model weights are not committed to this repository. Download them separately and follow each upstream license.

## Kyutai Pocket TTS v4.0.1

- CLI binary (`pocket-tts`) is MIT licensed by Kyutai.
- Default voice weights (`kyutai/pocket-tts-without-voice-cloning`, `english_18m_refl_2026-10`) are licensed under **CC-BY-4.0**.
- Attribution is required when redistributing weights or generated audio samples.
- Anti-impersonation terms apply. Do not use voice synthesis to impersonate real individuals or bypass consent.
- Optional Apache-2.0 alternative for environments that prefer Apache-2.0 weights is KittenTTS 2 Nano.

## Speech and turn models

- Silero VAD (`silero_vad.onnx`) is MIT licensed by Silero Team.
- Smart Turn v3.2 (`smart-turn-v3.2-cpu.onnx`) is BSD-2-Clause licensed by Pipecat / Daily.
- Moonshine Tiny EN INT8 ONNX (`moonshine-tiny-en-int8`) is MIT licensed by Useful Sensors.
- ONNX Runtime (`libonnxruntime.so`) is MIT licensed by Microsoft.

## GPL hygiene

PACE has zero GPL-3.0 dependencies in `Cargo.toml`. It avoids `espeak-ng` and `phonemizer` completely by using Kyutai Pocket TTS v4.0.1 for local speech synthesis.
