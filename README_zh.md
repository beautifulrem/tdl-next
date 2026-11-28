<div align="center">
  <img src="docs/assets/img/logo.png" width="136" alt="tdl-next logo">
  <h1>tdl-next</h1>
  <p><strong>高性能纯 Rust 原生 Telegram 传输工具集 — 现代 CLI、本地鉴权 HTTP Range 服务与全屏 TUI。</strong></p>

  <p>
    <a href="https://github.com/beautifulrem/tdl-next/actions/workflows/ci.yml"><img src="https://img.shields.io/github/actions/workflow/status/beautifulrem/tdl-next/ci.yml?branch=main&style=flat-square&label=CI" alt="CI Status"></a>
    <a href="https://github.com/beautifulrem/tdl-next/releases"><img src="https://img.shields.io/github/v/release/beautifulrem/tdl-next?include_prereleases&style=flat-square&color=blue" alt="Release"></a>
    <a href="https://www.npmjs.com/package/tdl-next"><img src="https://img.shields.io/npm/v/tdl-next?style=flat-square&color=cb3837" alt="npm"></a>
    <a href="https://www.rust-lang.org/"><img src="https://img.shields.io/badge/rust-1.96%2B%20(2024)-orange?style=flat-square" alt="Rust 1.96+"></a>
    <a href="LICENSE"><img src="https://img.shields.io/badge/license-AGPL--3.0--only-green?style=flat-square" alt="License: AGPL-3.0-only"></a>
  </p>

  <p>
    <a href="README.md">English</a> · <strong>简体中文</strong> · <a href="docs/README.md">完整文档</a> · <a href="docs/migration.md">迁移指南</a> · <a href="CHANGELOG.md">更新日志</a>
  </p>
</div>

---

**tdl-next**（命令行程序名为 `tdl`）是从零构建的纯 Rust（Edition 2024）独立 Telegram 传输工具集。项目将多连接隔离的自适应 MTProto 2.0 传输引擎、面向自动化脚本与 AI Agent 的现代 CLI、有界动态行内进度、本地 Bearer 鉴权 HTTP Range 流媒体服务以及 6 视图 `ratatui` 全屏终端界面整合在单一轻量二进制中。

## 核心亮点

- **多通道物理隔离的 MTProto 引擎**：通过 `MediaLanePool` 为每个目标数据中心建立独立 TCP 连接与独立 `session_id`（优先使用 `media_only` 节点并支持 `PQInnerDataDc` 独立密钥空间握手），内置 AIMD 自适应并发控制、`FILE_REFERENCE_EXPIRED` 单飞自动刷新、`FILE_MIGRATE_X` 跨区路由、`invokeWithTakeout` 限流豁免会话，以及加密 CDN 的 AES-256-CTR 解密与强制 SHA-256 `FileHash` 校验。
- **512 KiB 分片级崩溃安全续传**：单写者 SQLite WAL 实时持久化分片位图（`ChunkBitmap`），配合 `.part` 临时文件（`pwrite` + `fsync` + 原子重命名）与启动对账，断网或 `SIGKILL` 强杀后仅补齐缺失分片，无需整文件重下。
- **三种终端与自动化形态**：
  - **标准 CLI 与脚本模式**：严格遵循 `clig.dev` 分离 `stdout`/`stderr`，原生支持 `--json` / `--jsonl`、确定性退出码（`0`–`6`、`130`、`143`）、`NO_COLOR` 及 5 种 Shell 补全。
  - **行内动态进度（Inline UI）**：仅渲染至 `stderr`，自适应窄终端并安全处理中日韩双宽字符与组合 Emoji。
  - **全屏交互式 TUI（`tdl tui`）**：涵盖 `Transfers`、`Queue`、`History`、`Chats`、`Network`、`Accounts` 六大视图，支持 Vim 快捷键、鼠标滚轮点击、实时吞吐波形图及 Panic/信号终端状态自动恢复。
- **默认安全（Security by Default）**：优先存储凭据于系统钥匙串（macOS Keychain / Windows Credential Manager / Linux Secret Service），无桌面环境自动回退至 `0o600` 权限的 `Argon2id` + `ChaCha20Poly1305` 加密保险箱（`vault.enc`）；全路径经过 `SafePath` 防目录穿越与防符号链接校验；HTTPS 代理强制证书验证；`dl --serve` 默认仅监听 `127.0.0.1` 并强制 Bearer Token 鉴权与消息白名单。
- **平滑兼容原版工作流**：完整保留 `dl`、`up`、`fwd`、`chat`、`login`、`backup`、`recover` 常用参数、`expr` 过滤/路由表达式与 Go `text/template` 命名模板，支持一键无损导入旧版 Go `bbolt` / `data.kv` / `.backup.tdl` 数据。

