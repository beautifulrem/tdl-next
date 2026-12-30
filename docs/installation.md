# Installation

**English** · [简体中文](zh/installation.md)

`tdln` is a single program with no other dependencies. It runs on macOS, Windows, and Linux with glibc 2.28 or newer, and it does not interfere with an installed Go `tdl`.

| Method | Good for |
|---|---|
| [Install script](#install-script) | Most people. No Node.js or Rust needed. |
| [Homebrew](#homebrew) | macOS and Linux with Homebrew. |
| [Scoop](#scoop) | Windows with Scoop. |
| [npm, pnpm, or Bun](#npm-pnpm-or-bun) | Machines that already have Node.js. |
| [Cargo](#cargo) | Building from source. |
| [Docker](#docker) | Servers and NAS devices. |
| [Release archive](#release-archive) | Manual installation, or checking the build provenance. |

Then set up [shell completions](#shell-completions), or continue with the [Quickstart](quickstart.md).

## Install script

The script downloads the latest stable release and checks its SHA-256 checksum. It does not need root or administrator rights.

### macOS and Linux

```sh
curl -fsSL https://raw.githubusercontent.com/beautifulrem/tdl-next/main/scripts/install.sh | sh
```

To choose an installation folder, pass `--dir` after `sh -s --`. To pin a version, add `--version` followed by a [published release tag](https://github.com/beautifulrem/tdl-next/releases).

```sh
curl -fsSL https://raw.githubusercontent.com/beautifulrem/tdl-next/main/scripts/install.sh | sh -s -- \
  --dir "$HOME/.local/bin"
```

| Option | Variable | Description |
|---|---|---|
| `--version <TAG>` | | Release to install, or `nightly` for the latest build of `main`. |
| `--dir <PATH>` | `TDLN_INSTALL_DIR` | Target folder. Default: `/usr/local/bin` if you can write to it, otherwise `$XDG_BIN_HOME` or `~/.local/bin`. |
| `--proxy [URL]` | `TDLN_GITHUB_PROXY` | Download through a GitHub mirror. Without a URL: `https://mirror.ghproxy.com/`. |
| | `TDLN_DOWNLOAD_BASE_URL` | Download server. Default: `https://github.com`. |
| | `TDLN_API_BASE_URL` | GitHub API server. Default: `https://api.github.com`. |

### Windows

In PowerShell 5.1 or newer:

```powershell
irm https://raw.githubusercontent.com/beautifulrem/tdl-next/main/scripts/install.ps1 | iex
```

To choose an installation folder, pass `-InstallDir`. To pin a version, add `-Version` followed by a [published release tag](https://github.com/beautifulrem/tdl-next/releases).

```powershell
$script = irm https://raw.githubusercontent.com/beautifulrem/tdl-next/main/scripts/install.ps1
& ([scriptblock]::Create($script)) -InstallDir "$Env:LOCALAPPDATA\Programs\tdln"
```

Open a new terminal after installation so it picks up the change to your `PATH`.

| Parameter | Description |
|---|---|
| `-Version <TAG>` | Release to install, or `nightly` for the latest build of `main`. |
| `-InstallDir <PATH>` | Target folder. Default: `%LOCALAPPDATA%\Programs\tdln`, or `%ProgramFiles%\tdln` in an administrator shell. |
| `-Proxy $true` | Download through the mirror in `TDLN_GITHUB_PROXY`, or `https://mirror.ghproxy.com/`. |
| `-ProxyUrl <URL>` | Download through this mirror. |

### If GitHub is hard to reach

The mirror options apply only to the downloads. The script still asks the GitHub API for the latest version. If that fails too, name a version with `--version` or `-Version`, and the script skips the question.

### Old releases

The script and `tdln update` can install `v0.1.1` and newer. The older [v0.1.0](https://github.com/beautifulrem/tdl-next/releases/tag/v0.1.0) and its release candidates [rc.1](https://github.com/beautifulrem/tdl-next/releases/tag/v0.1.0-rc.1) and [rc.2](https://github.com/beautifulrem/tdl-next/releases/tag/v0.1.0-rc.2) install a program called `tdl` that uses `~/.tdl`, like the Go version. If you need one, unpack its archive into a separate folder and set `TDL_DATA_DIR` to a folder of its own.

## Homebrew

```sh
brew tap beautifulrem/tdl-next https://github.com/beautifulrem/tdl-next
brew install beautifulrem/tdl-next/tdln
```

This installs the ready-made binary and the completions for Bash, Zsh, and Fish.

## Scoop

```powershell
scoop bucket add tdl-next https://github.com/beautifulrem/tdl-next
scoop install tdl-next/tdln
```

If Windows then reports that `VCRUNTIME140.dll` is missing, install the Visual C++ runtime: `scoop bucket add extras`, and then `scoop install extras/vcredist2022`.

## npm, pnpm, or Bun

You need Node.js 22 or newer.

```sh
npm install -g tdl-next
```

To try it without installing:

```sh
npx tdl-next version
pnpm dlx tdl-next version
bunx tdl-next version
```

The package installs the commands `tdln` and `tdl-next`, which are the same. It contains a ready-made binary for your system, so nothing is compiled:

| System | Package |
|---|---|
| macOS (Apple Silicon) | `tdl-next-darwin-arm64` |
| macOS (Intel) | `tdl-next-darwin-x64` |
| Linux x86-64 | `tdl-next-linux-x64-gnu` |
| Linux arm64 | `tdl-next-linux-arm64-gnu` |
| Windows x86-64 | `tdl-next-windows-x64` |

npm has stable releases only.

## Cargo

You need Rust 1.96 or newer.

```sh
cargo install --git https://github.com/beautifulrem/tdl-next.git tdl-cli --locked
```

Or build a local copy:

```sh
git clone https://github.com/beautifulrem/tdl-next.git
cd tdl-next
cargo build --release --locked --bin tdln
./target/release/tdln version
```

For a smaller program, add `--no-default-features`. This leaves out the TUI, `dl --serve` and `tdln mcp`. Add `--features tui`, `--features serve` or `--features mcp` to keep one of them.

## Docker

Images for `linux/amd64` and `linux/arm64` are at `ghcr.io/beautifulrem/tdl-next`:

| Tag | Content |
|---|---|
| `latest` | Newest stable release. |
| `vX.Y.Z` | That release. |
| `edge` | Latest build of `main`. |

Accounts are stored in `/data`. Mount a folder there, and another for your downloads:

```sh
mkdir -p "$HOME/.tdl-next-docker" "$PWD/downloads"

# Sign in
docker run --rm -it --user "$(id -u):$(id -g)" -e HOME=/data \
  -v "$HOME/.tdl-next-docker:/data" \
  ghcr.io/beautifulrem/tdl-next:latest login -T qr

# Download
docker run --rm -it --user "$(id -u):$(id -g)" -e HOME=/data \
  -v "$HOME/.tdl-next-docker:/data" \
  -v "$PWD/downloads:/downloads" \
  ghcr.io/beautifulrem/tdl-next:latest dl -u https://t.me/telegram/458 -d /downloads
```

`--user` makes the files belong to you. Without it, the container runs as user `10001`.

A container has no system keychain, so credentials are stored in the encrypted file `/data/vault.enc`. To protect it with a passphrase, set `TDLN_VAULT_PASSPHRASE` in your shell before you sign in, and add `-e TDLN_VAULT_PASSPHRASE` to every `docker run`, including the first. You [cannot add it later](guide.md#protect-the-encrypted-file). Do not share this folder with a `tdln` that runs outside the container.

## Release archive

Every [release](https://github.com/beautifulrem/tdl-next/releases) has these files:

| File | System |
|---|---|
| `tdln_MacOS_arm64.tar.gz` | macOS (Apple Silicon) |
| `tdln_MacOS_64bit.tar.gz` | macOS (Intel) |
| `tdln_Linux_64bit.tar.gz` | Linux x86-64 |
| `tdln_Linux_arm64.tar.gz` | Linux arm64 |
| `tdln_Windows_64bit.zip` | Windows x86-64 |
| `tdln_checksums.txt` | SHA-256 checksums |

Check the archive, unpack it, and move `tdln` to a folder in your `PATH`:

```sh
# Checksum: Linux, then macOS
sha256sum -c tdln_checksums.txt --ignore-missing
shasum -a 256 -c tdln_checksums.txt --ignore-missing

# Build provenance, with the GitHub CLI
gh attestation verify tdln_MacOS_arm64.tar.gz --repo beautifulrem/tdl-next
```

## Shell completions

```sh
# Bash
mkdir -p ~/.local/share/bash-completion/completions
tdln completion bash > ~/.local/share/bash-completion/completions/tdln

# Zsh
tdln completion zsh > "${fpath[1]}/_tdln"

# Fish
tdln completion fish > ~/.config/fish/completions/tdln.fish

# Elvish
tdln completion elvish > ~/.config/elvish/lib/tdln.elv
```

```powershell
# PowerShell
tdln completion powershell >> $PROFILE
```

Then open a new terminal.

## AI agent skill

The repository contains an [Agent Skill](https://agentskills.io) that teaches Claude Code, Codex, Cursor, Pi, and similar assistants to use `tdln`:

```sh
npx skills add beautifulrem/tdl-next
```

If `tdl-next` is a dependency of your npm project, `npx skills sync` finds the skill in the package.

In Claude Code, you can also install it as a plugin:

```sh
claude plugin marketplace add beautifulrem/tdl-next
claude plugin install tdl-next@tdl-next
```

The skill is short. It tells the assistant to run `tdln skill`, which prints the guide for the installed version, so the guide never describes an option that your `tdln` does not have. With `tdln` 0.2.5 or older, the assistant reads a copy of the guide in the skill.

## MCP server

An assistant that cannot run commands, such as a desktop chat application, can use `tdln` through the [Model Context Protocol](https://modelcontextprotocol.io). Sign in with `tdln login` first, then add the server to the assistant. For Claude Code:

```sh
claude mcp add tdln -- tdln mcp
```

For an assistant that reads a JSON configuration:

```json
{
  "mcpServers": {
    "tdln": { "command": "tdln", "args": ["mcp"] }
  }
}
```

The server can list chats, read messages and download files. It sends nothing unless you start it with `tdln mcp --allow-send`. Downloads go to `TDLN_DOWNLOAD_DIR`, or else to `downloads` in the folder where the assistant starts the server. To limit it more, set the [limits for scripts and AI agents](security.md#limits-for-scripts-and-ai-agents) in the `env` part of the configuration. [`tdln mcp`](cli.md#tdln-mcp) lists the tools.

## Updating

If you used the install script or a release archive, `tdln` updates itself:

```sh
tdln update --dry-run   # only look for a new version
tdln update             # install it
```

Otherwise, update with the tool that installed it. `tdln update` prints the right command:

| Installed with | Update with |
|---|---|
| Homebrew | `brew upgrade tdln` |
| Scoop | `scoop update tdln` |
| npm | `npm install -g tdl-next@X.Y.Z` |
| pnpm | `pnpm add -g tdl-next@X.Y.Z` |
| Bun | `bun add -g tdl-next@X.Y.Z` |
| Yarn | `yarn global add tdl-next@X.Y.Z` |
| Cargo | `cargo install --locked --git https://github.com/beautifulrem/tdl-next.git --tag vX.Y.Z tdl-cli` |
| Docker | `docker pull ghcr.io/beautifulrem/tdl-next:latest` |

If Homebrew or Scoop does not find a new release yet, run `brew update` or `scoop update` first.

`tdln` also mentions new releases by itself, at most once a day. See [Release notices](cli.md#release-notices) for the rules and how to turn them off.

## Uninstalling

1. Sign out first: run `tdln account ls`, and then `tdln logout <NAMESPACE>` for each account. This ends the Telegram sessions and clears the system keychain. If you imported an account from Telegram Desktop, Desktop is signed out as well.
2. Remove the program with the tool that installed it, or delete the `tdln` file.
3. Delete the [data directory](guide.md#where-tdln-keeps-its-data).
