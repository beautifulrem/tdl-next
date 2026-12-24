# Benchmarks

**English** · [简体中文](zh/benchmarks.md)

Reproducible throughput, latency, CPU, and memory benchmarks for **tdl-next** (`tdln`), executed entirely offline against local loopback mocks (`tdl-testkit`).

> [!NOTE]
> `benches/rust_baseline` (`tdl-bench`) is an excluded standalone Cargo workspace (`exclude = ["benches/rust_baseline"]` in root `Cargo.toml`) so normal builds of `tdln` never compile benchmark dependencies.

## Methodology

- **Process isolation** — [`run_benchmarks.py`](../benches/rust_baseline/run_benchmarks.py) uses a fresh subprocess and isolated `HOME` and `TMPDIR` for each run. Wall times cover one full iteration. CPU time per operation divides the iteration cost by its operation count. CPU per GiB uses the full payload transferred in that iteration.
- **Byte counts** — For message parsing (S10) and SQLite upserts (F4), the table shows operations per second. The JSON report also gives MiB/s. Both the byte rate and CPU/GiB use the measured input file size or total value bytes written per iteration.
- **Resource measurements** — BSD `time -l` on macOS and GNU `time -v` on Linux report peak RSS per subprocess. The Python `resource` fallback measures CPU time only. Summaries exclude missing measurements. A metric with no samples appears as `null` in JSON and `-` in text reports.
- **Correctness gate:** Before timing begins, `tdl-bench --sanity` verifies end-to-end SHA-256 digests, HTTP `206` byte-range responses, SQLite WAL bitmap persistence, streaming export parsing, safe template rendering, and encrypted MTProto 2.0 loopback framing.
- **CLI startup check** — With [`hyperfine`](https://github.com/sharkdp/hyperfine) installed, only selected warm CLI scenarios get a second measurement. The Python runner measures cold startup in a fresh home directory for every run. The F1 partial-failure scenario reports throughput for the 9 MiB completed out of 10 MiB attempted.
- **TUI frame times** — The report pools individual frames across measured runs, excluding warmup. The default seven runs contribute 1,400 frames. The event count also covers all measured runs. The render burst rotates through Transfers, Queue, History and Network with 100 active tasks and 100 completed entries. Historical results below predate the populated Queue and History views.

## Running the suite

Requires Rust 1.96+ (`--release`: `lto = "thin"`, `strip = "symbols"`, `codegen-units = 1`) and Python 3.13+ on macOS or Linux:

```sh
# 1. Build release binaries and run the integrity sanity gate
cargo build --release --locked --target-dir target --bin tdln
cargo build --release --locked --manifest-path benches/rust_baseline/Cargo.toml --target-dir target --bin tdl-bench
./target/release/tdl-bench --sanity

# 2. Run the full suite and write JSON + Markdown reports
./benches/rust_baseline/run_benchmarks.sh --skip-build \
  --json-out ./tdln_bench_results.json \
  --md-out ./tdln_bench_summary.md
```

Filter subsets when iterating on a specific subsystem:

| Option | Purpose |
|---|---|
| `--filter <REGEX>` | Run only scenarios matching `<REGEX>` (for example `--filter 'dl_4gib\|sqlite_wal'`). |
| `--no-hyperfine` | Skip the optional `hyperfine` CLI startup cross-check. |
| `--skip-build` | Reuse existing binaries under `target/release/`. |
| `--rust-iters-override ID=N` | Override iteration count for quick local profiling. |

## Representative results (Apple M4, 24 GiB RAM, loopback)

### Comparison with archived Go `tdl` (`Go` branch @ `77cb441be6`)

| Workload | `tdln` Median | Legacy Go `tdl` | Wall Δ | `tdln` Peak RSS | Go Peak RSS |
|---|---:|---:|---:|---:|---:|
| Warm CLI `--help` / `version` (`hyperfine`) | 4.6–12.0 ms | 19.7–34.6 ms | -65% to -77% | 8.9 MiB | 25.0 MiB |
| 50 × 64 KiB small-file batch | 309.5 ms | 5,057.7 ms | -93.9% | 13.9 MiB | 23.7 MiB |
| 100 MiB + 512 KiB multi-lane download | 89.0 ms | 247.1 ms | -64.0% | 120.0 MiB | 244.3 MiB |
| 200 state & progress writes (SQLite WAL vs Bolt) | 26.2 ms | 1,636.1 ms | -98.4% | 10.4 MiB | 26.0 MiB |
| 500-key metadata upserts (historical, repeated identical value) | 0.01 ms | 1.52 ms | — | 10.4 MiB | 28.9 MiB |
| 10,000 exported messages JSON parse | 17.1 ms | 35.8 ms | -52.3% | 8.0 MiB | 39.7 MiB |
| 5,000 messages chat export JSON encode | 2.5 ms | 6.1 ms | -59.6% | 10.7 MiB | 36.2 MiB |
| 1,000 safe filename template renders | 1.5 ms | 2.6 ms | -42.5% | 9.5 MiB | 26.7 MiB |

The historical 500-key run inserted one additional key and then repeated the same value and timestamp. SQLite could skip those writes. Current F4a–c runs alternate two different 512-byte values on a key that is already in the initial set of 50, 250 or 500 keys. The historical times do not measure the cost of this workload.

The README chart shows four of these rows. It is drawn with [x-cmd draw](https://github.com/x-cmd/draw), and each `docs/assets/img/benchmark*.svg` keeps its data and settings in `<metadata>`. Redraw all four files when these numbers change.

### Extended transfer, proxy, fault-recovery & TUI workloads

| Workload | Median | P95 | Throughput | CPU / GiB | Peak RSS |
|---|---:|---:|---:|---:|---:|
| 4 GiB download (`8,192 × 512 KiB`, first and last 4 KiB sampled) | 3,056.2 ms | 4,000.7 ms | 1,340.2 MiB/s | 0.67 s | 23.5 MiB |
| 1 GiB download (`BoundedDiskWriter` + SHA-256) | 1,778.6 ms | 2,514.1 ms | 575.7 MiB/s | 1.66 s | 16.2 MiB |
| 1 GiB upload (positional reads + `saveBigFilePart`, before kernel digest checks) | 55.5 ms | 61.6 ms | 18,466.1 MiB/s | 0.41 s | 15.9 MiB |
| 64 MiB encrypted MTProto 2.0 loopback | 155.9 ms | 189.2 ms | 410.7 MiB/s | 7.04 s | 93.2 MiB |
| Multi-DC concurrent download (`DC1` + `DC2 media_only`) | 85.5 ms | 103.0 ms | 374.1 MiB/s | 7.04 s | 69.4 MiB |
| 30 mixed files (`32 KiB` to `64 MiB`) | 245.3 ms | 254.1 ms | 655.8 MiB/s | 0.70 s | 22.2 MiB |
| 16 MiB over SOCKS5 / HTTP `CONNECT` / HTTPS TLS proxy | 80.3–95.3 ms | 88.8–349.3 ms | 167.9–199.3 MiB/s | 10.2–19.8 s | 45.3–53.7 MiB |
| 16 MiB CDN AES-256-CTR + `FileHash` + `reuploadCdnFile` | 152.5 ms | 155.6 ms | 104.9 MiB/s | 12.16 s | 42.3 MiB |
| SQLite WAL resume (4.5 MiB reused, historical whole-file rate) | 36.9 ms | 42.2 ms | 434.2 MiB/s | 5.76 s | 43.9 MiB |
| `tdln dl --serve` `16 × 256 KiB` HTTP `206` Range reads | 24.6 ms | 25.9 ms | 163.0 MiB/s | 33.28 s | 48.4 MiB |
| TUI 100-task render burst (last run only, `0.15 ms` median / `0.37 ms` p95 frame) | 190.7 ms | 219.5 ms | 53,494 ops/s | — | 13.9 MiB |

The historical resume row used the full 16 MiB file size. The current benchmark requests cancellation at 25% and times reopening the engine, reconciling state and fetching the remaining bytes. Throughput and CPU/GiB use the bytes fetched during resume. CPU time includes the entire subprocess. The report shows the median reused bytes across measured runs.

## Key architectural optimizations

- **Positional disk I/O & zero-copy upload buffers:** On Unix, `BoundedDiskWriter` uses `write_all_at` without seek locks. Uploads use `disk::read_part_at_file` with a shared file handle and positional reads on Unix and Windows. The first attempt moves each 512 KiB buffer without cloning.
- **Batched SQLite WAL & cached statements:** `StorageHandle` caches prepared SQL statements, coalesces chunk-bitmap updates in memory between WAL flushes, caches sidecar permission checks, and batches multi-task resume lookups.
- **Pooled CDN sessions & hash cache:** `CdnClient` pools encrypted CDN connections per `(dc_id, addr, proxy)`, decrypts AES-256-CTR in place, and caches `FileHash` ranges across 512 KiB chunks.
- **Linear-time CJK/emoji truncation & event coalescing:** `tdl-core::text` accumulates grapheme widths in a single pass and `tdl-tui` drains batched worker updates per frame, keeping 100-task redraws well within a 16.67 ms (60 fps) budget.

## See also

- [Architecture](architecture.md) · [ADR 0001: protocol backend](adr/0001-protocol-backend.md) · [Testing](testing.md)
