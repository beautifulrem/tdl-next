<div align="center">
  <img src="docs/assets/img/logo.png" width="120" alt="tdl-next logo">
  <h1>tdl-next</h1>
  <p><b>在终端里高速、可续传地收发 Telegram 媒体。</b><br>
  用 <code>tdln</code> 下载、上传、转发、导出和流式播放；它是 <a href="https://github.com/iyear/tdl">tdl</a> 的 Rust 重写版。</p>
  <p>
    <a href="https://github.com/beautifulrem/tdl-next/actions/workflows/ci.yml"><img src="https://img.shields.io/github/actions/workflow/status/beautifulrem/tdl-next/ci.yml?branch=main&style=flat-square&label=CI" alt="CI"></a>
    <a href="https://github.com/beautifulrem/tdl-next/releases/latest"><img src="https://img.shields.io/github/v/release/beautifulrem/tdl-next?style=flat-square&color=blue" alt="最新版本"></a>
    <a href="https://www.npmjs.com/package/tdl-next"><img src="https://img.shields.io/npm/v/tdl-next?style=flat-square&color=cb3837" alt="npm"></a>
    <a href="LICENSE"><img src="https://img.shields.io/badge/license-AGPL--3.0-green?style=flat-square" alt="许可证：AGPL-3.0-only"></a>
  </p>
  <p>
    <a href="README.md">English</a> · <b>简体中文</b> · <a href="docs/zh/README.md">文档</a> · <a href="CHANGELOG.md">更新日志</a> · <a href="https://linux.do">LINUX DO</a>
  </p>
  <img src="docs/assets/demo/tui.gif" width="100%" alt="tdln tui：启动横幅、在 Chats 视图中排队下载三张壁纸、Transfers 实时进度、Network 吞吐量图、Accounts、History 与快捷键面板">
  <p><sub>真实的 <code>tdln tui</code> 会话，录制时连接的是测试套件自带的离线 Telegram 模拟集群。</sub></p>
</div>

## 为什么是 tdl-next

