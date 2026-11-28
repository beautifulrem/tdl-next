# Migrating from Go `tdl` (`iyear/tdl`)

This guide walks through upgrading existing sessions, KV stores, backups, and automation scripts from legacy Go `tdl` to **tdl-next**.

> The historical Go implementation (`77cb441be6`) is preserved untouched on the [`Go`](https://github.com/beautifulrem/tdl-next/tree/Go) branch for archival reference.

---

## 1. Importing Existing Sessions (`bbolt`, `file`, `data.kv`)

Go `tdl` stored session keys in unencrypted `bbolt` databases (`~/.tdl/data/`), JSON files, or legacy `data.kv` files (`0644`). `tdl-next` separates non-secret metadata into **SQLite WAL** and stores authentication keys in **OS Keychain** (or a `0o600` `ChaCha20Poly1305` `vault.enc`).

### Automatic First-Run Import

When `tdl-next` starts against an empty SQLite workspace (`$TDL_DATA_DIR`, default `~/.tdl`) that already contains `~/.tdl/data/` or `~/.tdl/data.kv`, it automatically imports your legacy namespaces without modifying the original Go files.

### Explicit Migration (`tdl migrate`)

```sh
# Interactive migration from default ~/.tdl/data
tdl migrate

# Non-interactive migration from a custom Bolt or File KV path
tdl --storage type=bolt,path=~/.tdl/data migrate --to sqlite --yes

# Emit a structured JSON migration report
tdl migrate --yes --json
```

---

## 2. Restoring & Encrypting Backups (`.backup.tdl`)

`tdl-next` reads legacy Go `.backup.tdl` (zstd) archives directly and adds authenticated encryption (`Argon2id` + `ChaCha20Poly1305` `.backup.tdl.enc`):

```sh
# Import a Go .backup.tdl file into SQLite + SecretStore
tdl recover -f 2026-backup.tdl

# Create an encrypted backup in tdl-next
tdl backup --encrypt -d accounts.backup.tdl.enc

# Non-interactive encrypted backup / restore
tdl backup --passphrase "$BACKUP_PASS" -d accounts.backup.tdl.enc
tdl recover -f accounts.backup.tdl.enc --passphrase "$BACKUP_PASS"
```

---

## 3. Environment Variable & Flag Updates

| Item | Legacy Go `tdl` | `tdl-next` |
|---|---|---|
| `TDL_STORAGE` | JSON (`{"type":"bolt","path":"..."}`) | Flag syntax (`sqlite` or `type=bolt,path=...`, matching `--storage`) |
| `-s, --size` (`TDL_SIZE`) | Up to `1048576` (`1 MiB`) | Default & max `524288` (`512 KiB`) for downloads |
| `login -T code` | `--code` or `-T code` | `-T code` (`--code` still accepted as a hidden alias) |
| Shell completions | Hidden flags | `tdl completion bash\|zsh\|fish\|powershell\|elvish` |

---

## 4. Updating `dl --serve` Integrations

`tdl dl --serve` now enforces **localhost binding (`127.0.0.1`)**, **Bearer token authentication**, and an **explicit `(dialog_id, message_id)` allowlist**:

```sh
# Start server in JSON mode to capture { url, token, allowlist_count }
tdl dl -u https://t.me/telegram/459 --serve --port 8080 --json

# Pass the Bearer header from curl, mpv, or ffmpeg
curl -H "Authorization: Bearer <TOKEN>" http://127.0.0.1:8080/1005640892/459 -o video.mp4
```

---

## 5. Replacing Legacy Unsigned Extensions (`ext`)

Legacy Go `tdl` extensions downloaded unsigned binaries and dumped raw session material to `/tmp`. In `tdl-next`, unsigned extension installation and execution are blocked:

- Inspect or remove leftover extension directories with `tdl ext ls` and `tdl ext remove <name>`.
- Replace extension workflows with native `--json` / `--jsonl` pipelines (`tdl chat ls --json`, `tdl chat export`, `tdl dl --jsonl`), `tdl doctor --json`, or `tdl tui`.

---

## 6. Headless Servers & Containers

On Linux servers or containers without a D-Bus Secret Service, `tdl-next` automatically falls back to `$TDL_DATA_DIR/vault.enc` (`0o600` inside a `0o700` directory). To protect the vault with a passphrase-derived `Argon2id` key instead of a local `vault.key` file, set:

```sh
export TDL_DISABLE_KEYRING=1
export TDL_VAULT_PASSPHRASE="your-strong-passphrase"
```
