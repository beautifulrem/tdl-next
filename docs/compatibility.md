# Compatibility & Behavioral Differences

`tdl-next` preserves core CLI workflows, templates, expressions, and legacy storage imports from Go `tdl` (`iyear/tdl`) while hardening security, protocol correctness, and crash recovery.

---

## 1. Preserved Compatibility

| Area | Guaranteed Behavior | Implementation |
|---|---|---|
| **Commands & Aliases** | `login` (`-T desktop\|code\|qr`, hidden `--code`), `logout`, `dl` (`download`), `up` (`upload`), `fwd` (`forward`), `chat ls\|export\|users`, `backup`, `recover`, `migrate`, `update` (`upgrade`), `extension` (`extensions`, `ext`), `version`, `help` | `crates/tdl-cli/src/cli.rs` |
| **Global Flags & `TDL_*` Envs** | `-n/--ns`, `--storage`, `--proxy`, `--ntp`, `--reconnect-timeout`, `-t/--threads`, `-l/--limit`, `--pool`, `--delay`, `-s/--size`, `--template`, `--debug`/`--verbose`, `--disable-progress-ps` | `crates/tdl-cli/src/cli.rs`, `crates/tdl-core/src/config.rs` |
| **`expr` Filters & Routers** | Go `expr-lang/expr` compatible evaluator (`--filter`, `--to`, `--edit`, `--caption`, and `-` schema introspection) across `EnvMessage`, `UploadEnv`, `ForwardEnv`, and `ChatDialog` | `crates/tdl-core/src/expr.rs` |
| **`UploadEnv.FileName` Stem** | Exposes filename stem without extension so existing `--to` / `--caption` expressions behave identically | `crates/tdl-engine/src/services/up.rs` |
| **Go `text/template` & `tplfunc`** | Compatible `{{ .DialogID }}_{{ .MessageID }}_{{ filenamify .FileName }}` default template and helper functions (`filenamify`, `formatDate`, `replace`, `lower`, `snakecase`, `kebabcase`, `camelcase`) | `crates/tdl-core/src/template.rs` |
| **Server-Side Media Forwarding** | `forward --edit` and unprotected `forward --mode clone` reuse existing server-side media (`send_existing_media`) without re-uploading unless `noforwards` is active | `crates/tdl-engine/src/services/forward.rs` |
| **Legacy Storage & Backups** | Imports Go `bbolt` directories (`~/.tdl/data/`), JSON `file` KV stores, `data.kv`, and `.backup.tdl` archives | `crates/tdl-storage/src/legacy/mod.rs` |

---

## 2. Intentional Differences

1. **`dl --serve` Security-by-Default**: Binds `127.0.0.1:<port>` instead of `0.0.0.0`, requires `Authorization: Bearer <token>` on every request, restricts access to an explicit `(dialog_id, message_id)` allowlist, sanitizes `Content-Disposition`, and supports exact RFC 9110 single/multipart `Range` and `If-Range`.
2. **Legacy `ext` Execution Block**: `tdl ext install`, `upgrade`, and external binary execution are blocked to eliminate unsigned binary execution and `/tmp` session credential exposure. `tdl ext ls` and `tdl ext remove` remain supported.
3. **`512 KiB` Download Chunk Ceiling (`-s, --size`)**: Enforces `MAX_DOWNLOAD_CHUNK_SIZE = 524_288` (`512 KiB`, matching Go's default) so serialized `upload.file` RPC responses stay cleanly within `grammers-mtproto`'s `MAX_BODY_SIZE` (`1,044,368` B) without forking upstream crates ([ADR 0001](adr/0001-protocol-backend.md)).
4. **Unified `TDL_STORAGE` Syntax**: Accepts the same `type=<kind>,path=<path>` or `sqlite` syntax as `--storage` rather than raw JSON strings.
5. **Post-Rewrite `--skip-same` Check**: `dl --skip-same` evaluates existing files **after** `--rewrite-ext` resolves the MIME-corrected extension, fixing false misses when extensions change.
6. **Saved Messages Aliases (`me` / `self`)**: `-c me`, `-c self`, and `--to me` resolve directly via `users.getUsers([InputUserSelf])` instead of failing `contacts.resolveUsername`.
7. **First-Class `tui`, `doctor`, `account`, and `completion` Commands**: Added alongside `--json` / `--jsonl` output and deterministic exit codes (`0`–`6`, `130`, `143`).

---

## 3. Legacy Go `tdl` Defects Resolved in `tdl-next`

| Legacy Go Defect | Resolution in `tdl-next` |
|---|---|
| `Takeout()` mutex self-deadlock on fallback + shared RPC/media socket | Lock-free `TakeoutManager` across RPCs; `MediaLanePool` isolates per-DC media TCP lanes (`media_only` preferred) |
| Unconditional `200ms` sleep on chunks `< 1 MiB` | Removed (`50 × 64 KiB` burst drops from `5,058 ms` to `310 ms`) |
| Silent single-file download error swallowing (exiting `0` on failure) | Typed `EngineError` propagation with deterministic non-zero exit codes and partial-batch failure reporting |
| `InsecureSkipVerify: true` on `https://` proxies | Strict `rustls` + `rustls-native-certs` verification (`tls_verify = false` rejected) |
| `0644`/`0777` plaintext session files & concurrent write races | Single-writer SQLite WAL actor + OS Keychain / `0o600` encrypted `vault.enc` |
| Non-topic `forward` attaching invalid `thread=0` `ReplyTo` header | Omits `ReplyTo` cleanly unless a positive target topic/thread is active |
| Literal unexpanded `~` in Linux Snap `tdata` discovery | Expands `<home>/snap/telegram-desktop/*/` accurately |
| `t.me/c/<id>/<msg>?comment=` passing `"c"` as peer username | Parses private channel IDs and resolves linked discussion comments accurately |
| Root-requiring unverified self-update | Non-root `beautifulrem/tdl-next` self-update with mandatory `tdl_checksums.txt` SHA-256 verification |
