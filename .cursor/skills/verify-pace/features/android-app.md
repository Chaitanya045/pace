# Android app

The native Jetpack Compose Android client (`android/`, `com.pace.voice`, `minSdk = 26`, `targetSdk = 35`) wraps `crates/pace-client-core` (`libpace_client_core.so` for `arm64-v8a` and `x86_64` via UniFFI 0.33 and bundled Opus/WebRTC APM) for hands-free walking sessions over Iroh QUIC. It handles QR/manual pairing (`pace pair`), write-only API key setup with smart defaults, live voice controls (`Mute`/`Unmute`, `Standby`/`Listen`, barge-in `Stop`), a rolling dB acoustic level tape with X-style thread-connected conversation turns, and a Vaul-style `Models & audio` + `Settings` bottom sheet (listening mode, `Client` vs `Host GTCRN` denoising, live model/STT/TTS switching, workspace browser, voiceprint enrollment, and paired device revocation). There is intentionally no standalone Command Approval screen.

## Sub-features

- `android-pairing` scans `pace://p1?...` QR codes via CameraX + FOSS ZXing (`MultiFormatReader`) or accepts manual `pace://p1?...` URI / `Host ID` + `XXXX-XX` entry, validates via `parsePairingQr`, stores the Ed25519 identity and paired host record inside `AndroidKeystoreVault` (AES-256-GCM, self-healing on key invalidation, `allowBackup="false"`).
- `android-setup-keys` provides strictly write-only empty password-masked provider key inputs (`OpenRouter`, `Deepgram`, `Anthropic`, `OpenAI`, `Groq`, `Inworld`), displays host `masked_hint` + verification state, summarizes smart defaults (`Agent`, `Speech`, `Voice`, `Workspace`), and triggers `assets.ensure` / `assets.cancel` with live progress when `setup_pending` is true.
- `android-walk-audio` keeps a hands-free `PaceWalkService` foreground service (`microphone|connectedDevice`, `RECORD_AUDIO` permission guard before `startForegroundService`, silent ongoing notification with `Mute`/`Standby`/`Stop`, `MediaSessionCompat` earbud buttons, partial wake lock) running full-duplex `PaceAudioEngine` (`48 kHz` / `16 kHz` capture, `24 kHz` playback, API 31+ `setCommunicationDevice` and API 26–30 SCO routing) with rolling dB metering and X-style thread turns (`You @voice` / `pace @<model>`).
- `android-models-settings` opens a Vaul-style bottom sheet (`Audio` and `Settings` tabs) with `Smart | Wake | Open` listening modes, `Client | Host GTCRN` noise suppression, live `Agent | Speech | Voice` model switching, 2×2 mono link telemetry, workspace directory browsing, voiceprint enrollment (`start`/`cancel`/`reset`), and paired device listing with 2-tap revocation/unpair confirmation.

## How to get to it (user POV)

- Build the native Rust libraries and UniFFI Kotlin bindings with `./scripts/build-android-core.sh --android --out-dir android/app/src/main/java --jni-out-dir android/app/src/main/jniLibs`.
- Build, test, and lint the Android project from `android/` with `./gradlew testDebugUnitTest lintDebug assembleDebug --no-daemon`.
- Install `android/app/build/outputs/apk/debug/app-debug.apk` on an Android device or emulator (`adb -s <serial> install -r ...`) and launch `PACE` (`com.pace.voice/.MainActivity`).
- In debug builds only (`BuildConfig.DEBUG`), `--es preview_screen walk|sheet|settings|pair|keys` renders deterministic preview states without touching live pairing or microphone capture.

## Driving it with control-pace

Preconditions:

- JDK 17 (`JAVA_HOME`), Android SDK (`ANDROID_HOME`), Android NDK `27.2.12479018` (`ANDROID_NDK_HOME`), Rust targets `aarch64-linux-android` and `x86_64-linux-android`, and `cargo-ndk` are installed.
- `crates/pace-client-core/uniffi.toml` sets `[crates.pace_client_core.bindings.kotlin]` with `android = true` and `java_8_compatible = true` so generated Kotlin stays API 26 lint-clean (`UniffiJnaCleaner` + `reachabilityFenceWorkaround`).

- **Build native Android `.so` libraries and Kotlin bindings.** Run `./scripts/build-android-core.sh --android --out-dir android/app/src/main/java --jni-out-dir android/app/src/main/jniLibs`. Verify `android/app/src/main/jniLibs/{arm64-v8a,x86_64}/libpace_client_core.so` and `android/app/src/main/java/uniffi/pace_client_core/pace_client_core.kt` exist and are non-empty.
- **Run JVM unit tests, Android lint, and debug APK assembly.** Run `cd android && ./gradlew testDebugUnitTest lintDebug assembleDebug --no-daemon`. Exit code is `0`; `HostModelsAndReducerTest` and `PaceViewModelTest` pass with `0` failures and `lintDebug` reports `0` errors.
- **Verify native `.so` packaging in `app-debug.apk`.** Run `unzip -l android/app/build/outputs/apk/debug/app-debug.apk | grep -E 'libpace_client_core\.so|libjnidispatch\.so'`. Confirm both `arm64-v8a` and `x86_64` `libpace_client_core.so` plus `libjnidispatch.so` are packaged.
- **Verify cold launch and preview screens on an isolated emulator.** Never run bare `adb` or kill an emulator another session started. Check `adb devices`, choose an unused even port (e.g. `5572`), launch `emulator -avd <avd-name> -port 5572 -read-only -no-window -no-audio -gpu swiftshader_indirect -no-boot-anim -no-snapshot-load -no-snapshot-save` (or create a disposable AVD with `avdmanager`), pin every command to `adb -s emulator-5572`, install `app-debug.apk`, confirm `am start -W -n com.pace.voice/.MainActivity` has zero `FATAL EXCEPTION`/`UnsatisfiedLinkError` in `logcat`, capture `--es preview_screen` screenshots (`walk`, `sheet`, `settings`, `pair`, `keys`) via `exec-out screencap -p`, inspect each PNG visually, and terminate only your own instance with `adb -s emulator-5572 emu kill`.

## Gotchas

- **Shared emulator collisions:** Always pass `-port <unused-port> -read-only -no-snapshot-load -no-snapshot-save` and pin every `adb` command to `-s emulator-<port>`. Bare `adb` can attach to or kill another session's running AVD.
- **Verified-unreachable physical hardware audio:** Real Bluetooth HFP/LE Audio acoustic echo cancellation, cellular/Wi-Fi handoffs, pocket-locked battery longevity, and camera QR decode under glare require a physical Android phone paired to a live `pace` daemon. Unit tests use `FakePaceClientGateway`, and emulator checks cover native library loading, Keystore initialization, Compose layout, and runtime stability.
- **Release `.symtab` stripping:** `[profile.release]` uses `strip = "symbols"`, so `scripts/build-android-core.sh --android` generates Kotlin bindings from the unstripped host debug cdylib of the same crate sources.
