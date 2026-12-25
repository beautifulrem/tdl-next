# 为 tdl-next 贡献

[English](../../CONTRIBUTING.md) · **简体中文**

> 本文译自英文版，如有出入以[英文版](../../CONTRIBUTING.md)为准。

感谢你的帮助。欢迎报告问题、提出想法、改进文档和提交代码。

## 开始之前

| 你想 | 做法 |
|---|---|
| 报告问题 | 先看[故障排查](troubleshooting.md)，再[新建 issue](https://github.com/beautifulrem/tdl-next/issues/new/choose)。 |
| 修复问题、改进文档或做小的整理 | 直接提交 Pull Request。 |
| 添加命令或选项，或改变行为 | 先[新建 issue](https://github.com/beautifulrem/tdl-next/issues/new/choose)，商定设计后再写代码。 |
| 报告安全漏洞 | 按[安全策略](security-policy.md)操作，不要公开发布。 |

## 准备环境

需要：

- Rust 1.96 或更新版本，包括 `rustfmt` 和 `clippy`；
- Python 3.13 或更新版本和 [`uv`](https://github.com/astral-sh/uv)，用于端到端测试。

```sh
git clone https://github.com/beautifulrem/tdl-next.git
cd tdl-next
cargo build --locked --bin tdln
./target/debug/tdln version
```

不需要 Telegram 账号。测试使用 `tdl-mock-dc`，它模拟 Telegram 的服务器。

## 代码结构

| 路径 | 内容 |
|---|---|
| `crates/tdl-cli` | `tdln` 命令：选项、输出和退出码 |
| `crates/tdl-tui` | 全屏界面 |
| `crates/tdl-serve` | `dl --serve` 的 HTTP 服务器 |
| `crates/tdl-engine` | 传输，以及每个命令的逻辑 |
| `crates/tdl-storage` | 数据库、会话密钥和备份 |
| `crates/tdl-core` | 共用类型、安全路径、模板和文字处理 |
| `crates/tdl-protocol` | 所有与 Telegram 通信的部分 |
| `crates/tdl-testkit` | 测试用的模拟服务器 |
| `crates/workspace-hack` | 没有代码，只有一份[依赖功能清单](architecture.md#共用的依赖功能) |
| `benches/rust_baseline` | 基准测试，有自己的工作区 |
| `tests/e2e` | 用 Python 编写的端到端测试 |
| `npm/tdl-next` | npm 包 |
| `scripts` | 安装脚本和发布工具 |
| `docs` | 文档，中文版在 `docs/zh` |

[架构](architecture.md)说明了各个 crate 如何协作。

## 代码规则

- **不使用 `unsafe`，** 也不使用 `todo!()` 和 `unimplemented!()`，由 lint 检查。
- **核心部分不依赖界面。** `tdl-core`、`tdl-protocol`、`tdl-storage` 和 `tdl-engine` 不能依赖 `clap`、`ratatui`、`crossterm` 或 HTTP 服务器。
- **`grammers` 的类型只在 `tdl-protocol` 内部使用。**
- **关闭 lint 时要说明原因：** 使用 `#[expect(lint, reason = "…")]`，不用 `#[allow(…)]`。
- **检查新依赖：** 运行 `cargo deny check`。依赖必须与 AGPL-3.0-only 兼容，来自 crates.io，并且不需要 OpenSSL。
- **运行 `cargo hakari generate`：** 添加、删除或更新依赖，或改变依赖的功能之后运行，以[减小测试编译的体积](architecture.md#共用的依赖功能)。
- **保持平台列表一致。** 以 `release.yml` 的构建矩阵为准，[其他文件](releasing.md#新增-npm-平台包)必须与它一致。
- **只使用虚构的测试数据。** 不要提交真实的 API 密钥、手机号、会话或聊天记录。

## 检查改动

开发过程中，一次测试一个 crate：

```sh
cargo test -p tdl-engine --locked
```

提交 Pull Request 之前，运行[完整的本地检查](testing.md#完整的本地检查)，其中包含 CI 的命令，但不包括 Windows 安装脚本的测试。

如果改动了传输、存储或全屏界面的绘制，还要运行基准测试的自检：

```sh
cargo run --release --manifest-path benches/rust_baseline/Cargo.toml --target-dir target -- --sanity
```

## 提交 Pull Request

- 从 `main` 创建分支，只包含一项改动。
- 每个问题修复都要有测试。
- 如果用户能察觉到改动，请更新文档和[更新日志](../../CHANGELOG.md)的 `[Unreleased]` 部分。
- 改动 `docs` 中的页面时，也要改动 `docs/zh` 中对应的页面。
- 提交标题用简短的英文祈使句，例如 `fix(engine): guard duplicate .part targets`。

`Go` 分支是存档，不接受改动。

## 许可证

提交贡献即表示你同意以 [AGPL-3.0-only](../../LICENSE) 授权你的内容。
