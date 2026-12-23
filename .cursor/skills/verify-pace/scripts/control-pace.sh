#!/usr/bin/env bash
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "$SCRIPT_DIR/../../../.." && pwd)"
PACE_BIN="${PACE_BIN:-$REPO_ROOT/target/release/pace}"
SIM_SCRIPT="$REPO_ROOT/tests/harness/sim_server.py"

subcmd="${1:-}"
shift || true

RUN_ID="${PACE_RUN_ID:-default}"
PORT="${PACE_SIM_PORT:-18790}"
PROOF_DIR="${PACE_PROOF_DIR:-/tmp/pace-verify-proof}"
CONFIG_PATH=""
ASSETS_DIR=""
T3_URL=""

parse_flags() {
  while [[ $# -gt 0 ]]; do
    case "$1" in
      --run-id) RUN_ID="$2"; shift 2 ;;
      --port) PORT="$2"; shift 2 ;;
      --proof-dir) PROOF_DIR="$2"; shift 2 ;;
      --config) CONFIG_PATH="$2"; shift 2 ;;
      --assets-dir) ASSETS_DIR="$2"; shift 2 ;;
      --t3-url) T3_URL="$2"; shift 2 ;;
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
  python3 -c 'import json,sys; print(json.dumps(sys.stdin.read().strip()))'
}

case "$subcmd" in
  launch)
    parse_flags "$@"
    SDIR="$(state_dir)"
    if [[ -f "$SDIR/state.env" ]]; then
      echo "Run $RUN_ID already has state at $SDIR/state.env; run cleanup first." >&2
      exit 1
    fi
    SIM_PY="${SIM_PYTHON:-python3}"
    if ! "$SIM_PY" -c "import aiohttp" >/dev/null 2>&1; then
      echo "Python '$SIM_PY' cannot import aiohttp; set SIM_PYTHON to a Python environment with aiohttp installed." >&2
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
    nohup "$SIM_PY" "$SIM_SCRIPT" --port "$PORT" >"$SDIR/sim.log" 2>&1 &
    SIM_PID=$!
    cat >"$SDIR/state.env" <<EOF
RUN_ID=$RUN_ID
SIM_PID=$SIM_PID
SIM_PORT=$PORT
PROOF_DIR=$PROOF_DIR
EOF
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
    echo "{\"launched\":true,\"run_id\":\"$RUN_ID\",\"sim_pid\":$SIM_PID,\"sim_port\":$PORT,\"proof_dir\":\"$PROOF_DIR\",\"state_dir\":\"$SDIR\"}"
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
    effective_t3_url="${T3_URL:-http://127.0.0.1:${SIM_PORT}}"
    doc_args+=("--t3-url" "$effective_t3_url")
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
    if [[ "$doc_rc" -eq 0 ]] && python3 -c 'import json,sys; json.load(open(sys.argv[1]))' "$tmp_out" >/dev/null 2>&1; then
      doc_ok=true
      doc_json="$(cat "$tmp_out")"
    else
      doc_err_json="$(json_str <"$tmp_err")"
      if [[ -s "$tmp_err" ]]; then
        cat "$tmp_err" >&2
      fi
    fi
    ver_json="$(printf '%s' "$bin_ver" | json_str)"
    echo "{\"run_id\":\"$RUN_ID\",\"sim_pid\":$SIM_PID,\"sim_pid_alive\":$alive,\"sim_port\":$SIM_PORT,\"sim_http_ok\":$sim_ok,\"pace_version\":$ver_json,\"doctor_ok\":$doc_ok,\"doctor_stderr\":$doc_err_json,\"doctor\":$doc_json}"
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
    echo "{\"cleaned\":true,\"run_id\":\"$RUN_ID\",\"proof_dir_preserved\":\"$PROOF_DIR\"}"
    ;;

  *)
    echo "Usage: control-pace.sh {launch|doctor|cli -- <args>|sim-state|sim-reset|cleanup} [--run-id ID] [--port PORT] [--proof-dir DIR] [--config FILE] [--assets-dir DIR] [--t3-url URL]" >&2
    exit 2
    ;;
esac
