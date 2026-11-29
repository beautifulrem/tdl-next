#!/usr/bin/env bash
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "$SCRIPT_DIR/../.." && pwd)"

export TDLN_E2E_TARGET="${TDLN_E2E_TARGET:-rust}"
if [[ "$TDLN_E2E_TARGET" != "rust" ]]; then
    echo "Error: TDLN_E2E_TARGET must be 'rust' (got: '$TDLN_E2E_TARGET')" >&2
    exit 2
fi

if [[ -z "${TDLN_BIN:-}" && "$TDLN_E2E_TARGET" == "rust" ]]; then
    if [[ -x "$REPO_ROOT/target/debug/tdln" ]]; then
        export TDLN_BIN="$REPO_ROOT/target/debug/tdln"
    elif [[ -x "$REPO_ROOT/target/release/tdln" ]]; then
        export TDLN_BIN="$REPO_ROOT/target/release/tdln"
    fi
fi

if [[ -z "${TDLN_MOCK_DC_BIN:-}" && -n "${TDL_MOCK_DC_BIN:-}" ]]; then
    export TDLN_MOCK_DC_BIN="$TDL_MOCK_DC_BIN"
fi

if [[ -z "${TDLN_MOCK_DC_BIN:-}" && "$TDLN_E2E_TARGET" == "rust" ]]; then
    if [[ -x "$REPO_ROOT/target/debug/tdl-mock-dc" ]]; then
        export TDLN_MOCK_DC_BIN="$REPO_ROOT/target/debug/tdl-mock-dc"
    elif [[ -x "$REPO_ROOT/target/release/tdl-mock-dc" ]]; then
        export TDLN_MOCK_DC_BIN="$REPO_ROOT/target/release/tdl-mock-dc"
    fi
fi
if [[ -n "${TDLN_MOCK_DC_BIN:-}" ]]; then
    export TDL_MOCK_DC_BIN="$TDLN_MOCK_DC_BIN"
fi

export PYTHONPATH="$SCRIPT_DIR${PYTHONPATH:+:$PYTHONPATH}"
if [[ -n "${TDLN_E2E_PYTHON:-}" ]]; then
    exec "$TDLN_E2E_PYTHON" -m pytest "$SCRIPT_DIR" "$@"
fi

if ! command -v uv >/dev/null 2>&1; then
    echo "Error: 'uv' is required to run E2E tests (or set TDLN_E2E_PYTHON)" >&2
    exit 2
fi

exec uv run --locked --no-active --project "$SCRIPT_DIR" pytest "$SCRIPT_DIR" "$@"
