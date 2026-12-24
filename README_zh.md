<div align="center">
  <img src="docs/assets/img/logo.png" width="120" alt="tdl-next logo">
  <h1>tdl-next</h1>
  <p><b>在终端里快速收发 Telegram 媒体，断了能接着传。</b><br>
  只需一个程序 <code>tdln</code>，就能下载、上传、转发、导出和边下边播。它是 <a href="https://github.com/iyear/tdl">tdl</a> 的 Rust 重写版。</p>
  <p>
    <a href="https://github.com/beautifulrem/tdl-next/actions/workflows/ci.yml"><img src="https://img.shields.io/github/actions/workflow/status/beautifulrem/tdl-next/ci.yml?branch=main&style=flat-square&label=CI" alt="CI"></a>
    <a href="https://github.com/beautifulrem/tdl-next/releases/latest"><img src="https://img.shields.io/github/v/release/beautifulrem/tdl-next?style=flat-square&color=blue" alt="最新版本"></a>
    <a href="https://www.npmjs.com/package/tdl-next"><img src="https://img.shields.io/npm/v/tdl-next?style=flat-square&color=cb3837" alt="npm"></a>
    <a href="LICENSE"><img src="https://img.shields.io/badge/license-AGPL--3.0-green?style=flat-square" alt="许可证：AGPL-3.0-only"></a>
  </p>
  <p>
    <a href="README.md">English</a> · <b>简体中文</b> · <a href="docs/zh/README.md">文档</a> · <a href="CHANGELOG.md">更新日志</a> · <a href="https://linux.do">LINUX DO</a>
  </p>
  <img src="docs/assets/demo/tui.gif" width="100%" alt="tdln tui：启动横幅、在 Chats 视图中下载三张壁纸、Transfers 实时进度、Network 速度图、Accounts、History 和按键帮助">
  <p><sub>实际运行 <code>tdln tui</code> 时的录屏，连接的是测试套件自带的离线 Telegram 模拟服务器。</sub></p>
</div>

## 亮点

- **快。** 每个 Telegram 数据中心都有专用的媒体连接池，并发数会随 Telegram 的限速自动调整。
- **断点续传。** 进度按分块保存。程序崩溃或按下 `Ctrl+C` 后，重新执行同一条命令，只下载缺少的部分。
- **不只下载链接，还能下载整个聊天。** 先导出聊天记录，再按类型和大小[过滤](docs/zh/filtering-and-templates.md)，并按自己的规则命名文件。
- **不用等下载完就能看。** `tdln dl --serve` 让 `mpv` 等播放器直接播放 Telegram 上的视频，还能拖动进度条。
- **手动用、写脚本都方便。** 在终端里有实时进度和[全屏界面](docs/zh/tui.md)，在脚本里有 [JSON 输出、预览和固定的退出码](docs/zh/automation.md)。
- **保护账号。** 会话密钥存放在系统钥匙串或加密文件中，不会写进数据库。

## 安装

macOS 和 Linux：

```sh
curl -fsSL https://raw.githubusercontent.com/beautifulrem/tdl-next/main/scripts/install.sh | sh
```

Windows（在 PowerShell 中执行）：

```powershell
irm https://raw.githubusercontent.com/beautifulrem/tdl-next/main/scripts/install.ps1 | iex
```

npm（需要 Node.js 22 或更新版本）：

```sh
npm install -g tdl-next
```

安装脚本会核对下载文件的校验和，不需要 root 或管理员权限。Homebrew、Scoop、Cargo、Docker、预编译压缩包、镜像加速、Shell 补全和更新方法见[安装指南](docs/zh/installation.md)。

## 快速上手

用手机扫描二维码登录，然后通过链接下载一条消息：

```sh
tdln login -T qr
tdln dl -u https://t.me/telegram/459
```

文件保存在 `./downloads`。接下来还可以：

```sh
# 下载一条消息所在的整个相册
tdln dl -u https://t.me/telegram/458 --group

# 导出某个聊天最近 200 条媒体消息，再下载其中的视频
tdln chat export -c @telegram -T last -i 200 -o telegram.json
tdln dl -f telegram.json --mime video/ --skip-same

# 不下载，直接看视频
tdln dl -u https://t.me/telegram/459 --serve

# 把一个文件夹里的照片按相册上传到收藏夹
tdln up -p ./photos --photo --group

# 转发一条消息到收藏夹
tdln fwd --from https://t.me/telegram/458
```

