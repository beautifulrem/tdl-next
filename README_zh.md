# TDL Next (`beautifulrem/tdl`)

<img align="right" src="docs/assets/img/logo.png" height="240" alt="tdl logo">

> 纯 Rust 原生 Telegram 传输工具集 — 下载、上传、转发、聊天导出、本地认证 HTTP Range 服务与全屏 TUI。

[English](README.md) | 简体中文

<p>
<img src="https://img.shields.io/badge/rust-1.96%2B%20(Edition%202024)-orange?style=flat-square" alt="Rust 1.96+ Edition 2024">
<img src="https://img.shields.io/github/license/beautifulrem/tdl?style=flat-square" alt="License: AGPL-3.0-only">
<img src="https://img.shields.io/github/actions/workflow/status/beautifulrem/tdl/ci.yml?branch=next&style=flat-square" alt="CI Status">
<img src="https://img.shields.io/github/v/release/beautifulrem/tdl?color=blue&style=flat-square" alt="Latest Release">
</p>

> 提示：英文工程文档为主参考；中文文档同步核心使用与迁移说明。如需完整 CLI/TUI/安全/兼容性细则，请同时参阅 `docs/*.md`。

**TDL Next** 是基于 `beautifulrem/tdl`（上游 `iyear/tdl` Go 基线提交 `77cb441be6`）进行的纯 Rust（Edition 2024）架构重构与产品升级版本，采用 `AGPL-3.0-only` 许可证。项目在保留 Go 版 `tdl` 核心命令兼容性与旧版数据迁移能力的同时，构建了无头优先（headless-first）的自适应 MTProto 传输引擎、符合 `clig.dev` 规范的 CLI、行内进度界面及 6 视图 `ratatui` 全屏 TUI。

---

## 核心特性

- **无头优先的 Rust 工作区（`crates/*`）**：`tdl-protocol`、`tdl-core`、`tdl-storage` 与 `tdl-engine` 完全不包含 `clap`、`ratatui`、`crossterm` 等终端依赖；所有业务 crate 均启用 `#![forbid(unsafe_code)]`。
- **多连接 DC 隔离与协议级正确性**：按 DC 隔离的 `MediaLanePool` 多条 TCP 连接（优先选择 `media_only` 节点，使用独立 `session_id` 与主 RPC/Updates 通道分离）、`AIMD` 自适应并发与 `appConfig` 队列上限控制、`FILE_REFERENCE_EXPIRED` 来源刷新、`FILE_MIGRATE_X`、`invokeWithTakeout` 以及加密 CDN 的 AES-256-CTR + 强制 SHA-256 `FileHash` 校验。
- **崩溃一致的断点续传**：单写者 SQLite WAL 模式（内置 `rusqlite`）持久化分片位图，配合 `.part` 预分配/原子落盘与 `SafePath` 路径防穿越校验。
- **默认安全（Security-by-Default）**：
  - 优先使用系统钥匙串（`keyring`），在无桌面密钥环环境下自动回退至 `0o600` 权限的 `ChaCha20Poly1305` 加密保险库（`vault.enc`）。
  - `tdl dl --serve` 默认仅绑定 `127.0.0.1`，强制 Bearer Token 鉴权与严格 `(dialog_id, message_id)` 白名单，并对 `Content-Disposition` 做头注入与 Bidi 字符清洗。
  - HTTPS 代理强制执行 `rustls` + `rustls-native-certs` 证书校验（拒绝关闭校验）。
  - 已废弃并阻断旧版 Go 未签名二进制扩展（`ext`）及 `/tmp` 裸会话导出。
  - 自更新（`tdl update`）与安装脚本指向 `beautifulrem/tdl`，无需 root/管理员权限，且在解压前强制执行 `tdl_checksums.txt` SHA-256 校验（失败即中止）。
- **三种终端交互模式**：
  1. **标准 CLI**：兼容 Go 版常用别名（`dl`、`up`、`fwd`、`chat`、`login`、`backup`、`recover`、`migrate`），支持 `--json` / `--jsonl` 标准输出、确定性退出码、`NO_COLOR` / 非 TTY 适配、`doctor` 自检与 Shell 自动补全。
  2. **行内进度 UI**：输出至 `stderr`，支持终端窄屏自适应、CJK 宽字符裁剪、`--debug` 诊断行及 `--disable-progress-ps`。
  3. **全屏 TUI（`tdl tui`）**：包含 `Transfers`、`Queue`、`History`、`Chats`、`Network`、`Accounts` 六大视图，支持 Vim/方向键、鼠标操作、窗口缩放及 panic/信号终端状态恢复。

