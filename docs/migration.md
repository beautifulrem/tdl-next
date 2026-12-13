# Migrating from Go `tdl`

**English** · [简体中文](zh/migration.md)

**tdl-next** (`tdln`) is designed for zero-collision coexistence with [`iyear/tdl`](https://github.com/iyear/tdl) (archived at commit `77cb441be6` on the [`Go`](https://github.com/beautifulrem/tdl-next/tree/Go) branch). You can install and run both tools on the same machine without touching each other's binaries, sessions, environment variables, or shell completions.

## Side-by-side isolation & account onboarding

| Resource | Legacy Go `tdl` | `tdl-next` (`tdln`) |
|---|---|---|
| Binary / npm bin / completions | `tdl`, `_tdl` | `tdln` (npm: `tdln` & `tdl-next`), `_tdln` |
| State directory & secrets | `~/.tdl` (plaintext `bbolt` / JSON KV) | `~/.tdl-next` (`tdln.sqlite` WAL + OS keychain or `0600` `vault.enc`) |
| Environment prefix | `TDL_*` | `TDLN_*` (`TDLN_NS`, `TDLN_DATA_DIR`, `TDLN_PROXY`, etc.) |
| Exports & backups | `tdl-export.json`, `.backup.tdl` | `tdln-export.json`, `tdln-users.json`, `.backup.tdln` / `.backup.tdln.enc` |

`tdln` does not include legacy `bbolt`/`file_kv` importers or `tdl migrate`. Onboard accounts directly and use native encrypted snapshots for portability:

```sh
tdln login -T desktop   # or: tdln login -T qr / tdln login -T code
tdln backup --encrypt -d accounts.backup.tdln.enc
tdln recover -f accounts.backup.tdln.enc
```

Enter the same passphrase at both prompts. For unattended migration, export `TDLN_BACKUP_PASSPHRASE` in the environment of both commands.

On headless Linux servers or containers without a D-Bus keyring, set `TDLN_DISABLE_KEYRING=1` and `TDLN_VAULT_PASSPHRASE` to protect `~/.tdl-next/vault.enc` with Argon2id.

## CLI & scripting differences

| Area | Legacy Go `tdl` | `tdln` |
|---|---|---|
| Storage flag | `--storage` JSON / `bbolt` / `file` | `--storage sqlite` (`TDLN_STORAGE`); the database lives in the data directory, chosen with `TDLN_DATA_DIR` (a `path=` in the spec is ignored with a warning) |
| Chunk & pool bounds | `-s` up to `1048576`; `--pool 0` unlimited | `-s` max `524288` (512 KiB, [ADR 0001](adr/0001-protocol-backend.md)); `--pool` `1..=64` |
| Download filters | `dl -i/--include` or `-e/--exclude` (filename extensions); `-f` reads exports | Same flags, plus `--mime`, `--min-size`, `--max-size` |
| Chat filters | `chat ls` and `chat export` accept `-f/--filter <EXPR>` | No expression evaluator. Use export ranges and download filters, or filter the exported JSON externally. |
| Upload & forward routing | `up --to <EXPR>`, `fwd --to/--edit <EXPR>` | `up -c/--chat <PEER> [--topic <ID>] [--caption <HTML>]`; `fwd --to <PEER> [--topic <ID>] [--edit <HTML>]` |
| Filename `--template` | Go `text/template` + `tplfunc` pipes | Safe placeholders (`.DialogID`, `.MessageID`, `.MessageDate`, `.FileName`, `.FileCaption`, `.FileSize`, `.DownloadDate`) + single helper (`filenamify`/`lower`/`upper`) |
| `dl --serve` HTTP server | Unauthenticated, served arbitrary IDs | Loopback `127.0.0.1`, requires `Authorization: Bearer <token>`, serves allowlisted `/<dialog_id>/<message_id>` only |
| Extensions | Unsigned binaries with `/tmp` session args | Execution/`install`/`upgrade` blocked; `tdln ext ls` and `tdln ext remove` kept for cleanup (use `--json`/`--jsonl` or `tdln tui` instead) |
| Saved Messages & `--skip-same` | Looked up `me` as username; checked pre-rewrite ext | `-c me`/`self` and `--to me` resolve directly to Saved Messages; `--skip-same` checks post-`--rewrite-ext` filename |

### Downloading selected media

For example, export recent messages from Saved Messages, then download only MP4 files of at least 1 MiB:

```sh
tdln chat export -c me -T last -i 100 -o recent.json
tdln dl -f recent.json --include mp4 --min-size 1048576 -d ./media --continue --skip-same --jsonl
```

Here `-i` is a count for `chat export -T last`, not an extension. The filters apply at download time and do not reproduce arbitrary Go expressions over chats or messages. After an interruption, rerun just the second command with the same export and destination. `--continue` resumes partial files. `--skip-same` skips existing files by name and size, not by content hash; omit it if you need to review name collisions.

### Updating `dl --serve` clients

`tdln dl --serve` binds `127.0.0.1` only, prints a 256-bit `Authorization: Bearer <TOKEN>` on startup (persisted per namespace in `SecretStore`), and serves only the messages passed via `-u` or `-f`:

```sh
# Start the server (--json emits {"url", "token", "allowlist_count"} on stdout)
tdln dl -u https://t.me/telegram/459 --serve --port 8080 --json

# Pass the Bearer header from curl, mpv, or ffmpeg
curl -H "Authorization: Bearer <TOKEN>" http://127.0.0.1:8080/
mpv --http-header-fields="Authorization: Bearer <TOKEN>" "http://127.0.0.1:8080/<DIALOG_ID>/459"
```

## Notable Go `tdl` bugs fixed

- **No 200 ms small-file sleep or `Takeout` deadlock:** Dedicated per-DC `media_only` connection lanes run without holding locks across RPCs (~16× faster on 50 × 64 KiB batches).
- **Strict TLS & link parsing:** HTTPS proxies always verify certificates (`InsecureSkipVerify` removed), Linux Snap `tdata` paths expand `<home>/snap/telegram-desktop/*/`, topics omit invalid `thread=0` headers when unset, and `t.me/c/<id>/<msg>?comment=<cid>` links parse private channel IDs accurately.

See [CLI reference](cli.md), [Filtering and templates](filtering-and-templates.md), and [Security design](security.md) for details.
