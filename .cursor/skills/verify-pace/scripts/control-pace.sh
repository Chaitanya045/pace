#!/usr/bin/env bash
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "$SCRIPT_DIR/../../../.." && pwd)"
PACE_BIN="${PACE_BIN:-$REPO_ROOT/target/release/pace}"
SIM_SCRIPT="$REPO_ROOT/tests/harness/sim_server.py"
PY_BIN="${SIM_PYTHON:-python3}"

subcmd="${1:-}"
shift || true

RUN_ID="${PACE_RUN_ID:-default}"
PORT="${PACE_SIM_PORT:-18790}"
PROOF_DIR="${PACE_PROOF_DIR:-/tmp/pace-verify-proof}"
CONFIG_PATH=""
ASSETS_DIR=""
T3_URL=""

require_val() {
  if [[ $# -lt 2 ]]; then
    echo "Missing value for flag: $1" >&2
    exit 2
  fi
}

parse_flags() {
  while [[ $# -gt 0 ]]; do
    case "$1" in
      --run-id) require_val "$@"; RUN_ID="$2"; shift 2 ;;
      --port) require_val "$@"; PORT="$2"; shift 2 ;;
      --proof-dir) require_val "$@"; PROOF_DIR="$2"; shift 2 ;;
      --config) require_val "$@"; CONFIG_PATH="$2"; shift 2 ;;
      --assets-dir) require_val "$@"; ASSETS_DIR="$2"; shift 2 ;;
      --t3-url) require_val "$@"; T3_URL="$2"; shift 2 ;;
      *) echo "Unknown flag: $1" >&2; exit 2 ;;
    esac
  done
}

state_dir() {
  echo "/tmp/pace-verify-${RUN_ID}"
}

load_state() {
  local sfile="$(state_dir)/state.env"
  if [[ ! -f "$sfile" ]]; then
    echo "No run state found at $sfile" >&2
    exit 1
  fi
  # shellcheck disable=SC1090
  source "$sfile"
}

json_str() {
  "$PY_BIN" -c 'import json,sys; print(json.dumps(sys.stdin.read().strip()))'
}

config_harness() {
  local cfg_path="$1"
  "$PY_BIN" - "$cfg_path" <<'PY' 2>/dev/null || echo "t3code"
import json, sys
try:
    with open(sys.argv[1], "r", encoding="utf-8") as f:
        data = json.load(f)
    h = data.get("coordinator", {}).get("harness", "t3code")
    print(h if isinstance(h, str) and h.strip() else "t3code")
except Exception:
    print("t3code")
PY
}

