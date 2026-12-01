# 为 tdl-next 做贡献

[English](../../CONTRIBUTING.md) · **简体中文**

> 本文译自英文版，如有出入以[英文版](../../CONTRIBUTING.md)为准。

感谢你为 **tdl-next**（`tdln`）做贡献。本指南介绍前置条件、工作区边界，以及提交 Pull Request 前需要运行的本地验证套件。

## 开始之前

- 缺陷修复、文档改进和小规模重构可以直接提交 Pull Request。
- 新增命令、参数或改变行为之前，请先[提交 Issue](https://github.com/beautifulrem/tdl-next/issues/new/choose)，就设计达成一致。
- 安全漏洞请按[安全策略](security-policy.md)私下报告，切勿发在公开的 Issue 或 Pull Request 中。

## 前置条件

- **Rust 1.96+**，以及 `rustfmt` 和 `clippy`
- **Python 3.13+** 和 [`uv`](https://github.com/astral-sh/uv)（用于 `tests/e2e` 和基准测试脚本）
- CI 运行的策略与脚本检查工具，列在[测试](testing.md#前置条件)文档中

构建 CLI 并做冒烟测试：

```sh
git clone https://github.com/beautifulrem/tdl-next.git
cd tdl-next
cargo build --locked --bin tdln
./target/debug/tdln version
```

## 工作区结构

```text
crates/
  tdl-core/       领域类型、SafePath、安全模板、CJK/ZWJ/双向文本工具、tdata 读取器
  tdl-protocol/   MTProto 后端（grammers）、按数据中心划分的媒体连接池、CDN 客户端、代理、SNTP
  tdl-storage/    SQLite WAL 状态、系统钥匙串 / vault.enc 机密、.backup.tdln 归档
  tdl-engine/     无界面的传输调度器、磁盘 I/O 与应用服务
  tdl-serve/      为 `tdln dl --serve` 提供服务的回环 HTTP/1.1 字节范围服务器
  tdl-tui/        全屏终端界面（ratatui + crossterm）
  tdl-cli/        `tdln` 二进制：clap CLI、JSON/JSONL 输出、进度界面（`tui`/`serve` feature）
  tdl-testkit/    `tdl-mock-dc`：用于集成测试和 E2E 测试的 MTProto/代理/SNTP/更新模拟服务器
benches/rust_baseline/   独立的基准测试工作区（`tdl-bench`，不属于根工作区）
tests/e2e/               针对 `tdl-mock-dc` 驱动 `tdln` 的黑盒 pytest E2E 套件
npm/tdl-next/            npm 启动器包（提供 `tdln` 和 `tdl-next` 两个命令）
scripts/                 安装脚本（`install.sh`、`install.ps1`）、Docker 发布文件、npm 暂存脚本
docs/                    用户指南、CLI 参考、架构与运维文档
```

crate 边界和数据流见[架构](architecture.md)文档。

## 架构规则

- **零 `unsafe`**：每个 crate 都强制 `unsafe_code = "forbid"`，Clippy 也禁止 `todo!()` 和 `unimplemented!()`。
- **无界面核心**：`tdl-core`、`tdl-protocol`、`tdl-storage` 和 `tdl-engine` 绝不能依赖 `clap`、`ratatui`、`crossterm` 或任何 HTTP 服务器 crate。
- **协议封装**：`grammers-*` 类型在 `tdl-protocol` 内部保持 `pub(crate)`。
- **供应链纪律**：新依赖必须通过 `cargo deny check`（与 `AGPL-3.0-only` 兼容、用 `rustls` 而不是 `openssl-sys`、只使用 crates.io 来源）。
- **测试夹具只用合成数据**：切勿提交真实的 Telegram API 密钥、手机号、会话或聊天导出。
- **覆盖 lint 须注明原因**：使用 `#[expect(lint, reason = "...")]` 而不是 `#[allow(...)]`，这样覆盖就不会在其针对的代码消失后仍悄悄保留（由 `clippy::allow_attributes` 强制执行）。
- **发布平台只有一个权威来源**：`release.yml` 的构建矩阵决定发布哪些压缩包；单元测试确保自更新服务和模拟更新服务器与它保持一致。

## 本地验证

提交 Pull Request 前，请运行 CI 所运行的检查。[测试](testing.md#完整的本地检查)文档按 job 逐一列出了这些检查，从格式化和 Clippy 到离线 E2E 套件（从不连接真实的 Telegram），并说明如何只运行单个 crate、单个 tier 或单个测试。

如果改动涉及传输、存储或 TUI 渲染路径，还要运行 `cargo run --release --manifest-path benches/rust_baseline/Cargo.toml --target-dir target -- --sanity`。

## Pull Request 规范

- 从 `main` 创建分支，每个 Pull Request 只包含一项逻辑上独立的变更。（`Go` 分支是只读的历史存档。）
- 修复缺陷时附上回归测试；对于用户可见的变更，同时更新文档和 [CHANGELOG.md](../../CHANGELOG.md) 中的 `[Unreleased]`。
- 提交标题使用简洁的祈使句（`fix(engine): guard duplicate .part targets`、`docs: clarify --serve auth`）。

## 许可证

提交贡献即表示你同意以 [AGPL-3.0-only](../../LICENSE) 许可证授权你的贡献。
