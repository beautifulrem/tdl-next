# Live Telegram E2E Tests (`Not Run / Blocked` by Default)

These tests exercise the real `tdl` executable against live Telegram servers.
Because this repository bundles no Telegram API credentials or test accounts,
all `@pytest.mark.live_telegram` tests are gated by `tests/e2e/conftest.py` and
reported as **`Not Run / Blocked`** unless explicitly enabled.

## Prerequisites

1. A dedicated **test Telegram account** (never use a primary/production account).
2. Authorized Telegram API credentials:
   - `TDL_LIVE_TESTS=1`
   - `TDL_API_ID=<numeric_api_id>`
   - `TDL_API_HASH=<32_char_api_hash>`
3. An existing authorized session (either in default `$HOME` via `TDL_LIVE_HOME=/path/to/home` or via `TDL_LIVE_STORAGE`).

## Optional Environment Variables

| Variable | Purpose | Default |
|---|---|---|
| `TDL_BIN` | Path to compiled `tdl` binary | `target/debug/tdl` or `target/release/tdl` |
| `TDL_LIVE_HOME` | Override `HOME` to reuse an authenticated test session (automatically clears sandbox `XDG_*_HOME` overrides; forwards host `XDG_*_HOME` when `TDL_LIVE_HOME == $HOME`) | Isolated pytest `sandbox.home` |
| `TDL_LIVE_NS` | Namespace passed via `-n <ns>` | `default` |
| `TDL_LIVE_STORAGE` | Storage spec passed via `--storage <spec>` (overrides home/XDG session discovery) | Binary default |
| `TDL_LIVE_UPLOAD_CHAT` | Target chat for 4 KiB upload probe | `me` (Saved Messages) |
| `TDL_LIVE_DL_URL` | Optional `t.me/...` message URL for small download verification | Unset (upload-only check) |
| `TDL_LIVE_DL_SHA256` | Optional expected SHA-256 hex digest for the file downloaded from `TDL_LIVE_DL_URL` | Unset (non-empty file check) |
| `TDL_LIVE_FORWARD_FROM` | Optional `t.me/...` message URL for `forward --dry-run` | Unset (skips dry-run sub-case) |
| `TDL_PROXY` | Proxy URL (`socks5://...` or `http://...`) if required | Direct |

## Running

Verify default blocked gating (no credentials):

```bash
env -u TDL_LIVE_TESTS -u TDL_API_ID -u TDL_API_HASH ./tests/e2e/run_e2e.sh -m live_telegram -v
```

Run live Telegram tests with authorized test credentials:

```bash
TDL_LIVE_TESTS=1 TDL_API_ID=<id> TDL_API_HASH=<hash> TDL_LIVE_HOME=$HOME ./tests/e2e/run_e2e.sh -m live_telegram -v
```

## Safety Rules

- Never commit `TDL_API_ID`, `TDL_API_HASH`, session files, `.backup.tdl`, or phone numbers to Git.
- `test_live_forward_dry_run` strictly uses `--dry-run`; `test_live_small_download_and_upload` uploads only a 4 KiB deterministic payload to `me` (or `TDL_LIVE_UPLOAD_CHAT`).
