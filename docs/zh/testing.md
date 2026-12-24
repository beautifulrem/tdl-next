# 测试

[English](../testing.md) · **简体中文**

> 本文译自英文版，如有出入以[英文版](../testing.md)为准。

本文说明 **tdl-next**（`tdln`）如何通过单元测试、集成测试、离线 E2E 测试和需手动开启的真实 Telegram 测试套件进行测试，与 [`.github/workflows/ci.yml`](../../.github/workflows/ci.yml) 保持一致。

## 前置条件

- **Rust 1.96+**，附带 `rustfmt` 和 `clippy`
- **Python 3.13+** 和 [`uv`](https://github.com/astral-sh/uv)（`tests/e2e/run_e2e.sh` 按锁定的 `tests/e2e/uv.lock` 准备环境；设置了 `TDLN_E2E_PYTHON` 时则直接使用它）
- 策略与脚本检查需要：[`cargo-deny`](https://github.com/EmbarkStudios/cargo-deny)、`shellcheck`、PowerShell（`pwsh`）和 [`actionlint`](https://github.com/rhysd/actionlint)

## 完整的本地检查

以下是 `ci.yml` 运行的命令，按作业分组：

```sh
# lint-and-policy: 格式检查、Clippy（工作区、CLI feature 子集、基准测试工作区）、rustdoc
cargo fmt --all -- --check
cargo fmt --manifest-path benches/rust_baseline/Cargo.toml -- --check
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo clippy -p tdl-cli --no-default-features --all-targets --locked -- -D warnings
cargo clippy -p tdl-cli --no-default-features --features tui --all-targets --locked -- -D warnings
cargo clippy -p tdl-cli --no-default-features --features serve --all-targets --locked -- -D warnings
cargo clippy --manifest-path benches/rust_baseline/Cargo.toml --locked --target-dir target --all-targets -- -D warnings
RUSTDOCFLAGS="-D warnings" cargo doc --workspace --no-deps --locked

# lint-and-policy: 供应链策略（许可证、禁用项、RustSec 安全公告）
cargo deny check

# lint-and-policy: 安装脚本、npm 暂存脚本和工作流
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
actionlint -color .github/workflows/ci.yml .github/workflows/release.yml .github/workflows/npm-publish.yml

# rust-test: 工作区测试（Linux、macOS、Windows），然后是 tdl-cli 的 feature 子集（仅 Linux）
cargo test --workspace --locked
cargo test --manifest-path benches/rust_baseline/Cargo.toml --locked --target-dir target
cargo test -p tdl-cli --no-default-features --locked
cargo test -p tdl-cli --no-default-features --features tui --locked
cargo test -p tdl-cli --no-default-features --features serve --locked

# cross-check: 需要先安装目标平台（`rustup target add <target>`）；对于
# aarch64-unknown-linux-gnu，还需将 CC_aarch64_unknown_linux_gnu 和
# CARGO_TARGET_AARCH64_UNKNOWN_LINUX_GNU_LINKER 设为 aarch64-linux-gnu-gcc
cargo check --workspace --all-targets --locked --target x86_64-apple-darwin
cargo check --workspace --all-targets --locked --target aarch64-unknown-linux-gnu

# e2e-offline: 测试框架自检，然后是 Tier 1-4
cargo build --locked --bin tdln --bin tdl-mock-dc
export TDLN_BIN="$PWD/target/debug/tdln" TDLN_MOCK_DC_BIN="$PWD/target/debug/tdl-mock-dc"
./tests/e2e/run_e2e.sh -m selftest -v
./tests/e2e/run_e2e.sh -m "not live_telegram and not selftest" -n auto --dist=worksteal -v
```

如需只测试单个 crate，使用 `cargo test -p <crate> --locked`（例如 `cargo test -p tdl-engine --locked`）。

`tdl-cli`、`tdl-core`、`tdl-engine`、`tdl-serve`、`tdl-storage`、`tdl-testkit` 和 `tdl-tui` 都把各自的集成测试汇总到单个 `tests/integration/main.rs` 二进制中（每个套件一个 `mod` 文件），这样构建测试时每个 crate 只链接一次依赖树，而不是每个文件链接一次。测试框架隔离或需手动开启的套件保留各自的二进制：`tdl-tui/tests/pty_restore.rs`（`harness = false`），以及 `tdl-protocol/tests/live_poc.rs` 和 `tarpit_timeout.rs`。

在 Unix 上，Rust 终端测试通过 `python3 -E -B` 运行 `crates/tdl-cli/tests/pty/` 下的脚本和 `crates/tdl-tui/tests/pty_restore.py`。运行这些测试时，`PATH` 中需要有 `python3`。

调整终端输入处理时，运行 `tests/e2e/run_e2e.sh tests/e2e/tier3/test_t3_12_tui_pty_ns_chats_cjk_resize.py`。这个测试在缩放后立即发送 Tab，随后等待切换到目标视图。在两个动作之间加入延迟可能掩盖按键遗漏。

## Rust crate 测试套件

| Crate | 覆盖重点 |
|---|---|
| `tdl-core` | 状态转换、`TemplateRenderer`、CJK/ZWJ/双向文本显示宽度、针对分块边界/位图/链接/文件名的属性测试、`SafePath`、`tdata`、流式导出 JSON。 |
| `tdl-protocol` | `MediaLanePool` 并发与跨 DC 认证、`LoopbackSocksBridge`、`CdnClient`（`FileHash` 与 `CdnHashCache`）、`OriginRef`、Takeout、SNTP、tarpit 超时、需手动开启的 `live_poc`。 |
| `tdl-storage` | SQLite WAL 写入退避、`WalReadPool` 自动提交检查、`SecretStore`（`vault.enc` / 系统钥匙串）、`SIGKILL` 后的 `.part` 崩溃恢复、`.backup.tdln` / `.backup.tdln.enc` 快照。 |
| `tdl-engine` | 自适应并发、`TransferKernel`、`BoundedDiskWriter`、`.part` 冲突防护、取消安全、下载/上传/转发/聊天/认证/更新/诊断服务。 |
| `tdl-serve` | 本地回环绑定、常量时间 Bearer 认证、白名单、singleflight 分块缓存、RFC 9110 `Range`/`If-Range` 边界、`Content-Disposition` 与 `nosniff` 响应头。 |
| `tdl-tui` | 六个视图、Vim/鼠标输入、实时切换命名空间、机密信息脱敏、`NO_COLOR`/单色渲染、`TestBackend` 快照，以及 `pty_restore` 信号/panic 恢复。 |
| `tdl-cli` | `clap` 参数/别名、`tui`/`serve` feature 开关、退出码（`0`–`6`、`130`、`143`）、JSON/JSONL 契约、`stderr` 进度与 TTY 提示处理。 |
| `tdl-testkit` | 多 DC 的 `MockTelegramCluster`、`tdl-mock-dc` HTTP 控制服务器（`/v1/reset`、`/v1/net/{proxy,ntp,update}`）、故障脚本，以及协议 PoC 测试套件。 |

## 离线端到端测试套件（`tests/e2e`）

`tests/e2e` 把编译好的 `tdln` 二进制当作黑盒进程，在隔离的临时沙箱中测试它：通过本地回环 TCP 和 PTY 驱动 `tdl-mock-dc`，并借助 `POST /v1/reset` 在多个测试之间复用模拟集群。
测试框架为每个模拟服务器传入 `--exit-on-stdin-eof` 并保持标准输入管道打开。测试进程意外退出时，管道关闭，服务器随之退出。单独启动的服务器默认仍等待退出信号。

通过 `POST /v1/seed/message` 写入测试消息时，用 `peer_user_id`、`peer_chat_id` 或 `peer_channel_id` 区分数字 ID 相同的用户、普通群组和频道。旧字段 `peer_id` 按已登记的类型推断，依次优先匹配频道、普通群组和用户。`POST /v1/seed/messages` 每次替换一个会话的历史。要只清空用户 42 的历史，可发送 `{"peer_user_id":42,"messages":[]}`。如果会话字段有冲突，整批消息都会被拒绝。

`TDLN_BIN` 和 `TDLN_MOCK_DC_BIN` 指定被测的二进制；未设置时，测试框架先用 `target/debug`，再用 `target/release`。每个沙箱都有自己的 `HOME` 和 XDG 目录，运行 `tdln` 时设置 `TDLN_DISABLE_KEYRING=1` 和 `TDLN_NO_SYSTEM_PROXY=1`，并移除宿主机的 `TDLN_*`、代理、颜色和终端尺寸相关变量，因此测试运行绝不会触及系统钥匙串，也不依赖宿主机的设置。

```sh
./tests/e2e/run_e2e.sh -m tier1 -v
./tests/e2e/run_e2e.sh -m tier2 -k download -v
```

| Pytest 标记 | 目录 | 范围 |
|---|---|---|
| `tier1` | `tier1/` | 覆盖登录、传输、聊天导出、`--serve`、备份、CLI JSON 和 TUI 的正常路径契约。 |
| `tier2` | `tier2/` | 边界、安全与故障注入（`SIGKILL` 后的续传、`ENOSPC`、被篡改的 CDN `FileHash`、符号链接/路径穿越、不可信的代理 TLS、`FILE_REFERENCE_EXPIRED`、`FLOOD_WAIT`、加密 `backup` 提示期间的 `SIGINT`/`SIGTERM`）。 |
| `tier3` | `tier3/` | 功能两两组合（过滤、模板、代理、命名空间、Takeout）。 |
| `tier4` | `tier4/` | 多步骤的真实场景工作流。 |
| `selftest` | `harness_selftest/` | `tdl-mock-dc` 控制端点、`tdata` 构造器和 PTY 驱动的自检。 |
| `live_telegram` | `live/` | 针对 Telegram 生产 DC 的测试，需手动开启（未启用时跳过）。 |

## 真实 Telegram 测试（需手动开启）

真实 Telegram 测试套件在 CI 中会被跳过，并且需要专用的测试账号：

```sh
# 1. Rust 协议 PoC（使用单数形式的 TDLN_LIVE_TEST=1）
TDLN_LIVE_TEST=1 TDLN_API_ID=<id> TDLN_API_HASH=<hash> \
  cargo test -p tdl-protocol --test live_poc -- --ignored --nocapture

# 2. 端到端真实测试套件（使用复数形式的 TDLN_LIVE_TESTS=1）
TDLN_LIVE_TESTS=1 TDLN_API_ID=<id> TDLN_API_HASH=<hash> \
  TDLN_LIVE_HOME=/path/to/test/home \
  TDLN_BIN="$PWD/target/release/tdln" \
  ./tests/e2e/run_e2e.sh -m live_telegram -v
```

真实测试环境变量的完整参考：[`tests/e2e/live/README.md`](../../tests/e2e/live/README.md)。

## 持续集成

`ci.yml` 在 `main` 分支的代码变更和 Pull Request 上运行（`docs/**`、`*.md`、`LICENSE` 和 `NOTICE` 通过 `paths-ignore` 跳过）：

| 作业 | 运行器 | 检查项 |
|---|---|---|
| `lint-and-policy` | `ubuntu-24.04` | `cargo fmt --check`、`cargo clippy --locked -D warnings`（工作区、CLI feature 子集、`benches/rust_baseline`）、带 `-D warnings` 的 `cargo doc`、`cargo-deny`、`bash -n`/`sh -n`、`shellcheck`、PowerShell AST 解析、基准报告测试、`stage-npm.py --self-test`、`actionlint`。 |
| `rust-test` | `ubuntu-24.04`、`macos-latest`、`windows-latest` | `cargo test --workspace --locked`，另在 Linux 上运行独立基准工作区测试和 `tdl-cli` 的 feature 子集测试。 |
| `cross-check` | `macos-latest`、`ubuntu-24.04` | 针对交叉编译目标 `x86_64-apple-darwin` 和 `aarch64-unknown-linux-gnu` 运行 `cargo check --workspace --all-targets --locked`。 |
| `e2e-offline` | `ubuntu-24.04` | 并行构建 `tdln` + `tdl-mock-dc`，随后通过锁定依赖的 `uv` 以 pytest 运行 `selftest`，再用 `pytest-xdist`（每个 CPU 一个进程）并行运行离线 Tier 1–4。 |
