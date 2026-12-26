#!/usr/bin/env bash
set -euo pipefail

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
MODE="android"
OUT_DIR="$REPO_ROOT/target/uniffi/kotlin"
JNI_OUT_DIR="$REPO_ROOT/target/android/jniLibs"

usage() {
  cat <<'EOF'
Usage: scripts/build-android-core.sh [OPTIONS]

Build the Android-only `pace-client-core` native library and generate UniFFI Kotlin bindings.

Options:
  --check-kotlin-only     Build host cdylib and generate/verify Kotlin bindings without Android NDK.
  --android               Build arm64-v8a + x86_64 Android `.so` libraries via cargo-ndk and generate Kotlin bindings (default).
  --out-dir DIR           Output directory for generated Kotlin bindings (default: target/uniffi/kotlin).
  --jni-out-dir DIR       Output directory for Android jniLibs (default: target/android/jniLibs).
  -h, --help              Show this help message.
EOF
}

while [[ $# -gt 0 ]]; do
  case "$1" in
    --check-kotlin-only)
      MODE="check-kotlin-only"
      shift
      ;;
    --android)
      MODE="android"
      shift
      ;;
    --out-dir)
      if [[ $# -lt 2 ]]; then
        echo "Error: --out-dir requires a directory argument." >&2
        exit 2
      fi
      OUT_DIR="$2"
      shift 2
      ;;
    --jni-out-dir)
      if [[ $# -lt 2 ]]; then
        echo "Error: --jni-out-dir requires a directory argument." >&2
        exit 2
      fi
      JNI_OUT_DIR="$2"
      shift 2
      ;;
    -h|--help)
      usage
      exit 0
      ;;
    *)
      echo "Error: unknown argument '$1'" >&2
      usage >&2
      exit 2
      ;;
  esac
done

generate_and_verify_kotlin() {
  local library_path="$1"
  if [[ ! -f "$library_path" ]]; then
    echo "Error: expected compiled library at $library_path" >&2
    exit 1
  fi

  mkdir -p "$OUT_DIR"
  echo "Generating UniFFI Kotlin bindings from: $library_path"
  cargo run --manifest-path "$REPO_ROOT/Cargo.toml" --locked \
    -p pace-client-core --features bindgen-cli --bin uniffi-bindgen -- \
    generate --library "$library_path" --language kotlin \
    --config "$REPO_ROOT/crates/pace-client-core/uniffi.toml" \
    --out-dir "$OUT_DIR"

  local kt_files
  kt_files="$(find "$OUT_DIR" -type f -name '*.kt' -size +0c | sort)"
  if [[ -z "$kt_files" ]]; then
    echo "Error: no non-empty .kt files generated under $OUT_DIR" >&2
    exit 1
  fi

  echo "Generated Kotlin bindings:"
  echo "$kt_files"
}

if [[ "$MODE" == "check-kotlin-only" ]]; then
  echo "Building host pace-client-core cdylib for Kotlin bindgen check..."
  cargo build --manifest-path "$REPO_ROOT/Cargo.toml" --locked -p pace-client-core --lib

  case "$(uname -s)" in
    Darwin)
      CDYLIB="$REPO_ROOT/target/debug/libpace_client_core.dylib"
      ;;
    Linux)
      CDYLIB="$REPO_ROOT/target/debug/libpace_client_core.so"
      ;;
    *)
      if [[ -f "$REPO_ROOT/target/debug/libpace_client_core.so" ]]; then
        CDYLIB="$REPO_ROOT/target/debug/libpace_client_core.so"
      elif [[ -f "$REPO_ROOT/target/debug/libpace_client_core.dylib" ]]; then
        CDYLIB="$REPO_ROOT/target/debug/libpace_client_core.dylib"
      else
        echo "Error: unsupported host OS '$(uname -s)' and no debug cdylib found." >&2
        exit 1
      fi
      ;;
  esac

  generate_and_verify_kotlin "$CDYLIB"
  exit 0
fi

# Android NDK build mode
if ! command -v cargo-ndk >/dev/null 2>&1; then
  echo "Error: cargo-ndk is not installed. Install it with: cargo install cargo-ndk" >&2
  exit 1