[iyear/tdl](https://github.com/iyear/tdl) 让 Telegram 下载可以写进脚本。tdl-next 保留了它的命令形态，用 Rust 重新实现了引擎：每个数据中心都有自己的媒体连接池；进度按分块写入 SQLite，进程被杀掉后能从断点继续；同一个引擎同时驱动可编排的 CLI 和全屏 TUI。它与 Go 版 `tdl` 并存安装，不共用任何路径或环境变量。

## 亮点

- **多数据中心并行传输**：每个数据中心有专属的媒体通道，遇到 flood wait 自动降速，之后自行恢复。
- **崩溃安全的续传**：分块进度记录在 SQLite WAL 中，下载中断后只补拉没写完的分块。
- **一个引擎，两种界面**：终端里有行内进度和结果回执，脚本可用 `--json` / `--jsonl` 与固定退出码，另有六个视图的[全屏 TUI](docs/zh/tui.md)。
- **边下边播**：`tdln dl --serve` 在 `127.0.0.1` 上提供带令牌校验、支持 Range 拖动的媒体服务，`mpv` 或 VLC 可直接打开。
- **过滤与安全命名**：按扩展名、MIME 前缀和大小筛选，上传可投递到论坛话题，文件名[模板](docs/zh/filtering-and-templates.md)不会越出目标目录。
- **密钥不进数据库**：会话密钥保存在系统钥匙串或 `Argon2id` + `ChaCha20-Poly1305` 加密保险库中，从不写入 SQLite。

## 安装

```sh
# macOS 与 Linux（按发布校验和核对 SHA-256，无需 root）
curl -fsSL https://raw.githubusercontent.com/beautifulrem/tdl-next/main/scripts/install.sh | sh

# Windows（PowerShell）
irm https://raw.githubusercontent.com/beautifulrem/tdl-next/main/scripts/install.ps1 | iex

# npm、pnpm 或 bun（也可以直接运行：npx tdl-next）
npm install -g tdl-next
```

<details>
<summary><b>Cargo</b></summary>

需要 Rust 1.96 或更新版本。加上 `--no-default-features` 可构建不含 TUI 与 `--serve` 的精简无界面版本。

```sh
cargo install --git https://github.com/beautifulrem/tdl-next.git tdl-cli --locked
```

</details>

<details>
<summary><b>Docker</b></summary>

在使用标准 Docker 绑定挂载的 Linux 主机上，以当前用户运行容器。请使用独立的数据目录。可通过宿主环境设置 `TDLN_VAULT_PASSPHRASE`。

```sh
mkdir -p "$HOME/.tdl-next-docker" "$PWD/downloads"
docker run --rm -it --user "$(id -u):$(id -g)" \
  -e HOME=/data -e TDLN_VAULT_PASSPHRASE \
  -v "$HOME/.tdl-next-docker:/data" \
  -v "$PWD/downloads:/downloads" \
  ghcr.io/beautifulrem/tdl-next:latest doctor
```

</details>

预编译压缩包、来源证明校验、代理和 Shell 补全见[安装指南](docs/zh/installation.md)。

## 快速上手

<img src="docs/assets/demo/cli.gif" width="100%" alt="tdln version 绘制横幅，tdln chat ls 列出五个会话，tdln dl 带实时进度下载三个文件并输出结果回执">

```sh
# 1. 登录：导入 Telegram Desktop、扫描二维码，或使用登录验证码
tdln login -T desktop
tdln login -T qr

# 2. 下载一条消息或整个相册
tdln dl -u https://t.me/telegram/458 -d ./downloads --group

# 3. 导出聊天记录，再下载其中不超过 500 MiB 的视频，未完成的自动续传
tdln chat export -c @telegram -T last -i 200 -o tdln-export.json
tdln dl -f tdln-export.json -d ./downloads --mime video/ --max-size 524288000 --continue --skip-same

# 4. 不必先下载，直接串流到本地播放器
tdln dl -u https://t.me/telegram/459 --serve --port 8080

# 5. 把照片按相册上传、转发一条消息，或打开 TUI
tdln up -p ./photos -c me --photo --group
tdln fwd --from https://t.me/telegram/458 --to me
tdln tui
```

用 `-n <namespace>` 隔离多个账号，用 `tdln doctor` 检查网络与存储。[快速上手](docs/zh/quickstart.md)逐步讲解每个环节，[CLI 参考](docs/zh/cli.md)列出全部命令和参数。

## 全屏 TUI

`tdln tui` 让你不离开终端就能盯传输、翻聊天里的媒体、切换账号。按 `1`–`6` 切换视图，按 `?` 查看全部快捷键。

<table>
  <tr>
    <td width="50%"><img src="docs/assets/demo/chats.png" alt="Chats 视图：左侧是会话列表，右侧是所选会话的媒体"></td>
    <td width="50%"><img src="docs/assets/demo/network.png" alt="Network 视图：上方是吞吐量图，下方是连接池信息"></td>
  </tr>
  <tr>
    <td align="center"><sub><b>Chats</b>：选中文件，按 <code>d</code> 下载</sub></td>
    <td align="center"><sub><b>Network</b>：吞吐量、连接通道、代理与存储状态</sub></td>
  </tr>
</table>

界面跟随终端的深色或浅色主题，在真彩色终端上使用从蓝到橙的品牌渐变，设置 `NO_COLOR` 时退回纯文本样式。详见 [TUI 文档](docs/zh/tui.md)。

## 性能

以下是 Apple M4 上的本地回环测试结果。基准套件对 1 GiB 下载文件校验完整的 SHA-256，对 4 GiB 文件抽查首尾各 4 KiB。详见[测试方法与结果](docs/zh/benchmarks.md)。

![tdl-next 与 Go tdl 耗时对比](https://www.x-cmd.com/draw/echarts?scheme=light&w=1000&h=560&d=%7B%22backgroundColor%22%3A%22%23FAF8F4%22%2C%22animation%22%3Afalse%2C%22title%22%3A%7B%22text%22%3A%22tdl-next%20%28Rust%29%20vs%20Go%20tdl%22%2C%22subtext%22%3A%22Apple%20M4%20%E5%9B%9E%E7%8E%AF%E5%9F%BA%E5%87%86%20%C2%B7%20%E5%8D%95%E4%BD%8D%20ms%22%2C%22left%22%3A%22center%22%2C%22top%22%3A10%2C%22textStyle%22%3A%7B%22fontSize%22%3A32%2C%22fontWeight%22%3A%22bold%22%2C%22color%22%3A%22%23262626%22%7D%2C%22subtextStyle%22%3A%7B%22fontSize%22%3A15%2C%22color%22%3A%22%236F6A63%22%7D%7D%2C%22legend%22%3A%7B%22top%22%3A74%2C%22right%22%3A40%2C%22itemWidth%22%3A18%2C%22itemHeight%22%3A13%2C%22itemGap%22%3A26%2C%22textStyle%22%3A%7B%22color%22%3A%22%236F6A63%22%2C%22fontSize%22%3A17%2C%22fontWeight%22%3A%22bold%22%7D%7D%2C%22grid%22%3A%7B%22left%22%3A200%2C%22right%22%3A130%2C%22top%22%3A130%2C%22bottom%22%3A92%7D%2C%22tooltip%22%3A%7B%22trigger%22%3A%22axis%22%2C%22axisPointer%22%3A%7B%22type%22%3A%22shadow%22%7D%7D%2C%22xAxis%22%3A%7B%22type%22%3A%22log%22%2C%22logBase%22%3A10%2C%22min%22%3A1%2C%22max%22%3A20000%2C%22name%22%3A%22%E8%80%97%E6%97%B6%EF%BC%88ms%EF%BC%89%22%2C%22nameLocation%22%3A%22middle%22%2C%22nameGap%22%3A48%2C%22nameTextStyle%22%3A%7B%22color%22%3A%22%236F6A63%22%2C%22fontSize%22%3A15%2C%22fontWeight%22%3A%22bold%22%7D%2C%22axisLabel%22%3A%7B%22color%22%3A%22%236F6A63%22%2C%22fontSize%22%3A14%2C%22showMaxLabel%22%3Afalse%7D%2C%22splitLine%22%3A%7B%22show%22%3Afalse%7D%2C%22axisLine%22%3A%7B%22show%22%3Afalse%7D%2C%22axisTick%22%3A%7B%22show%22%3Afalse%7D%7D%2C%22yAxis%22%3A%7B%22type%22%3A%22category%22%2C%22inverse%22%3Atrue%2C%22data%22%3A%5B%2250%C3%9764KiB%20%E5%B0%8F%E6%96%87%E4%BB%B6%E6%89%B9%E9%87%8F%22%2C%22100MiB%20%E5%A4%9A%E8%BF%9E%E6%8E%A5%E4%B8%8B%E8%BD%BD%22%2C%22200%20%E6%AC%A1%E7%8A%B6%E6%80%81%E5%86%99%E5%85%A5%22%2C%224GiB%20%E6%B5%81%E5%BC%8F%E4%B8%8B%E8%BD%BD%22%2C%22%E5%86%B7%E5%90%AF%E5%8A%A8%20--help%2Fversion%22%5D%2C%22axisLabel%22%3A%7B%22color%22%3A%22%236F6A63%22%2C%22fontSize%22%3A16%2C%22fontWeight%22%3A%22bold%22%7D%2C%22axisTick%22%3A%7B%22show%22%3Afalse%7D%2C%22axisLine%22%3A%7B%22lineStyle%22%3A%7B%22color%22%3A%22%23D8D1C6%22%7D%7D%7D%2C%22series%22%3A%5B%7B%22name%22%3A%22tdln%20%28Rust%29%22%2C%22type%22%3A%22bar%22%2C%22barMaxWidth%22%3A16%2C%22data%22%3A%5B%7B%22value%22%3A309.5%2C%22label%22%3A%7B%22formatter%22%3A%22309.5%20ms%22%7D%7D%2C%7B%22value%22%3A89.0%2C%22label%22%3A%7B%22formatter%22%3A%2289.0%20ms%22%7D%7D%2C%7B%22value%22%3A26.2%2C%22label%22%3A%7B%22formatter%22%3A%2226.2%20ms%22%7D%7D%2C%7B%22value%22%3A3056.2%2C%22label%22%3A%7B%22formatter%22%3A%223056.2%20ms%22%7D%7D%2C%7B%22value%22%3A12.0%2C%22label%22%3A%7B%22formatter%22%3A%224.6%E2%80%9312.0%20ms%22%7D%7D%5D%2C%22itemStyle%22%3A%7B%22color%22%3A%22%23D9814C%22%2C%22borderRadius%22%3A%5B0%2C4%2C4%2C0%5D%7D%2C%22label%22%3A%7B%22show%22%3Atrue%2C%22position%22%3A%22right%22%2C%22color%22%3A%22%23D9814C%22%2C%22fontSize%22%3A15%2C%22fontWeight%22%3A%22bold%22%7D%7D%2C%7B%22name%22%3A%22Go%20tdl%22%2C%22type%22%3A%22bar%22%2C%22barMaxWidth%22%3A16%2C%22data%22%3A%5B%7B%22value%22%3A5057.7%2C%22label%22%3A%7B%22formatter%22%3A%225057.7%20ms%22%7D%7D%2C%7B%22value%22%3A247.1%2C%22label%22%3A%7B%22formatter%22%3A%22247.1%20ms%22%7D%7D%2C%7B%22value%22%3A1636.1%2C%22label%22%3A%7B%22formatter%22%3A%221636.1%20ms%22%7D%7D%2C%7B%22value%22%3Anull%2C%22label%22%3A%7B%22formatter%22%3A%22%22%7D%7D%2C%7B%22value%22%3A34.6%2C%22label%22%3A%7B%22formatter%22%3A%2219.7%E2%80%9334.6%20ms%22%7D%7D%5D%2C%22itemStyle%22%3A%7B%22color%22%3A%22%234F8A86%22%2C%22borderRadius%22%3A%5B0%2C4%2C4%2C0%5D%7D%2C%22label%22%3A%7B%22show%22%3Atrue%2C%22position%22%3A%22right%22%2C%22color%22%3A%22%234F8A86%22%2C%22fontSize%22%3A15%2C%22fontWeight%22%3A%22bold%22%7D%7D%5D%7D)

| 场景 | `tdln`（Rust） | Go `tdl` | 峰值内存（`tdln`） |
|---|---:|---:|---:|
| 50 × 64 KiB 小文件批量下载 | 309.5 ms | 5,057.7 ms | 13.9 MiB |
| 100 MiB + 512 KiB 多连接下载 | 89.0 ms | 247.1 ms | 120.0 MiB |
| 200 次状态与进度写入 | 26.2 ms | 1,636.1 ms | 10.4 MiB |
| 4 GiB 流式下载（8,192 个分块） | 3,056.2 ms（1.31 GiB/s） | — | 23.5 MiB |
| 热启动 `--help` / `version`（`hyperfine`） | 4.6–12.0 ms | 19.7–34.6 ms | 8.9 MiB |

## 从 Go 版 `tdl` 迁移

`tdln` 不会碰 `~/.tdl`、`TDL_*` 环境变量和 `_tdl` 补全；它自己的数据放在 `~/.tdl-next`，变量统一用 `TDLN_*` 前缀。用 `tdln login -T desktop|qr|code` 导入账号，用 `tdln backup` / `tdln recover` 在机器之间迁移。参数对照和有意为之的安全差异见[迁移指南](docs/zh/migration.md)。原 Go 源码存档在 [`Go`](https://github.com/beautifulrem/tdl-next/tree/Go) 分支。

## 文档

| | |
|---|---|
| **入门** | [安装](docs/zh/installation.md) · [快速上手](docs/zh/quickstart.md) · [从 Go 版 `tdl` 迁移](docs/zh/migration.md) |
| **参考** | [CLI](docs/zh/cli.md) · [全屏 TUI](docs/zh/tui.md) · [过滤与模板](docs/zh/filtering-and-templates.md) · [安全设计](docs/zh/security.md) · [Agent 技能](skills/tdl-next/SKILL.md) |
| **工程** | [架构](docs/zh/architecture.md) · [ADR 0001](docs/zh/adr/0001-protocol-backend.md) · [基准测试](docs/zh/benchmarks.md) · [测试](docs/zh/testing.md) · [发布流程](docs/zh/releasing.md) |

## 参与贡献

提交 Pull Request 前请先阅读[参与贡献指南](docs/zh/contributing.md)。安全漏洞请按[安全策略](docs/zh/security-policy.md)私下报告。

## 致谢

tdl-next 源自 [iyear/tdl](https://github.com/iyear/tdl) 的思路，基于 [grammers](https://codeberg.org/Lonami/grammers) 与 [ratatui](https://github.com/ratatui/ratatui) 构建，详见 [NOTICE](NOTICE)。以 [AGPL-3.0-only](LICENSE) 许可证发布。

感谢 [LINUX DO](https://linux.do) 社区的支持。
