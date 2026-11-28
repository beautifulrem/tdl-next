# Compatibility

This page lists how tdl-next compares with Go tdl ([`iyear/tdl`](https://github.com/iyear/tdl)): what stays the same, what changed on purpose, and which Go bugs are fixed. Read it before switching existing scripts over; the [migration guide](migration.md) has the step-by-step instructions.

## What stays the same

| Area | Behavior | Source |
|---|---|---|
| Commands and aliases | `login` (`-T desktop\|code\|qr`, hidden `--code`), `logout`, `download` (`dl`), `upload` (`up`), `forward` (`fwd`), `chat ls\|export\|users`, `backup`, `recover`, `update` (`upgrade`), `extension` (`extensions`, `ext`), `version`, `help` | `crates/tdl-cli/src/cli.rs` |
| Global flags and `TDL_*` variables | `-n/--ns`, `--storage`, `--proxy`, `--ntp`, `--reconnect-timeout`, `-t/--threads`, `-l/--limit`, `--pool`, `--delay`, `-s/--size`, `--template`, `--debug`/`--verbose`, `--disable-progress-ps` | `crates/tdl-cli/src/cli.rs`, `crates/tdl-core/src/config.rs` |
| Filename templates | Default `{{ .DialogID }}_{{ .MessageID }}_{{ filenamify .FileName }}` with safe placeholders (`.DialogID`, `.MessageID`, `.MessageDate`, `.FileName`, `.FileCaption`, `.FileSize`, `.DownloadDate`), single-level helpers (`filenamify`, `lower`, `upper`), and `{{- ... -}}` whitespace trimming. | `crates/tdl-core/src/template.rs` |
| Server-side forwarding | `forward --edit` and `forward --mode clone` reuse media already on Telegram's servers instead of re-uploading it, unless the source chat has forwarding restricted (`noforwards`). | `crates/tdl-engine/src/services/forward.rs` |
| Native backups (`.backup.tdl` / `.backup.tdl.enc`) | Bounded zstd JSON snapshot bundles (`BackupManager`) with optional `Argon2id` + `ChaCha20-Poly1305` authenticated encryption (`tdl backup` / `tdl recover`). | `crates/tdl-storage/src/backup.rs` |

## What changed on purpose

### `dl --serve` requires authentication

The HTTP server started by `tdl dl --serve`:

- listens on `127.0.0.1` only;
- requires `Authorization: Bearer <token>` on every request;
- serves only the messages given on the command line, as `/<dialog_id>/<message_id>`;
- sanitizes the `Content-Type` and `Content-Disposition` headers it sends;
- supports RFC 9110 `Range` and `If-Range`, including multi-range requests.

See [Update `dl --serve` integrations](migration.md#update-dl---serve-integrations) for what to change in clients.

### Extensions are blocked

`tdl ext install`, `tdl ext upgrade` and running extension binaries are blocked, because extensions were unsigned binaries that received session data through `/tmp`. `tdl ext ls` and `tdl ext remove` still work so you can clean up.

### Download chunks are capped at 512 KiB

`-s`/`--size` defaults to, and cannot exceed, `524288` bytes (512 KiB). A 1 MiB response does not fit in the largest message the underlying MTProto library (`grammers-mtproto`) accepts. [ADR 0001](adr/0001-protocol-backend.md) has the measurements.

### SQLite-only `--storage` and `TDL_STORAGE`

`--storage` and `TDL_STORAGE` accept `sqlite` or `type=sqlite,path=<path>` rather than raw JSON strings or legacy Go `bbolt`/`file` backends.

### Native filters and safe templates instead of Go `expr` and `text/template` VM

`tdl-next` replaces the Go `expr` interpreter (`--filter`, `-` schema introspection, expression `--to`/`--edit`/`--caption`) and Go `text/template` VM functions (`formatDate`, `replace`, `snakecase`, `kebabcase`, `camelcase`, `repeat`, `trim`, `substr`) with native `--include`, `--exclude`, `--mime`, `--min-size` and `--max-size` flags, literal Telegram HTML `--caption` and `--edit`, `--topic` routing on `up` and `forward`, and safe `TemplateRenderer` placeholders.

### No legacy Go `bbolt` or `tdl migrate` importer

`tdl-next` uses SQLite WAL + OS keychain/`vault.enc` and native `.backup.tdl` / `.backup.tdl.enc` JSON bundles exclusively; legacy Go `bbolt`/`file_kv`/`gotd` `.backup.tdl` binary translation and `tdl migrate` are not included. The archived `Go` branch (`77cb441be6`) preserves the original Go implementation.

### `--skip-same` runs after `--rewrite-ext`

`dl --skip-same` compares against the final filename, after `--rewrite-ext` has corrected the extension from the MIME type. Files whose extension changed are no longer re-downloaded.

### `me` and `self` mean Saved Messages

`-c me`, `-c self` and `--to me` resolve to your own account (Saved Messages) directly, instead of being looked up as usernames.

### New commands, feature flags and output modes

tdl-next adds `tui`, `doctor`, `account` and `completion`, `--json`/`--jsonl` output, and fixed exit codes (`0` to `6`, `130`, `143`). `tui` and `serve` are gated behind optional Cargo features on `tdl-cli` (`default = ["tui", "serve"]`). See the [CLI reference](cli.md).

## Go tdl bugs fixed in tdl-next

| Go tdl behavior | tdl-next |
|---|---|
| `Takeout()` could deadlock on its fallback path, and RPCs and media shared one connection per DC. | Takeout holds no lock across network calls. Media transfers use their own connections per DC, preferring `media_only` endpoints. |
| Each download slept 200 ms after writing a final part shorter than the chunk size, which dominated the run time for many small files. | No sleep. See the small-file results in [Benchmarks](benchmarks.md). |
| HTTPS proxies were used with `InsecureSkipVerify: true`. | Proxy certificates and hostnames are always verified. Turning verification off is rejected. |
| Sessions, including auth keys, were stored unencrypted on disk. | Secrets live in the OS keychain or an encrypted `0600` vault. SQLite holds no secrets and has a single writer. |
| Forwarding to a chat without topics attached an invalid `thread=0` reply header. | The reply header is only set when a positive topic or thread ID is targeted. |
| Telegram Desktop `tdata` discovery for the Linux Snap package used a literal, unexpanded `~`. | `<home>/snap/telegram-desktop/*/` is expanded correctly. |
| `t.me/c/<id>/<msg>?comment=<cid>` links passed `"c"` as a username. | Private channel IDs are parsed and the linked discussion comment is resolved. |

## See also

- [Migration guide](migration.md)
- [CLI reference](cli.md)
- [Filtering and templates](filtering-and-templates.md)
- [Security design](security.md)