fi

NDK_DIR="${ANDROID_NDK_HOME:-${ANDROID_NDK_ROOT:-}}"
if [[ -z "$NDK_DIR" || ! -d "$NDK_DIR" ]]; then
  echo "Error: ANDROID_NDK_HOME (or ANDROID_NDK_ROOT) is not set to a valid Android NDK directory." >&2
  exit 1
fi

# Generate stable per-ABI CMake toolchain shims under target/ so CMake's try_compile,
# libopus_sys (bundled-opus), and incremental rebuilds always receive the exact ABI and API level
# matching minSdk = 26 without referencing deleted temp paths.
TOOLCHAIN_DIR="$REPO_ROOT/target/android/cmake-toolchains"
mkdir -p "$TOOLCHAIN_DIR"

cat > "$TOOLCHAIN_DIR/arm64-v8a.cmake" <<EOF
set(ANDROID_ABI "arm64-v8a" CACHE STRING "" FORCE)
set(ANDROID_PLATFORM "android-26" CACHE STRING "" FORCE)
include("${NDK_DIR}/build/cmake/android.toolchain.cmake")
EOF

cat > "$TOOLCHAIN_DIR/x86_64.cmake" <<EOF
set(ANDROID_ABI "x86_64" CACHE STRING "" FORCE)
set(ANDROID_PLATFORM "android-26" CACHE STRING "" FORCE)
include("${NDK_DIR}/build/cmake/android.toolchain.cmake")
EOF

export ANDROID_NDK="$NDK_DIR"
export ANDROID_NDK_ROOT="$NDK_DIR"
export CMAKE_TOOLCHAIN_FILE_aarch64_linux_android="$TOOLCHAIN_DIR/arm64-v8a.cmake"
export CMAKE_TOOLCHAIN_FILE_x86_64_linux_android="$TOOLCHAIN_DIR/x86_64.cmake"
if [[ -z "${CMAKE_GENERATOR:-}" ]]; then
  if command -v ninja >/dev/null 2>&1; then
    export CMAKE_GENERATOR="Ninja"
  else
    export CMAKE_GENERATOR="Unix Makefiles"
    if [[ -z "${CMAKE_MAKE_PROGRAM:-}" ]] && command -v make >/dev/null 2>&1; then
      export CMAKE_MAKE_PROGRAM="$(command -v make)"
    fi
  fi
fi

mkdir -p "$JNI_OUT_DIR"
echo "Building Android native libraries (arm64-v8a, x86_64) into $JNI_OUT_DIR..."
cargo ndk -P 26 -t arm64-v8a -t x86_64 -o "$JNI_OUT_DIR" build \
  --manifest-path "$REPO_ROOT/Cargo.toml" --locked --release \
  -p pace-client-core --features bundled-opus

ANDROID_CDYLIB="$JNI_OUT_DIR/arm64-v8a/libpace_client_core.so"
if [[ ! -f "$ANDROID_CDYLIB" ]]; then
  ANDROID_CDYLIB="$JNI_OUT_DIR/x86_64/libpace_client_core.so"
fi
if [[ ! -f "$ANDROID_CDYLIB" ]]; then
  echo "Error: expected compiled Android library under $JNI_OUT_DIR" >&2
  exit 1
fi

# Release profile strips `.symtab` which `uniffi-bindgen --library` scans, so build the
# unstripped host cdylib from the exact same crate sources to emit Kotlin bindings.
echo "Building unstripped host pace-client-core cdylib for UniFFI Kotlin metadata..."
cargo build --manifest-path "$REPO_ROOT/Cargo.toml" --locked -p pace-client-core --lib
case "$(uname -s)" in
  Darwin)
    HOST_CDYLIB="$REPO_ROOT/target/debug/libpace_client_core.dylib"
    ;;
  *)
    HOST_CDYLIB="$REPO_ROOT/target/debug/libpace_client_core.so"
    ;;
esac

generate_and_verify_kotlin "$HOST_CDYLIB"
