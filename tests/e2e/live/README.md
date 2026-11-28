# Live Telegram tests

The tests in this directory run the real `tdl` binary against the live Telegram network. This page is for contributors who have a Telegram test account and want to check tdl-next end to end.

The repository contains no Telegram API credentials or test accounts. Every test marked `live_telegram` is therefore skipped by [`tests/e2e/conftest.py`](../conftest.py) and reported as `Not Run / Blocked` unless you enable it.

## What the tests do

| Test | What it runs |
|---|---|
| `test_live_auth_and_doctor` | `tdl doctor --json` and `tdl account ls --json` |
| `test_live_chat_ls_json` | `tdl chat ls -o json` |
| `test_live_small_download_and_upload` | Uploads a 4 KiB deterministic file to Saved Messages (or `TDL_LIVE_UPLOAD_CHAT`). If `TDL_LIVE_DL_URL` is set, also downloads that message and checks the file. |
| `test_live_forward_dry_run` | `tdl forward --dry-run` from `TDL_LIVE_FORWARD_FROM` to Saved Messages. Skipped if the variable is not set. |

The only message the tests send is the 4 KiB upload. The forward test always uses `--dry-run`.

## Requirements

1. A dedicated Telegram test account. Do not use your personal account.
2. Telegram API credentials for that account.
3. A session that is already logged in, found either through `TDL_LIVE_HOME` or through `TDL_LIVE_DATA_DIR`.

The tests run only when all three of these variables are set:

| Variable | Value |
|---|---|
| `TDL_LIVE_TESTS` | `1` |
| `TDL_API_ID` | Your numeric API ID |
| `TDL_API_HASH` | Your API hash |

## Optional variables

| Variable | Purpose | Default |
|---|---|---|
| `TDL_BIN` | Path to the `tdl` binary to test | `target/debug/tdl`, then `target/release/tdl` |
| `TDL_LIVE_HOME` | `HOME` directory that holds a logged-in session. The sandbox's `XDG_*_HOME` overrides are cleared; if it equals your own `$HOME`, your `XDG_*_HOME` values are passed through. | The isolated pytest sandbox home |
| `TDL_LIVE_NS` | Namespace, passed as `-n <ns>` | `default` |
| `TDL_LIVE_DATA_DIR` | Data directory forwarded via `TDL_DATA_DIR`. Takes precedence over the session found through `HOME` or XDG. | The binary's default |
| `TDL_LIVE_UPLOAD_CHAT` | Chat that receives the 4 KiB upload | `me` (Saved Messages) |
| `TDL_LIVE_DL_URL` | `t.me/...` message link to download | Unset: upload only |
| `TDL_LIVE_DL_SHA256` | Expected SHA-256 (hex) of the file downloaded from `TDL_LIVE_DL_URL` | Unset: only checks that the file is not empty |
| `TDL_LIVE_FORWARD_FROM` | `t.me/...` message link for the `forward --dry-run` test | Unset: test skipped |
| `TDL_PROXY` | Proxy URL (`socks5://...` or `http://...`) | Direct connection |

## Running

Check that the tests are skipped without credentials:

```sh
env -u TDL_LIVE_TESTS -u TDL_API_ID -u TDL_API_HASH ./tests/e2e/run_e2e.sh -m live_telegram -v
```

All four tests are skipped, and the summary includes this line:

```text
----------------- LIVE_TELEGRAM: Not Run / Blocked (4 test(s)) -----------------
```

Run the tests with your test account's credentials and session:

```sh
TDL_LIVE_TESTS=1 TDL_API_ID=<id> TDL_API_HASH=<hash> TDL_LIVE_HOME="$HOME" \
  ./tests/e2e/run_e2e.sh -m live_telegram -v
```

Run these commands from the repository root.

## Safety

- Never commit `TDL_API_ID`, `TDL_API_HASH`, session files, `.backup.tdl` files or phone numbers.
- Point `TDL_LIVE_HOME` or `TDL_LIVE_DATA_DIR` at the test account's session only.

## See also

- [Testing](../../../docs/testing.md)
- [Security](../../../docs/security.md)
