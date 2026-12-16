# Installation

**English** · [简体中文](zh/installation.md)

**tdl-next** ships as a single self-contained binary named **`tdln`** with SQLite and `rustls` compiled in — no external database or OpenSSL runtime is required. Because the binary, data directory (`~/.tdl-next`), and environment variables (`TDLN_*`) are distinct, `tdln` installs cleanly alongside legacy Go `tdl`.

- [Install script (macOS, Linux, Windows)](#install-script)
- [npm, pnpm, bun](#npm-pnpm-bun)
- [Cargo](#cargo)
- [Docker](#docker)
- [Prebuilt archives & verification](#prebuilt-archives--verification)
- [Shell completions](#shell-completions)
- [Updating](#updating)

## Install script

Both installers verify the archive SHA-256 digest against `tdln_checksums.txt` before extracting and work without root or Administrator privileges.

The first `tdln` release is `v0.1.1`. The current installers and `tdln update` cannot install [v0.1.0](https://github.com/beautifulrem/tdl-next/releases/tag/v0.1.0), [rc.1](https://github.com/beautifulrem/tdl-next/releases/tag/v0.1.0-rc.1) or [rc.2](https://github.com/beautifulrem/tdl-next/releases/tag/v0.1.0-rc.2). Those builds ship `tdl` and default to `~/.tdl`. To use one separately, download its `tdl_*` archive, verify it against `tdl_checksums.txt` and extract it outside your usual binary directories. Set `TDL_DATA_DIR` to a dedicated directory before running the legacy executable.

Both installers apply the mirror prefix only to the archive and checksum downloads. They query the GitHub API separately to select a version. If the API is unreachable, pass `--version` or `-Version` to skip that query, or set `TDLN_API_BASE_URL` to a compatible API endpoint.

### macOS and Linux

```sh
curl -fsSL https://raw.githubusercontent.com/beautifulrem/tdl-next/main/scripts/install.sh | sh
```

Pass flags after `sh -s --` to pin a release or choose a custom directory:

```sh
curl -fsSL https://raw.githubusercontent.com/beautifulrem/tdl-next/main/scripts/install.sh | sh -s -- \
  --version v0.2.4 \
  --dir "$HOME/.local/bin"
```

| Option / Variable | Description |
|---|---|
| `--version <TAG>` | Install a specific release tag (default: latest stable release). |
| `--dir <PATH>` / `TDLN_INSTALL_DIR` | Target directory (`/usr/local/bin` if writable, else `$XDG_BIN_HOME` or `$HOME/.local/bin`). |
| `--proxy [URL]` / `TDLN_GITHUB_PROXY` | Prefix archive and checksum URLs with a mirror. Passing `--proxy` without a URL selects `https://mirror.ghproxy.com/`. |
| `TDLN_DOWNLOAD_BASE_URL` | Override GitHub download base URL (default `https://github.com`). |
| `TDLN_API_BASE_URL` | Override GitHub API base URL (default `https://api.github.com`). |

### Windows (PowerShell 5.1+)

```powershell
irm https://raw.githubusercontent.com/beautifulrem/tdl-next/main/scripts/install.ps1 | iex
```

To pass parameters:

```powershell
$script = irm https://raw.githubusercontent.com/beautifulrem/tdl-next/main/scripts/install.ps1
& ([scriptblock]::Create($script)) -Version "v0.2.4" -InstallDir "$Env:LOCALAPPDATA\Programs\tdln"
```

| Parameter | Description |
|---|---|
| `-Version <TAG>` | Install a specific release tag. |
| `-InstallDir <PATH>` | Install directory (default `%LOCALAPPDATA%\Programs\tdln`, or `%ProgramFiles%\tdln` when elevated). |
| `-Proxy $true` | Use `TDLN_GITHUB_PROXY`, falling back to `https://mirror.ghproxy.com/`. |
| `-ProxyUrl <URL>` | Prefix archive and checksum URLs with `<URL>`, overriding `TDLN_GITHUB_PROXY`. |

The script adds the install directory to your user `PATH` (or machine `PATH` for `%ProgramFiles%\tdln`); open a new terminal session afterwards.

## npm, pnpm, bun

Use Node.js 22 or later for the npm launcher. The standalone `tdln` binary has no Node.js dependency.

`tdl-next` resolves a single prebuilt native binary via `optionalDependencies` and exposes two commands: `tdln` and `tdl-next` (never overwriting `tdl`):

| Platform | Package |
|---|---|
| macOS (Apple Silicon) | `tdl-next-darwin-arm64` |
| macOS (Intel) | `tdl-next-darwin-x64` |
| Linux x86-64 (glibc >= 2.28) | `tdl-next-linux-x64-gnu` |
| Linux arm64 (glibc >= 2.28) | `tdl-next-linux-arm64-gnu` |
| Windows x86-64 | `tdl-next-windows-x64` |

```sh
# Install globally (stable releases only; pre-releases are on GitHub Releases / GHCR :edge)
npm install -g tdl-next

# Or run ephemerally without global install
npx tdl-next version
pnpm dlx tdl-next doctor
bunx tdl-next tui
```

Set `TDLN_BINARY_PATH` if you want the npm launcher to invoke a custom local `tdln` binary.

To try the latest automated pre-release from `main`, pass `--version nightly` to `install.sh` (or `-Version "nightly"` to `install.ps1`).

## Cargo

Requires Rust 1.96 or newer:

```sh
cargo install --git https://github.com/beautifulrem/tdl-next.git tdl-cli --locked
```

This installs `~/.cargo/bin/tdln`. To build from a local checkout:

```sh
git clone https://github.com/beautifulrem/tdl-next.git
cd tdl-next
cargo build --release --locked --bin tdln
./target/release/tdln version
```

`tdl-cli` enables `default = ["tui", "serve"]`. Pass `--no-default-features` (optionally adding `--features tui` or `--features serve`) to omit `tdl-tui`, `tdl-serve`, and `ratatui` for minimal headless deployments.

## Docker

Multi-arch images (`linux/amd64`, `linux/arm64`) are published to `ghcr.io/beautifulrem/tdl-next` (`:latest`, `:vX.Y.Z`, and `:edge` for automated `main` pre-releases). The container runs as non-root UID `10001` (`tdln`) with `TDLN_DATA_DIR=/data` and `TDLN_DISABLE_KEYRING=1`. Pass `TDLN_VAULT_PASSPHRASE` to protect `/data/vault.enc` with an Argon2id-derived key.

For standard Linux bind mounts, create both directories as the host user and run Docker with that UID and GID. Keep container data separate from any host installation. If using a passphrase, export `TDLN_VAULT_PASSPHRASE` in your shell and use the same value on each run.

```sh
mkdir -p "$HOME/.tdl-next-docker" "$PWD/downloads"
docker run --rm -it --user "$(id -u):$(id -g)" \
  -e HOME=/data -e TDLN_VAULT_PASSPHRASE \
  -v "$HOME/.tdl-next-docker:/data" \
  ghcr.io/beautifulrem/tdl-next:latest login -T qr

docker run --rm -it --user "$(id -u):$(id -g)" \
  -e HOME=/data -e TDLN_VAULT_PASSPHRASE \
  -v "$HOME/.tdl-next-docker:/data" \
  -v "$PWD/downloads:/downloads" \
  ghcr.io/beautifulrem/tdl-next:latest dl -u https://t.me/telegram/458 -d /downloads
```

## Prebuilt archives & verification

Every [GitHub Release](https://github.com/beautifulrem/tdl-next/releases) includes:

| Asset | Target |
|---|---|
| `tdln_MacOS_arm64.tar.gz` | `aarch64-apple-darwin` |
| `tdln_MacOS_64bit.tar.gz` | `x86_64-apple-darwin` |
| `tdln_Linux_64bit.tar.gz` | `x86_64-unknown-linux-gnu` (glibc >= 2.28) |
| `tdln_Linux_arm64.tar.gz` | `aarch64-unknown-linux-gnu` (glibc >= 2.28) |
| `tdln_Windows_64bit.zip` | `x86_64-pc-windows-msvc` |
| `tdln_checksums.txt` | SHA-256 digests of all release archives |

Verify SHA-256 digests and GitHub SLSA build provenance before extracting:

```sh
# Linux / macOS checksum check
sha256sum -c tdln_checksums.txt --ignore-missing
shasum -a 256 -c tdln_checksums.txt --ignore-missing

# GitHub CLI provenance attestation verification
gh attestation verify tdln_MacOS_arm64.tar.gz --repo beautifulrem/tdl-next
```

## Shell completions

`tdln completion <SHELL>` emits completion scripts scoped to `tdln` (`_tdln`), never colliding with `_tdl`:

```sh
tdln completion bash > ~/.local/share/bash-completion/completions/tdln
tdln completion zsh > "${fpath[1]}/_tdln"
tdln completion fish > ~/.config/fish/completions/tdln.fish
tdln completion elvish > ~/.config/elvish/lib/tdln.elv
```

```powershell
tdln completion powershell >> $PROFILE
```

## AI coding agent skill

Install the bundled [Agent Skills](https://agentskills.io) definition (`skills/tdl-next/SKILL.md`) for Claude Code, Codex, Cursor, Pi, and compatible assistants:

```sh
npx skills add beautifulrem/tdl-next
```

When `tdl-next` is installed as a project-local npm dependency (`npm install tdl-next`), `npx skills sync` also picks up the bundled skill (for global installs, use `npx skills add beautifulrem/tdl-next`).

## Updating

For standalone or script-installed binaries, `tdln update` (alias `upgrade`) verifies `tdln_checksums.txt` and atomically replaces the binary in place:

```sh
tdln update --dry-run                 # Check available version without modifying disk
tdln update                           # Prompt and apply latest stable release
tdln update --yes                     # Apply non-interactively
tdln update --version v0.2.4 --force  # Pin or reinstall a specific tag
```

Other installs update through the tool that installed them. `tdln update` prints that tool's command instead of replacing a binary the tool manages (`--force` replaces it anyway):

| Installed with | Update with |
|---|---|
| npm | `npm install -g tdl-next@X.Y.Z` |
| pnpm / Bun / Yarn | `pnpm add -g tdl-next@X.Y.Z` / `bun add -g tdl-next@X.Y.Z` / `yarn global add tdl-next@X.Y.Z` |
| Cargo | `cargo install --locked --git https://github.com/beautifulrem/tdl-next.git --tag vX.Y.Z tdl-cli` |
| Docker | `docker pull ghcr.io/beautifulrem/tdl-next:latest` |

Replace `X.Y.Z` with the version shown by `tdln update`. With an explicit `--version`, Docker uses the matching `:vX.Y.Z` image tag. Use the release archive for exact Homebrew versions or npm prereleases.

On a terminal, tdln also mentions a newer stable release after a command and in the TUI, at most once a day, with the right one of these commands (release-archive installs are asked whether to update now). See [Release notices](cli.md#release-notices); `tdln update --notify off` or `TDLN_NO_UPDATE_CHECK=1` turns them off.
