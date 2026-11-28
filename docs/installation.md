# Installation

This page covers every supported way to install `tdl`, how to verify a download, and how to keep it up to date. tdl-next ships as a single native binary named `tdl` with SQLite and TLS built in, so there is no separate database or OpenSSL package to install.

- [Install script (macOS, Linux, Windows)](#install-script)
- [npm, pnpm, bun](#npm-pnpm-bun)
- [Cargo](#cargo)
- [Docker](#docker)
- [Prebuilt archives](#prebuilt-archives)
- [Verifying a download](#verifying-a-download)
- [Shell completions](#shell-completions)
- [Updating](#updating)

## Install script

The install scripts download a release archive from GitHub, check its SHA-256 digest against `tdl_checksums.txt` before extracting anything, and install the binary. They do not need root or Administrator rights.

By default they install the latest stable release. If no stable release exists, they fall back to the newest pre-release.

### macOS and Linux

```sh
curl -fsSL https://raw.githubusercontent.com/beautifulrem/tdl-next/main/scripts/install.sh | sh
```

To pin a version or choose the install directory, pass options after `sh -s --`:

```sh
curl -fsSL https://raw.githubusercontent.com/beautifulrem/tdl-next/main/scripts/install.sh | sh -s -- \
  --version v0.1.0 \
  --dir "$HOME/.local/bin"
```

| Option | Description |
|---|---|
| `--version <TAG>` | Install a specific release tag, including pre-releases. |
| `--dir <PATH>` | Install directory. |
| `--proxy [URL]` | Prefix GitHub URLs with a mirror. Without a URL, uses `https://mirror.ghproxy.com/`. |
| `-h`, `--help` | Show help. |

The default directory is `/usr/local/bin` when you run as root or it is writable, otherwise `$XDG_BIN_HOME`, otherwise `$HOME/.local/bin`. The script prints a hint if that directory is not on your `PATH`.

The script also reads these environment variables:

| Variable | Description |
|---|---|
| `TDL_INSTALL_DIR` | Default install directory. |
| `TDL_GITHUB_PROXY` | Default GitHub proxy prefix. |
| `TDL_DOWNLOAD_BASE_URL` | Download base URL (default `https://github.com`). |
| `TDL_API_BASE_URL` | GitHub API base URL (default `https://api.github.com`). |

### Windows

Run in PowerShell 5.1 or later:

```powershell
irm https://raw.githubusercontent.com/beautifulrem/tdl-next/main/scripts/install.ps1 | iex
```

To pass options, load the script as a script block:

```powershell
$script = irm https://raw.githubusercontent.com/beautifulrem/tdl-next/main/scripts/install.ps1
& ([scriptblock]::Create($script)) -Version "v0.1.0" -InstallDir "$Env:LOCALAPPDATA\Programs\tdl"
```

| Parameter | Description |
|---|---|
| `-Version <TAG>` | Install a specific release tag. |
| `-InstallDir <PATH>` | Install directory. |
| `-Proxy $true` | Use `TDL_GITHUB_PROXY`, or `https://mirror.ghproxy.com/` if it is unset. |
| `-ProxyUrl <URL>` | Use this GitHub proxy prefix. |

The default directory is `%LOCALAPPDATA%\Programs\tdl`, or `%ProgramFiles%\tdl` when run as Administrator. The script adds the directory to your user `PATH` (the machine `PATH` for an Administrator install into `%ProgramFiles%`). Open a new terminal afterwards. The `TDL_INSTALL_DIR`, `TDL_GITHUB_PROXY`, `TDL_DOWNLOAD_BASE_URL` and `TDL_API_BASE_URL` environment variables work as on macOS and Linux.

## npm, pnpm, bun

The `tdl-next` package pulls in one platform package that contains the native binary for your system:

| Platform | Package |
|---|---|
| macOS, Apple Silicon | `tdl-next-darwin-arm64` |
| macOS, Intel | `tdl-next-darwin-x64` |
| Linux x86-64 (glibc) | `tdl-next-linux-x64-gnu` |
| Linux arm64 (glibc) | `tdl-next-linux-arm64-gnu` |
| Windows x86-64 | `tdl-next-windows-x64` |

Install globally:

```sh
npm install -g tdl-next
```

The `latest` dist-tag always points at the newest stable release. Pre-releases are published only under the `next` dist-tag:

```sh
npm install -g tdl-next@next
```

The package provides two commands, `tdl` and `tdl-next`. You can also run it without installing:

```sh
npx tdl-next version
pnpm dlx tdl-next doctor
bunx tdl-next tui
```

## Cargo

Building from source needs Rust 1.96 or newer.

```sh
cargo install --git https://github.com/beautifulrem/tdl-next.git --tag v0.1.0 --locked tdl-cli
```

This installs the `tdl` binary into `~/.cargo/bin`. To build from a clone instead:

```sh
git clone https://github.com/beautifulrem/tdl-next.git
cd tdl-next
cargo build --release --locked --bin tdl
./target/release/tdl version
```

`tdl-cli` enables `default = ["tui", "serve"]`. Pass `--no-default-features` (and optionally `--features tui` or `--features serve`) to build a minimal headless binary without the fullscreen TUI and/or HTTP Range server.

## Docker

Images for `linux/amd64` and `linux/arm64` are published to `ghcr.io/beautifulrem/tdl-next`. Every release is tagged with its version (for example `:v0.1.0`), and `:latest` points at the newest stable release.

The image runs as a non-root user, keeps its data in `/data` and uses `/downloads` as the working directory. The OS keychain is not available in a container, so the image stores session secrets in an encrypted vault file under `/data`. Set `TDL_VAULT_PASSPHRASE` to derive the vault key from a passphrase instead of a key file stored next to the vault.

Log in once, then run commands against the same volume:

```sh
docker run --rm -it \
  -e TDL_VAULT_PASSPHRASE="your-strong-passphrase" \
  -v "$HOME/.tdl-docker:/data" \
  ghcr.io/beautifulrem/tdl-next:latest login -T qr

docker run --rm -it \
  -e TDL_VAULT_PASSPHRASE="your-strong-passphrase" \
  -v "$HOME/.tdl-docker:/data" \
  -v "$PWD/downloads:/downloads" \
  ghcr.io/beautifulrem/tdl-next:latest dl -u https://t.me/telegram/458 -d /downloads
```

## Prebuilt archives

Each [GitHub release](https://github.com/beautifulrem/tdl-next/releases) contains:

| Asset | Target |
|---|---|
| `tdl_MacOS_arm64.tar.gz` | `aarch64-apple-darwin` (Apple Silicon) |
| `tdl_MacOS_64bit.tar.gz` | `x86_64-apple-darwin` (Intel) |
| `tdl_Linux_64bit.tar.gz` | `x86_64-unknown-linux-gnu` |
| `tdl_Linux_arm64.tar.gz` | `aarch64-unknown-linux-gnu` |
| `tdl_Windows_64bit.zip` | `x86_64-pc-windows-msvc` |
| `tdl_checksums.txt` | SHA-256 digests of the archives |

Each archive contains the `tdl` (or `tdl.exe`) binary at its root. Extract it and put it somewhere on your `PATH`.

## Verifying a download

Check the SHA-256 digest of the archives you downloaded:

```sh
# Linux
sha256sum -c tdl_checksums.txt --ignore-missing

# macOS
shasum -a 256 -c tdl_checksums.txt --ignore-missing
```

Releases also carry GitHub build provenance attestations. Verify one with the [GitHub CLI](https://cli.github.com/):

```sh
gh attestation verify tdl_MacOS_arm64.tar.gz --repo beautifulrem/tdl-next
```

## Shell completions

`tdl completion <SHELL>` prints a completion script to stdout. Supported shells are `bash`, `zsh`, `fish`, `powershell` and `elvish`.

```sh
# Bash
tdl completion bash > ~/.local/share/bash-completion/completions/tdl

# Zsh (any directory on your $fpath)
tdl completion zsh > "${fpath[1]}/_tdl"

# Fish
tdl completion fish > ~/.config/fish/completions/tdl.fish

# Elvish
tdl completion elvish > ~/.config/elvish/lib/tdl.elv
```

```powershell
tdl completion powershell >> $PROFILE
```

## Updating

If you installed with the install script or a prebuilt archive, `tdl update` (alias `upgrade`) replaces the binary in place. It downloads the release archive for your platform, checks its SHA-256 digest against `tdl_checksums.txt`, then swaps the binary atomically. The directory that holds `tdl` must be writable.

```sh
# Show the current and latest version without changing anything
tdl update --dry-run

# Update after a confirmation prompt
tdl update

# Update without prompting
tdl update --yes

# Install a specific release, even if it is the version you already have
tdl update --version v0.1.0 --force
```

Without `--version`, `tdl update` picks the latest stable release. It only falls back to the newest pre-release if no stable release exists.

If you installed with npm, Cargo or Docker, update through that tool instead (for example `npm install -g tdl-next` or `docker pull ghcr.io/beautifulrem/tdl-next:latest`).

## See also

- [Quickstart](quickstart.md)
- [CLI reference](cli.md)
- [Security](security.md)
- [Migrating from Go tdl](migration.md)
