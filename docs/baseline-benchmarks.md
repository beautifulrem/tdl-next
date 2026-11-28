# Go Baseline Benchmarks (`77cb441be6c41b71335b236155e08cc9f453477a`)

This document records the reproducible Go baseline benchmarks for `beautifulrem/tdl` prior to the Rust rewrite. All measurements were collected with all production Go source files untouched relative to baseline commit `77cb441be6c41b71335b236155e08cc9f453477a`.

---

## 1. Environment & Toolchain Metadata

| Field | Value |
|---|---|
| **Baseline Commit SHA** | `77cb441be6c41b71335b236155e08cc9f453477a` (`master` Go production baseline) |
| **OS** | macOS `27.2.1` (`BuildVersion: 26B131`) |
| **Architecture / CPU** | `arm64` — Apple M4 (10 cores) |
| **System Memory** | `24.0 GiB` |
| **Go Toolchain** | `go version go1.27.1 darwin/arm64` |
| **Rust Toolchain** | `rustc 1.96.0 (ac68faa20 2026-05-25)`, `cargo 1.96.0 (30a34c682 2026-05-25)` |
| **Rust Quality-Gate Tools** | `cargo-audit 0.22.2`, `cargo-deny 0.22.1`, `hyperfine 2.0.0`, `cargo-nextest 0.9.152` |

---

## 2. Measurement Methodology & Isolation

To prevent monotonic `ru_maxrss` contamination across scenarios and avoid mutating user state in `~/.tdl`:

1. **Single-Compilation Harness**: `benches/go_baseline/run_baseline.py` compiles the `tdl` CLI (`go build .`) and the benchmark binary (`go test -c ./benches/go_baseline`) once into an isolated temporary directory, and verifies `TestBenchSanity` (byte-identical SHA-256 verification for 64 KiB, 1 MiB, and 5 MiB+tail mock downloads plus HTTP `206 Partial Content` range serving) before recording any benchmark numbers.
2. **Per-Scenario Subprocess Isolation**: Every CLI invocation and every Go benchmark (`-test.bench=^<Name>$ -test.benchmem`) executes in its own isolated subprocess wrapped by `/usr/bin/time -l` across `7` to `9` timed runs after `1`–`2` warmup runs.
3. **Isolated `HOME` / `TMPDIR`**: Because `pkg/consts/consts.go` `init()` and `cmd/root.go` `PersistentPreRunE` create and open `$HOME/.tdl`, every subprocess receives a temporary `HOME`:
   - `S2_cli_help_cold` uses a fresh empty `HOME` on each run.
   - `S1`, `S3`, `S3b` use a pre-warmed isolated temporary `HOME`.
4. **Thread-Safe Mock MTProto Transport**: Because `gotd/td/tgmock.Mock` mutates an unsynchronized `calls` slice, `benches/go_baseline/mock_test.go` implements a thread-safe `mockMTProtoInvoker` backed by a read-only deterministic payload buffer that performs real `gotd/td` TL serialization/deserialization (`*tg.UploadGetFileRequest` / `*tg.UploadFile`).

---

## 3. Exact Reproduction Commands

```bash
cd /Volumes/Remi/tdl

# 1. Verify mock downloader & HTTP range pipeline byte-level correctness
go test -v ./benches/go_baseline -run TestBenchSanity

# 2. Run the full reproducible Go baseline benchmark suite (Synthetic + Fault-Injection)
./benches/go_baseline/run_baseline.sh

# Optional: filter a subset or export JSON
./benches/go_baseline/run_baseline.sh --filter "S5|F3" --json-out /path/to/results.json
```

---

## 4. Tier 1: Synthetic Local Tier (S1–S13)