<img src="docs/assets/demo/cli.gif" width="100%" alt="tdln version 显示横幅，tdln chat ls 列出五个聊天，tdln dl 下载三个文件并显示实时进度和结果">

第一次使用？[快速上手](docs/zh/quickstart.md)会带你从登录一步步做到批量下载。

## 全屏界面

运行 `tdln tui`，可以查看传输、浏览聊天里的媒体、切换账号。按 `1`–`6` 切换视图，按 `?` 查看所有按键。

<table>
  <tr>
    <td width="50%"><img src="docs/assets/demo/chats.png" alt="Chats 视图：左边是聊天，右边是所选聊天的媒体"></td>
    <td width="50%"><img src="docs/assets/demo/network.png" alt="Network 视图：上方是速度图，下方是连接信息"></td>
  </tr>
  <tr>
    <td align="center"><sub><b>Chats</b>：选中文件，按 <code>d</code> 下载</sub></td>
    <td align="center"><sub><b>Network</b>：速度、连接、代理和存储状态</sub></td>
  </tr>
</table>

## 文档

| 我想… | 阅读 |
|---|---|
| 开始使用 | [安装](docs/zh/installation.md) · [快速上手](docs/zh/quickstart.md) |
| 完成某件事 | [用户指南](docs/zh/guide.md) · [过滤与文件名](docs/zh/filtering-and-templates.md) · [全屏界面](docs/zh/tui.md) |
| 解决问题 | [故障排查与常见问题](docs/zh/troubleshooting.md) |
| 写脚本或接入 AI 代理 | [自动化](docs/zh/automation.md) · [代理技能](skills/tdl-next/SKILL.md) |
| 查选项或退出码 | [CLI 参考](docs/zh/cli.md) |
| 从 Go 版 `tdl` 换过来 | [迁移指南](docs/zh/migration.md) |
| 了解或修改代码 | [架构](docs/zh/architecture.md) · [安全设计](docs/zh/security.md) · [参与贡献](docs/zh/contributing.md) |

全部页面见[文档首页](docs/zh/README.md)。

## 性能

<p align="center">
  <a href="docs/zh/benchmarks.md">
    <picture>
      <source media="(prefers-color-scheme: dark)" srcset="docs/assets/img/benchmark-zh-dark.svg">
      <img src="docs/assets/img/benchmark-zh-light.svg" alt="tdln 相对 Go tdl 的加速比：200 次状态写入 62×，50 个小文件 16×，CLI 热启动 2.9–4.3×，100 MiB 下载 2.8×">
    </picture>
  </a>
</p>

这些数据在 Apple M4 上连接本地服务器测得，反映的是程序自身的开销，不是你的网速。连接真实的 Telegram 时，速度通常取决于你的网络和账号限制。测试方法、完整结果和复现命令见[基准测试](docs/zh/benchmarks.md)。

## 使用前须知

- **用你自己的账号登录。** `tdln` 使用普通的 Telegram 账号，只能看到该账号能看到的内容，不支持机器人令牌。
- **速度上限由 Telegram 决定。** 没有 Premium 的账号在大量传输时会被限速。`tdln` 会自动等待并继续，但没有任何设置能绕过限速。
- **请合理使用。** Telegram 会[留意使用非官方客户端的账号](https://core.telegram.org/api/obtaining_api_id#using-the-api-id)，并封禁滥用者。tdl-next 与 Telegram 没有关联。
- **可以和 Go 版 `tdl` 同时安装。** 两者的文件、设置和命令完全分开。原来的 Go 代码存档在 [`Go`](https://github.com/beautifulrem/tdl-next/tree/Go) 分支。

## 参与贡献

欢迎报告问题、提出想法和提交 Pull Request。请先阅读[参与贡献](docs/zh/contributing.md)。安全漏洞请按[安全策略](docs/zh/security-policy.md)私下报告。

## 致谢

tdl-next 源自 [iyear/tdl](https://github.com/iyear/tdl)，基于 [grammers](https://codeberg.org/Lonami/grammers) 和 [ratatui](https://github.com/ratatui/ratatui) 构建。感谢 [LINUX DO](https://linux.do) 社区的支持。

## 许可证

[AGPL-3.0-only](LICENSE)。第三方声明见 [NOTICE](NOTICE)。
