#!/usr/bin/env bash
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "${SCRIPT_DIR}/.." && pwd)"

if [[ -n "${TEST_SRCDIR:-}" && -f "${TEST_SRCDIR}/_main/e2e/local_llm_e2e.py" ]]; then
  PY_SCRIPT="${TEST_SRCDIR}/_main/e2e/local_llm_e2e.py"
elif [[ -f "${SCRIPT_DIR}/local_llm_e2e.py" ]]; then
  PY_SCRIPT="${SCRIPT_DIR}/local_llm_e2e.py"
else
  echo "error: unable to locate e2e/local_llm_e2e.py" >&2
  exit 1
fi

if [[ -z "${TABD_BIN:-}" ]]; then
  if [[ -x "${REPO_ROOT}/target/release/tabd" ]]; then
    TABD_BIN="${REPO_ROOT}/target/release/tabd"
  elif [[ -x "${REPO_ROOT}/target/debug/tabd" ]]; then
    TABD_BIN="${REPO_ROOT}/target/debug/tabd"
  elif [[ -x "/Users/avestabarzegar/.cargo/bin/tabd" ]]; then
    TABD_BIN="/Users/avestabarzegar/.cargo/bin/tabd"
  elif [[ -x "${HOME:-}/.cargo/bin/tabd" ]]; then
    TABD_BIN="${HOME}/.cargo/bin/tabd"
  elif command -v tabd >/dev/null 2>&1; then
    TABD_BIN="$(command -v tabd)"
  else
    echo "error: tabd binary not found; set TABD_BIN or build with cargo build --release" >&2
    exit 1
  fi
fi
export TABD_BIN

exec python3 "${PY_SCRIPT}" "$@"
