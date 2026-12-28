# PACE

PACE (Pocket Agent Control Engine) is a single-binary Rust voice bridge for coding agents. Keep your Android phone locked in a pocket with Bluetooth earbuds over a direct, encrypted Iroh QUIC connection to talk to T3 Code v2, OpenCode CLI, Claude Code CLI, Codex CLI, or any custom CLI coding agent in the workspace directory you choose.

PACE runs zero custom LLM brain. Your chosen coding agent handles all reasoning and tools, guided by a portable `pace-voice` Agent Skill (`skills/pace-voice/SKILL.md`) that PACE installs globally without modifying `AGENTS.md` in any workspace.

## Highlights

- **QR-first Android app onboarding over Iroh QUIC (`pace/app/1`)**: Run bare `pace` on your workstation to print a terminal QR code and manual pairing code immediately — even before ONNX models are downloaded. Scan from the PACE Android app to authenticate via Ed25519 endpoint identity, configure API keys, browse host workspaces, download verified speech assets with live progress, and hot-reload speech or agent backends without restarting the daemon.
- **Dual-tap GTCRN neural host denoising (`gtcrn_simple.onnx`)**: Streaming 16 kHz STFT/ISTFT GTCRN denoising runs on the host with an exact 256-sample delay line so Tap A (raw 80 Hz HPF audio) preserves adaptive noise-floor tracking and CAM++ speaker verification while Tap B (denoised audio) feeds Silero VAD v6 and spectral harmonicity analysis. Automatically bypassed when the Android app signals hardware/client noise suppression is active.
- **Live API key validation, dynamic model catalog, and hot-reload**: Validate provider keys (`OpenRouter`, `Deepgram`, `OpenAI`, `Anthropic`, `Groq`, `Mistral`, `Inworld`, `Fish`, `OpenCode Go`) from the Android app, refresh live STT/TTS/DDSD/agent model catalogs, save keys atomically with Unix `0600` permissions, and hot-reload speech engines or coding-agent backends live via `config.apply`.
- **Multi-harness `ConversationBackend` support**: `t3code` (T3 Code v2 `@effect/rpc` WebSocket coordinator thread), `opencode` (`opencode run --format json`), `claude` (`claude -p --output-format stream-json`), `codex` (`codex exec --json`), and `custom-cli`.
- **Portable `pace-voice` Agent Skill**: `skills/pace-voice/SKILL.md` is installed automatically by `pace setup` or on demand with `pace install-skill` into `~/.agents/skills/pace-voice/SKILL.md` and existing harness skill directories, primed once on turn 1 of a new session.
- **User-chosen workspace directory**: Pick any directory on your machine (`coordinator.workspace_dir`, `--workspace`, or `workspaces.browse` from the Android app) with zero dummy projects and zero `AGENTS.md` edits.
- **Six speech presets**: Local ONNX + Pocket TTS, local Phonon 31M Q8, hybrid OpenRouter STT (`deepgram/nova-3` or `openai/whisper-large-v3-turbo`), hybrid Deepgram STT, featherweight cloud speech, and T3 `audio.cpp`.
- **4-stage intentional-voice cascade** (`voiceprint-smart`, `wake-window`, `open-filtered`): hardened Silero VAD v6 + 80 Hz HPF + GTCRN dual-tap denoiser + SFM/pitch/siren gating, local 3D-Speaker CAM++ voiceprint verification, streaming `backchannel-fp32` nod suppression, local streaming Zipformer2 KWS (`Hey PACE` / `Okay PACE`), and pre-dispatch DDSD fast-path + OpenRouter ZDR micro-gate.
- **Two-mode `ApprovalPolicy` for T3 Code** (`notify-only` default, opt-in `voice-strict`): `orchestration.getThreadProjection` command hydration, strict `VerifiedOwner` voiceprint enforcement when enrolled, and automatic `notify-only` downgrade for commands over 160 characters.
- **Configurable `AckPolicy`** (`earcon` default warm 90 ms chime, plus opt-in `none` and `reflex-ack`), paired with immediate pre-tool clause flushing so agent progress sentences speak before slow tools finish.

