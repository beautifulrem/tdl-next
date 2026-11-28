# Benchmarks

This page records how tdl-next's performance is measured, the latest results, and the profiling work behind them. It is for contributors working on performance and for anyone who wants to reproduce the numbers.

The results come from two tracks. Track 1 compares tdl-next with the original Go implementation on the same scenarios. Track 2, the R5 matrix, covers larger and more varied workloads that only run against tdl-next. Every scenario runs on the local machine against mock servers over loopback. None of these numbers were measured against real Telegram data centers.

> **Workspace note:** `benches/rust_baseline/` (`tdl-bench`) is maintained as an excluded standalone Cargo workspace (`exclude = ["benches/rust_baseline"]` in root `Cargo.toml`) so default workspace builds do not compile the benchmark harness. `S11_texpr_eval_10000`, `S11b_texpr_eval_env_10000` and hotspot `H9` (`expr.rs`) below are preserved as historical pre-R2 measurements; `run_benchmarks.py` runs 50 active scenarios after `expr.rs` was removed.

## Contents

- [Environment](#environment)
- [Methodology](#methodology)
- [Running the benchmarks](#running-the-benchmarks)
- [Track 1: Go parity (historical)](#track-1-go-parity-historical)
- [Track 2: R5 extended matrix](#track-2-r5-extended-matrix)
- [Profiling and optimizations](#profiling-and-optimizations)
- [Results against targets](#results-against-targets)

## Environment

All results on this page were recorded on this machine:

| Property | Value |
|---|---|
| Hardware | Apple M4 (10 cores), 24.0 GiB unified memory |
| OS | macOS 26.2 (Darwin `27.2.1` arm64, Build `26B131`) |
| Rust Toolchain | `rustc 1.96.0 (ac68faa20 2026-05-25)` (`--release`) |
| Historical Go Baseline | `go version go1.27.1 darwin/arm64` (`Go` branch @ `77cb441be6`) |
| Benchmark Branch | `main` |
| Harness | `benches/rust_baseline/` (`tdl-bench` + `run_benchmarks.py` + `run_benchmarks.sh`) |

## Methodology

- Every run starts a fresh subprocess under `/usr/bin/time -l`, with its own temporary `HOME` and `TMPDIR` that are removed afterwards. The runner records wall-clock time (median, p95, standard deviation), CPU time per operation and per GiB, instructions retired, cycles elapsed, physical memory footprint, and peak RSS.
- Before any timing, the runner calls `tdl-bench --sanity`, which checks SHA-256 digests, HTTP `206` range responses, SQLite WAL, export parsing, template rendering and MTProto loopback behavior.
- Most scenarios are measured 7 to 9 times after warmup. `R5_1b_ul_1gib`, `R5_1c_dl_4gib` and `R5_6b_fault_flood_wait` are measured 5 times.
- CLI startup is cross-checked with `hyperfine --warmup 2 --runs 9`, which avoids the roughly 4 to 5 ms that the `/usr/bin/time -l` wrapper adds through `wait4` and `dyld`.
- For the historical Go runs, Go's default `-benchtime` of `1s` ran fast benchmarks (`S4`, `S10a`, `S10b`, `S11`, `S12`, `S13`, `F4a`–`F4d`) 10,000 to 1,000,000 times, with different GC and RSS behavior, which distorted the comparison. The runner therefore fixed the Go iteration count with `-test.benchtime=<K>x` to match `tdl-bench --iters <K>`, and ran Go and Rust back to back in the same session.

## Running the benchmarks

The harness lives in [`benches/rust_baseline`](../benches/rust_baseline): the `tdl-bench` binary, [`run_benchmarks.py`](../benches/rust_baseline/run_benchmarks.py), and the [`run_benchmarks.sh`](../benches/rust_baseline/run_benchmarks.sh) wrapper.

Requirements:

- macOS. The runner uses `/usr/bin/time -l`, `sw_vers` and `sysctl`.
- Python 3.
- A `go` binary on `PATH`. The runner records `go version` in its metadata, even though the Go comparison runs no longer happen (see below).
- [`hyperfine`](https://github.com/sharkdp/hyperfine), optional. The CLI startup cross-check is skipped if it is not installed.

Steps:

1. Build the release binaries and run the sanity check:

   ```sh
   cargo build --release --bin tdl
   cargo build --release --manifest-path benches/rust_baseline/Cargo.toml --target-dir target --bin tdl-bench
   ./target/release/tdl-bench --sanity
   ```

2. Run the suite. It writes JSON results and Markdown tables:

   ```sh
   ./benches/rust_baseline/run_benchmarks.sh --skip-build \
     --json-out ./tdl_bench_results.json \
     --md-out ./tdl_bench_summary.md
   ```

Useful options:

| Option | Effect |
|---|---|
| `--track parity` | Run only the Track 1 scenarios (`S*`, `F*`) |
| `--track r5` | Run only the Track 2 scenarios |
| `--filter <regex>` | Run only scenarios whose ID matches |
| `--no-hyperfine` | Skip the CLI startup cross-check |
| `--skip-build` | Use the existing binaries in `target/release` |

The benchmarks do not touch the real Telegram network. The opt-in live protocol test is described in [Testing](testing.md#live-telegram-tests).

## Track 1: Go parity (historical)

These scenarios compare tdl-next with the Go implementation at commit `77cb441be6` on the archived `Go` branch, built with `go version go1.27.1 darwin/arm64`. The Go baseline code, including `benches/go_baseline`, is not part of this repository any more. The runner skips the Go runs when that directory is missing, so the Go columns below are historical measurements and cannot be reproduced from this branch. The Rust columns can.

### Synthetic scenarios (S1–S13)

| Scenario | Rust Med (ms) | Go Med (ms) | Wall Δ | Rust P95 | Rust Stddev | Rust Throughput | Rust CPU/op (ms) | Go CPU/op (ms) | Rust RSS (MiB) | Go RSS (MiB) | RSS Δ |
|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| `S1_cli_version_warm` | 16.63 | 11.44 | +45.3% | 17.14 | 0.69 | 60 ops/s | 0.000 | 0.000 | 8.86 | 24.88 | -64.4% |
| `S2_cli_help_cold` | 16.54 | 10.71 | +54.5% | 19.37 | 1.44 | 60 ops/s | 0.000 | 0.000 | 8.86 | 24.88 | -64.4% |
| `S3_cli_help_warm` | 15.92 | 10.37 | +53.6% | 16.30 | 0.39 | 63 ops/s | 0.000 | 0.000 | 8.88 | 24.80 | -64.2% |
| `S3b_cli_dl_help_warm` | 16.68 | 10.52 | +58.5% | 17.56 | 0.63 | 60 ops/s | 0.000 | 0.000 | 8.84 | 25.05 | -64.7% |
| `S4_dl_1mib` | 11.59 | 0.62 | +1783.2% | 16.53 | 2.82 | 86.25 MiB/s | 3.550 | 0.500 | 14.62 | 27.83 | -47.4% |
| `S5_dl_50x64kib` | 309.51 | 5057.70 | -93.9% | 411.14 | 66.68 | 10.10 MiB/s | 150.000 | 30.000 | 13.92 | 23.69 | -41.2% |
| `S6_dl_64mib` | 63.60 | 22.92 | +177.5% | 102.06 | 20.20 | 1006.29 MiB/s | 60.000 | 60.000 | 80.02 | 160.45 | -50.1% |
| `S7_dl_100mib_plus_tail` | 89.02 | 247.12 | -64.0% | 99.89 | 6.89 | 1128.93 MiB/s | 80.000 | 110.000 | 119.97 | 244.25 | -50.9% |
| `S8a_serve_http_full_16mib` | 23.68 | 6.96 | +240.0% | 31.20 | 5.92 | 675.79 MiB/s | 180.000 | 20.000 | 83.55 | 55.70 | +50.0% |
| `S8b_serve_http_range_16x256kib` | 28.90 | 5.50 | +425.5% | 34.30 | 3.09 | 138.40 MiB/s | 170.000 | 10.000 | 37.14 | 54.84 | -32.3% |
| `S9_sqlite_wal_200ops` | 26.18 | 80.74 | -67.6% | 63.52 | 18.70 | 7.46 MiB/s | 30.000 | 100.000 | 10.41 | 26.00 | -60.0% |
| `S10a_tmessage_parse_2000` | 3.31 | 6.29 | -47.4% | 3.66 | 0.19 | 604,959 ops/s | 3.200 | 12.800 | 7.88 | 28.23 | -72.1% |
| `S10b_tmessage_parse_10000` | 17.07 | 35.77 | -52.3% | 19.06 | 1.30 | 585,785 ops/s | 16.500 | 78.500 | 8.00 | 39.69 | -79.8% |
| `S11_texpr_eval_10000` *(historical pre-R2; `expr.rs` removed)* | 3.81 | 3.76 | +1.3% | 5.29 | 0.77 | 2,627,184 ops/s | 4.000 | 4.300 | 31.30 | 45.56 | -31.3% |
| `S12_tplfunc_render_1000` | 1.49 | 2.59 | -42.5% | 1.85 | 0.20 | 672,378 ops/s | 1.450 | 2.850 | 9.48 | 26.66 | -64.4% |
| `S13_chat_export_encode_5000` | 2.46 | 6.09 | -59.6% | 4.27 | 1.04 | 2,032,734 ops/s | 2.100 | 7.200 | 10.66 | 36.17 | -70.5% |

Notes:

- CLI startup. The `S1`–`S3b` rows above run under the `/usr/bin/time -l` wrapper, which adds about 5 ms of `wait4` and `dyld` overhead to each single-shot measurement. Measured directly with `hyperfine 2.0.0` (9 runs after 2 warmups), `tdl` started in 4.6–12.0 ms with 8.8–8.9 MiB RSS across `version`, `--help` and `dl --help`, and the Go `tdl-go` in 19.7–34.6 ms with 24.9–25.0 MiB RSS: about 2x–7x faster, with 64% to 65% lower peak RSS. The two measurements disagree on Go's startup time (about 10–11 ms in the table, 19.7–34.6 ms under `hyperfine`); both are recorded here as measured.
- `S9` storage (200 KV and task operations). Rust SQLite WAL took 26.18 ms (30 ms CPU, 10.41 MiB RSS). Go `DriverFile` took 80.74 ms (100 ms CPU, 26.00 MiB RSS), so Rust is 67.6% faster. Against Go `DriverBolt` (`S9a`, 1,636.09 ms) and Go `DriverLegacy` (`S9c`, 1,636.03 ms), Rust is 98.4% faster.
- `S4`, `S6` and `S7` measure different amounts of work. Go's `BenchmarkDL_1MiB` and `runSingleFileDLBenchmark` (in `benches/go_baseline/synthetic_bench_test.go` on the `Go` branch) write with `os.Create` straight to disk, without SQLite WAL persistence, `SafePath`, `BoundedDiskWriter` (`pwrite` plus `fsync`) or `ChunkBitmap` tracking. The Rust scenarios run the full `EngineHandle` disk and SQLite pipeline and check `total_bytes` on every run; SHA-256 verification is covered by `tdl-bench --sanity` and the `R5_*` scenarios. At 64 MiB (`S6`), Rust uses the same CPU per GiB as Go (0.960 s/GiB) with 50.1% lower peak RSS (80.02 MiB against 160.45 MiB). At 100 MiB plus a tail (`S7`), Rust is 64.0% faster (89.02 ms against 247.12 ms), uses 27.3% less CPU per GiB (0.815 against 1.121 s/GiB), and has 50.9% lower peak RSS.
- `S8a` and `S8b` (`tdl-serve`). `ServeMediaRangeReader` keeps a bounded 16 MiB chunk cache per reader (`MAX_CACHE_BYTES`), and `S8a` aggregates the response in-process with `reqwest` `Bytes`. Go streams uncached through `ServeContent` in `net/http`. On range reads (`S8b`), Rust has 32.3% lower peak RSS (37.14 against 54.84 MiB).

### Fault-injection scenarios (F1–F4)

| Scenario | Rust Med (ms) | Go Med (ms) | Wall Δ | Rust P95 | Rust Stddev | Rust Throughput | Rust CPU/op (ms) | Go CPU/op (ms) | Rust RSS (MiB) | Go RSS (MiB) | RSS Δ |
|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| `F1_downloader_error_swallow` | 84.11 | 5.91 | +1324.3% | 101.40 | 10.64 | 118.89 MiB/s | 40.000 | 10.000 | 15.89 | 29.61 | -46.3% |
| `F2a_slow_stalled_chunks_threads1` | 1476.09 | 770.85 | +91.5% | 1525.51 | 26.80 | 5.42 MiB/s | 30.000 | 0.000 | 20.91 | 37.73 | -44.6% |
| `F2b_slow_stalled_chunks_threads4` | 741.21 | 310.51 | +138.7% | 743.88 | 1.91 | 10.79 MiB/s | 20.000 | 0.000 | 21.41 | 39.05 | -45.2% |
| `F3a_small_file_200ms_stall_limit1` | 187.03 | 4039.61 | -95.4% | 192.03 | 4.13 | 6.68 MiB/s | 30.000 | 10.000 | 13.31 | 23.33 | -42.9% |
| `F3b_small_file_200ms_stall_limit2` | 177.28 | 2021.59 | -91.2% | 275.53 | 53.31 | 7.05 MiB/s | 30.000 | 20.000 | 13.53 | 23.44 | -42.3% |
| `F3c_small_file_200ms_stall_limit8` | 127.89 | 610.67 | -79.1% | 138.09 | 7.99 | 9.77 MiB/s | 40.000 | 20.000 | 14.23 | 23.86 | -40.3% |
| `F4a_kv_file_rewrite_50keys` | 0.01 | 0.19 | -94.2% | 0.01 | 0.00 | 92,992 ops/s | 0.020 | 0.260 | 10.06 | 26.23 | -61.6% |
| `F4b_kv_file_rewrite_250keys` | 0.01 | 0.81 | -98.6% | 0.01 | 0.00 | 86,522 ops/s | 0.050 | 2.600 | 10.20 | 27.08 | -62.3% |
| `F4c_kv_file_rewrite_500keys` | 0.01 | 1.52 | -99.2% | 0.01 | 0.00 | 82,285 ops/s | 0.200 | 13.000 | 10.44 | 28.91 | -63.9% |
| `F4d_kv_concurrent8` | 0.38 | 0.67 | -42.8% | 0.49 | 0.09 | 20,816 ops/s | 3.500 | 1.200 | 11.12 | 24.42 | -54.4% |

Notes:

- `F1` error handling. Go's `BenchmarkFault_DownloaderErrorSwallow` swallows the mid-stream chunk error and returns `err == nil`. Rust records the failed state in SQLite and returns an error, so nothing is silently corrupted.
- `F2a` and `F2b` chunk size and AIMD. Following [ADR-0001](adr/0001-protocol-backend.md) (`grammers` `MAX_REQUEST_SIZE = 1,044,368` bytes and Telegram's `MAX_DOWNLOAD_CHUNK_SIZE = 512 KiB`), Rust requests an 8 MiB file as 16 chunks of 512 KiB, while the Go mock reads 8 chunks of 1 MiB. Rust therefore hits 4 stalled chunks to Go's 2. In `F2b` (`threads = 4`), the `AdaptiveConcurrency` AIMD controller also starts with one probe chunk and halves `cwnd` on the 200 ms stall every 4th chunk (741 ms, and 45.2% lower RSS than Go's 39.05 MiB). This avoids queuing too many requests during `FLOOD_WAIT` or slow DC bursts on real Telegram.
- `F3a`–`F3c` small files. Removing Go's 200 ms `WriteAt` serialization stall makes these 79.1% to 95.4% faster (4,039.6 ms to 187.0 ms at `limit=1`) with 40.3% to 42.9% lower RSS.
- `F4a`–`F4d` KV concurrency. The Rust `StorageHandle` (WAL plus an in-memory overlay) is O(1): 0.01 ms and 82k–93k ops/s regardless of key count. That is 94.2% to 99.2% faster than Go's full-file rewrite, with 61.6% to 63.9% lower RSS. In `F4d`, concurrent Rust writes lose no updates, whereas Go's `DriverFile` races (3.58 ms before normalization, 0.67 ms after). Go `F4e_kv_bolt_concurrent8` took 65.45 ms.

## Track 2: R5 extended matrix

The R5 scenarios run only against tdl-next. They cover transfers from 1 MiB to 4 GiB, batches of small files, mixed sizes, multiple DCs and namespaces, SOCKS5 and HTTP(S) proxies, fault injection, and TUI rendering under load.

| Scenario | Runs | Median (ms) | P95 (ms) | Stddev (ms) | Throughput | CPU/op (ms) | CPU/GiB (s) | Peak RSS (MiB) | Verification / Notes |
|---|---:|---:|---:|---:|---:|---:|---:|---:|---|
| `S8b_mid_range_16x256kib` | 7 | 24.55 | 25.87 | 1.41 | 162.96 MiB/s | 130.000 | 33.280 | 48.36 | `tdl-serve` 16×256 KiB mid-file closed-end `206` Range GETs |
| `S9_sqlite_bitmap_200ops` | 7 | 0.40 | 0.50 | 0.06 | 250,993.94 MiB/s | <1.0 | <1.0 | 10.34 | `StorageHandle` 200× `mark_chunk_done` + `flush` + resume |
| `S11b_texpr_eval_env_10000` *(historical pre-R2; `expr.rs` removed)* | 7 | 1.68 | 1.70 | 0.11 | 5,955,563 ops/s | 1.700 | - | 15.73 | Zero-alloc `ExprEnv` filter across 10,000 `EnvMessage` structs |
| `R5_1a_mtproto_1mib` | 7 | 18.65 | 19.45 | 0.59 | 53.63 MiB/s | 12.000 | 12.288 | 19.89 | `MockTelegramCluster` encrypted MTProto 2.0 loopback (`1 MiB`) |
| `R5_1a_mtproto_16mib` | 7 | 61.10 | 63.36 | 2.72 | 261.86 MiB/s | 130.000 | 8.320 | 42.55 | `MockTelegramCluster` encrypted MTProto 2.0 loopback (`16 MiB`) |
| `R5_1a_mtproto_64mib` | 7 | 155.85 | 189.20 | 20.91 | 410.66 MiB/s | 440.000 | 7.040 | 93.22 | `MockTelegramCluster` encrypted MTProto 2.0 loopback (`64 MiB`) |
| `R5_1a_mtproto_256mib` | 7 | 876.84 | 1066.93 | 153.66 | 291.96 MiB/s | 2020.000 | 8.080 | 288.44 | `MockTelegramCluster` encrypted MTProto 2.0 loopback (`256 MiB`) |
| `R5_1b_dl_1gib` | 7 | 1778.64 | 2514.07 | 419.19 | 575.72 MiB/s | 1660.000 | 1.660 | 16.17 | `1 GiB` download (`TransferKernel` + `BoundedDiskWriter` + SHA-256) |
| `R5_1b_ul_1gib` | 5 | 55.45 | 61.63 | 5.88 | 18,466.07 MiB/s | 410.000 | 0.410 | 15.89 | `1 GiB` upload (`TransferKernel` + `BoundedDiskReader` + `saveBigFilePart`) |
| `R5_1c_dl_4gib` | 5 | 3056.17 | 4000.65 | 596.01 | 1340.24 MiB/s | 2680.000 | 0.670 | 23.53 | `4 GiB` (`8,192×512 KiB`), `ChunkBitmap::is_complete()`, `> u32::MAX` boundary |
| `R5_2a_small_50x64kib` | 7 | 259.37 | 348.60 | 43.93 | 12.05 MiB/s | 130.000 | 42.598 | 14.02 | 50 × 64 KiB SHA-256 verified batch (`limit=2, threads=4`) |
| `R5_2b_small_100x64kib` | 7 | 403.44 | 443.87 | 25.96 | 15.49 MiB/s | 150.000 | 24.576 | 14.73 | 100 × 64 KiB SHA-256 verified batch (`limit=4, threads=4`) |
| `R5_2c_small_100x128kib` | 7 | 424.27 | 460.57 | 36.25 | 29.46 MiB/s | 150.000 | 12.288 | 15.39 | 100 × 128 KiB SHA-256 verified batch (`limit=8, threads=4`) |
| `R5_3_mixed_sizes` | 7 | 245.31 | 254.09 | 11.71 | 655.77 MiB/s | 110.000 | 0.700 | 22.23 | 30 mixed files: `20×32KiB + 8×4MiB + 2×(64MiB+123KiB)` |
| `R5_4a_multi_dc` | 7 | 85.53 | 102.99 | 8.96 | 374.12 MiB/s | 220.000 | 7.040 | 69.44 | Multi-DC (`DC1` + `DC2 media_only`) concurrent `2×16 MiB` |
| `R5_4b_multi_ns` | 7 | 155.84 | 163.11 | 17.04 | 308.00 MiB/s | 350.000 | 7.467 | 50.30 | Multi-account 3 isolated namespaces concurrent `3×16 MiB` |
| `R5_5a_proxy_socks5` | 7 | 80.27 | 349.32 | 144.64 | 199.32 MiB/s | 160.000 | 10.240 | 46.09 | `MockSocks5Proxy` `16 MiB` (`tunneled=5`) |
| `R5_5b_proxy_http_connect` | 7 | 81.23 | 88.82 | 4.06 | 196.96 MiB/s | 190.000 | 12.160 | 45.28 | `MockHttpProxy` `CONNECT` `16 MiB` (`tunneled=5`) |
| `R5_5c_proxy_https_connect` | 7 | 95.28 | 109.42 | 9.91 | 167.93 MiB/s | 310.000 | 19.840 | 53.73 | `MockHttpsProxy` TLS `CONNECT` `16 MiB` (`tunneled=5`) |
| `R5_6a_fault_tcp_drop` | 7 | 114.08 | 127.72 | 7.68 | 140.25 MiB/s | 90.000 | 5.760 | 39.94 | Transient TCP drop after 8 `getFile` requests (`16 MiB`) |
| `R5_6b_fault_flood_wait` | 5 | 1076.10 | 1081.86 | 12.13 | 14.87 MiB/s | 100.000 | 6.400 | 42.70 | `FLOOD_WAIT_1` per-DC cooldown recovery (`16 MiB`) |
| `R5_6c_fault_file_ref_expired` | 7 | 44.87 | 45.94 | 1.27 | 356.62 MiB/s | 70.000 | 4.480 | 43.12 | `FILE_REFERENCE_EXPIRED` single-flight refresh (`16 MiB`) |
| `R5_6d_fault_cdn_filehash` | 7 | 152.53 | 155.57 | 2.57 | 104.90 MiB/s | 190.000 | 12.160 | 42.25 | CDN `DC203` AES-256-CTR + `FileHash` SHA-256 + `reuploadCdnFile` |
| `R5_6e_fault_crash_resume` | 7 | 36.85 | 42.15 | 3.82 | 434.15 MiB/s | 90.000 | 5.760 | 43.91 | Mid-transfer cancel & SQLite WAL resume (`resumed=4.5 MiB`) |
| `R5_7_tui_render_burst` | 7 | 190.67 | 219.50 | 13.52 | 53,494 ops/s | 190.000 | - | 13.91 | 100 tasks burst: frame med `0.147 ms`, P95 `0.366 ms`, max `0.493 ms` (< `16.67 ms` 60fps) |

## Profiling and optimizations

Each hotspot below was found with `/usr/bin/sample` and `/usr/bin/time -l`, fixed, and then measured again. The labels (`H1`, `H2`, ...) are the hotspot IDs used during the investigation.

### Findings and fixes

#### H9: expressions (historical pre-R2), chunk bitmaps and export

Files: `crates/tdl-core/src/{expr.rs [historical pre-R2], chunk.rs, export.rs}`.

Before the fix, `/usr/bin/sample` on `S11` showed 1,184 of 1,208 main-thread samples (98.0%) in `eval_matches -> regex::Regex::new`. Regex patterns were recompiled more than 10,000 times per sweep (2,715.97 ms wall, 2,310 ms CPU). `eval_bool` also built a `BTreeMap<String, ExprValue>` for every message (`S11b`: 2,298 ms), `ChunkBitmap::insert_coalesced` rebuilt its `Vec<ByteRange>` on sequential appends, and `export.rs` allocated a `String` key for every JSON object field.

The fix added `ExprNode::MatchesLiteral`, which compiled a pattern once and cached it in an `Arc<OnceLock<Result<Regex, String>>>`, and a bounded `thread_local!` cache for dynamic patterns. It also added the allocation-free `ExprEnv` trait (`eval_bool_env`, `eval_string_env` and `eval_route_target_env`, with a `resolve_member` fast path), an O(1) fast path for sequential appends in `ChunkBitmap::insert_coalesced`, and enum `FieldKey` Serde visitors in `export.rs`.

Afterwards, `Regex::new` dropped from 98.0% of samples to about 0%. `S11` went from 2,715.97 ms to 3.81 ms (-99.9%), `S11b` from 2,298.18 ms to 1.68 ms (-99.9%), and `S13` from 8.85 ms to 2.46 ms (-72.2%).

#### H1 and H7: storage writes and task lookups

Files: `crates/tdl-storage/src/{writer.rs, handle.rs}`, `crates/tdl-engine/src/services/dl.rs`.

`/usr/bin/sample` on `S5` showed `enforce_db_sidecar_permissions` making 6 `lstat` and `chmod` syscalls on every WAL flush and immediate write (`__fcntl (613)`, `__open (103)`, `__chmod (66)`). Every flush opened a per-task `tx.savepoint()`, even for a single row, and `dl.rs` ran `N` serial `get_task` queries (50–100 `spawn_blocking` round trips).

The fix caches the `(wal, shm)` sidecar permission state across flushes and resets it on `CheckpointTruncate`. Single-task flushes skip the `savepoint()`, the `SELECT 1` preparation is hoisted, and `dl.rs` uses the new batched `StorageHandle::get_tasks_by_ids` query.

#### H2, H5 and H6: disk I/O and scheduling

Files: `crates/tdl-engine/src/{disk.rs, scheduler.rs}`.

`BoundedDiskWriter` on Unix now uses positional `FileExt::write_all_at` (`pwrite`, one syscall instead of `seek` plus `write_all`). The `shared.bitmap` mutex is released before `storage.mark_chunk_done().await?`. `BoundedDiskReader::open_checked` and `read_part_at_file` (`FileExt::read_at`) open an upload's source file once per task instead of once per 512 KiB part. Upload chunk payloads are moved on the first attempt instead of cloning 512 KiB buffers.

#### H4: CDN downloads

File: `crates/tdl-protocol/src/cdn.rs`.

`R5_6d_fault_cdn_filehash` opened a new `connect_with_auth` plus `InvokeWithLayer(InitConnection)` for every CDN chunk, and copied each chunk for AES-256-CTR decryption (312.57 ms, 360 ms CPU).

The fix pools one `Sender<transport::Full, mtp::Encrypted>` per `(dc_id, addr, proxy_url)`. `InitConnection` is sent only on new connections, and a reused socket is dropped cleanly when the transport fails. It also added `decrypt_cdn_chunk_in_place` and skips `extend_from_slice` for transfers with a single sub-chunk. `R5_6d` went from 312.57 ms to 152.53 ms (-51.2% wall, -47.2% CPU per GiB).

#### H8 and H11: HTTP range reads and TUI rendering

Files: `crates/tdl-engine/src/serve_stream.rs`, `crates/tdl-core/src/text.rs`, `crates/tdl-tui/src/lib.rs`.

`ServeMediaRangeReader` no longer allocates and copies a 512 KiB `Vec` twice for single-block and single-chunk reads, and skips `cache.lock()` when `cache_cap_bytes == 0`. In `tdl-tui`, each `select!` wakeup drains up to 64 pending `WorkerUpdate` events, and `truncate_to_width` (now in `tdl-core::text`, re-exported by `tdl-tui::text`) accumulates widths incrementally in O(G) instead of recomputing prefixes in O(G^2). The maximum frame time in `R5_7` went from 3.625 ms to 0.493 ms (-86.4%).

### Before and after

| Scenario | Before Med (ms) | After Med (ms) | Wall Δ | Before CPU/GiB (or CPU/op) | After CPU/GiB (or CPU/op) | CPU Δ | Before RSS (MiB) | After RSS (MiB) | RSS Δ |
|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| `S11_texpr_eval_10000` *(historical pre-R2)* | 2715.97 | 3.81 | -99.9% | 2310.00 ms | 4.00 ms | -99.8% | 32.34 | 31.30 | -3.2% |
| `S11b_texpr_eval_env_10000` *(historical pre-R2)* | 2298.18 | 1.68 | -99.9% | 2180.00 ms | 1.70 ms | -99.9% | 17.02 | 15.73 | -7.5% |
| `S13_chat_export_encode_5000` | 8.85 | 2.46 | -72.2% | 8.10 ms | 2.10 ms | -74.1% | 10.81 | 10.66 | -1.4% |
| `R5_1b_ul_1gib` | 151.52 | 55.45 | -63.4% | 0.890 s/GiB | 0.410 s/GiB | -53.9% | 19.44 | 15.89 | -18.2% |
| `R5_1c_dl_4gib` | 5470.93 | 3056.17 | -44.1% | 1.482 s/GiB | 0.670 s/GiB | -54.8% | 23.97 | 23.53 | -1.8% |
| `R5_1b_dl_1gib` | 2823.71 | 1778.64 | -37.0% | 2.720 s/GiB | 1.660 s/GiB | -39.0% | 16.20 | 16.17 | -0.2% |
| `R5_6d_fault_cdn_filehash` | 312.57 | 152.53 | -51.2% | 23.040 s/GiB | 12.160 s/GiB | -47.2% | 46.77 | 42.25 | -9.7% |
| `R5_2b_small_100x64kib` | 728.78 | 403.44 | -44.6% | 40.960 s/GiB | 24.576 s/GiB | -40.0% | 14.69 | 14.73 | +0.3% |
| `R5_1a_mtproto_64mib` | 271.31 | 155.85 | -42.6% | 10.560 s/GiB | 7.040 s/GiB | -33.3% | 93.44 | 93.22 | -0.2% |
| `S5_dl_50x64kib` | 537.04 | 309.51 | -42.4% | 72.090 s/GiB | 49.152 s/GiB | -31.8% | 14.00 | 13.92 | -0.6% |
| `S4_dl_1mib` | 14.25 | 11.59 | -18.6% | 4.864 s/GiB | 3.635 s/GiB | -25.3% | 14.67 | 14.62 | -0.3% |
| `S7_dl_100mib_plus_tail` | 119.43 | 89.02 | -25.5% | 1.019 s/GiB | 0.815 s/GiB | -20.0% | 120.56 | 119.97 | -0.5% |
| `R5_7_tui_render_burst` | 334.90 | 190.67 | -43.1% | 330.00 ms | 190.00 ms | -42.4% | 14.06 | 13.91 | -1.1% |

## Results against targets

The optimization work had two exploratory targets.

The first was a 20% reduction in CPU per GiB on the main data paths and CPU hotspots. It was met on all of the main optimized paths: `R5_1c_dl_4gib` -54.8%, `R5_1b_ul_1gib` -53.9%, `R5_1b_dl_1gib` -39.0%, `R5_6d_fault_cdn_filehash` -47.2%, `R5_3_mixed_sizes` -45.0%, `R5_2b` and `R5_2c` -40.0%, `R5_1a_mtproto_64mib` -33.3%, `S5` -31.8%, `S4` -25.3%, `S7` -20.0%, `S13` -74.1% and historical pre-R2 `S11` -99.8%. The exception is `tdl-serve` (`S8a` and `S8b`), where CPU per GiB improved by 10.0% and 10.5%. There the cost is dominated by the in-process HTTP client (`reqwest`) and Hyper's HTTP/1.1 framing rather than by `ServeMediaRangeReader`.

The second was 30% lower peak RSS than the Go baseline. It was met in 25 of the 26 Track 1 scenarios, with reductions from 31.3% to 79.8%: `S1`–`S3b` -64.2% to -64.7%, `S6` and `S7` -50.1% and -50.9%, `S8b` -32.3%, `S9` -60.0%, `S10a` and `S10b` -72.1% and -79.8%, `S13` -70.5%, and `F1`–`F4d` -40.3% to -63.9%. The one miss is `S8a_serve_http_full_16mib` (83.55 MiB against Go's 55.70 MiB, +50.0%). It comes from the default 16 MiB chunk cache in `ServeMediaRangeReader` plus buffering of `reqwest::Response::bytes()` in the single-process harness. When streaming 4 GiB (`R5_1c_dl_4gib`), Rust sustains 1,340.24 MiB/s at 23.53 MiB peak RSS.

No benchmarks have been run against the live Telegram network, because that requires live credentials.

## See also

- [Architecture](architecture.md)
- [Testing](testing.md)
- [ADR-0001: protocol backend](adr/0001-protocol-backend.md)
