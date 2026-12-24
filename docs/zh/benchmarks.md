# 基准测试

[English](../benchmarks.md) · **简体中文**

> 本文译自英文版，如有出入以[英文版](../benchmarks.md)为准。

**tdl-next**（`tdln`）的可复现吞吐、延迟、CPU 与内存基准测试，完全离线运行，对端为本地回环上的模拟服务（`tdl-testkit`）。

> [!NOTE]
> `benches/rust_baseline`（`tdl-bench`）是一个被排除在外的独立 Cargo 工作区（根目录 `Cargo.toml` 中的 `exclude = ["benches/rust_baseline"]`），因此正常构建 `tdln` 时绝不会编译基准测试的依赖。

## 测试方法

- **进程隔离** — [`run_benchmarks.py`](../../benches/rust_baseline/run_benchmarks.py) 每轮启动独立的子进程，使用隔离的 `HOME` 和 `TMPDIR`。挂钟耗时按完整迭代统计。每次操作的 CPU 时间按本次迭代的操作数均摊，每 GiB 的 CPU 时间按该迭代实际传输的总字节数折算。
- **字节统计** — 消息解析（S10）和 SQLite 写入（F4）的表格显示每秒操作数，JSON 报告还提供 MiB/s。字节吞吐量和每 GiB 的 CPU 时间按实际输入文件大小或每轮写入的值的总字节数计算。
- **资源统计** — macOS 使用 BSD `time -l`，Linux 使用 GNU `time -v`，分别测量每个子进程的峰值内存（RSS）。回退到 Python `resource` 时仅测量 CPU 时间。汇总时会排除缺失样本。若某项指标没有有效样本，JSON 中显示 `null`，文本报告中显示 `-`。
- **正确性门禁**：开始计时之前，`tdl-bench --sanity` 会校验端到端 SHA-256 摘要、HTTP `206` 字节范围响应、SQLite WAL 位图持久化、流式导出解析、安全模板渲染，以及加密的 MTProto 2.0 本地回环分帧。
- **CLI 启动检查** — 安装了 [`hyperfine`](https://github.com/sharkdp/hyperfine) 时，仅对筛选出的热启动场景做交叉验证。冷启动由 Python 脚本每次使用全新的临时主目录测量。F1 部分失败场景尝试传输 10 MiB，吞吐量按成功完成的 9 MiB 计算。
- **TUI 帧耗时** — 报告合并所有正式测量轮次的单帧样本，排除预热轮次。默认 7 轮共 1,400 帧，事件数也按所有正式轮次合计。 突发渲染测试轮换传输、队列、历史和网络视图，包含 100 个活动任务和 100 条已完成记录。下表的历史数据采集时，队列和历史视图尚未填入这些记录。

## 运行基准测试套件

需要在 macOS 或 Linux 上安装 Rust 1.96+（`--release`：`lto = "thin"`、`strip = "symbols"`、`codegen-units = 1`）和 Python 3.13+：

```sh
# 1. 构建 release 二进制并运行完整性校验门禁
cargo build --release --locked --target-dir target --bin tdln
cargo build --release --locked --manifest-path benches/rust_baseline/Cargo.toml --target-dir target --bin tdl-bench
./target/release/tdl-bench --sanity

# 2. 运行完整套件，并输出 JSON + Markdown 报告
./benches/rust_baseline/run_benchmarks.sh --skip-build \
  --json-out ./tdln_bench_results.json \
  --md-out ./tdln_bench_summary.md
```

针对某个子系统反复迭代时，可以筛选出部分场景运行：

| 选项 | 用途 |
|---|---|
| `--filter <REGEX>` | 只运行匹配 `<REGEX>` 的场景（例如 `--filter 'dl_4gib\|sqlite_wal'`）。 |
| `--no-hyperfine` | 跳过可选的 `hyperfine` CLI 启动交叉验证。 |
| `--skip-build` | 复用 `target/release/` 下已有的二进制。 |
| `--rust-iters-override ID=N` | 覆盖迭代次数，便于在本地快速分析性能。 |

## 代表性结果（Apple M4，24 GiB 内存，本地回环）

### 与已归档的 Go 版 `tdl` 对比（`Go` 分支 @ `77cb441be6`）

| 工作负载 | `tdln` 中位数 | 旧版 Go `tdl` | 耗时 Δ | `tdln` 峰值内存（RSS） | Go 峰值内存（RSS） |
|---|---:|---:|---:|---:|---:|
| CLI 热启动 `--help` / `version`（`hyperfine`） | 4.6–12.0 ms | 19.7–34.6 ms | -65% 至 -77% | 8.9 MiB | 25.0 MiB |
| 50 × 64 KiB 小文件批量下载 | 309.5 ms | 5,057.7 ms | -93.9% | 13.9 MiB | 23.7 MiB |
| 100 MiB + 512 KiB 多通道下载 | 89.0 ms | 247.1 ms | -64.0% | 120.0 MiB | 244.3 MiB |
| 200 次状态与进度写入（SQLite WAL vs Bolt） | 26.2 ms | 1,636.1 ms | -98.4% | 10.4 MiB | 26.0 MiB |
| 500 个键的元数据写入（历史数据，重复提交相同值） | 0.01 ms | 1.52 ms | — | 10.4 MiB | 28.9 MiB |
| 10,000 条导出消息的 JSON 解析 | 17.1 ms | 35.8 ms | -52.3% | 8.0 MiB | 39.7 MiB |
| 5,000 条消息的聊天导出 JSON 编码 | 2.5 ms | 6.1 ms | -59.6% | 10.7 MiB | 36.2 MiB |
| 1,000 次安全文件名模板渲染 | 1.5 ms | 2.6 ms | -42.5% | 9.5 MiB | 26.7 MiB |

历史测试预填 500 个键后额外插入一个键，此后重复提交相同的值和时间戳，SQLite 可以跳过这些写入。当前 F4a–c 从预填的 50、250 或 500 个键中选取一个，交替写入两个内容不同、长度均为 512 字节的值。历史耗时无法代表这项操作的成本。

README 中的图表取自上表中的四行，用 [x-cmd draw](https://github.com/x-cmd/draw) 绘制。每个 `docs/assets/img/benchmark*.svg` 都在 `<metadata>` 中保存了数据和设置。更新这些数字时，需要重新生成全部四个文件。

### 扩展的传输、代理、故障恢复与 TUI 工作负载

| 工作负载 | 中位数 | P95 | 吞吐 | CPU / GiB | 峰值内存（RSS） |
|---|---:|---:|---:|---:|---:|
| 4 GiB 下载（`8,192 × 512 KiB`，抽查首尾各 4 KiB） | 3,056.2 ms | 4,000.7 ms | 1,340.2 MiB/s | 0.67 s | 23.5 MiB |
| 1 GiB 下载（`BoundedDiskWriter` + SHA-256） | 1,778.6 ms | 2,514.1 ms | 575.7 MiB/s | 1.66 s | 16.2 MiB |
| 1 GiB 上传（按偏移读取 + `saveBigFilePart`，引入内核摘要校验前） | 55.5 ms | 61.6 ms | 18,466.1 MiB/s | 0.41 s | 15.9 MiB |
| 64 MiB 加密 MTProto 2.0 本地回环 | 155.9 ms | 189.2 ms | 410.7 MiB/s | 7.04 s | 93.2 MiB |
| 多 DC 并发下载（`DC1` + `DC2 media_only`） | 85.5 ms | 103.0 ms | 374.1 MiB/s | 7.04 s | 69.4 MiB |
| 30 个混合文件（`32 KiB` 至 `64 MiB`） | 245.3 ms | 254.1 ms | 655.8 MiB/s | 0.70 s | 22.2 MiB |
| 16 MiB 经 SOCKS5 / HTTP `CONNECT` / HTTPS TLS 代理 | 80.3–95.3 ms | 88.8–349.3 ms | 167.9–199.3 MiB/s | 10.2–19.8 s | 45.3–53.7 MiB |
| 16 MiB CDN AES-256-CTR + `FileHash` + `reuploadCdnFile` | 152.5 ms | 155.6 ms | 104.9 MiB/s | 12.16 s | 42.3 MiB |
| SQLite WAL 续传（复用 4.5 MiB，历史整文件折算速率） | 36.9 ms | 42.2 ms | 434.2 MiB/s | 5.76 s | 43.9 MiB |
| `tdln dl --serve` `16 × 256 KiB` HTTP `206` Range 读取 | 24.6 ms | 25.9 ms | 163.0 MiB/s | 33.28 s | 48.4 MiB |
| TUI 100 个任务的突发渲染（仅最后一轮的帧耗时中位数 `0.15 ms` / p95 `0.37 ms`） | 190.7 ms | 219.5 ms | 53,494 ops/s | — | 13.9 MiB |

上表历史续传数据按完整的 16 MiB 文件折算。当前基准会在进度达到 25% 时请求取消，计时范围包括重开引擎、核对状态和下载剩余字节。吞吐量与 CPU/GiB 按续传阶段新取回的字节数计算。CPU 时间包含整个子进程，报告列出各次正式测量中复用字节数的中位数。

## 关键架构优化

- **按偏移读写的磁盘 I/O 与零拷贝上传缓冲区**：Unix 上的 `BoundedDiskWriter` 使用 `write_all_at`，无需 seek 锁。上传时，`disk::read_part_at_file` 在 Unix 和 Windows 上复用同一个文件句柄，按偏移读取分片。首次尝试上传的分片直接移动 512 KiB 缓冲区，不做克隆。
- **批量化 SQLite WAL 与语句缓存**：`StorageHandle` 缓存预编译的 SQL 语句，在两次 WAL 刷写之间于内存中合并分块位图更新，缓存 sidecar 文件的权限检查结果，并批量执行多任务的续传查询。
- **CDN 会话池与哈希缓存**：`CdnClient` 按 `(dc_id, addr, proxy)` 池化加密的 CDN 连接，原地解密 AES-256-CTR，并跨 512 KiB 分块缓存 `FileHash` 范围。
- **线性时间的 CJK/emoji 截断与事件合并**：`tdl-core::text` 单次遍历累加字素宽度，`tdl-tui` 每帧批量取出 worker 的更新，让 100 个任务的重绘耗时稳稳控制在 16.67 ms（60 fps）的预算之内。

## 另请参阅

- [架构](architecture.md) · [ADR 0001：协议后端](adr/0001-protocol-backend.md) · [测试](testing.md)
