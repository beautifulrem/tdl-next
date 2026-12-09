#!/usr/bin/env bash
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"

# TDLN_BIN and TDLN_MOCK_DC_BIN name the binaries under test; when unset, the
# harness falls back to target/debug, then target/release.
export PYTHONPATH="$SCRIPT_DIR${PYTHONPATH:+:$PYTHONPATH}"

# Prepend $SCRIPT_DIR only when the caller gave no explicit file/dir/nodeid target.
has_target=0
skip_next=0
after_dd=0
for arg in "$@"; do
    if [[ $after_dd -eq 1 ]]; then
        has_target=1
        break
    fi
    if [[ $skip_next -eq 1 ]]; then
        skip_next=0
        continue
    fi
    case "$arg" in
        --)
            after_dd=1
            ;;
        -k|-m|-c|-o|-n|-p|-r|-W|--assert|--basetemp|--capture|--code-highlight|--color|--confcutdir|--config-file|--deselect|--doctest-glob|--doctest-report|--durations|--durations-min|--ignore|--ignore-glob|--import-mode|--junit-prefix|--junit-xml|--junitprefix|--junitxml|--last-failed-no-failures|--lfnf|--log-auto-indent|--log-cli-date-format|--log-cli-format|--log-cli-level|--log-date-format|--log-disable|--log-file|--log-file-date-format|--log-file-format|--log-file-level|--log-file-mode|--log-format|--log-level|--max-warnings|--maxfail|--override-ini|--pastebin|--pdbcls|--pythonwarnings|--report-chars|--rootdir|--show-capture|--tb|--verbosity)
            skip_next=1
            ;;
        -*)
            # Bundled short flags ending in a value-taking flag (e.g. -vk), excluding
            # attached values whose last char happens to be in [kmconprW] (e.g. -Werror, -rp).
            if [[ "$arg" =~ ^-[^-kmconprW]*[kmconprW]$ ]]; then
                skip_next=1
            fi
            ;;
        *)
            if [[ "$arg" == *::* || "${arg%%::*}" == *.py || -d "$arg" ]]; then
                has_target=1
                break
            fi
            ;;
    esac
done

if [[ $has_target -eq 1 ]]; then
    PYTEST_ARGS=(-c "$SCRIPT_DIR/pyproject.toml" --rootdir="$SCRIPT_DIR" "$@")
else
    PYTEST_ARGS=("$SCRIPT_DIR" "$@")
fi

if [[ -n "${TDLN_E2E_PYTHON:-}" ]]; then
    exec "$TDLN_E2E_PYTHON" -m pytest "${PYTEST_ARGS[@]}"
fi

if ! command -v uv >/dev/null 2>&1; then
    echo "Error: 'uv' is required to run E2E tests (or set TDLN_E2E_PYTHON)" >&2
    exit 2
fi

exec uv run --locked --no-active --project "$SCRIPT_DIR" pytest "${PYTEST_ARGS[@]}"