## Quickstart

Install PACE on Linux (`x86_64`, `aarch64`) or macOS (`aarch64`).

```sh
cargo binstall pace-voice
# Or build from source (requires cmake and libopus-dev, or use --features bundled-opus):
cargo build --release
```

Start the PACE daemon on your workstation. On a fresh machine with no paired Android devices, `pace` starts in QR pairing mode immediately (without blocking on ONNX model downloads):

```sh
MALLOC_ARENA_MAX=2 pace
```

Scan the printed QR code in the PACE Android app to pair your phone, enter any optional API keys, pick your coding-agent harness and workspace directory, and trigger SHA-256-verified asset downloads from your phone.

To pair an additional Android device later, run:

```sh
pace pair
```

If you prefer terminal-driven setup before starting the daemon, run the 5-step interactive setup wizard:

```sh
pace setup
```

If you choose T3 Code, issue a scoped orchestration token and register your chosen workspace directory if `pace setup` could not invoke the `t3` CLI:

```sh
export PACE_T3_TOKEN="$(t3 auth session issue --scope orchestration:read --scope orchestration:operate --ttl 30d --label pace-voice --token-only)"
t3 project add /path/to/your/workspace
```

## Architecture

```text
Android phone in pocket (Bluetooth earbuds)
  |  PACE Android app over Iroh QUIC (ALPN: pace/app/1, Ed25519 mTLS)
  |  - Reliable BiStream: length-prefixed JSON control plane & live events
  |  - Unreliable QUIC Datagrams: 20 ms VoIP Opus (16/24/48 kHz uplink, 24 kHz downlink)
  v
PACE single binary (Rust)
  - ControlPlane (boots before ONNX): QR pairing, 0600 device registry & API keys,
    key validation, live model catalog, workspace browser, resumable asset downloader, hot-reload
  - Stage 1: Hardened Silero VAD v6 (strict 512-sample FIFO, 80 Hz HPF, dual-tap GTCRN denoiser,
    DTX-aware adaptive floor on raw Tap A, SFM/pitch/siren, 5-of-7 onset) + 2-tier Smart Turn v3.2
  - Stage 2: Local 3D-Speaker CAM++ voiceprint verification (raw HPF voiced PCM)
    + streaming backchannel-fp32 + adaptive Duck-and-Verify barge-in
  - Stage 3/4: Local Zipformer2 KWS (wake-window) + pre-dispatch DDSD fast-path
    & OpenRouter ZDR micro-gate (runs before playback cancel or coordinator dispatch)
  - CancelAwarePcmPipe (<25 ms cutoff) + SmartClauseChunker
  - STT: Local (Moonshine v2 Small, Parakeet TDT v2, Cohere Nano, Moonshine Tiny, T3 audio.cpp)
         OR Cloud (OpenRouter Deepgram Nova-3 / Whisper, Deepgram Nova-3, Groq, OpenCode Go, Mistral, OpenAI)
  - TTS: Local (Kyutai Pocket 100M wer_rl, Phonon 31M Q8, T3 audio.cpp)
         OR Cloud (Inworld TTS-2 Flash WS, Deepgram Aura-2 WS, OpenRouter, Fish, OpenAI)
  - Host safety: getThreadProjection approval hydration, 160-char voice cap, VerifiedOwner voiceprint gate,
                 negation-first classifier, acceptAlways and acceptForSession ban, paired-device allowlist
  - AckPolicy (earcon default, none, reflex-ack) + portable pace-voice skill priming
  v
Coding agent harness (in your chosen workspace directory)
  - T3 Code v2 (:3773, @effect/rpc WebSocket coordinator thread)
  - OpenCode CLI (opencode run --format json)
  - Claude Code CLI (claude -p --output-format stream-json)
  - Codex CLI (codex exec --json)
  - Custom CLI (configured command and args)
```

## Speech presets

Choose a preset in the PACE Android app, `pace setup`, or `pace init --preset <name>`.

