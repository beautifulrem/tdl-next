# Live Telegram E2E tests

The tests in this directory run the compiled **`tdln`** binary against production Telegram data centers. Because the repository stores zero credentials or live sessions, [`tests/e2e/conftest.py`](../conftest.py) skips all `live_telegram` tests unless explicitly enabled.

## Test cases

| Test | Actions |
|---|---|
| `test_live_auth_and_doctor` | Runs `tdln doctor --json` and `tdln account ls --json`. |
| `test_live_chat_ls_json` | Runs `tdln chat ls -o json`. |
| `test_live_small_download_and_upload` | Uploads a deterministic 4 KiB file to Saved Messages (or `TDLN_LIVE_UPLOAD_CHAT`), and downloads/verifies `TDLN_LIVE_DL_URL` when set. |
| `test_live_forward_dry_run` | Runs `tdln forward --dry-run` from `TDLN_LIVE_FORWARD_FROM` to Saved Messages (skipped when unset). |

Only the 4 KiB upload writes to Telegram; forwarding always uses `--dry-run`.

## Required environment variables

Use a **dedicated test account** (never a personal account) with an already-authenticated session in `TDLN_LIVE_HOME` or `TDLN_LIVE_DATA_DIR`:

| Variable | Value |
|---|---|
| `TDLN_LIVE_TESTS` | `1` |
| `TDLN_API_ID` | Numeric Telegram API ID |
| `TDLN_API_HASH` | Telegram API hash |

## Optional environment variables

| Variable | Purpose | Default |
|---|---|---|
| `TDLN_BIN` | Path to the `tdln` binary under test | `target/debug/tdln`, then `target/release/tdln` |
| `TDLN_LIVE_HOME` | `HOME` containing an authenticated `~/.tdl-next` session | Isolated pytest sandbox `HOME` |
| `TDLN_LIVE_NS` | Account namespace passed as `-n <ns>` | `default` |
| `TDLN_LIVE_DATA_DIR` | Data directory forwarded via `TDLN_DATA_DIR` | Binary default (`~/.tdl-next`) |
| `TDLN_LIVE_UPLOAD_CHAT` | Target chat for the 4 KiB upload | `me` (Saved Messages) |
| `TDLN_LIVE_DL_URL` | `t.me/...` message URL to download | Unset (upload only) |
| `TDLN_LIVE_DL_SHA256` | Expected hex SHA-256 of `TDLN_LIVE_DL_URL` | Unset (checks non-empty output) |
| `TDLN_LIVE_FORWARD_FROM` | `t.me/...` message URL for `forward --dry-run` | Unset (test skipped) |
| `TDLN_PROXY` | Upstream proxy URL (`socks5://...`, `http://...`, `https://...`) | Direct connection |

## Running from repository root

```sh
# Verify tests skip cleanly when credentials are absent
env -u TDLN_LIVE_TESTS -u TDLN_API_ID -u TDLN_API_HASH ./tests/e2e/run_e2e.sh -m live_telegram -v

# Execute against a dedicated test session
TDLN_LIVE_TESTS=1 TDLN_API_ID=<id> TDLN_API_HASH=<hash> TDLN_LIVE_HOME="/path/to/test-home" \
  ./tests/e2e/run_e2e.sh -m live_telegram -v
```

## Safety

- Never commit `TDLN_API_ID`, `TDLN_API_HASH`, `tdata` directories, `.backup.tdln` archives, or phone numbers.
- Point `TDLN_LIVE_HOME` or `TDLN_LIVE_DATA_DIR` strictly at an isolated test account.

See [Testing](../../../docs/testing.md) and [Security design](../../../docs/security.md).