case "$subcmd" in
  launch)
    parse_flags "$@"
    SDIR="$(state_dir)"
    if [[ -f "$SDIR/state.env" ]]; then
      echo "Run $RUN_ID already has state at $SDIR/state.env; run cleanup first." >&2
      exit 1
    fi
    if ! "$PY_BIN" -c "import aiohttp" >/dev/null 2>&1; then
      echo "Python '$PY_BIN' cannot import aiohttp; set SIM_PYTHON to a Python environment with aiohttp installed." >&2
      exit 1
    fi
    mkdir -p "$SDIR" "$PROOF_DIR"
    if [[ ! -x "$PACE_BIN" ]]; then
      (cd "$REPO_ROOT" && cargo build --release)
    fi
    if [[ ! -f "$SIM_SCRIPT" ]]; then
      rm -rf "$SDIR"
      echo "Missing simulator script: $SIM_SCRIPT" >&2
      exit 1
    fi
    nohup "$PY_BIN" "$SIM_SCRIPT" --port "$PORT" >"$SDIR/sim.log" 2>&1 &
    SIM_PID=$!
    {
      printf 'RUN_ID=%q\n' "$RUN_ID"
      printf 'SIM_PID=%q\n' "$SIM_PID"
      printf 'SIM_PORT=%q\n' "$PORT"
      printf 'PROOF_DIR=%q\n' "$PROOF_DIR"
    } >"$SDIR/state.env"
    ready=0
    for _ in $(seq 1 50); do
      if ! kill -0 "$SIM_PID" 2>/dev/null; then
        echo "Simulator exited early; log:" >&2
        cat "$SDIR/sim.log" >&2 || true
        rm -rf "$SDIR"
        exit 1
      fi
      if curl -fsS "http://127.0.0.1:${PORT}/sim/state" >/dev/null 2>&1; then
        ready=1
        break
      fi
      sleep 0.1
    done
    if [[ "$ready" -ne 1 ]]; then
      echo "Timed out waiting for simulator readiness on port $PORT" >&2
      kill -TERM "$SIM_PID" 2>/dev/null || true
      rm -rf "$SDIR"
      exit 1
    fi
    run_id_json="$(printf '%s' "$RUN_ID" | json_str)"
    proof_json="$(printf '%s' "$PROOF_DIR" | json_str)"
    sdir_json="$(printf '%s' "$SDIR" | json_str)"
    echo "{\"launched\":true,\"run_id\":$run_id_json,\"sim_pid\":$SIM_PID,\"sim_port\":$PORT,\"proof_dir\":$proof_json,\"state_dir\":$sdir_json}"
    ;;

  doctor)
    parse_flags "$@"
    load_state
    alive=false
    if kill -0 "$SIM_PID" 2>/dev/null; then
      alive=true
    fi
    sim_ok=false
    if curl -fsS "http://127.0.0.1:${SIM_PORT}/sim/state" >/dev/null 2>&1; then
      sim_ok=true
    fi
    bin_ver="$("$PACE_BIN" --version 2>&1 || true)"
    doc_args=("doctor" "--json")
    if [[ -n "$CONFIG_PATH" ]]; then
      doc_args+=("--config" "$CONFIG_PATH")
    fi
    if [[ -n "$ASSETS_DIR" ]]; then
      doc_args+=("--assets-dir" "$ASSETS_DIR")
    fi
    if [[ -n "$T3_URL" ]]; then
      doc_args+=("--t3-url" "$T3_URL")
    elif [[ -z "$CONFIG_PATH" || "$(config_harness "$CONFIG_PATH")" == "t3code" ]]; then
      doc_args+=("--t3-url" "http://127.0.0.1:${SIM_PORT}")
    fi
    tmp_out="$(mktemp)"
    tmp_err="$(mktemp)"
    trap 'rm -f "$tmp_out" "$tmp_err"' EXIT
    set +e
    "$PACE_BIN" "${doc_args[@]}" >"$tmp_out" 2>"$tmp_err"
    doc_rc=$?
    set -e
    doc_ok=false
    doc_json="null"
    doc_err_json="\"\""
    if [[ "$doc_rc" -eq 0 ]] && "$PY_BIN" -c 'import json,sys; json.load(open(sys.argv[1]))' "$tmp_out" >/dev/null 2>&1; then
      doc_ok=true
      doc_json="$(cat "$tmp_out")"
    else
      doc_err_json="$(json_str <"$tmp_err")"
      if [[ -s "$tmp_err" ]]; then
        cat "$tmp_err" >&2
      fi
    fi
    run_id_json="$(printf '%s' "$RUN_ID" | json_str)"
    ver_json="$(printf '%s' "$bin_ver" | json_str)"
    echo "{\"run_id\":$run_id_json,\"sim_pid\":$SIM_PID,\"sim_pid_alive\":$alive,\"sim_port\":$SIM_PORT,\"sim_http_ok\":$sim_ok,\"pace_version\":$ver_json,\"doctor_ok\":$doc_ok,\"doctor_stderr\":$doc_err_json,\"doctor\":$doc_json}"
    if [[ "$alive" != "true" || "$sim_ok" != "true" || "$doc_ok" != "true" ]]; then
      exit 1
    fi
    ;;

  cli)
    if [[ "${1:-}" == "--" ]]; then
      shift
    fi
    if [[ ! -x "$PACE_BIN" ]]; then
      echo "PACE binary not found at $PACE_BIN" >&2
      exit 1
    fi
    if [[ -z "${PACE_PROOF_DIR:-}" && -n "${PACE_RUN_ID:-}" ]]; then
      sfile="$(state_dir)/state.env"
      if [[ -f "$sfile" ]]; then
        # shellcheck disable=SC1090
        source "$sfile"
      fi
    fi
    if [[ -n "${PACE_CAPTURE_NAME:-}" ]]; then
      mkdir -p "$PROOF_DIR"
      set +e
      "$PACE_BIN" "$@" >"$PROOF_DIR/${PACE_CAPTURE_NAME}.stdout" 2>"$PROOF_DIR/${PACE_CAPTURE_NAME}.stderr"
      rc=$?
      set -e
      echo "$rc" >"$PROOF_DIR/${PACE_CAPTURE_NAME}.exit"
      cat "$PROOF_DIR/${PACE_CAPTURE_NAME}.stdout"
      cat "$PROOF_DIR/${PACE_CAPTURE_NAME}.stderr" >&2
      exit "$rc"
    else
      exec "$PACE_BIN" "$@"
    fi
    ;;

  sim-state)
    parse_flags "$@"
    load_state
    curl -fsS "http://127.0.0.1:${SIM_PORT}/sim/state"
    ;;

  sim-reset)
    parse_flags "$@"
    load_state
    curl -fsS -X POST "http://127.0.0.1:${SIM_PORT}/sim/reset"
    ;;

  cleanup)
    parse_flags "$@"
    SDIR="$(state_dir)"
    if [[ -f "$SDIR/state.env" ]]; then
      # shellcheck disable=SC1090
      source "$SDIR/state.env"
      if [[ -n "${SIM_PID:-}" ]] && kill -0 "$SIM_PID" 2>/dev/null; then
        kill -TERM "$SIM_PID" 2>/dev/null || true
        for _ in $(seq 1 20); do
          if ! kill -0 "$SIM_PID" 2>/dev/null; then
            break
          fi
          sleep 0.1
        done
        if kill -0 "$SIM_PID" 2>/dev/null; then
          kill -KILL "$SIM_PID" 2>/dev/null || true
        fi
      fi
      rm -rf "$SDIR"
    fi
    run_id_json="$(printf '%s' "$RUN_ID" | json_str)"
    proof_json="$(printf '%s' "$PROOF_DIR" | json_str)"
    echo "{\"cleaned\":true,\"run_id\":$run_id_json,\"proof_dir_preserved\":$proof_json}"
    ;;

  *)
    echo "Usage: control-pace.sh {launch|doctor|cli -- <args>|sim-state|sim-reset|cleanup} [--run-id ID] [--port PORT] [--proof-dir DIR] [--config FILE] [--assets-dir DIR] [--t3-url URL]" >&2
    exit 2
    ;;
esac