| Preset | Alias | STT | TTS | Speech keys | Notes |
|---|---|---|---|---|---|
| `local-pocket` | `local` | Local `moonshine-v2-small` (`en`) | Local Pocket 100M `wer_rl` (`michael`) | 0 | Recommended default, 100% offline, `$0` |
| `local-phonon` | | Local `moonshine-v2-small` (`en`) | Local Phonon 31M Q8 (`Easton`) | 0 | Offline, AVX2+FMA `ptts` sidecar, `$0` |
| `hybrid-openrouter` | `openrouter` | OpenRouter `deepgram/nova-3` (`en-IN`) | Local Pocket 100M `wer_rl` (`michael`) | 1 | `OPENROUTER_API_KEY`, switchable to `openai/whisper-large-v3-turbo` |
| `hybrid-deepgram` | | Deepgram `nova-3` (`en-IN`) | Local Pocket 100M `wer_rl` (`michael`) | 1 | `DEEPGRAM_API_KEY`, accent-tuned STT |
| `featherweight-cloud` | `cloud` | Deepgram `nova-3` (`en-IN`) | Inworld `inworld-tts-2-flash` WS (`Dennis`) | 2 | `DEEPGRAM_API_KEY` + `INWORLD_API_KEY`, ~75 MB RAM |
| `t3-audio-cpp` | | T3 Code `/api/voice` local STT | T3 Code `/api/voice` local TTS | 0 | Reuses T3 Code's built-in `audio.cpp` endpoints |

Starter examples for all 6 presets live in `configs/`.

## Coding agent harnesses and the `pace-voice` skill

Set `coordinator.harness` in config (or pass `--harness <name> --workspace <dir> [--model <slug>]`, or switch live from the PACE Android app) to pick any supported harness:

- `t3code` (default): Connects over `@effect/rpc` WebSocket to one persistent coordinator thread. Resolves binding via `--thread-id`, `coordinator-state.json`, active `PACE Voice` title lookup (matching `coordinator.workspace_dir` or `coordinator.project_id` when set), or a fresh `orchestration.launchThread` call. Fails loudly with an actionable `t3 project add` hint if `workspace_dir` is not yet registered in T3 Code.
- `opencode`: Spawns `opencode run --format json --dir <workspace>` and resumes the saved `session_id` across turns (works with OpenRouter, OpenCode Go, or local Ollama models).
- `claude`: Spawns `claude -p --output-format stream-json --verbose --include-partial-messages` in `<workspace>` and resumes with `--resume <session_id>`.
- `codex`: Spawns `codex exec --json --skip-git-repo-check` in `<workspace>` and resumes with `codex exec resume --json --skip-git-repo-check <session_id> -` (without `-C`).
- `custom-cli`: Spawns `coordinator.command` with `coordinator.args` (supporting `{prompt}`, `{workspace}`, `{session_id}`, `{model}` placeholders and `PACE_WORKSPACE`, `PACE_SESSION_ID`, `PACE_MODEL` env vars).

`pace setup` and `pace install-skill` write `skills/pace-voice/SKILL.md` atomically to `~/.agents/skills/pace-voice/SKILL.md` and mirror it into existing harness skill folders (`~/.claude/skills`, `~/.codex/skills`, `~/.config/opencode/skills`, `~/.cursor/skills`, `~/.gemini/config/skills`, and `~/.t3/userdata/providers/antigravity/*/config/skills`, deduplicating symlinks). On turn 1 of a new thread or CLI session, PACE prepends a one-line skill directive once and persists `skill_primed: true` in `coordinator-state.json`. PACE never creates or modifies `AGENTS.md` in any workspace.

## Intentional-voice listening modes and enrollment

PACE filters bystanders, ambient noise, backchannel nods (`mm-hmm`, `right`), and side conversations before cancelling playback or touching your coding agent:

- `voiceprint-smart` (recommended with OpenRouter): Uses your locally enrolled 3D-Speaker CAM++ voiceprint (`~/.config/pace/voiceprint.json`, `0600`) to drop bystanders before STT (`0` STT calls) and runs the pre-dispatch DDSD fast-path + OpenRouter ZDR micro-gate to drop owner side-talk, TV/podcast narration, and prompt injections. Gracefully degrades to `wake-window` (or `open-filtered`) until you enroll.
- `wake-window` (recommended for 100% local offline): Runs local streaming Zipformer2 KWS (`Hey PACE`, `Okay PACE`, `Stop listening`) while in standby and opens a 20 s active conversation window (30 s for pending approvals) after each reply finishes.
- `open-filtered`: Keeps the mic open through Stage-1 acoustic DSP, backchannel suppression, and pre-dispatch DDSD filtering without requiring a wake word.

