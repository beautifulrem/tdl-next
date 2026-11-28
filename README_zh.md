<div align="center">
  <img src="docs/assets/img/logo.png" width="160" alt="tdl-next logo：戴安全帽、乘着纸飞机的螃蟹">
  <h1>tdl-next</h1>
  <p>用 Rust 编写的高速、可断点续传的 Telegram 下载、上传与导出工具。</p>
  <p>
    <a href="https://github.com/beautifulrem/tdl-next/actions/workflows/ci.yml"><img src="https://img.shields.io/github/actions/workflow/status/beautifulrem/tdl-next/ci.yml?branch=main&style=flat-square&label=CI" alt="CI"></a>
    <a href="https://github.com/beautifulrem/tdl-next/releases/latest"><img src="https://img.shields.io/github/v/release/beautifulrem/tdl-next?style=flat-square&color=blue" alt="最新版本"></a>
    <a href="https://www.npmjs.com/package/tdl-next"><img src="https://img.shields.io/npm/v/tdl-next?style=flat-square&color=cb3837" alt="npm"></a>
    <a href="LICENSE"><img src="https://img.shields.io/badge/license-AGPL--3.0-green?style=flat-square" alt="许可证：AGPL-3.0-only"></a>
  </p>
  <p>
    <a href="README.md">English</a> · <b>简体中文</b> · <a href="docs/README.md">文档（英文）</a> · <a href="CHANGELOG.md">更新日志</a>
  </p>
</div>