---

## 安装方式

### 一键安装脚本（推荐，免 root / 免管理员，强制 SHA-256 校验）

**macOS 与 Linux：**

```sh
curl -fsSL https://raw.githubusercontent.com/beautifulrem/tdl-next/main/scripts/install.sh | sh
```

**Windows（PowerShell）：**

```powershell
irm https://raw.githubusercontent.com/beautifulrem/tdl-next/main/scripts/install.ps1 | iex
```

> 可附加 `--version v0.1.0-rc.1`（PowerShell 为 `-Version v0.1.0-rc.1`）安装指定正式版或预发布版，或使用 `--proxy` 启用 GitHub 镜像加速。

### npm / pnpm / bun

基于 `optionalDependencies` 按当前系统与架构按需拉取单一原生二进制包，零编译开销：

```sh
npm install -g tdl-next
# 或免安装直接运行：
npx tdl-next version
```

### Cargo（从源码构建）

需要 Rust **1.96+**（Edition 2024）：

```sh
cargo install --git https://github.com/beautifulrem/tdl-next.git tdl-cli --locked
```

### Docker（GHCR）

```sh
docker run --rm -it \
  -v "$HOME/.tdl:/data" \
  -v "$PWD/downloads:/downloads" \
  ghcr.io/beautifulrem/tdl-next:latest doctor
```

> `:latest` 指向最新的**正式版**。在首个正式版发布之前，请使用预发布版本标签，例如 `:v0.1.0-rc.1`。

完整的校验签名验证（`gh attestation verify`）、环境变量与自动补全配置请参阅 [docs/installation.md](docs/installation.md)。

---

## 快速上手

### 1. 登录账号与多命名空间

```sh
# 从本机 Telegram Desktop 直接导入会话（只读，不踢出桌面端）
tdl login -T desktop

# 或使用二维码 / 短信验证码登录
tdl login -T qr
tdl login -T code

# 使用 -n / --ns 管理多个独立账号命名空间
tdl -n work login -T qr
tdl account ls
```

### 2. 查看会话与导出聊天记录

```sh
# 列出当前账号会话（支持 table / json / jsonl）
tdl chat ls -o table

# 导出最近 200 条消息
tdl chat export -c @telegram -T last -i 200 -o export.json
```

### 3. 高速下载与本地流媒体服务

```sh
# 从消息链接下载（自动展开媒体相册，支持分片级断点续传）
tdl dl -u https://t.me/telegram/458,https://t.me/telegram/459 -d ./downloads --group

# 从导出的 JSON 批量过滤下载
tdl dl -f export.json -d ./downloads --filter 'Media.Size < 500 * 1024 * 1024' --continue --skip-same

# 启动本地 127.0.0.1 Bearer 鉴权 HTTP Range 流媒体服务（供 mpv / VLC / ffmpeg 直接拉流）
tdl dl -u https://t.me/telegram/459 --serve --port 8080
```

### 4. 上传与转发

```sh
# 将本地目录按图片相册上传至收藏夹（Saved Messages，"me"）
tdl up -p ./photos -c me --photo --group

# 直接转发或克隆消息
tdl fwd --from https://t.me/telegram/458 --to me --mode direct
```

### 5. 全屏终端管理器与环境自检

```sh
tdl tui
tdl doctor --json
```

---

## 性能基准概览

测试环境：Apple M4（`aarch64-apple-darwin`，`--release`），独立子进程隔离测量并包含 SHA-256 逐字节完整性校验（完整 51 项测试方法与结果见 [docs/benchmarks.md](docs/benchmarks.md)）：