Enroll your voiceprint offline from 2–5 short 16 kHz PCM16 WAV clips, or live inside the PACE Android app:

```sh
pace enroll --from-wavs clip1.wav clip2.wav clip3.wav clip4.wav clip5.wav
pace enroll --test probe.wav
pace enroll --reset
```

## Device pairing and management

Every paired Android device is authenticated by its Iroh Ed25519 endpoint identity and recorded in `~/.config/pace/devices.json` (`0600`). Unpaired endpoints are rejected at the QUIC handshake boundary unless an unexpired single-use pairing token is active.

```sh
pace                                   # Start daemon (auto-prints QR when 0 devices are paired)
pace pair                              # Start daemon with a fresh QR code to pair another device
pace devices list [--json]             # List paired and revoked devices
pace devices revoke <device_id>        # Immediately revoke a device
pace devices revoke-all                # Revoke all paired devices
pace app-selftest                      # Run loopback Iroh QUIC + Opus + RPC self-test
```

## Approval and acknowledgment policies

### Approval policy (`approval_policy`)

For `t3code`, shell events omit command details on pending runtime requests. PACE calls `orchestration.getThreadProjection` to hydrate the exact `requestId` prompt before announcing anything aloud.

- `notify-only` (default): PACE speaks the hydrated command aloud and refuses spoken approval locally without sending a wire decision. CLI harnesses always run in `notify-only` mode and manage command approvals themselves.
- `voice-strict` (opt-in for `t3code` via `--approval-policy voice-strict`, config, or the Android app): Allows spoken `approve once` (sends `decision: "accept"`) or `decline` (sends `decision: "decline"`) for the exact FIFO `requestId`. Any command longer than 160 characters or missing a hydrated prompt automatically downgrades to `notify-only`.

The host-side classifier intercepts approval utterances before the coordinator sees them, rejects filler (`yeah`, `okay`, `uh-huh`) and mixed filler (`yeah approve once`), bans `acceptAlways`, `accept_always`, `acceptForSession`, and `accept_for_session` at both classifier and wire boundaries, and gives negation strict precedence over `approve once`.

### Acknowledgment policy (`ack_policy`)

- `earcon` (default): Plays a cached 90 ms warm chime if the agent stays silent for 350 ms after turn commit.
- `none` (opt-in via `--ack-policy none` or config): Silent until the agent emits its own spoken narration sentence before running tools.
- `reflex-ack` (opt-in via `--ack-policy reflex-ack` or config): Speaks a short local acknowledgment immediately for substantive requests, prepends `[Already told user: "..."]`, and suppresses coordinator `commentary` deltas.

## Safety rules

- Spoken output strips raw internal IDs (`thr-`, `proj-`, `req-`) and UUIDs.
- Stream parsers drop `plan`, `reasoning`, `thinking`, and `proposed_plan` items so internal chain-of-thought is never spoken aloud.
- Iroh QUIC connections authenticate every peer against `devices.json` (`0600`) by cryptographic Ed25519 `EndpointId`. Single-use pairing tokens expire after 5 minutes and lock out after 5 failed attempts; revoking a device closes its live session immediately.
- Host identity (`identity.json`), paired devices (`devices.json`), voiceprints (`voiceprint.json`), and secrets (`secrets.json`) are written atomically with Unix `0600` permissions (`mode & 0o077 == 0`) and refused on read if permissions are broader. Environment variables override `secrets_file`, which overrides inline config fields.
- Deepgram STT requests always send `mip_opt_out=true`.
- CLI harnesses only receive explicit provider env keys when unset in the parent environment, and barge-in kills the active child immediately.

## Useful commands

