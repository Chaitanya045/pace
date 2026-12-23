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

parse_flags() {
  while [[ $# -gt 0 ]]; do
    case "$1" in
      --run-id) RUN_ID="$2"; shift 2 ;;
      --port) PORT="$2"; shift 2 ;;
      --proof-dir) PROOF_DIR="$2"; shift 2 ;;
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

case "$subcmd" in
  launch)
    parse_flags "$@"
    SDIR="$(state_dir)"
    mkdir -p "$SDIR" "$PROOF_DIR"
    if [[ -f "$SDIR/state.env" ]]; then
      echo "Run $RUN_ID already has state at $SDIR/state.env; run cleanup first." >&2
      exit 1
    fi
    if [[ ! -x "$PACE_BIN" ]]; then
      (cd "$REPO_ROOT" && cargo build --release)
    fi
    if [[ ! -f "$SIM_SCRIPT" ]]; then
      echo "Missing simulator script: $SIM_SCRIPT" >&2
      exit 1
    fi
    SIM_PY="${SIM_PYTHON:-python3}"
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
    doc_json="$("$PACE_BIN" doctor --json 2>&1)"
    echo "{\"run_id\":\"$RUN_ID\",\"sim_pid\":$SIM_PID,\"sim_pid_alive\":$alive,\"sim_port\":$SIM_PORT,\"sim_http_ok\":$sim_ok,\"pace_version\":\"$bin_ver\",\"doctor\":$doc_json}"
    if [[ "$alive" != "true" || "$sim_ok" != "true" ]]; then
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
    echo "Usage: control-pace.sh {launch|doctor|cli -- <args>|sim-state|cleanup} [--run-id ID] [--port PORT] [--proof-dir DIR]" >&2
    exit 2
    ;;
esac
