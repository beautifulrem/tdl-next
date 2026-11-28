#!/usr/bin/env bash
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "$SCRIPT_DIR/../.." && pwd)"
VENV_DIR="$SCRIPT_DIR/.venv"
STAMP_FILE="$VENV_DIR/.deps_stamp"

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

if [[ -n "${TDL_E2E_PYTHON:-}" ]]; then
    PYTHON_BIN="$TDL_E2E_PYTHON"
else
    if ! command -v uv >/dev/null 2>&1; then
        echo "Error: 'uv' is required to manage $VENV_DIR (or set TDL_E2E_PYTHON)" >&2
        exit 2
    fi

    PYPROJECT_HASH="$(shasum -a 256 "$SCRIPT_DIR/pyproject.toml" 2>/dev/null | awk '{print $1}' || sha256sum "$SCRIPT_DIR/pyproject.toml" | awk '{print $1}')"
    if [[ ! -x "$VENV_DIR/bin/python" ]]; then
        uv venv --python 3.13 "$VENV_DIR" >/dev/null
    fi

    if [[ ! -f "$STAMP_FILE" ]] || [[ "$(cat "$STAMP_FILE")" != "$PYPROJECT_HASH" ]]; then
        DEPS=("pytest>=8.3" "cryptography>=49.0" "aiohttp>=3.14" "zstandard>=0.25")
        if ! uv pip install --python "$VENV_DIR/bin/python" --offline "${DEPS[@]}" >/dev/null 2>&1; then
            uv pip install --python "$VENV_DIR/bin/python" "${DEPS[@]}" >/dev/null
        fi
        printf '%s' "$PYPROJECT_HASH" > "$STAMP_FILE"
    fi
    PYTHON_BIN="$VENV_DIR/bin/python"
fi

export PYTHONPATH="$SCRIPT_DIR${PYTHONPATH:+:$PYTHONPATH}"
exec "$PYTHON_BIN" -m pytest "$SCRIPT_DIR" "$@"
