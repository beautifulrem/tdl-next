# 基准测试

[English](../benchmarks.md) · **简体中文**

> 本文译自英文版，如有出入以[英文版](../benchmarks.md)为准。

`tdln` 有多快，如何测量，以及怎样自己测一遍。

> [!IMPORTANT]
> 所有测试都在一台电脑上连接本地模拟服务器进行，衡量的是程序本身的工作，不是 Telegram 或你的网络的速度。使用真实账号时，速度通常取决于 [Telegram 的限制](troubleshooting.md#下载慢或经常暂停)。

## 与 Go 版 `tdl` 比较

测试环境是 24 GiB 内存的 Apple M4。Go 版 `tdl` 是 `Go` 分支的 `77cb441be6` 提交。时间为中位数。

| 任务 | `tdln` | Go 版 `tdl` | 时间变化 | `tdln` 的内存 | Go 版 `tdl` 的内存 |
|---|---:|---:|---:|---:|---:|
| 启动并显示 `--help` 或 `version` | 4.6–12.0 ms | 19.7–34.6 ms | −65% 到 −77% | 8.9 MiB | 25.0 MiB |
| 下载 50 个 64 KiB 的文件 | 309.5 ms | 5,057.7 ms | −93.9% | 13.9 MiB | 23.7 MiB |
| 以 512 KiB 分块下载 100 MiB | 89.0 ms | 247.1 ms | −64.0% | 120.0 MiB | 244.3 MiB |
| 保存 200 次状态和进度 | 26.2 ms | 1,636.1 ms | −98.4% | 10.4 MiB | 26.0 MiB |
| 写入 500 个元数据键 ¹ | 0.01 ms | 1.52 ms | — | 10.4 MiB | 28.9 MiB |
| 读取 10,000 条导出的消息 | 17.1 ms | 35.8 ms | −52.3% | 8.0 MiB | 39.7 MiB |
| 写入 5,000 条消息的导出文件 | 2.5 ms | 6.1 ms | −59.6% | 10.7 MiB | 36.2 MiB |
| 用模板生成 1,000 个文件名 | 1.5 ms | 2.6 ms | −42.5% | 9.5 MiB | 26.7 MiB |

¹ 这不是公平的比较。这个旧测试反复写入同一个值，SQLite 可以跳过这样的写入。现在的测试交替写入两个值，还没有与 Go 版 `tdl` 比较过。

差距最大的几项原因很简单。Go 版 `tdl` 几乎在每个文件结束时都停顿 200 ms，让进度显示跟上，而且每次写入数据库都同步到磁盘。`tdln` 两者都不做。

## `tdln` 的其他结果

| 任务 | 中位数 | 第 95 百分位 | 吞吐量 | 每 GiB 的 CPU 时间 | 内存 |
|---|---:|---:|---:|---:|---:|
| 下载 4 GiB，抽样核对 | 3,056.2 ms | 4,000.7 ms | 1,340.2 MiB/s | 0.67 s | 23.5 MiB |
| 下载 1 GiB 到磁盘，计算 SHA-256 | 1,778.6 ms | 2,514.1 ms | 575.7 MiB/s | 1.66 s | 16.2 MiB |
| 上传 1 GiB ² | 55.5 ms | 61.6 ms | 18,466.1 MiB/s | 0.41 s | 15.9 MiB |
| 通过加密的 MTProto 传输 64 MiB | 155.9 ms | 189.2 ms | 410.7 MiB/s | 7.04 s | 93.2 MiB |
| 同时从两个数据中心下载 | 85.5 ms | 103.0 ms | 374.1 MiB/s | 7.04 s | 69.4 MiB |
| 30 个 32 KiB 到 64 MiB 的文件 | 245.3 ms | 254.1 ms | 655.8 MiB/s | 0.70 s | 22.2 MiB |
| 通过 SOCKS5、HTTP 或 HTTPS 代理传输 16 MiB | 80.3–95.3 ms | 88.8–349.3 ms | 167.9–199.3 MiB/s | 10.2–19.8 s | 45.3–53.7 MiB |
| 从 CDN 下载 16 MiB，解密并核对 | 152.5 ms | 155.6 ms | 104.9 MiB/s | 12.16 s | 42.3 MiB |
| 继续 16 MiB 的下载，已完成 4.5 MiB ³ | 36.9 ms | 42.2 ms | 434.2 MiB/s | 5.76 s | 43.9 MiB |
| 向 `dl --serve` 发送 16 个 256 KiB 的范围请求 | 24.6 ms | 25.9 ms | 163.0 MiB/s | 33.28 s | 48.4 MiB |
| 绘制有 100 个任务的全屏界面 ⁴ | 190.7 ms | 219.5 ms | 53,494 个事件/s | — | 13.9 MiB |

² 测量时，上传还不计算各部分的摘要。现在的版本在这里要做更多工作。<br>
³ 这个旧测试用完整的 16 MiB 除以时间。现在的测试只计算中断后下载的字节数。<br>
⁴ 单帧用时的中位数是 0.15 ms，第 95 百分位是 0.37 ms。每秒 60 帧时，每帧有 16.67 ms 可用。测试时 Queue 和 History 视图还是空的。

## 自己运行

需要 macOS 或 Linux、Rust 1.96 或更新版本，以及 Python 3.13 或更新版本。

1. 编译程序并运行自检：

   ```sh
   cargo build --release --locked --target-dir target --bin tdln
   cargo build --release --locked --manifest-path benches/rust_baseline/Cargo.toml --target-dir target --bin tdl-bench
   ./target/release/tdl-bench --sanity
   ```

2. 运行基准测试并生成报告：

   ```sh
   ./benches/rust_baseline/run_benchmarks.sh --skip-build \
     --json-out ./tdln_bench_results.json \
     --md-out ./tdln_bench_summary.md
   ```

| 选项 | 说明 |
|---|---|
| `--filter <REGEX>` | 只运行匹配的测试，例如 `'dl_4gib\|sqlite_wal'`。 |
| `--rust-iters-override <ID>=<N>` | 更改某个测试的迭代次数。 |
| `--no-hyperfine` | 不对启动时间做第二次测量。 |
| `--skip-build` | 使用 `target/release` 中的程序。 |

## 测试方法

- **先保证正确。** 计时之前，`--sanity` 会检查文件摘要、范围响应、保存的进度、导出文件的解析、模板和加密连接。
- **独立的进程。** 每次运行都是新的进程，使用各自的空 `HOME` 和 `TMPDIR`。
- **时间。** 总时间覆盖一次完整的迭代。每次操作的 CPU 时间是整个迭代的开销除以操作次数。
- **吞吐量。** 按实际传输或写入的字节计算。读取导出文件和写入数据库时，摘要显示每秒操作数，JSON 报告中还有 MiB/s。有计划内失败的测试只计算成功的 9 MiB，而不是请求的 10 MiB。
- **内存。** 峰值内存在 macOS 上来自 `time -l`，在 Linux 上来自 GNU `time -v`。如果两者都没有，只测量 CPU 时间。缺失的值在 JSON 中是 `null`，在摘要中是 `-`，不计入平均值。
- **启动时间。** 冷启动每次使用新的主目录。如果安装了 [`hyperfine`](https://github.com/sharkdp/hyperfine)，会对部分热启动再测一次。
- **全屏界面。** 合并所有测量运行的帧，默认七次运行共 1,400 帧。测试在 Transfers、Queue、History 和 Network 之间切换，有 100 个进行中和 100 个已完成的任务。

## README 中的图表

图表显示第一个表格中的四行，用 [x-cmd draw](https://github.com/x-cmd/draw) 绘制。每个 `docs/assets/img/benchmark*.svg` 文件的 `<metadata>` 中都有数据和设置。如果数字有变化，请重新绘制全部四个文件。