| 测试场景 | `tdl-next` (Rust) | 旧版 Go `tdl` | 提升幅度 |
|---|---:|---:|---|
| 命令行裸启动耗时（`hyperfine`） | **4.6 – 12.0 ms**（`8.9 MiB` RSS） | 19.7 – 34.6 ms（`24.9 MiB` RSS） | **快 2x–7x**，内存 **-64%** |
| 小文件突发下载（`50 × 64 KiB`） | **309.5 ms**（`13.9 MiB` RSS） | 5,057.7 ms（`23.7 MiB` RSS） | **快 16.3x**，内存 **-41%** |
| `100 MiB + 尾块` 多通道下载 | **89.0 ms**（`120.0 MiB` RSS） | 247.1 ms（`244.3 MiB` RSS） | **快 2.8x**，内存 **-51%** |
| 任务/状态持久化（`200` 次写入） | **26.2 ms**（SQLite WAL） | 1,636.1 ms（`bbolt`） | **快 62x**，内存 **-60%** |
| `4 GiB` 超大文件流式下载 | **1,340 MiB/s**（峰值仅 `23.5 MiB` RSS） | — | O(1) 有界内存占用 |
| 全屏 TUI 100 任务突发渲染 | **0.147 ms / 帧**（P95 `0.37 ms`） | — | 远低于 60 FPS `16.67 ms` 预算 |

---

## 文档导航

| 文档 | 内容说明 |
|---|---|
| **[文档总览](docs/README.md)** | 按角色划分的阅读路径与完整文档目录 |
| **[安装与校验指南](docs/installation.md)** | Shell / PowerShell / npm / Cargo / Docker 安装、SLSA 签名验证与自动补全 |
| **[快速上手与常用配方](docs/quickstart.md)** | 登录、多账号、下载续传、相册上传、转发、流媒体播放与 JSON/Agent 集成 |
| **[CLI 命令参考](docs/cli.md)** | 全部子命令、全局参数、`TDL_*` 环境变量、退出码与 JSON/JSONL 输出结构 |
| **[全屏 TUI 指南](docs/tui.md)** | 六大视图详解、快捷键与鼠标交互、配色模式、CJK 宽字符安全机制 |
| **[表达式过滤与命名模板](docs/filtering-and-templates.md)** | `expr` 过滤/路由语法（`-` 字段自省）与 `text/template` 文件命名函数实例 |
| **[旧版 Go `tdl` 迁移指南](docs/migration.md)** | 迁移 `bbolt`/`data.kv`/`.backup.tdl`、`TDL_STORAGE`、`serve` 鉴权与 `ext` 替代方案 |
| **[兼容性与行为差异](docs/compatibility.md)** | 保留行为对照、安全加固差异与已修复旧版缺陷列表 |
| **[系统架构设计](docs/architecture.md)** | 工作区依赖图、`MediaLanePool`、自适应调度器、SQLite WAL Actor 与 `tdl-serve` |
| **[安全架构](docs/security.md)** | 凭据保险箱、`SafePath`、代理严格 TLS 与加密 CDN `FileHash` 验证 |
| **[性能基准报告](docs/benchmarks.md)** | 可复现基准测试方法论、剖析优化过程与完整数据表 |
| **[测试与验证手册](docs/testing.md)** | 单元/属性/SIGKILL 崩溃恢复/PTY、371 项离线 E2E 与实网 Telegram 验证 |
| **[版本发布与打包发布](docs/releasing.md)** | Pre-release / Release 标签规范、GitHub Actions、GHCR 镜像与 npm 多平台发布 |

---

## 从原版 Go `tdl` 迁移

若本机已有旧版 Go `tdl` 的 `~/.tdl/data`（`bbolt`）或 `.backup.tdl` 备份归档，`tdl-next` 在首次启动空数据目录时会自动检测导入，也可显式执行：

```sh
tdl migrate --storage type=bolt,path=~/.tdl/data --to sqlite --yes
```

历史 Go 语言基线代码（`77cb441b`）完整归档保留在仓库的 [`Go`](https://github.com/beautifulrem/tdl-next/tree/Go) 分支。详见 [docs/migration.md](docs/migration.md)。

---

## 参与贡献与安全反馈

- 欢迎提交 Issue 与 Pull Request，开发与测试流程请参阅 [CONTRIBUTING.md](CONTRIBUTING.md)。
- 若发现潜在安全问题，请遵循 [SECURITY.md](SECURITY.md) 通过私密安全通告渠道反馈。

## 开源许可

本项目基于 [GNU Affero General Public License v3.0 (`AGPL-3.0-only`)](LICENSE) 开源发布。第三方依赖与上游基线版权声明见 [NOTICE](NOTICE)。
