# 安装

[English](../installation.md) · **简体中文**

> 本文译自英文版，如有出入以[英文版](../installation.md)为准。

`tdln` 是一个独立的程序，不依赖其他软件。它支持 macOS、Windows，以及使用 glibc 2.28 或更新版本的 Linux，也不会影响已经安装的 Go 版 `tdl`。

| 方式 | 适合 |
|---|---|
| [安装脚本](#安装脚本) | 大多数人。不需要 Node.js 或 Rust。 |
| [Homebrew](#homebrew) | 已经有 Homebrew 的 macOS 和 Linux。 |
| [Scoop](#scoop) | 已经有 Scoop 的 Windows。 |
| [npm、pnpm 或 Bun](#npmpnpm-或-bun) | 已经有 Node.js 的电脑。 |
| [Cargo](#cargo) | 从源码编译。 |
| [Docker](#docker) | 服务器和 NAS。 |
| [发布压缩包](#发布压缩包) | 手动安装，或核对构建来源。 |

安装后可以配置 [Shell 补全](#shell-补全)，或继续阅读[快速上手](quickstart.md)。

## 安装脚本

脚本下载最新的稳定版并核对 SHA-256 校验和，不需要 root 或管理员权限。

### macOS 和 Linux

```sh
curl -fsSL https://raw.githubusercontent.com/beautifulrem/tdl-next/main/scripts/install.sh | sh
```

要指定安装目录，在 `sh -s --` 后加 `--dir`。要固定版本，再加 `--version` 和一个[已发布的版本标签](https://github.com/beautifulrem/tdl-next/releases)。

```sh
curl -fsSL https://raw.githubusercontent.com/beautifulrem/tdl-next/main/scripts/install.sh | sh -s -- \
  --dir "$HOME/.local/bin"
```

| 选项 | 变量 | 说明 |
|---|---|---|
| `--version <TAG>` | | 要安装的版本，`nightly` 表示 `main` 分支的最新构建。 |
| `--dir <PATH>` | `TDLN_INSTALL_DIR` | 目标目录。默认是 `/usr/local/bin`，没有写入权限时使用 `$XDG_BIN_HOME` 或 `~/.local/bin`。 |
| `--proxy [URL]` | `TDLN_GITHUB_PROXY` | 通过 GitHub 镜像下载。不写 URL 时使用 `https://mirror.ghproxy.com/`。 |
| | `TDLN_DOWNLOAD_BASE_URL` | 下载服务器，默认 `https://github.com`。 |
| | `TDLN_API_BASE_URL` | GitHub API 服务器，默认 `https://api.github.com`。 |

### Windows

在 PowerShell 5.1 或更新版本中执行：

```powershell
irm https://raw.githubusercontent.com/beautifulrem/tdl-next/main/scripts/install.ps1 | iex
```

用 `-InstallDir` 指定安装目录。要固定版本，再加 `-Version` 和一个[已发布的版本标签](https://github.com/beautifulrem/tdl-next/releases)。

```powershell
$script = irm https://raw.githubusercontent.com/beautifulrem/tdl-next/main/scripts/install.ps1
& ([scriptblock]::Create($script)) -InstallDir "$Env:LOCALAPPDATA\Programs\tdln"
```

安装后请打开新的终端，让脚本对 `PATH` 的修改生效。

| 参数 | 说明 |
|---|---|
| `-Version <TAG>` | 要安装的版本，`nightly` 表示 `main` 分支的最新构建。 |
| `-InstallDir <PATH>` | 目标目录。默认是 `%LOCALAPPDATA%\Programs\tdln`，在管理员终端中是 `%ProgramFiles%\tdln`。 |
| `-Proxy $true` | 通过 `TDLN_GITHUB_PROXY` 中的镜像或 `https://mirror.ghproxy.com/` 下载。 |
| `-ProxyUrl <URL>` | 通过指定的镜像下载。 |

### 访问 GitHub 有困难时

镜像选项只用于下载文件，脚本仍然会向 GitHub API 查询最新版本。如果这一步也失败，用 `--version` 或 `-Version` 指定版本，脚本就不再查询。

### 旧版本

脚本和 `tdln update` 可以安装 `v0.1.1` 及以后的版本。更早的 [v0.1.0](https://github.com/beautifulrem/tdl-next/releases/tag/v0.1.0) 及其候选版 [rc.1](https://github.com/beautifulrem/tdl-next/releases/tag/v0.1.0-rc.1)、[rc.2](https://github.com/beautifulrem/tdl-next/releases/tag/v0.1.0-rc.2) 安装的程序叫 `tdl`，和 Go 版一样使用 `~/.tdl`。如果确实需要，请把压缩包解压到单独的文件夹，并把 `TDL_DATA_DIR` 设为专用的目录。

## Homebrew

```sh
brew tap beautifulrem/tdl-next https://github.com/beautifulrem/tdl-next
brew install beautifulrem/tdl-next/tdln
```

这会安装现成的程序，以及 Bash、Zsh 和 Fish 的补全。

## Scoop

```powershell
scoop bucket add tdl-next https://github.com/beautifulrem/tdl-next
scoop install tdl-next/tdln
```

如果之后 Windows 提示缺少 `VCRUNTIME140.dll`，请安装 Visual C++ 运行库：先执行 `scoop bucket add extras`，再执行 `scoop install extras/vcredist2022`。

## npm、pnpm 或 Bun

需要 Node.js 22 或更新版本。

```sh
npm install -g tdl-next
```

不安装，直接试用：

```sh
npx tdl-next version
pnpm dlx tdl-next version
bunx tdl-next version
```

安装后有 `tdln` 和 `tdl-next` 两个命令，作用相同。包里是适合你系统的现成程序，不需要编译：

| 系统 | 包 |
|---|---|
| macOS（Apple 芯片） | `tdl-next-darwin-arm64` |
| macOS（Intel） | `tdl-next-darwin-x64` |
| Linux x86-64 | `tdl-next-linux-x64-gnu` |
| Linux arm64 | `tdl-next-linux-arm64-gnu` |
| Windows x86-64 | `tdl-next-windows-x64` |

npm 上只有稳定版。

## Cargo

需要 Rust 1.96 或更新版本。

```sh
cargo install --git https://github.com/beautifulrem/tdl-next.git tdl-cli --locked
```

或者在本地编译：

```sh
git clone https://github.com/beautifulrem/tdl-next.git
cd tdl-next
cargo build --release --locked --bin tdln
./target/release/tdln version
```

加上 `--no-default-features` 可以减小程序体积，去掉全屏界面、`dl --serve` 和 `tdln mcp`。用 `--features tui`、`--features serve` 或 `--features mcp` 可以保留其中一个。

## Docker

`ghcr.io/beautifulrem/tdl-next` 提供 `linux/amd64` 和 `linux/arm64` 镜像：

| 标签 | 内容 |
|---|---|
| `latest` | 最新的稳定版。 |
| `vX.Y.Z` | 指定的版本。 |
| `edge` | `main` 分支的最新构建。 |

账号保存在 `/data`。把一个文件夹挂载到那里，再挂载一个文件夹存放下载内容：

```sh
mkdir -p "$HOME/.tdl-next-docker" "$PWD/downloads"

# 登录
docker run --rm -it --user "$(id -u):$(id -g)" -e HOME=/data \
  -v "$HOME/.tdl-next-docker:/data" \
  ghcr.io/beautifulrem/tdl-next:latest login -T qr

# 下载
docker run --rm -it --user "$(id -u):$(id -g)" -e HOME=/data \
  -v "$HOME/.tdl-next-docker:/data" \
  -v "$PWD/downloads:/downloads" \
  ghcr.io/beautifulrem/tdl-next:latest dl -u https://t.me/telegram/458 -d /downloads
```

`--user` 让文件属于你自己。不加时，容器以用户 `10001` 运行。

容器里没有系统钥匙串，所以凭据保存在加密文件 `/data/vault.enc` 中。要用口令保护它，请在登录前先在终端中设置 `TDLN_VAULT_PASSPHRASE`，并在每条 `docker run` 命令中加上 `-e TDLN_VAULT_PASSPHRASE`，包括第一条。[之后不能再添加](guide.md#保护加密文件)。不要让容器外运行的 `tdln` 使用同一个文件夹。

## 发布压缩包

每个[版本](https://github.com/beautifulrem/tdl-next/releases)都有这些文件：

| 文件 | 系统 |
|---|---|
| `tdln_MacOS_arm64.tar.gz` | macOS（Apple 芯片） |
| `tdln_MacOS_64bit.tar.gz` | macOS（Intel） |
| `tdln_Linux_64bit.tar.gz` | Linux x86-64 |
| `tdln_Linux_arm64.tar.gz` | Linux arm64 |
| `tdln_Windows_64bit.zip` | Windows x86-64 |
| `tdln_checksums.txt` | SHA-256 校验和 |

核对压缩包，解压，再把 `tdln` 移动到 `PATH` 中的某个目录：

```sh
# 校验和：先是 Linux，后是 macOS
sha256sum -c tdln_checksums.txt --ignore-missing
shasum -a 256 -c tdln_checksums.txt --ignore-missing

# 用 GitHub CLI 核对构建来源
gh attestation verify tdln_MacOS_arm64.tar.gz --repo beautifulrem/tdl-next
```

## Shell 补全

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

然后打开一个新的终端。

## AI 代理技能

代码库中有一份 [Agent Skill](https://agentskills.io)，教 Claude Code、Codex、Cursor、Pi 等助手使用 `tdln`：

```sh
npx skills add beautifulrem/tdl-next
```

如果 `tdl-next` 是你的 npm 项目的依赖，`npx skills sync` 会找到包中的技能。

在 Claude Code 里，也可以把它作为插件安装：

```sh
claude plugin marketplace add beautifulrem/tdl-next
claude plugin install tdl-next@tdl-next
```

这份技能很短。它让助手运行 `tdln skill`，这个命令输出与已安装版本对应的使用指南，所以指南不会提到你的 `tdln` 没有的选项。如果 `tdln` 是 0.2.5 或更早的版本，助手会阅读技能中附带的一份指南。

## MCP 服务器

不能运行命令的助手，例如桌面聊天应用，可以通过 [Model Context Protocol](https://modelcontextprotocol.io) 使用 `tdln`。先用 `tdln login` 登录，再把服务器加到助手里。Claude Code 的做法：

```sh
claude mcp add tdln -- tdln mcp
```

读取 JSON 配置的助手：

```json
{
  "mcpServers": {
    "tdln": { "command": "tdln", "args": ["mcp"] }
  }
}
```

服务器可以列出聊天、读取消息和下载文件。只有用 `tdln mcp --allow-send` 启动时，它才会发送内容。下载的文件放在 `TDLN_DOWNLOAD_DIR` 中；没有设置时，放在助手启动服务器的文件夹下的 `downloads` 里。想进一步限制它，可以在配置的 `env` 部分设置[对脚本和 AI 代理的限制](security.md#对脚本和-ai-代理的限制)。[`tdln mcp`](cli.md#tdln-mcp) 列出了全部工具。

## 更新

如果用安装脚本或发布压缩包安装，`tdln` 可以自己更新：

```sh
tdln update --dry-run   # 只查看有没有新版本
tdln update             # 安装新版本
```

其他情况下，用当初的安装工具更新。`tdln update` 会显示对应的命令：

| 安装方式 | 更新命令 |
|---|---|
| Homebrew | `brew upgrade tdln` |
| Scoop | `scoop update tdln` |
| npm | `npm install -g tdl-next@X.Y.Z` |
| pnpm | `pnpm add -g tdl-next@X.Y.Z` |
| Bun | `bun add -g tdl-next@X.Y.Z` |
| Yarn | `yarn global add tdl-next@X.Y.Z` |
| Cargo | `cargo install --locked --git https://github.com/beautifulrem/tdl-next.git --tag vX.Y.Z tdl-cli` |
| Docker | `docker pull ghcr.io/beautifulrem/tdl-next:latest` |

如果 Homebrew 或 Scoop 还找不到新版本，请先运行 `brew update` 或 `scoop update`。

有新版本时，`tdln` 也会主动提醒，每天最多一次。具体规则和关闭方法见[新版本提醒](cli.md#新版本提醒)。

## 卸载

1. 先退出登录：执行 `tdln account ls`，再对每个账号执行 `tdln logout <NAMESPACE>`。这会结束 Telegram 会话，并清除系统钥匙串中的内容。如果账号是从 Telegram Desktop 导入的，Desktop 也会退出登录。
2. 用当初的安装工具卸载，或直接删除 `tdln` 文件。
3. 删除[数据目录](guide.md#tdln-的数据存放位置)。