| Scenario | Runs | Median (ms) | P95 (ms) | Stddev (ms) | Throughput (MiB/s or ops/s) | CPU Median (s) | Peak RSS Median (MiB) | Go B/op | Go allocs/op |
|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| `S1_cli_version_warm` | 9 | 13.42 | 13.85 | 0.26 | 74.5 ops/s | 0.000 | 24.89 | - | - |
| `S2_cli_help_cold` | 7 | 14.06 | 14.42 | 0.18 | 71.1 ops/s | 0.000 | 24.92 | - | - |
| `S3_cli_help_warm` | 9 | 13.51 | 14.05 | 0.34 | 74.0 ops/s | 0.000 | 25.02 | - | - |
| `S3b_cli_dl_help_warm` | 9 | 13.88 | 14.51 | 0.35 | 72.0 ops/s | 0.000 | 25.12 | - | - |
| `S4_dl_1mib` | 7 | 0.82 | 1.06 | 0.14 | 1212.20 MiB/s | 0.810 | 29.25 | 2111449 | 99 |
| `S5_dl_50x64kib` | 7 | 5039.18 | 5040.30 | 2.55 | 0.62 MiB/s | 0.030 | 23.94 | 7207144 | 3898 |
| `S6_dl_64mib` | 7 | 20.89 | 23.28 | 1.50 | 3064.15 MiB/s | 0.060 | 159.66 | 134775920 | 833 |
| `S7_dl_100mib_plus_tail` | 7 | 236.65 | 244.93 | 5.00 | 424.68 MiB/s | 0.100 | 244.22 | 211641376 | 1273 |
| `S8a_serve_http_full_16mib` | 7 | 8.54 | 9.35 | 0.72 | 1874.06 MiB/s | 0.020 | 55.77 | 34418920 | 511 |
| `S8b_serve_http_range_16x256kib` | 7 | 5.89 | 6.17 | 0.21 | 678.66 MiB/s | 0.020 | 55.34 | 25514048 | 1854 |
| `S9a_kv_bolt_200ops` | 7 | 1416.26 | 1669.17 | 131.54 | 0.14 MiB/s | 0.060 | 24.16 | 4961400 | 12101 |
| `S9b_kv_file_200ops` | 7 | 86.71 | 101.28 | 8.07 | 2.25 MiB/s | 0.110 | 26.28 | 107551560 | 152227 |
| `S9c_kv_legacy_200ops` | 7 | 1524.95 | 1648.61 | 68.71 | 0.13 MiB/s | 0.060 | 24.03 | 4950568 | 12099 |
| `S10a_tmessage_parse_2000` | 7 | 8.83 | 10.69 | 1.47 | 226462.3 ops/s | 0.790 | 28.81 | 9702470 | 164155 |
| `S10b_tmessage_parse_10000` | 7 | 48.11 | 55.41 | 3.89 | 207850.0 ops/s | 1.390 | 39.61 | 48304790 | 816153 |
| `S11_texpr_eval_10000` | 7 | 4.49 | 5.32 | 0.53 | 2228331.8 ops/s | 0.390 | 45.73 | 970539 | 10002 |
| `S12_tplfunc_render_1000` | 7 | 2.49 | 2.80 | 0.16 | 401492.4 ops/s | 0.650 | 26.42 | 956453 | 31004 |
| `S13_chat_export_encode_5000` | 7 | 5.29 | 5.51 | 0.17 | 945342.6 ops/s | 0.630 | 36.42 | 2723646 | 35016 |

Notes:
- For `cli_*` scenarios, `/usr/bin/time -l` reports `0.000s` CPU at 10ms granularity for ~13ms runs (`subproc_wall_ms` via `time.perf_counter()` captures sub-millisecond wall time).
- `S8b_serve_http_range_16x256kib` uses tail-aligned 256 KiB ranges (`bytes=16515072-16777215`) because `gotd/contrib/http_io.Handler` streams via `partio.StreamAt` until EOF without truncating to `Range.End`, causing closed-end mid-file ranges to exceed `Content-Length`.

---

## 5. Tier 2: Simulated Fault-Injection Tier (F1–F4)

| Scenario | Runs | Median (ms) | P95 (ms) | Stddev (ms) | Throughput (MiB/s or ops/s) | CPU Median (s) | Peak RSS Median (MiB) | Go B/op | Go allocs/op |
|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| `F1_downloader_error_swallow` | 7 | 5.61 | 5.95 | 0.41 | 1782.88 MiB/s* | 0.000 | 29.47 | 19025520 | 942 |
| `F2a_slow_stalled_chunks_threads1` | 7 | 767.30 | 770.01 | 1.77 | 10.43 MiB/s | 0.020 | 37.92 | 16855016 | 220 |
| `F2b_slow_stalled_chunks_threads4` | 7 | 308.88 | 311.86 | 2.04 | 25.90 MiB/s | 0.020 | 39.09 | 16869224 | 267 |
| `F3a_small_file_200ms_stall_limit1` | 7 | 4027.67 | 4029.70 | 1.59 | 0.31 MiB/s | 0.010 | 23.28 | 2886272 | 1568 |
| `F3b_small_file_200ms_stall_limit2` | 7 | 2015.64 | 2025.99 | 5.37 | 0.62 MiB/s | 0.010 | 23.39 | 2891536 | 1583 |
| `F3c_small_file_200ms_stall_limit8` | 7 | 608.63 | 612.52 | 2.36 | 2.05 MiB/s | 0.020 | 24.08 | 2918304 | 1651 |
| `F4a_kv_file_rewrite_50keys` | 7 | 0.12 | 0.16 | 0.01 | 8010.6 ops/s | 0.330 | 26.53 | 125650 | 183 |
| `F4b_kv_file_rewrite_250keys` | 7 | 1.30 | 1.76 | 0.54 | 767.4 ops/s | 1.030 | 27.34 | 771964 | 797 |
| `F4c_kv_file_rewrite_500keys` | 7 | 2.57 | 2.95 | 0.28 | 389.3 ops/s | 1.840 | 29.84 | 1713504 | 1559 |
| `F4d_kv_file_concurrent8` | 7 | 1.77 | 2.31 | 0.32 | 4518.4 ops/s | 0.520 | 25.03 | 46592 | 271 |
| `F4e_kv_bolt_concurrent8` | 7 | 65.13 | 68.07 | 5.05 | 122.8 ops/s | 0.060 | 22.11 | 173788 | 363 |

