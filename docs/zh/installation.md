# 安装

[English](../installation.md) · **简体中文**

> 本文译自英文版，如有出入以[英文版](../installation.md)为准。

**tdl-next** 以单个自包含二进制 **`tdln`** 发布，SQLite 和 `rustls` 已编译在内，不需要外部数据库或 OpenSSL 运行时。二进制名、数据目录（`~/.tdl-next`）和环境变量（`TDLN_*`）都与旧版 Go `tdl` 不同，因此两者可以互不干扰地并存安装。

- [安装脚本（macOS、Linux、Windows）](#安装脚本)
- [npm, pnpm, bun](#npm-pnpm-bun)
- [Cargo](#cargo)
- [Docker](#docker)
- [预编译压缩包与校验](#预编译压缩包与校验)
- [Shell 补全](#shell-补全)
- [更新](#更新)

## 安装脚本

两个安装脚本都会在解压前用 `tdln_checksums.txt` 核对压缩包的 SHA-256 摘要，且无需 root 或管理员权限。

`tdln` 从 `v0.1.1` 开始发布。当前安装脚本和 `tdln update` 不支持 [v0.1.0](https://github.com/beautifulrem/tdl-next/releases/tag/v0.1.0)、[rc.1](https://github.com/beautifulrem/tdl-next/releases/tag/v0.1.0-rc.1) 和 [rc.2](https://github.com/beautifulrem/tdl-next/releases/tag/v0.1.0-rc.2)。这三个版本提供的程序名为 `tdl`，默认使用 `~/.tdl`。如需单独使用，请下载对应的 `tdl_*` 压缩包，根据 `tdl_checksums.txt` 校验后解压到独立目录。运行前将 `TDL_DATA_DIR` 设为专用的数据目录。

两个安装脚本只给压缩包和校验文件的下载地址加镜像前缀。查询版本时会单独访问 GitHub API。如果无法访问该 API，可用 `--version` 或 `-Version` 指定版本以跳过查询，或将 `TDLN_API_BASE_URL` 设为兼容的 API 地址。

### macOS 与 Linux

```sh
curl -fsSL https://raw.githubusercontent.com/beautifulrem/tdl-next/main/scripts/install.sh | sh
```

在 `sh -s --` 后传入参数，可以固定版本或指定安装目录：

```sh
curl -fsSL https://raw.githubusercontent.com/beautifulrem/tdl-next/main/scripts/install.sh | sh -s -- \
  --version v0.2.4 \
  --dir "$HOME/.local/bin"
```

| 选项 / 变量 | 说明 |
|---|---|
| `--version <TAG>` | 安装指定的发布标签（默认为最新稳定版）。 |
| `--dir <PATH>` / `TDLN_INSTALL_DIR` | 目标目录（`/usr/local/bin` 可写时用它，否则用 `$XDG_BIN_HOME` 或 `$HOME/.local/bin`）。 |
| `--proxy [URL]` / `TDLN_GITHUB_PROXY` | 给压缩包和校验文件的下载地址加镜像前缀。单独传入 `--proxy` 时使用 `https://mirror.ghproxy.com/`。 |
| `TDLN_DOWNLOAD_BASE_URL` | 覆盖 GitHub 下载基础 URL（默认 `https://github.com`）。 |
| `TDLN_API_BASE_URL` | 覆盖 GitHub API 基础 URL（默认 `https://api.github.com`）。 |

### Windows（PowerShell 5.1+）

```powershell
irm https://raw.githubusercontent.com/beautifulrem/tdl-next/main/scripts/install.ps1 | iex
```

需要传参时：

```powershell
$script = irm https://raw.githubusercontent.com/beautifulrem/tdl-next/main/scripts/install.ps1
& ([scriptblock]::Create($script)) -Version "v0.2.4" -InstallDir "$Env:LOCALAPPDATA\Programs\tdln"
```

| 参数 | 说明 |
|---|---|
| `-Version <TAG>` | 安装指定的发布标签。 |
| `-InstallDir <PATH>` | 安装目录（默认 `%LOCALAPPDATA%\Programs\tdln`，以管理员身份运行时为 `%ProgramFiles%\tdln`）。 |
| `-Proxy $true` | 使用 `TDLN_GITHUB_PROXY`，未设置时回退到 `https://mirror.ghproxy.com/`。 |
| `-ProxyUrl <URL>` | 给压缩包和校验文件的下载地址加上 `<URL>` 前缀，优先于 `TDLN_GITHUB_PROXY`。 |

脚本会把安装目录加入用户 `PATH`（安装到 `%ProgramFiles%\tdln` 时加入系统 `PATH`），安装完成后请新开一个终端会话。

## npm, pnpm, bun

使用 Node.js 运行 npm 启动器时需要 22 或更高版本。独立安装的 `tdln` 二进制文件无需 Node.js。

`tdl-next` 通过 `optionalDependencies` 只解析出一个与平台匹配的预编译原生二进制，并提供 `tdln` 和 `tdl-next` 两个命令（不会覆盖 `tdl`）：

| 平台 | 包 |
|---|---|
| macOS（Apple Silicon） | `tdl-next-darwin-arm64` |
| macOS（Intel） | `tdl-next-darwin-x64` |
| Linux x86-64（glibc >= 2.28） | `tdl-next-linux-x64-gnu` |
| Linux arm64（glibc >= 2.28） | `tdl-next-linux-arm64-gnu` |
| Windows x86-64 | `tdl-next-windows-x64` |

```sh
# 全局安装（仅稳定版；预发布版见 GitHub Releases / GHCR :edge）
npm install -g tdl-next

# 或者不全局安装，临时运行
npx tdl-next version
pnpm dlx tdl-next doctor
bunx tdl-next tui
```

如果想让 npm 启动器调用你本地自定义的 `tdln` 二进制，设置 `TDLN_BINARY_PATH` 即可。

想试用 `main` 分支自动构建的最新预发布版，可以给 `install.sh` 传 `--version nightly`（或给 `install.ps1` 传 `-Version "nightly"`）。

## Cargo

需要 Rust 1.96 或更新版本：

```sh
cargo install --git https://github.com/beautifulrem/tdl-next.git tdl-cli --locked
```

这会安装 `~/.cargo/bin/tdln`。从本地检出的源码构建：

```sh
git clone https://github.com/beautifulrem/tdl-next.git
cd tdl-next
cargo build --release --locked --bin tdln
./target/release/tdln version
```

`tdl-cli` 默认启用 `default = ["tui", "serve"]`。传入 `--no-default-features`（可再加 `--features tui` 或 `--features serve`）可以去掉 `tdl-tui`、`tdl-serve` 和 `ratatui`，适合最小化的无界面部署。

## Docker

多架构镜像（`linux/amd64`、`linux/arm64`）发布在 `ghcr.io/beautifulrem/tdl-next`（标签有 `:latest`、`:vX.Y.Z`，以及对应 `main` 自动预发布的 `:edge`）。容器以非 root 用户 UID `10001`（`tdln`）运行，并设置了 `TDLN_DATA_DIR=/data` 和 `TDLN_DISABLE_KEYRING=1`。传入 `TDLN_VAULT_PASSPHRASE` 后，`/data/vault.enc` 会用 Argon2id 派生的密钥加密保护。

使用标准 Linux 绑定挂载时，请预先创建目录并用宿主用户的 UID 和 GID 运行容器。使用独立于宿主安装的数据目录。若使用口令，请在宿主环境导出 `TDLN_VAULT_PASSPHRASE`，每次运行都使用同一口令。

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

## 预编译压缩包与校验

每个 [GitHub Release](https://github.com/beautifulrem/tdl-next/releases) 都包含：

| 文件 | 目标平台 |
|---|---|
| `tdln_MacOS_arm64.tar.gz` | `aarch64-apple-darwin` |
| `tdln_MacOS_64bit.tar.gz` | `x86_64-apple-darwin` |
| `tdln_Linux_64bit.tar.gz` | `x86_64-unknown-linux-gnu`（glibc >= 2.28） |
| `tdln_Linux_arm64.tar.gz` | `aarch64-unknown-linux-gnu`（glibc >= 2.28） |
| `tdln_Windows_64bit.zip` | `x86_64-pc-windows-msvc` |
| `tdln_checksums.txt` | 所有发布压缩包的 SHA-256 摘要 |

解压前先核对 SHA-256 摘要和 GitHub SLSA 构建来源证明：

```sh
# Linux / macOS 校验和检查
sha256sum -c tdln_checksums.txt --ignore-missing
shasum -a 256 -c tdln_checksums.txt --ignore-missing

# 用 GitHub CLI 验证来源证明
gh attestation verify tdln_MacOS_arm64.tar.gz --repo beautifulrem/tdl-next
```

## Shell 补全

`tdln completion <SHELL>` 生成只作用于 `tdln` 的补全脚本（`_tdln`），不会与 `_tdl` 冲突：

```sh
tdln completion bash > ~/.local/share/bash-completion/completions/tdln
tdln completion zsh > "${fpath[1]}/_tdln"
tdln completion fish > ~/.config/fish/completions/tdln.fish
tdln completion elvish > ~/.config/elvish/lib/tdln.elv
```

```powershell
tdln completion powershell >> $PROFILE
```

## AI 编码代理技能

为 Claude Code、Codex、Cursor、Pi 等兼容 [Agent Skills](https://agentskills.io) 规范的编码代理安装技能（`skills/tdl-next/SKILL.md`）：

```sh
npx skills add beautifulrem/tdl-next
```

若在项目本地作为 npm 依赖安装了 `tdl-next`（`npm install tdl-next`），也可通过 `npx skills sync` 同步内置技能（全局安装请使用 `npx skills add beautifulrem/tdl-next`）。

## 更新

对于独立下载或通过脚本安装的二进制，`tdln update`（别名 `upgrade`）会核对 `tdln_checksums.txt`，再原子地原地替换二进制：

```sh
tdln update --dry-run                 # 只检查可用版本，不改动磁盘
tdln update                           # 确认后更新到最新稳定版
tdln update --yes                     # 非交互方式直接更新
tdln update --version v0.2.4 --force  # 固定或重新安装指定标签
```

其他安装方式通过安装它的工具更新。对这些工具管理的二进制，`tdln update` 只打印对应命令而不替换（加 `--force` 仍会替换）：

| 安装方式 | 更新命令 |
|---|---|
| npm | `npm install -g tdl-next@X.Y.Z` |
| pnpm / Bun / Yarn | `pnpm add -g tdl-next@X.Y.Z` / `bun add -g tdl-next@X.Y.Z` / `yarn global add tdl-next@X.Y.Z` |
| Cargo | `cargo install --locked --git https://github.com/beautifulrem/tdl-next.git --tag vX.Y.Z tdl-cli` |
| Docker | `docker pull ghcr.io/beautifulrem/tdl-next:latest` |

将 `X.Y.Z` 替换为 `tdln update` 提示的版本号。显式指定 `--version` 时，Docker 使用对应的 `:vX.Y.Z` 镜像标签。Homebrew 用户需要指定版本或 npm 用户需要预发布版时，请使用对应的发布归档。

在终端中，tdln 还会在命令结束后和 TUI 里提示更新的稳定版，每天最多一次，并给出上表中对应的命令（发布归档安装的会直接询问是否立即更新）。详见[新版本提示](cli.md#新版本提示)；`tdln update --notify off` 或 `TDLN_NO_UPDATE_CHECK=1` 可关闭提示。