```sh
pace                                   # Default: `pace start` (auto-QR on first run)
pace pair [--config <file>] [--verbose]
pace devices list [--json] [--config <file>]
pace devices revoke <device_id> [--config <file>]
pace devices revoke-all [--config <file>]
pace app-selftest [--json=true|false]
pace setup [--non-interactive] [--transport app] [--preset <name>] [--harness <name>] [--workspace <dir>] [--model <slug>] [--listening-mode voiceprint-smart|wake-window|open-filtered] [--skip-download]
pace enroll [--profile <name>] [--from-wavs <wav>...] [--test <wav>] [--reset]
pace install-skill [--harness <name>] [--dir <path>]
pace init --preset <name> --path pace.json [--force]
pace doctor [--config ~/.config/pace/pace.json] --json
pace start [--config ~/.config/pace/pace.json] [--harness <name>] [--workspace <dir>] [--model <slug>] [--thread-id <id>] [--project <id-or-title>] [--approval-policy notify-only|voice-strict] [--ack-policy earcon|reflex-ack|none] [--listening-mode voiceprint-smart|wake-window|open-filtered]
pace repl [--config ~/.config/pace/pace.json] [--sim-port 18770] [--harness <name>] [--workspace <dir>] [--model <slug>] [--thread-id <id>] [--project <id-or-title>] [--approval-policy notify-only|voice-strict]
pace sim --sim-port 18770 [--config <file>] [--speech-mode local|cloud] [--speech-backend t3] [--listening-mode <mode>] [--out <file>]
```

## Runtime assets (not in git)

Assets are downloaded on demand by `pace setup` or from the PACE Android app into `${XDG_DATA_HOME:-~/.local/share}/pace/`. Override locations with `--assets-dir`, `--models-dir`, `--bin-dir`, `--lib-dir`, or `PACE_*_DIR` environment variables.

- `lib/libonnxruntime.so` (or `.dylib` on macOS, ONNX Runtime v1.24.1)
- `bin/pocket-tts` (Kyutai Pocket TTS v4.0.1)
- `models/pocket-tts/english_2026-10_wer_rl.yaml` and `models/pocket-tts/voices/{michael,eve}.safetensors`
- `models/silero_vad_16k_op15.onnx` (Silero VAD v6.3, MIT; falls back to legacy `silero_vad.onnx`)
- `models/gtcrn_simple.onnx` (GTCRN streaming 16 kHz neural speech denoiser, `k2-fsa/sherpa-onnx`, MIT / Apache-2.0)
- `models/3dspeaker_speech_campplus_sv_en_voxceleb_16k.onnx` (3D-Speaker CAM++ speaker verification, Apache-2.0)
- `models/backchannel-fp32.onnx` (Pipecat streaming backchannel detector, BSD-2-Clause)
- `models/kws-zh-en-3m/` (Zipformer2 zh-en-3M streaming KWS `chunk-8`, Apache-2.0, downloaded for `wake-window` / `voiceprint-smart`)
- `models/smart-turn-v3.2-cpu.onnx` (Smart Turn v3.2)
- `models/moonshine-v2-small/` (`quantized_26_11_07`), `models/parakeet-tdt-0.6b-v2-int8/`, or `models/cohere-transcribe-2.0-nano-int8/` (only for local STT presets)
- `models/hf-pocket-tts/` (ungated Kyutai Pocket TTS weights)
- Optional: `bin/ptts`, `models/phonon-31m-en/model.q8.gguf`, and `models/phonon-voices/{Easton,Zoey}.safetensors` (Apache-2.0, AVX2+FMA only)

See [THIRD_PARTY_NOTICES.md](./THIRD_PARTY_NOTICES.md) for license terms, including Kyutai and NVIDIA CC-BY-4.0 attribution.

## Android app

The native Android client lives under `android/` (Jetpack Compose, Kotlin 2.1, `minSdk = 26`, `targetSdk = 35`) and links `crates/pace-client-core` via UniFFI 0.33 (`arm64-v8a` and `x86_64` with bundled static `libopus` and `sonora` AEC/NS). It provides QR or manual `XXXX-XX` pairing, write-only API key setup with smart defaults, hands-free walking controls (`Mute`/`Unmute`, `Standby`/`Listen`, barge-in `Stop`), a live rolling dB acoustic tape with X-style thread-connected conversation turns, and a `Models & audio` + `Settings` bottom sheet (listening mode, `Client` vs `Host GTCRN` denoising, live model switching, workspace browser, voiceprint enrollment, and paired device management).