**tdl-next**（命令名 `tdl`）让你在终端里收发 Telegram 文件：从消息链接或导出的聊天记录下载媒体、上传文件和相册、转发消息、导出聊天记录。所有传输都走多连接并支持断点续传。它是 [iyear/tdl](https://github.com/iyear/tdl) 的 Rust 完全重写版，保留了原有的命令习惯，并能直接导入旧版数据。

## 特性

- **传输快**：每个文件通过每个数据中心的多条专用连接并行下载，并发数会根据限流情况自动调整。
- **随时续传**：进度按分块保存，下载中断后会从停下的地方继续，进程崩溃也不例外。
- **三种使用方式**：在脚本中使用 `--json` / `--jsonl` 输出和稳定的退出码；在终端里查看行内进度；或用 `tdl tui` 打开全屏界面。
- **边下边看**：`tdl dl --serve` 在本机启动一个带令牌验证的 HTTP 服务，mpv、VLC 等播放器可以直接拖动播放。
- **过滤与命名模板**：用 `Media.Size < 500 * 1024 * 1024` 这样的表达式挑选消息，用模板为文件命名。
- **默认安全**：会话保存在系统钥匙串或加密保险库中；下载文件不会写出目标目录；自更新会校验 SHA-256。
- **Go 版用户无缝上手**：沿用 `dl`、`up`、`fwd`、`chat`、`login`、`backup`、`recover` 等命令名，一条命令即可迁移已有会话。

## 安装

**macOS 和 Linux**

```sh
curl -fsSL https://raw.githubusercontent.com/beautifulrem/tdl-next/main/scripts/install.sh | sh
```

**Windows（PowerShell）**

```powershell
irm https://raw.githubusercontent.com/beautifulrem/tdl-next/main/scripts/install.ps1 | iex
```

安装脚本会先校验 SHA-256 再解压，不需要 root 或管理员权限。要安装指定版本，加上 `--version v0.1.0`（PowerShell 用 `-Version v0.1.0`）。

**npm、pnpm 或 bun**

```sh
npm install -g tdl-next
```

会自动安装对应平台的预编译二进制：macOS（arm64、x64）、Linux（x64、arm64，glibc）、Windows（x64）。不想安装可以直接运行 `npx tdl-next`。预发布版本发布在 `next` 标签下：`npm install -g tdl-next@next`。

**Cargo**（需要 Rust 1.96 及以上）

```sh
cargo install --git https://github.com/beautifulrem/tdl-next.git tdl-cli --locked
```

**Docker**

```sh
docker run --rm -it \
  -v "$HOME/.tdl:/data" \
  -v "$PWD/downloads:/downloads" \
  ghcr.io/beautifulrem/tdl-next:latest doctor
```

每个 [GitHub Release](https://github.com/beautifulrem/tdl-next/releases) 都附带所有平台的预编译压缩包。来源证明校验、代理设置和 Shell 自动补全见[安装指南](docs/installation.md)。

## 快速上手

登录。可以导入现有的 Telegram Desktop 会话，也可以扫码登录：

```sh
tdl login -T desktop
tdl login -T qr
```

从消息链接下载媒体到 `./downloads`：

```sh
tdl dl -u https://t.me/telegram/458 -d ./downloads --group
```

导出一个聊天，再下载其中所有小于 500 MiB 的文件，并接着上次的进度继续：

```sh
tdl chat export -c @telegram -T last -i 200 -o export.json
tdl dl -f export.json -d ./downloads --filter 'Media.Size < 500 * 1024 * 1024' --continue
```

把一个文件夹以相册形式上传到收藏夹（Saved Messages）：

```sh
tdl up -p ./photos -c me --photo --group
```

转发一条消息：

```sh
tdl fwd --from https://t.me/telegram/458 --to me
```

在任意命令后加 `-n <名称>` 可以隔离多个账号，运行 `tdl doctor` 可以检查环境配置。更多用法见[快速上手](docs/quickstart.md)，全部命令和参数见 [CLI 参考](docs/cli.md)。

## 全屏界面

`tdl tui` 打开全屏界面，可以查看传输、队列、历史、聊天、网络状态和账号，支持 Vim 风格按键和鼠标。

```text
 1:Transfers* │ 2:Queue │ 3:History │ 4:Chats │ 5:Network │ 6:Accounts          ns:default
┌─ Transfers — Active (2) ─────────────────────────────────────────────────────────────────┐
│ release_demo_4k.mp4                   50%  16/32    28.4 MiB/s ETA:02s    w:4/4          │
│ dataset_shard_02.tar.zst              18%  36/200   41.2 MiB/s ETA:04s    w:4/4          │
└──────────────────────────────────────────────────────────────────────────────────────────┘
┌─ Selected Transfer ──────────────────────────────────────────────────────────────────────┐
│ State: Running  │  8.0 MiB / 16.0 MiB  │  Dest: downloads/release_demo_4k.mp4            │
│ [████████████████████████░░░░░░░░░░░░░░░░░░░░░░░░] 50%                                   │
└──────────────────────────────────────────────────────────────────────────────────────────┘
 j/k:move  p:pause  r:resume  x:cancel  /:filter  1-6/Tab:views  t:theme  ?:help  q:quit
```

所有视图和按键见 [TUI 指南](docs/tui.md)。

## 性能

与被替代的 Go 版 `tdl` 对比，在 Apple M4 上对本地模拟服务器测试，所有结果都逐字节校验 SHA-256：

| 场景 | tdl-next | Go tdl |
|---|---:|---:|
| 50 个小文件（每个 64 KiB） | 309.5 ms | 5,057.7 ms |
| 多连接下载 100 MiB 文件 | 89.0 ms | 247.1 ms |
| 200 次进度/状态写入 | 26.2 ms | 1,636.1 ms |

下载 4 GiB 文件的速度约为 1,340 MiB/s，峰值内存 23.5 MiB。测试方法和完整结果见 [docs/benchmarks.md](docs/benchmarks.md)。

## 从 Go 版 `tdl` 迁移

tdl-next 可以读取现有的 `~/.tdl` 数据和 `.backup.tdl` 备份，一条命令即可导入：

```sh
tdl migrate --storage "type=bolt,path=$HOME/.tdl/data" --yes
```

哪些数据会被迁移见[迁移指南](docs/migration.md)，有意做出的行为差异见[兼容性说明](docs/compatibility.md)。原 Go 版代码保留在 [`Go`](https://github.com/beautifulrem/tdl-next/tree/Go) 分支。

## 文档

文档以英文为主：

- [安装](docs/installation.md)、[快速上手](docs/quickstart.md)
- [CLI 参考](docs/cli.md)、[TUI 指南](docs/tui.md)、[过滤与命名模板](docs/filtering-and-templates.md)
- [迁移](docs/migration.md)、[兼容性](docs/compatibility.md)
- [架构](docs/architecture.md)、[安全设计](docs/security.md)、[基准测试](docs/benchmarks.md)、[测试](docs/testing.md)、[发布流程](docs/releasing.md)

## 参与贡献

欢迎贡献代码。提交 Pull Request 前请先阅读 [CONTRIBUTING.md](CONTRIBUTING.md)。如果发现安全漏洞，请按 [SECURITY.md](SECURITY.md) 的方式私下报告，不要公开披露。

## 致谢

tdl-next 建立在 [iyear/tdl](https://github.com/iyear/tdl) 所确立的工作方式之上，MTProto 实现基于 [grammers](https://github.com/Lonami/grammers)，终端界面基于 [ratatui](https://github.com/ratatui/ratatui)。第三方声明见 [NOTICE](NOTICE)。

## 许可证

[AGPL-3.0-only](LICENSE)
