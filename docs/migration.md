# Migration Guide: Upgrading from Go `tdl` to TDL Next

This guide covers migrating existing sessions, KV storage, backups, scripts, and workflows from Go `tdl` (`iyear/tdl` / `beautifulrem/tdl` `77cb441be6`) to **TDL Next**.

---

## 1. Migrating Local Sessions & Storage (`bbolt`, `file`, `data.kv`)

Go `tdl` stored session auth keys and state in `bbolt` (`~/.tdl/data/`), JSON `file` KV stores, or legacy `data.kv` files (`0644`/`0777`). TDL Next replaces those with **SQLite WAL** (non-secret metadata + task bitmaps) and **`SecretStore`** (OS keychain or `0o600` `ChaCha20Poly1305` `vault.enc`).

### Option A: Automatic Startup Import
On startup, when TDL Next opens an empty SQLite workspace (`$TDL_DATA_DIR`, default `~/.tdl`), `EngineHandle::auto_import_legacy_on_startup()` automatically detects and imports compatible legacy Go sources in that directory into SQLite + `SecretStore`.

### Option B: Explicit Migration (`tdl migrate`)
To migrate explicitly and inspect or confirm namespaces:

```sh
# Interactive confirmation
tdl migrate

# Non-interactive migration from a specific Bolt/File store
tdl --storage type=bolt,path=~/.tdl/data migrate --to sqlite --yes

# JSON report for automation
tdl migrate --yes --json
```

Notes:
- `--to` only accepts `sqlite` in TDL Next (`tdl migrate --to bolt` is rejected with exit code `2`).
- If `SecretStore` rolls back or SQLite fails mid-import, migration aborts atomically without partial secret corruption.

---

## 2. Backups & Recovery (`tdl backup` / `tdl recover`)

TDL Next reads both legacy Go `.backup.tdl` (zstd-compressed) archives and TDL Next encrypted `.backup.tdl.enc` archives:

```sh
# Restore an existing Go .backup.tdl archive into SQLite + SecretStore
tdl recover -f 2026-11-26.backup.tdl

# Create a new encrypted backup in TDL Next
tdl backup --encrypt -d my-namespaces.backup.tdl.enc
# Or non-interactively:
tdl backup --passphrase "$BACKUP_PASSPHRASE" -d my-namespaces.backup.tdl.enc

# Restore an encrypted backup
tdl recover -f my-namespaces.backup.tdl.enc --passphrase "$BACKUP_PASSPHRASE"
```

Security caps: `tdl recover` caps uncompressed zstd output at `64 MiB` (`MAX_BACKUP_UNCOMPRESSED_BYTES`) to prevent decompression bombs.

---

## 3. Environment Variables & Flag Changes

### `TDL_STORAGE` Syntax
- **Go `tdl`**: `export TDL_STORAGE='{"type":"bolt","path":"/path/to/data"}'`
- **TDL Next**: Use Go-flag-style spec strings:
  ```sh
  export TDL_STORAGE='sqlite'
  # Or when pointing migrate at a legacy source:
  export TDL_STORAGE='type=bolt,path=/path/to/data'
  ```

### `-s` / `--size` (`TDL_SIZE`)
- Keep `--size 524288` (`512 KiB`, the default) or smaller 4 KiB-aligned divisors of `1 MiB` (`4096`..`524288`).
- Download scripts passing `--size 1048576` (`1 MiB`) must lower `--size` to `524288` (see [Compatibility](compatibility.md#23--s----size-download-chunk-ceiling-512-kib)).

### `login -T code`
- `--code` still works as a hidden alias, but scripts should migrate to `tdl login -T code`.

### Shell Completions
- **Go `tdl`**: hidden completion / `gen doc` commands.
- **TDL Next**: `tdl completion bash|zsh|fish|powershell|elvish > ...`.

---

## 4. Adapting `dl --serve` Consumers

Because `tdl dl --serve --port 8080` now enforces localhost binding and Bearer auth:
1. Read the token emitted on `stdout`:
   - Human mode prints:
     ```text
     Serving on http://127.0.0.1:8080
     Authorization: Bearer <token>
     ```
   - Automation mode (`--json` / `--jsonl`) emits a single JSON line:
     ```json
     {"url":"http://127.0.0.1:8080","token":"<token>","allowlist_count":1}
     ```
2. Pass `-H "Authorization: Bearer <token>"` from `curl`, `mpv`, `ffmpeg`, or local media players.
3. Only files explicitly listed in `-u` / `-f` when starting `--serve` are accessible (IDOR queries to other dialog/message IDs are rejected).

---

## 5. Replacing Legacy Go Extensions (`ext`, `F25`)

Unsigned third-party binary extensions (`~/.tdl/extensions/*`) and `/tmp` raw-session sharing are **disabled** in TDL Next:

1. **Inspect existing extensions**:
   ```sh
   tdl ext ls
   ```
2. **Clean up unused legacy extension directories**:
   ```sh
   tdl ext remove --dry-run <name>
   tdl ext remove <name>
   ```
3. **Replace extension scripts with native TDL Next primitives**:
   - Use `tdl chat ls --json`, `tdl chat export --with-content -o out.json`, `tdl dl --jsonl`, `tdl up --jsonl`, and `tdl fwd --jsonl` piped to `jq`, Python, or shell scripts.
   - Use `tdl tui` for interactive browsing, queue control, and diagnostics.
   - Use `tdl doctor --json` for environment and connectivity checks.

---

## 6. Headless Linux / Container Credential Storage

If running in Docker, CI, or SSH without a D-Bus Secret Service:
- TDL Next automatically detects unavailable OS keyrings and falls back to `$TDL_DATA_DIR/vault.enc` (`0o600` file inside `0o700` directory).
- You can also force vault mode explicitly with `TDL_DISABLE_KEYRING=1` and optionally supply `TDL_VAULT_PASSPHRASE=<secret>` so vault keys are derived with `Argon2id` rather than stored in `vault.key`.