Build the Rust native libraries, UniFFI Kotlin bindings, and debug APK:

```sh
rustup target add aarch64-linux-android x86_64-linux-android
cargo install cargo-ndk --locked
export ANDROID_NDK_HOME="$ANDROID_HOME/ndk/27.2.12479018"
./scripts/build-android-core.sh --android \
  --out-dir android/app/src/main/java \
  --jni-out-dir android/app/src/main/jniLibs
cd android && ./gradlew testDebugUnitTest lintDebug assembleDebug --no-daemon
adb install -r app/build/outputs/apk/debug/app-debug.apk
```

Start `pace` (or `pace pair`) on your computer, open PACE on Android, and scan the terminal QR code (or choose `Enter code` for manual pairing).

## Verification

```sh
cargo fmt --check
cargo clippy --workspace --locked --all-targets -- -D warnings
cargo test --workspace --locked
cargo build --locked --release
./target/release/pace app-selftest
cd android && ./gradlew testDebugUnitTest lintDebug assembleDebug --no-daemon
```

The offline T3 Code v2 and speech simulator lives in `tests/harness/` (`sim_server.py`, `scenarios.json`, `t3-sim`). Repository agents can run the full verification checklist via [.cursor/skills/verify-pace/SKILL.md](./.cursor/skills/verify-pace/SKILL.md).

## Releases and verification

PACE uses a shared build-and-publish pipeline ([.github/workflows/_release-build.yml](./.github/workflows/_release-build.yml)) with monotonic Obtainium-compatible Android `versionCode`s (`scripts/version.py`) across two release channels:

- **Nightly pre-releases (automated on `main`)**: Every non-docs merge to `main` triggers [.github/workflows/nightly.yml](./.github/workflows/nightly.yml) (also runnable on demand via `workflow_dispatch`). It resolves the next monotonic `vX.Y.Z-nightlyN` tag and `versionCode` (`base + N`), builds bundled Linux (`x86_64`, `aarch64`) and macOS (`aarch64`) CLI archives with `PACE_VERSION_OVERRIDE=X.Y.Z-nightlyN` plus the signed R8 `arm64-v8a` Android APK (`pace-vX.Y.Z-nightlyN.apk`), attaches `SHA256SUMS.txt` and keyless Sigstore SLSA build provenance attestations, and publishes a GitHub Pre-release (`PACE vX.Y.Z-nightlyN`). Nightly runs never publish to crates.io.
- **Stable releases (manual `workflow_dispatch` or tag push)**: Trigger [.github/workflows/release.yml](./.github/workflows/release.yml) from the GitHub Actions UI (`workflow_dispatch` with `bump`: `patch` / `minor` / `major`, an optional explicit `version`, or `dry_run: true`) to automatically bump `Cargo.toml`, `crates/pace-client-core/Cargo.toml`, `Cargo.lock`, and `android/app/build.gradle.kts` via `scripts/bump_version.py`, verify `cargo metadata --locked`, commit `Release vX.Y.Z`, and atomically push `main` plus annotated tag `vX.Y.Z`. You can also push a matching `vX.Y.Z` tag manually. Stable releases emit both `pace-vX.Y.Z.apk` and the unversioned `pace-arm64-v8a.apk` alias (`versionCode = base + 999`), all native CLI archives, `SHA256SUMS.txt`, Sigstore SLSA attestations, and publish `pace-voice` to crates.io when Trusted Publishing or `CARGO_REGISTRY_TOKEN` is configured.

Verify downloaded release archives before extracting:

```sh
sha256sum -c SHA256SUMS.txt
gh attestation verify pace-<target>.tar.xz -R Chaitanya045/pace
gh attestation verify pace-v<version>.apk -R Chaitanya045/pace
```

## License

MIT. See [LICENSE](./LICENSE).
