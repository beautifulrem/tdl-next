# Migration guide

This guide is for people moving from Go tdl ([`iyear/tdl`](https://github.com/iyear/tdl)) to tdl-next. It covers importing sessions and backups, and the changes you may need to make to scripts.

The Go code that tdl-next replaces is kept, unchanged, on the [`Go`](https://github.com/beautifulrem/tdl-next/tree/Go) branch (commit `77cb441be6`).

## How storage changed

Go tdl kept sessions, including Telegram auth keys, unencrypted on disk: in a bbolt directory (`~/.tdl/data/`), a single `data.kv` bbolt file, or a JSON file store.

tdl-next splits that data in two:

- Non-secret metadata (namespaces, transfer state, history) goes into a SQLite database in the data directory (`$TDL_DATA_DIR`, default `~/.tdl`).
- Auth keys and other secrets go into the OS keychain. Where no keychain is available, they go into an encrypted vault file, `vault.enc`. See [Headless servers and containers](#headless-servers-and-containers).

tdl-next only reads the Go files. It never modifies or deletes them.

## Import your sessions

### Automatic import

The first time tdl-next starts, it looks in the data directory for Go data:

- a bbolt directory at `$TDL_DATA_DIR/data/`
- a `data.kv` file at `$TDL_DATA_DIR/data.kv`

If it finds either one and tdl-next has no accounts yet, it imports every namespace it finds. Once an import has happened, or once tdl-next has accounts of its own, this check no longer runs.

The JSON file store is not picked up automatically. Use `tdl migrate` for it.

### Explicit import with `tdl migrate`

Use `tdl migrate` to import from a non-default location, or from a JSON file store. Pass the source with the global `--storage` flag:

```sh
# Auto-detect Go data in the data directory (asks for confirmation)
tdl migrate

# Import a bbolt directory without prompting
tdl --storage "type=bolt,path=$HOME/.tdl/data" migrate --yes

# Import a JSON file store
tdl --storage "type=file,path=/path/to/store.json" migrate --yes

# Print a machine-readable report
tdl migrate --yes --json
```

Things to know:

- `tdl migrate` can overwrite namespaces that already exist in tdl-next, so it asks for confirmation unless you pass `-y`/`--yes`.
- `--to` is accepted for compatibility with Go tdl, but the only valid target is `sqlite`.
- `--storage` does not expand `~`. Use `$HOME` or an absolute path.

## Restore and create backups

`tdl recover` reads Go `.backup.tdl` archives (zstd) directly. `tdl backup` writes the same format, and can also write an encrypted archive (`.backup.tdl.enc`, Argon2id plus ChaCha20-Poly1305).

```sh
# Import a Go backup
tdl recover -f 2026-backup.tdl

# Create an encrypted backup (prompts for a passphrase)
tdl backup --encrypt -d accounts.backup.tdl.enc

# Same, without a prompt, for scripts
tdl backup --passphrase "$BACKUP_PASS" -d accounts.backup.tdl.enc
tdl recover -f accounts.backup.tdl.enc --passphrase "$BACKUP_PASS"
```

Without `-d`, `tdl backup` names the file after the current time, for example `YYYY-MM-DD-HH_MM_SS.backup.tdl` (or `.backup.tdl.enc` when encrypted).

## Update scripts

Most commands, flags and `TDL_*` variables work as before. Check these:

| What | In tdl-next |
|---|---|
| `TDL_STORAGE` | Uses the same syntax as `--storage`: `sqlite` or `type=<kind>,path=<path>`. |
| `-s`, `--size` (`TDL_SIZE`) | Default and maximum are `524288` (512 KiB). Larger values are rejected. See [ADR 0001](adr/0001-protocol-backend.md) for why. |
| `login --code` | Still accepted as a hidden alias. The documented form is `tdl login -T code`. |
| Shell completions | Generate with `tdl completion bash\|zsh\|fish\|powershell\|elvish`. |

The full list of differences is in [Compatibility](compatibility.md).

## Update `dl --serve` integrations

`tdl dl --serve` now requires authentication and only serves what you asked for:

- It listens on `127.0.0.1` only (port `8080` unless you pass `--port`).
- Every request needs an `Authorization: Bearer <token>` header.
- Only the messages passed with `-u` or `-f` are served, at `/<dialog_id>/<message_id>`. `GET /` lists them.

On startup, `tdl` prints the URL and the token. With `--json`, it prints them as one JSON object (`url`, `token`, `allowlist_count`). The token is stored with the account's secrets and reused on later runs.

```sh
# Start the server and capture the URL and token
tdl dl -u https://t.me/telegram/459 --serve --port 8080 --json

# List the served messages, then fetch one
curl -H "Authorization: Bearer <TOKEN>" http://127.0.0.1:8080/
curl -H "Authorization: Bearer <TOKEN>" http://127.0.0.1:8080/<DIALOG_ID>/459 -o video.mp4
```

Players such as mpv and ffmpeg can send the same header.

## Replace extensions

Go tdl extensions were unsigned binaries, and they passed session data through `/tmp`. tdl-next does not install, upgrade or run them.

- `tdl ext ls` lists leftover extension directories, and `tdl ext remove <name>` deletes one.
- Most extension use cases are covered by built-in features: `--json`/`--jsonl` output (for example `tdl chat ls --json` or `tdl dl --jsonl`), `tdl chat export`, `tdl doctor --json` and `tdl tui`.

## Headless servers and containers

On a Linux server or container without a D-Bus Secret Service, tdl-next stores secrets in `$TDL_DATA_DIR/vault.enc` instead of a keychain. The vault is mode `0600` inside a `0700` directory.

By default the vault key comes from a local `vault.key` file next to it. To derive the key from a passphrase instead (Argon2id), set:

```sh
export TDL_DISABLE_KEYRING=1
export TDL_VAULT_PASSPHRASE="your-strong-passphrase"
```

`TDL_DISABLE_KEYRING=1` forces the vault even where a keychain exists. A vault created with a passphrase cannot be opened without `TDL_VAULT_PASSPHRASE`.

## See also

- [Compatibility](compatibility.md)
- [Quickstart](quickstart.md)
- [CLI reference](cli.md)
- [Security design](security.md)
