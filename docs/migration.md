# Migration guide

This guide is for people moving from Go tdl ([`iyear/tdl`](https://github.com/iyear/tdl)) to tdl-next. It covers onboarding accounts, native backups, and the changes you may need to make to scripts.

The Go code that tdl-next replaces is kept, unchanged, on the [`Go`](https://github.com/beautifulrem/tdl-next/tree/Go) branch (commit `77cb441be6`).

## How storage changed

Go tdl kept sessions, including Telegram auth keys, unencrypted on disk: in a bbolt directory (`~/.tdl/data/`), a single `data.kv` bbolt file, or a JSON file store.

tdl-next splits that data in two:

- Non-secret metadata (namespaces, transfer state, history) goes into a SQLite database in the data directory (`$TDL_DATA_DIR`, default `~/.tdl`).
- Auth keys and other secrets go into the OS keychain. Where no keychain is available, they go into an encrypted vault file, `vault.enc`. See [Headless servers and containers](#headless-servers-and-containers).

## Onboard existing accounts

`tdl-next` does not embed legacy Go `bbolt`/`file_kv` importers, `tdl migrate`, or `gotd` binary `.backup.tdl` translation. Sign in cleanly using Telegram Desktop `tdata`, QR login, or phone login code:

```sh
# Import an existing local Telegram Desktop session (read-only)
tdl login -T desktop

# Or authenticate via QR code or phone login code
tdl login -T qr
tdl login -T code

# Manage isolated namespaces with -n / --ns
tdl -n work login -T qr
```

## Native backups and recovery

`tdl backup` and `tdl recover` read and write native zstd JSON snapshot bundles (`.backup.tdl`), with optional `Argon2id` + `ChaCha20-Poly1305` authenticated encryption (`.backup.tdl.enc`):

```sh
# Create an encrypted backup (prompts for a passphrase)
tdl backup --encrypt -d accounts.backup.tdl.enc

# Same, without a prompt, for scripts
tdl backup --passphrase "$BACKUP_PASS" -d accounts.backup.tdl.enc
tdl recover -f accounts.backup.tdl.enc --passphrase "$BACKUP_PASS"
```

Without `-d`, `tdl backup` names the file after the current time, for example `YYYY-MM-DD-HH_MM_SS.backup.tdl` (or `.backup.tdl.enc` when encrypted).

## Update scripts

Check these differences when moving existing scripts from Go `tdl` to `tdl-next`:

| Item | Legacy Go `tdl` | `tdl-next` |
|---|---|---|
| `TDL_STORAGE` | `bbolt` / `file` KV specs or JSON | `sqlite` or `type=sqlite,path=<PATH>` (matching `--storage`) |
| `-s`, `--size` (`TDL_SIZE`) | Up to `1048576` (1 MiB) | Default and max `524288` (512 KiB) for downloads ([ADR 0001](adr/0001-protocol-backend.md)) |
| `login -T code` | `--code` or `-T code` | `-T code` (`--code` still accepted as a hidden alias) |
| Shell completions | Hidden flags | `tdl completion bash\|zsh\|fish\|powershell\|elvish` |
| Download filtering | `--filter <EXPR>` (`expr`) | Native `--include`, `--exclude`, `--mime`, `--min-size`, `--max-size` |
| Upload destination & captions | `up --to <EXPR>`, `--caption <EXPR>` | `up -c/--chat <PEER> [--topic <ID>] [--caption <HTML>]` |
| Forward destination & captions | `fwd --to <EXPR>`, `--edit <EXPR>` | `fwd --to <PEER> [--topic <ID>] [--edit <HTML>]` |
| Output `--template` | Full Go `text/template` + `tplfunc` | Safe placeholders (`.DialogID`, `.MessageID`, `.MessageDate`, `.FileName`, `.FileCaption`, `.FileSize`, `.DownloadDate`) + `filenamify`/`lower`/`upper` |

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
