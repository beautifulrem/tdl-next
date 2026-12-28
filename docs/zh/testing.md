# 测试

[English](../testing.md) · **简体中文**

> 本文译自英文版，如有出入以[英文版](../testing.md)为准。

如何运行 `tdln` 的测试，以及各类测试覆盖哪些内容。除[真实环境测试](#真实环境测试)外，所有测试都不会连接 Telegram。

- [快速检查](#快速检查)
- [准备工作](#准备工作)
- [完整的本地检查](#完整的本地检查)
- [Rust 测试](#rust-测试)
- [端到端测试](#端到端测试)
- [真实环境测试](#真实环境测试)
- [持续集成](#持续集成)

## 快速检查

只改动一个 crate 时：

```sh
cargo test -p tdl-engine --locked
cargo clippy -p tdl-engine --all-targets --locked -- -D warnings
cargo fmt --all
```

如果改变了命令的行为，还要运行[端到端测试](#端到端测试)的第一级。

## 准备工作

- Rust 1.96 或更新版本，包括 `rustfmt` 和 `clippy`
- Python 3.13 或更新版本和 [`uv`](https://github.com/astral-sh/uv)，用于端到端测试
- `PATH` 中有 `python3`，用于需要终端的 Rust 测试（macOS 和 Linux）

只有完整检查还需要 [`cargo-deny`](https://github.com/EmbarkStudios/cargo-deny)、[`cargo-hakari`](https://github.com/guppy-rs/guppy)、[`ruff`](https://github.com/astral-sh/ruff)、`shellcheck`、`yq`、PowerShell（`pwsh`）和 [`actionlint`](https://github.com/rhysd/actionlint)。可选的本地钩子使用 [`pre-commit`](https://pre-commit.com/)。

## 完整的本地检查

以下是 [`ci.yml`](../../.github/workflows/ci.yml) 中的命令，按任务分组。

**`lint-and-policy`**

```sh
# 格式和 lint
cargo fmt --all -- --check
cargo fmt --manifest-path benches/rust_baseline/Cargo.toml -- --check
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo clippy -p tdl-cli --no-default-features --all-targets --locked -- -D warnings
cargo clippy -p tdl-cli --no-default-features --features tui --all-targets --locked -- -D warnings
cargo clippy -p tdl-cli --no-default-features --features serve --all-targets --locked -- -D warnings
cargo clippy -p tdl-cli --no-default-features --features mcp --all-targets --locked -- -D warnings
cargo clippy --manifest-path benches/rust_baseline/Cargo.toml --locked --target-dir target --all-targets -- -D warnings
cargo check -p tdl-cli --locked
cargo check -p tdl-cli --no-default-features --locked
cargo check -p tdl-cli --no-default-features --features tui --locked
cargo check -p tdl-cli --no-default-features --features serve --locked
cargo check -p tdl-cli --no-default-features --features mcp --locked
RUSTDOCFLAGS="-D warnings" cargo doc --workspace --no-deps --locked

# 依赖的许可证、来源、已知漏洞和 workspace-hack 一致性
cargo deny check
cargo hakari generate --diff

# Python 端到端测试 lint 和格式检查（不要在仓库根目录传 --config tests/e2e/pyproject.toml）
ruff check tests/e2e
ruff format --check tests/e2e

# 脚本和工作流
for script in scripts/install.sh scripts/npm-bootstrap.sh tests/e2e/run_e2e.sh benches/rust_baseline/run_benchmarks.sh; do
  bash -n "$script" || exit 1
done
sh -n scripts/install.sh
shellcheck scripts/install.sh scripts/npm-bootstrap.sh tests/e2e/run_e2e.sh benches/rust_baseline/run_benchmarks.sh
pwsh -NoProfile -Command '$e = $null; [System.Management.Automation.Language.Parser]::ParseFile("scripts/install.ps1", [ref]$null, [ref]$e) > $null; if ($e.Count -gt 0) { $e; exit 1 }'
python3 scripts/stage-npm.py --self-test
python3 -m unittest discover -s benches/rust_baseline
for workflow in .github/workflows/{release,npm-publish}.yml; do
  yq -e '.concurrency.queue == "max" and .concurrency.cancel-in-progress == false' "$workflow" || exit 1
done
python3 scripts/check-action-pins.py
actionlint -color .github/workflows/ci.yml .github/workflows/release.yml .github/workflows/npm-publish.yml
```

> **注意：** 不要运行 `cargo hakari manage-deps`（`crates/workspace-hack` 有意保留为 dev-dependency）；只运行 `cargo hakari generate` 或 `cargo hakari generate --diff`。

**Pre-commit 钩子**

仓库提供了 [`.pre-commit-config.yaml`](../../.pre-commit-config.yaml)，在提交前针对改动文件运行 `cargo fmt --all -- --check`、`ruff check tests/e2e`、`ruff format --check tests/e2e`、`shellcheck` 和 `cargo hakari generate --diff`：

```sh
pre-commit install
pre-commit run --all-files
```

**`rust-test`**（后四条在 CI 中只在 Linux 上运行）

```sh
cargo test --workspace --locked
cargo test --manifest-path benches/rust_baseline/Cargo.toml --locked --target-dir target
cargo test -p tdl-cli --no-default-features --locked
cargo test -p tdl-cli --no-default-features --features tui --locked
cargo test -p tdl-cli --no-default-features --features serve --locked
cargo test -p tdl-cli --no-default-features --features mcp --locked
```

**`cross-check`**

先用 `rustup target add <TARGET>` 安装每个目标。对于 arm64 Linux，还要把 `CC_aarch64_unknown_linux_gnu` 和 `CARGO_TARGET_AARCH64_UNKNOWN_LINUX_GNU_LINKER` 设为 `aarch64-linux-gnu-gcc`。

```sh
cargo check --workspace --all-targets --locked --target x86_64-apple-darwin
cargo check --workspace --all-targets --locked --target aarch64-unknown-linux-gnu
```

**`e2e-offline`**

```sh
cargo build --locked --bin tdln --bin tdl-mock-dc
export TDLN_BIN="$PWD/target/debug/tdln" TDLN_MOCK_DC_BIN="$PWD/target/debug/tdl-mock-dc"
./tests/e2e/run_e2e.sh -m selftest -v
./tests/e2e/run_e2e.sh -m "not live_telegram and not selftest" -n auto --dist=worksteal -v
```

## Rust 测试

| Crate | 主要内容 |
|---|---|
| `tdl-core` | 传输状态、模板、文字宽度、安全路径、链接、`tdata` 和导出的列表。对分块、链接和文件名做属性测试。 |
| `tdl-protocol` | 媒体连接、登录其他数据中心、代理、CDN 核对、Takeout、SNTP 和超时。 |
| `tdl-storage` | 高负载下的数据库写入、会话密钥、`SIGKILL` 之后的恢复和备份。 |
| `tdl-engine` | 调度、磁盘写入、路径冲突、取消，以及每个命令的服务。 |
| `tdl-serve` | 令牌、允许访问的消息、范围请求、缓存和响应头。 |
| `tdl-tui` | 视图、键盘和鼠标、切换账号、隐藏密钥、快照和恢复终端。 |
| `tdl-cli` | 选项、不含 `tui` 或 `serve` 的构建、退出码、JSON 输出、进度和提问。 |
| `tdl-testkit` | 模拟服务器本身。 |

大多数 crate 把所有集成测试编译成一个程序 `tests/integration/main.rs`，因为为每个文件单独链接很慢。新增文件时，在其中加上 `mod`。需要独立进程的测试单独存放，例如 `tdl-tui` 中的 `pty_restore.rs`。操作终端的 Python 脚本在 `crates/tdl-cli/tests/pty/` 和 `crates/tdl-tui/tests/pty_restore.py`。

如果改动了全屏界面读取输入的方式，还要运行下面的测试。它在改变窗口大小后立即按 `Tab`，曾经因此发现过丢失按键的问题：

```sh
./tests/e2e/run_e2e.sh tests/e2e/tier3/test_t3_12_tui_pty_ns_chats_cjk_resize.py
```

## 端到端测试

`tests/e2e` 中的测试像用户一样运行编译好的 `tdln`，连接 `tdl-mock-dc`，包括在终端中运行。

```sh
cargo build --locked --bin tdln --bin tdl-mock-dc
./tests/e2e/run_e2e.sh -m tier1 -v
./tests/e2e/run_e2e.sh -m tier2 -k download -v
```

| 标记 | 范围 |
|---|---|
| `tier1` | 每个命令的正常使用。 |
| `tier2` | 边界、攻击和故障：进程被杀、磁盘已满、CDN 数据损坏、路径攻击、无效证书、引用过期、限速和信号。 |
| `tier3` | 组合使用，例如过滤加模板，或代理加多个账号。 |
| `tier4` | 由多个命令组成的较长流程。 |
| `selftest` | 测试工具本身。 |
| `live_telegram` | [真实环境测试](#真实环境测试)，默认跳过。 |

`run_e2e.sh` 按 `tests/e2e/uv.lock` 安装 Python 包。要使用其他 Python，请设置 `TDLN_E2E_PYTHON`。

**测试哪个程序。** 由 `TDLN_BIN` 和 `TDLN_MOCK_DC_BIN` 指定。没有设置时，先查找 `target/debug`，再查找 `target/release`。

**隔离。** 每个测试有自己的主目录。钥匙串和代理自动查找都已关闭，并会移除终端中的 `TDLN_*`、代理、颜色和终端相关变量。测试不会接触你的账号。

**测试数据。** 测试通过模拟服务器的控制接口创建消息：

- 用 `peer_user_id`、`peer_chat_id` 或 `peer_channel_id` 指定聊天，因为不同类型的聊天可能有相同的数字。旧的 `peer_id` 优先匹配频道。
- `POST /v1/seed/messages` 会替换一个聊天的全部历史。例如，`{"peer_user_id":42,"messages":[]}` 会清空它。
- 如果一条消息的聊天字段互相矛盾，整批数据都会被拒绝。
- `POST /v1/reset` 恢复默认的测试数据，让多个测试可以共用一个模拟服务器。发送 `{"seed_default":false}` 可以得到空的服务器。

如果测试进程意外退出，它启动的模拟服务器会自动停止。手动启动的模拟服务器会一直运行，直到你停止它。

## 真实环境测试

这些测试连接真实的 Telegram。请使用单独的、丢失也没关系的账号。CI 不会运行它们。

```sh
# 只测试协议（TDLN_LIVE_TEST）
TDLN_LIVE_TEST=1 TDLN_API_ID=<ID> TDLN_API_HASH=<HASH> \
  cargo test -p tdl-protocol --test live_poc -- --ignored --nocapture

# 测试整个程序（TDLN_LIVE_TESTS，末尾有 S）
TDLN_LIVE_TESTS=1 TDLN_API_ID=<ID> TDLN_API_HASH=<HASH> \
  TDLN_LIVE_HOME=/path/to/test/home \
  TDLN_BIN="$PWD/target/release/tdln" \
  ./tests/e2e/run_e2e.sh -m live_telegram -v
```

全部变量见 [`tests/e2e/live/README.md`](../../tests/e2e/live/README.md)。

## 持续集成

`ci.yml` 在所有 Pull Request 和推送到 `main` 时运行。

| 任务 | 运行环境 | 检查内容 |
|---|---|---|
| `lint-and-policy` | Linux | 格式、Clippy、rustdoc、依赖、`cargo-hakari`、Ruff（Python 端到端测试）、脚本和工作流 |
| `rust-test` | Linux、macOS、Windows | 所有 Rust 测试。功能子集和基准测试只在 Linux 上运行。 |
| `cross-check` | macOS、Linux | 能否为 Intel macOS 和 arm64 Linux 编译。 |
| `e2e-offline` | Linux | 自检，然后并行运行第 1 到第 4 级 |
