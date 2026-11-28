# Go `tdl` Compatibility & Behavioral Differences

TDL Next (`next`) maintains high CLI and data compatibility with Go `tdl` (`iyear/tdl` / `beautifulrem/tdl` @ `77cb441be6`) while prioritizing **security-by-default**, **protocol correctness**, and **clean native Rust design**.

---

## 1. Preserved Go `tdl` Parity

| Area | Preserved Behavior in TDL Next | Source |
|---|---|---|
| **Commands & Aliases** | `login` (`-T desktop\|code\|qr`, hidden `--code`), `logout`, `dl` (`download`), `up` (`upload`), `fwd` (`forward`), `chat ls\|export\|users`, `backup`, `recover`, `migrate`, `update` (`upgrade`), `extension` (`extensions`, `ext`), `version`, `help` | `crates/tdl-cli/src/cli.rs` |
| **Global Flags & `TDL_*` Envs** | `-n/--ns` (`TDL_NS`), `--storage` (`TDL_STORAGE`), `--proxy` (`TDL_PROXY`), `--ntp` (`TDL_NTP`), `--reconnect-timeout` (`TDL_RECONNECT_TIMEOUT`), `-t/--threads` (`TDL_THREADS`), `-l/--limit` (`TDL_LIMIT`), `--pool` (`TDL_POOL`), `--delay` (`TDL_DELAY`), `-s/--size` (`TDL_SIZE`), `--template` (`TDL_TEMPLATE`), `--debug`/`--verbose` (`TDL_DEBUG`), `--disable-progress-ps` (`TDL_DISABLE_PROGRESS_PS`) | `crates/tdl-cli/src/cli.rs`, `crates/tdl-core/src/config.rs` |
| **`expr` Filters & Routers** | Clean-room Go `github.com/expr-lang/expr` compatible evaluator (`--filter`, `--to`, `--edit`, `--caption`, `-` field introspection) for `EnvMessage`, `UploadEnv`, `ForwardEnv`, `ChatDialog` | `crates/tdl-core/src/expr.rs` |
| **`UploadEnv.FileName` Parity** | `UploadEnv.FileName` exposes the filename **stem without extension** (matching Go `app/up/up.go:151`) so existing `--to` / `--caption` expressions behave identically | `crates/tdl-engine/src/services/up.rs:617-620, 657-659` |
| **`text/template` & `tplfunc`** | Compatible `{{ .DialogID }}_{{ .MessageID }}_{{ filenamify .FileName }}` default template and functions (`filenamify`, `replace`, `snakecase`, `kebabcase`, `camelcase`, Go binary byte & date formatters) | `crates/tdl-core/src/template.rs` |
| **`forward` `send_existing_media` Parity** | `forward --edit` and unprotected `forward --mode clone` use server-side `send_existing_media` without downloading/re-uploading unless the source chat enforces `noforwards` (`ForwardsRestricted` / `DropAuthorForbidden`), matching Go `core/forwarder/forwarder.go:150-156` | `crates/tdl-engine/src/services/forward.rs:428-485` |
| **Legacy Storage & Backups** | Imports Go `bbolt` (`~/.tdl/data/`), `file` JSON KV, legacy `data.kv`, and `.backup.tdl` archives | `crates/tdl-storage/src/legacy/mod.rs` |

---

## 2. Explicit Differences & Breaking Changes

### 2.1 `ext` / `extension` / `extensions` Deprecation & Execution Block (`F25`)
- **Go `tdl` behavior**: Downloaded arbitrary unsigned binaries from GitHub and executed them as `tdl <ext>`, dumping raw session material into `/tmp`.
- **TDL Next behavior**: Deprecated and execution-blocked for security (`crates/tdl-cli/src/commands/extension.rs`):
  - `tdl ext list` (`ls`): Inspects `data_dir/extensions` (skipping symlinks) read-only and outputs deprecation guidance (`--json` / `--jsonl` supported).
  - `tdl ext install` / `upgrade`: Refuses path traversal (`2`), prints a deprecation/security block notice to `stderr`, and exits `1` (or exits `0` cleanly under `--dry-run` with no side effects).
  - `tdl ext remove`: Safely removes verified non-symlink direct subdirectories under `data_dir/extensions` (or previews under `--dry-run`).
  - `tdl <legacy-ext>`: Invoking an unknown/legacy extension subcommand exits `2` (`CliExit::Usage`) without spawning external binaries or writing session files to `/tmp`.
- **Alternative**: Compose native CLI commands (`--json`, `--jsonl`, `chat export`, `dl`, `up`, `forward`) or use `tdl tui`. See [Migration Guide](migration.md).

