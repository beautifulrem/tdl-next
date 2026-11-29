<div align="center">
  <img src="docs/assets/img/logo.png" width="150" alt="tdl-next logo">
  <h1>tdl-next</h1>
  <p>用 Rust 编写的高速、可断点续传 Telegram 媒体传输、聊天导出与流式播放工具。</p>
  <p>
    <a href="https://github.com/beautifulrem/tdl-next/actions/workflows/ci.yml"><img src="https://img.shields.io/github/actions/workflow/status/beautifulrem/tdl-next/ci.yml?branch=main&style=flat-square&label=CI" alt="CI"></a>
    <a href="https://github.com/beautifulrem/tdl-next/releases/latest"><img src="https://img.shields.io/github/v/release/beautifulrem/tdl-next?style=flat-square&color=blue" alt="最新版本"></a>
    <a href="https://www.npmjs.com/package/tdl-next"><img src="https://img.shields.io/npm/v/tdl-next?style=flat-square&color=cb3837" alt="npm"></a>
    <a href="LICENSE"><img src="https://img.shields.io/badge/license-AGPL--3.0-green?style=flat-square" alt="许可证：AGPL-3.0-only"></a>
  </p>
  <p>
    <a href="README.md">English</a> · <b>简体中文</b> · <a href="docs/README.md">文档</a> · <a href="CHANGELOG.md">更新日志</a>
  </p>
</div>

