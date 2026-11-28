#!/usr/bin/env bash
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "$SCRIPT_DIR/../.." && pwd)"

export TDL_E2E_TARGET="${TDL_E2E_TARGET:-rust}"
if [[ "$TDL_E2E_TARGET" != "rust" ]]; then
    echo "Error: TDL_E2E_TARGET must be 'rust' (got: '$TDL_E2E_TARGET')" >&2
    exit 2
fi

if [[ -z "${TDL_BIN:-}" && "$TDL_E2E_TARGET" == "rust" ]]; then
    if [[ -x "$REPO_ROOT/target/debug/tdl" ]]; then
        export TDL_BIN="$REPO_ROOT/target/debug/tdl"
    elif [[ -x "$REPO_ROOT/target/release/tdl" ]]; then
        export TDL_BIN="$REPO_ROOT/target/release/tdl"
    fi
fi

if [[ -z "${TDL_MOCK_DC_BIN:-}" && "$TDL_E2E_TARGET" == "rust" ]]; then
    if [[ -x "$REPO_ROOT/target/debug/tdl-mock-dc" ]]; then
        export TDL_MOCK_DC_BIN="$REPO_ROOT/target/debug/tdl-mock-dc"
    elif [[ -x "$REPO_ROOT/target/release/tdl-mock-dc" ]]; then
        export TDL_MOCK_DC_BIN="$REPO_ROOT/target/release/tdl-mock-dc"
    fi
fi

export PYTHONPATH="$SCRIPT_DIR${PYTHONPATH:+:$PYTHONPATH}"
if [[ -n "${TDL_E2E_PYTHON:-}" ]]; then
    exec "$TDL_E2E_PYTHON" -m pytest "$SCRIPT_DIR" "$@"
fi

if ! command -v uv >/dev/null 2>&1; then
    echo "Error: 'uv' is required to run E2E tests (or set TDL_E2E_PYTHON)" >&2
    exit 2
fi

exec uv run --locked --project "$SCRIPT_DIR" pytest "$SCRIPT_DIR" "$@"