*\*`F1_downloader_error_swallow`: `10 x 1 MiB` where file #3 fails on chunk #1 (`tgerr 500 INTERNAL`). `Downloader.Download()` logs and swallows the non-cancel error, returning `nil` (silent partial failure: 9 MiB downloaded, 1 MiB incomplete, exit 0).*

---

## 6. Tier 3: Live Network Tier

**Status:** `Not Run / Blocked (no live Telegram credentials)`

No Telegram `API_ID`, `API_HASH`, or authenticated test account session is available in this environment. When authorized credentials are supplied, run the isolated live baseline commands from a built `tdl` binary:

```bash
# 1. Authenticate in an isolated benchmark namespace
./tdl -n bench_live login -T qr

# 2. Download baseline (cold, isolated directory, progress ps disabled)
/usr/bin/time -l ./tdl -n bench_live dl -u "<MESSAGE_URL>" -d ./tdl_live_bench --restart --disable-progress-ps

# 3. Chat export baseline
/usr/bin/time -l ./tdl -n bench_live chat export -c "<CHAT_ID>" -T last -i 1000 -o ./tdl_live_export.json
```

---

## 7. Key Baseline Bottleneck & Defect Observations

1. **Artificial 200 ms Small-File / Tail-Chunk Stall (`core/downloader/progress.go:49-51`)**:
   Every write smaller than `MaxPartSize` (`1 MiB`) triggers an unconditional `time.Sleep(200 * time.Millisecond)`.
   - `S5_dl_50x64kib` (`3.125 MiB` across 50 files at `Limit=2`) takes **5,039.18 ms** (`0.62 MiB/s`), matching `(50 / 2) * 200 ms = 5,000 ms`.
   - `F3a/F3b/F3c` (`20 x 64 KiB`) confirm the exact `ceil(N / limit) * 200 ms` floor: **4,027.67 ms** (`Limit=1`), **2,015.64 ms** (`Limit=2`), **608.63 ms** (`Limit=8`).
   - `S7_dl_100mib_plus_tail` (`100 MiB + 512 KiB`) drops from `3,064.15 MiB/s` (`S6_dl_64mib`, exact 1 MiB multiple) to `424.68 MiB/s` (`236.65 ms`) because its single 512 KiB tail chunk hits the 200 ms sleep.
2. **2x Payload Heap Allocation in `core/downloader` + `gotd/td`**:
   `S6_dl_64mib` allocates **134.8 MB** (`134,775,920 B/op`, Peak RSS **159.66 MiB**) and `S7_dl_100mib_plus_tail` allocates **211.6 MB** (`211,641,376 B/op`, Peak RSS **244.22 MiB**) due to intermediate TL buffer + slice allocations per 1 MiB chunk.
3. **Silent Partial Failure in `core/downloader/downloader.go:47-62`**:
   In `F1_downloader_error_swallow`, `Downloader.Download()` swallows non-`context.Canceled` errors and passes `rerr == nil` to `OnDone`, returning `nil` while leaving incomplete `.tmp` files to be renamed to final paths by `app/dl/progress.go:78-80`.
4. **KV Store Trade-off (`pkg/kv/bolt.go` vs `pkg/kv/file.go`)**:
   - `DriverBolt` (`S9a`: **1,416.26 ms** for 200 `Set` + 200 `Get`) incurs per-key fsync transaction latency (`122.8 ops/s` under 8-goroutine concurrency in `F4e`).
   - `DriverFile` (`S9b`: **86.71 ms**, **107.55 MiB** allocated for 200 ops) re-reads, JSON-unmarshals, JSON-marshals, and truncates the entire store on every `Set` (`0.12 ms -> 1.30 ms -> 2.57 ms` and `125 KB -> 772 KB -> 1.71 MB` per `Set` from 50 to 500 keys in `F4a–F4c`), while silently dropping concurrent updates (`F4d`, verified in `pkg/kv/file_test.go`).
5. **Bounded `F2` Concurrency Scaling**:
   With 50 ms per-chunk latency and 150 ms stalls every 4th chunk on an 8 MiB file, `Threads=4` (`F2b`: **308.88 ms**, `25.90 MiB/s`) improves `2.48x` over `Threads=1` (`F2a`: **767.30 ms**, `10.43 MiB/s`), leaving headroom for adaptive multi-connection DC lanes and chunk pipelining in TDL Next.