### 2.2 `dl --serve --port` Security-by-Default (`F23`)
- **Go `tdl` behavior**: Bound `0.0.0.0:8080` with no authentication, allowed arbitrary dialog/message IDOR access, did not sanitize `Content-Disposition`, and streamed `gotd/contrib/http_io` until EOF (breaking closed-end mid-file `Range` requests).
- **TDL Next behavior**:
  - Binds `127.0.0.1:<port>` exclusively by default (`allow_non_loopback: false`).
  - Requires `Authorization: Bearer <token>` on every request (printed on startup or emitted in `--json`/`--jsonl`).
  - Enforces a strict `ServeAllowlist` of pre-resolved `(dialog_id, message_id)` pairs (rejecting unauthorized IDs).
  - Sanitizes `Content-Disposition` (ASCII fallback + RFC 5987 `filename*=` + Bidi control stripping) and supports exact RFC 9110 single/multipart `Range` and `If-Range`.

### 2.3 `-s` / `--size` Download Chunk Ceiling (`512 KiB`)
- **Go `tdl` behavior**: Defaulted `--size` to `512 KiB` (`524_288`), allowing download sizes up to `1 MiB` (`1_048_576`).
- **TDL Next behavior**: Defaults to `524_288` (`512 KiB`) and enforces `MAX_DOWNLOAD_CHUNK_SIZE = 524_288` (`tdl-protocol/src/chunk.rs:8`).
- **Reason**: Unpatched `grammers-mtproto 0.12.0` (`Message::MAX_BODY_SIZE = 1_044_368`) panics on full `1 MiB` `upload.file` responses (`1_048_604` serialized bytes, `+4,236 B` overflow; see [ADR 0001 §3.3](adr/0001-protocol-backend.md#33-512-kib-vs-1-mib-chunk-ceiling-measured-poc-evidence)). Passing `--size 1048576` is rejected at validation time with exit code `2`.

### 2.4 `TDL_STORAGE` Environment Variable Format
- **Go `tdl` behavior**: `TDL_STORAGE` accepted JSON (`{"type":"bolt","path":"..."}`), while `--storage` accepted `type=bolt,path=...`.
- **TDL Next behavior**: Both `--storage` and `TDL_STORAGE` use Go-flag syntax: `sqlite`, `bolt`/`bbolt`, `file`, or `type=<kind>,path=<path>` (`crates/tdl-core/src/config.rs:236-278, 475-479`). Legacy `bolt`/`file` specs trigger migration/compat handling rather than writing unencrypted `0o644` JSON files.

### 2.5 `dl --skip-same` Post-Rewrite Ordering
- **Go `tdl` behavior**: Checked `--skip-same` before `--rewrite-ext` adjusted the extension, causing false misses when extensions were rewritten.
- **TDL Next behavior**: `dl --skip-same` checks size/filename equality **after** `--rewrite-ext` resolves the final destination filename (`crates/tdl-engine/src/services/dl.rs:334-344, 756-818`).

### 2.6 `completion`, `doctor`, `tui`, and `account` Commands
- **`completion <SHELL>`**: Replaces Go's hidden `completion` / `gen doc` flags with first-class `bash`, `zsh`, `fish`, `powershell`, and `elvish` completion output on `stdout`.
- **`doctor` & `tui`**: New native commands for diagnostics and fullscreen TUI.
- **`account ls` / `account logout`**: Clean structured namespace management alongside top-level `logout`.

---

## 3. Go Baseline Defects Fixed in TDL Next

| Go `tdl` Defect | TDL Next Fix |
|---|---|
| `core/dcpool/dcpool.go`: `Takeout()` self-deadlock + shared RPC/media socket + ignored `media_only` | `MediaLanePool` isolates per-DC media sockets (`media_only` preferred); `takeout.rs` holds zero locks across RPCs |
| `core/downloader/progress.go:49`: unconditional `200ms` sleep on chunks `< 1 MiB` | Removed completely (`S5_dl_50x64kib` bottleneck eliminated) |
| `core/downloader/downloader.go:47`: silent error swallowing returning exit `0` | Total/single failure propagates as typed `EngineError` (exit `2`/`4`/`5`/`6`); mixed partial-batch `dl` failure emits `DlSummaryJson.failed` (or `stderr` summary) and exits `1` |
| `core/util/netutil/netutil.go:11`: `InsecureSkipVerify: true` on HTTPS proxy | Strict `rustls` + `rustls-native-certs` verification (`tls_verify = false` rejected) |
| `pkg/kv/file.go`: `0644`/`0777` permissions & lost concurrent writes | SQLite WAL single-writer actor + `SecretStore` (`keyring` / `0o600` vault) |
| `app/forward`: `thread=0` `ReplyTo` bug on non-topic forwards | Properly omits `ReplyTo` when target thread is absent/0 |
| `tpath_linux.go:32`: literal `~` in Linux snap `tdata` glob | Expands `<home>/snap/telegram-desktop/*/` properly |
| `tutil.go:35-65`: `t.me/c/<id>/<msg>?comment=` passes `"c"` as peer | Parses numeric channel IDs and `?comment=` / `?thread=` accurately |
| `update`: targets `iyear/tdl`, requires root, skips verification | Targets `beautifulrem/tdl`, checks user writability, verifies `tdl_checksums.txt` SHA-256 |