**tdl-next** 提供 **`tdln`** 命令行工具，用于在终端中下载、上传、转发、流式播放和导出 Telegram 媒体。项目受 [iyear/tdl](https://github.com/iyear/tdl) 启发并以 Rust 全新重写，使用独立数据目录（`~/.tdl-next`）与 `TDLN_*` 环境变量，可与旧版 `tdl` 零冲突并存。

## 特性

- **多数据中心并行传输** — 每个数据中心建立多条专用媒体连接，并根据限流信号自适应调节并发度。
- **崩溃安全的断点续传** — 基于 SQLite WAL 记录分块进度，中断或进程异常退出后无需重传已完成分块。
- **CLI、JSON 与全屏 TUI** — 支持 `--json` / `--jsonl` 与固定退出码编排脚本、终端行内进度，或通过 `tdln tui` 打开全屏界面。
- **本地鉴权流式播放** — `tdln dl --serve` 在 `127.0.0.1` 启动带令牌校验的 HTTP Range 服务，供 `mpv`、VLC 直接拖动播放。
- **原生过滤与安全命名模板** — 按扩展名、MIME 前缀与文件大小过滤媒体，支持论坛 `--topic` 路由与安全占位符命名。
- **加固凭据存储** — 会话密钥保存在系统钥匙串或 `Argon2id` + `ChaCha20-Poly1305` 加密保险库（`vault.enc`）中，绝不写入 SQLite。

## 安装

**macOS 与 Linux**（自动根据 `tdln_checksums.txt` 校验 SHA-256，无需 root 权限）：

```sh
curl -fsSL https://raw.githubusercontent.com/beautifulrem/tdl-next/main/scripts/install.sh | sh
```

**Windows（PowerShell）**：

```powershell
irm https://raw.githubusercontent.com/beautifulrem/tdl-next/main/scripts/install.ps1 | iex
```

**npm、pnpm 或 bun**（安装预编译 `tdln` 与 `tdl-next` 命令；也可直接运行 `npx tdl-next`）：

```sh
npm install -g tdl-next
```

**Cargo**（需 Rust 1.96+；传入 `--no-default-features` 可构建不含 `tui`/`serve` 的精简无界面版本）：

```sh
cargo install --git https://github.com/beautifulrem/tdl-next.git tdl-cli --locked
```

**Docker**：

```sh
docker run --rm -it \
  -e TDLN_VAULT_PASSPHRASE="change-me" \
  -v "$HOME/.tdl-next:/data" \
  -v "$PWD/downloads:/downloads" \
  ghcr.io/beautifulrem/tdl-next:latest doctor
```

预编译压缩包、构建来源证明校验、代理配置与 Shell 自动补全见 [docs/installation.md](docs/installation.md)。

## 快速上手

```sh
# 1. 登录账号（导入本机 Telegram Desktop tdata、扫码登录或短信验证码登录）
tdln login -T desktop
tdln login -T qr

# 2. 从消息链接下载单个媒体或整组相册
tdln dl -u https://t.me/telegram/458 -d ./downloads --group

# 3. 导出聊天记录，并断点续传下载 500 MiB 以内的视频文件
tdln chat export -c @telegram -T last -i 200 -o tdln-export.json
tdln dl -f tdln-export.json -d ./downloads --mime video/ --max-size 524288000 --continue --skip-same

# 4. 启动本地 HTTP Range 服务，边下边播无需等待完整下载
tdln dl -u https://t.me/telegram/459 --serve --port 8080

# 5. 以相册形式上传目录、转发消息，或启动全屏终端界面
tdln up -p ./photos -c me --photo --group
tdln fwd --from https://t.me/telegram/458 --to me
tdln tui
```

附加 `-n <命名空间>` 可隔离多个账号，运行 `tdln doctor` 可自检网络与存储状态。全部子命令与参数见[快速上手](docs/quickstart.md)与 [CLI 参考](docs/cli.md)。

## 性能

Apple M4 本地回环基准测试（全部通过逐字节 SHA-256 校验，测试方法见 [docs/benchmarks.md](docs/benchmarks.md)）：

| 场景 | `tdln`（Rust） | 旧版 Go `tdl` | `tdln` 峰值内存 |
|---|---:|---:|---:|
| 50 × 64 KiB 小文件批量下载 | 309.5 ms | 5,057.7 ms | 13.9 MiB |
| 100 MiB 多连接并行下载 | 89.0 ms | 247.1 ms | 120.0 MiB |
| 200 次状态与进度持久化写入 | 26.2 ms | 1,636.1 ms | 10.4 MiB |
| 4 GiB 流式下载（8,192 个分块） | 3,056.2 ms (1.34 GiB/s) | — | 23.5 MiB |
| CLI `--help` 冷启动（`hyperfine`） | 4.6–12.0 ms | 19.7–34.6 ms | 8.9 MiB |

## 从 Go 版 `tdl` 迁移

`tdln` 可与旧版 `tdl` 同时安装，不会读写 `~/.tdl`、`TDL_*` 环境变量或 `_tdl` 补全脚本。请使用 `tdln login -T desktop|qr|code` 接入账号，并通过 `tdln backup` / `tdln recover`（`.backup.tdln` / `.backup.tdln.enc`）备份与恢复状态。命令行参数对照与安全策略变更见 [docs/migration.md](docs/migration.md)；原 Go 实现归档于 [`Go`](https://github.com/beautifulrem/tdl-next/tree/Go) 分支。

## 文档

- **入门指南：** [安装说明](docs/installation.md) · [快速上手](docs/quickstart.md) · [从 Go 版 `tdl` 迁移](docs/migration.md)
- **使用参考：** [CLI 参考](docs/cli.md) · [全屏 TUI 指南](docs/tui.md) · [过滤与命名模板](docs/filtering-and-templates.md)
- **工程设计：** [系统架构](docs/architecture.md) · [ADR 0001](docs/adr/0001-protocol-backend.md) · [安全设计](docs/security.md) · [基准测试](docs/benchmarks.md) · [测试指南](docs/testing.md) · [发布流程](docs/releasing.md)

## 参与贡献与安全

提交 Pull Request 前请阅读 [CONTRIBUTING.md](CONTRIBUTING.md)。如发现安全漏洞，请遵循 [SECURITY.md](SECURITY.md) 私下报告。

## 致谢与许可证

受 [iyear/tdl](https://github.com/iyear/tdl) 启发，基于 [grammers](https://codeberg.org/Lonami/grammers) 与 [ratatui](https://github.com/ratatui/ratatui) 构建（第三方声明见 [NOTICE](NOTICE)）。遵循 [AGPL-3.0-only](LICENSE) 许可证开源。
