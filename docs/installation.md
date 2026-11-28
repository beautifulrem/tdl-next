# Installation & Verification

`tdl-next` ships as a single self-contained native binary named **`tdl`** (with bundled SQLite and pure-Rust TLS — zero runtime shared-library dependencies beyond system libc).

---

## 1. Standalone Install Scripts (macOS, Linux & Windows)

Without `--version` / `-Version`, both scripts install the latest stable release, or the newest pre-release while no stable release has been published yet (`tdl update` also falls back, choosing the highest-SemVer pre-release).

Both scripts verify the archive's SHA-256 digest against `tdl_checksums.txt` **before** extracting any files and install into a user-writable directory by default when run without root/Administrator privileges.

### Linux & macOS (`POSIX sh`)

```sh
curl -fsSL https://raw.githubusercontent.com/beautifulrem/tdl-next/main/scripts/install.sh | sh
```

Install a specific version (including pre-releases) or customize the target directory / GitHub mirror:

```sh
curl -fsSL https://raw.githubusercontent.com/beautifulrem/tdl-next/main/scripts/install.sh | sh -s -- \
  --version v0.1.0-rc.1 \
  --dir "$HOME/.local/bin"
```

Default destination: `/usr/local/bin` if root or writable, otherwise `${XDG_BIN_HOME:-$HOME/.local/bin}`.

### Windows (`PowerShell 5.1+` / `pwsh`)

```powershell
irm https://raw.githubusercontent.com/beautifulrem/tdl-next/main/scripts/install.ps1 | iex
```

With explicit options:

```powershell
$script = irm https://raw.githubusercontent.com/beautifulrem/tdl-next/main/scripts/install.ps1
& ([scriptblock]::Create($script)) -Version "v0.1.0-rc.1" -InstallDir "$Env:LOCALAPPDATA\Programs\tdl"
```

---

## 2. npm / pnpm / bun

`tdl-next` uses platform-specific `optionalDependencies` (`tdl-next-darwin-arm64`, `tdl-next-darwin-x64`, `tdl-next-linux-x64-gnu`, `tdl-next-linux-arm64-gnu`, `tdl-next-win32-x64-msvc`) so package managers download only the native binary for your OS and CPU:

```sh
# Latest stable release (or newest pre-release while no stable exists)
npm install -g tdl-next

# Latest pre-release (release candidates / betas). Until the first stable
# release, pre-releases are published as `latest`, so the line above suffices.
npm install -g tdl-next@next

# Ephemeral execution (exposes both `tdl` and `tdl-next` commands)
npx tdl-next doctor
pnpm dlx tdl-next version
bunx tdl-next tui
```

---

## 3. Cargo (Build from Source)

Requires Rust **1.96+** (`edition = "2024"`):

```sh
# Install directly from GitHub
cargo install --git https://github.com/beautifulrem/tdl-next.git tdl-cli --locked

# Or clone and build locally
git clone https://github.com/beautifulrem/tdl-next.git
cd tdl-next
cargo build --release --locked --bin tdl
./target/release/tdl version
```

---

## 4. Docker (GitHub Container Registry)

Multi-architecture (`linux/amd64`, `linux/arm64`) non-root images are published to `ghcr.io/beautifulrem/tdl-next`. `:latest` tracks the newest stable release; every release (including pre-releases) is also tagged with its version, e.g. `:v0.1.0-rc.1`:

```sh
docker pull ghcr.io/beautifulrem/tdl-next:latest

# Persist session/vault state in ~/.tdl and write downloads to ./downloads
docker run --rm -it \
  -e TDL_VAULT_PASSPHRASE="your-strong-passphrase" \
  -v "$HOME/.tdl:/data" \
  -v "$PWD/downloads:/downloads" \
  ghcr.io/beautifulrem/tdl-next:latest dl -u https://t.me/telegram/458 -d /downloads
```

---

## 5. Prebuilt Archives & Supply-Chain Verification

Every GitHub Release on [`beautifulrem/tdl-next/releases`](https://github.com/beautifulrem/tdl-next/releases) includes:

| Asset | Target Triple |
|---|---|
| `tdl_MacOS_arm64.tar.gz` | `aarch64-apple-darwin` (Apple Silicon) |
| `tdl_MacOS_64bit.tar.gz` | `x86_64-apple-darwin` (Intel Mac) |
| `tdl_Linux_64bit.tar.gz` | `x86_64-unknown-linux-gnu` |
| `tdl_Linux_arm64.tar.gz` | `aarch64-unknown-linux-gnu` |
| `tdl_Windows_64bit.zip` | `x86_64-pc-windows-msvc` |
| `tdl_checksums.txt` | SHA-256 digests for all archives |

Verify both SHA-256 and GitHub SLSA Build Provenance Attestations with the [GitHub CLI](https://cli.github.com/):

```sh
shasum -a 256 -c tdl_checksums.txt --ignore-missing
gh attestation verify tdl_MacOS_arm64.tar.gz --repo beautifulrem/tdl-next
```

---

## 6. Shell Completions

Generate completions for your shell on `stdout`:

```sh
# Bash
tdl completion bash > ~/.local/share/bash-completion/completions/tdl

# Zsh
tdl completion zsh > "${fpath[1]}/_tdl"

# Fish
tdl completion fish > ~/.config/fish/completions/tdl.fish

# PowerShell
tdl completion powershell >> $PROFILE

# Elvish
tdl completion elvish > ~/.config/elvish/lib/tdl.elv
```

---

## 7. Self-Update (`tdl update`)

When installed as a standalone binary in a user-writable directory:

```sh
# Check for updates without modifying disk
tdl update --dry-run

# Verify SHA-256 and atomically upgrade in place
tdl update --yes
```

*(Note: If you installed via npm, Cargo, or Docker, update through that package manager instead.)*
