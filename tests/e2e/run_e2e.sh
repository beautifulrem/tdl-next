#!/usr/bin/env bash
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"

# TDLN_BIN and TDLN_MOCK_DC_BIN name the binaries under test; when unset, the
# harness falls back to target/debug, then target/release.
export PYTHONPATH="$SCRIPT_DIR${PYTHONPATH:+:$PYTHONPATH}"
if [[ -n "${TDLN_E2E_PYTHON:-}" ]]; then
    exec "$TDLN_E2E_PYTHON" -m pytest "$SCRIPT_DIR" "$@"
fi

if ! command -v uv >/dev/null 2>&1; then
    echo "Error: 'uv' is required to run E2E tests (or set TDLN_E2E_PYTHON)" >&2
    exit 2
fi

exec uv run --locked --no-active --project "$SCRIPT_DIR" pytest "$SCRIPT_DIR" "$@"