---

## 安装方式

### 一键安装脚本（默认非 root/非管理员 + 强制 SHA-256 校验）

**Linux 与 macOS（POSIX `sh`）：**

```sh
curl -fsSL https://raw.githubusercontent.com/beautifulrem/tdl/next/scripts/install.sh | sh
```

常用参数：`--version <TAG>`、`--dir <PATH>`、`--proxy [URL]`。若当前为 root 或 `/usr/local/bin` 可写则安装至 `/usr/local/bin`，否则自动安装至 `${XDG_BIN_HOME:-$HOME/.local/bin}`。

**Windows（PowerShell）：**

```powershell
irm https://raw.githubusercontent.com/beautifulrem/tdl/next/scripts/install.ps1 | iex
```

支持 `-Version <TAG>`、`-InstallDir <PATH>`、`-Proxy $True` 与 `-ProxyUrl <URL>`；普通用户默认安装至 `$Env:LOCALAPPDATA\Programs\tdl`，管理员权限默认安装至 `$Env:ProgramFiles\tdl`。

### 从源码构建（Rust `1.96+`，Edition 2024）

```sh
git clone https://github.com/beautifulrem/tdl.git
cd tdl
cargo build --release --locked --bin tdl
./target/release/tdl version
```

---

## 快速上手

```sh
# 1. 登录账号（支持 Telegram Desktop tdata 导入、验证码或二维码）
tdl login -T desktop
tdl login -T code
tdl login -T qr

# 2. 查看会话列表与导出消息
tdl chat ls -o table
tdl chat export -c @channel_or_id -T last -i 100 -o tdl-export.json

# 3. 下载媒体（支持 Takeout、相册展开、断点续传与本地 HTTP Range 服务）
tdl dl -u https://t.me/channel/123 -d downloads --group
tdl dl -f tdl-export.json --continue --skip-same
tdl dl -u https://t.me/channel/123 --serve --port 8080

# 4. 上传与转发
tdl up -p ./media_dir -c me --group
tdl fwd --from tdl-export.json --to @target_chat --mode direct

# 5. 启动全屏 TUI 或运行环境诊断
tdl tui
tdl doctor --json
```

---

## 工程文档索引（英文为主）

- [架构设计 (`docs/architecture.md`)](docs/architecture.md)（9 成员工作区 DAG：`8` 个 crate + `tdl-bench`、`MediaLanePool`、自适应调度器、SQLite WAL、`tdl-serve`）
- [CLI 命令参考 (`docs/cli.md`)](docs/cli.md)
- [全屏 TUI 手册 (`docs/tui.md`)](docs/tui.md)
- [Go 版兼容性与差异 (`docs/compatibility.md`)](docs/compatibility.md)
- [数据迁移指南 (`docs/migration.md`)](docs/migration.md)
- [安全设计 (`docs/security.md`)](docs/security.md)
- [测试与验证矩阵 (`docs/testing.md`)](docs/testing.md)（Rust 单元测试/集成/PTY、E2E Tiers 1–5 共 `375` 项：离线 `371` 项 + 实网 `4` 项验证通过、平台矩阵）
- [性能工程与基准结果 (`docs/performance.md`)](docs/performance.md)（Rust 与 Go 基线对比、扩展负载基准、性能剖析与优化）
- [里程碑路线图 (`docs/roadmap.md`)](docs/roadmap.md)（架构、核心引擎、CLI/TUI、离线与实网验收状态）
- [协议后端 ADR 0001 (`docs/adr/0001-protocol-backend.md`)](docs/adr/0001-protocol-backend.md)
- [协议与生态调研 (`docs/research.md`)](docs/research.md)
- [Go 基线基准数据 (`docs/baseline-benchmarks.md`)](docs/baseline-benchmarks.md)

---

## 许可证与归属声明

本项目采用 [GNU Affero General Public License v3.0 (`AGPL-3.0-only`)](LICENSE) 开源许可。
上游 Go 基线（`iyear/tdl`，保留在 `master` 分支提交 `77cb441be6c41b71335b236155e08cc9f453477a`）以及 `Lonami/grammers`、`ratatui` 等兼容第三方依赖的版权与归属说明见 [`NOTICE`](NOTICE)。
依赖许可与安全漏洞策略通过 [`deny.toml`](deny.toml) 与 `cargo-audit` 持续验证。
macOS、Linux 与 Windows 跨平台构建与测试已集成于 CI（[`ci.yml`](.github/workflows/ci.yml)、[`release.yml`](.github/workflows/release.yml)），实网 Telegram 测试套件默认按需通过授权凭据环境变量开启。
