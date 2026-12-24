# Benchmarks

**English** · [简体中文](zh/benchmarks.md)

How fast `tdln` is, how that was measured, and how to repeat it.

> [!IMPORTANT]
> All tests run on one computer against local mock servers. They measure the work of the program, not the speed of Telegram or of your connection. With a real account, [Telegram's limits](troubleshooting.md#downloads-are-slow-or-keep-pausing) usually decide.

## Compared with Go `tdl`

Apple M4 with 24 GiB of memory. Go `tdl` is commit `77cb441be6` of the `Go` branch. Times are medians.

| Task | `tdln` | Go `tdl` | Change in time | Memory of `tdln` | Memory of Go `tdl` |
|---|---:|---:|---:|---:|---:|
| Start and print `--help` or `version` | 4.6–12.0 ms | 19.7–34.6 ms | −65% to −77% | 8.9 MiB | 25.0 MiB |
| Download 50 files of 64 KiB | 309.5 ms | 5,057.7 ms | −93.9% | 13.9 MiB | 23.7 MiB |
| Download 100 MiB in 512 KiB chunks | 89.0 ms | 247.1 ms | −64.0% | 120.0 MiB | 244.3 MiB |
| Save state and progress 200 times | 26.2 ms | 1,636.1 ms | −98.4% | 10.4 MiB | 26.0 MiB |
| Write 500 metadata keys ¹ | 0.01 ms | 1.52 ms | — | 10.4 MiB | 28.9 MiB |
| Read 10,000 exported messages | 17.1 ms | 35.8 ms | −52.3% | 8.0 MiB | 39.7 MiB |
| Write an export of 5,000 messages | 2.5 ms | 6.1 ms | −59.6% | 10.7 MiB | 36.2 MiB |
| Create 1,000 file names from a template | 1.5 ms | 2.6 ms | −42.5% | 9.5 MiB | 26.7 MiB |

¹ Not a fair comparison. This older test wrote the same value again and again, and SQLite can skip such writes. The current test alternates between two values and has not been compared with Go `tdl`.

The largest differences have simple causes. Go `tdl` pauses for 200 ms at the end of nearly every file, so that its progress display can catch up, and it syncs its database to disk on every write. `tdln` does neither.

## More results for `tdln`

| Task | Median | 95th percentile | Throughput | CPU per GiB | Memory |
|---|---:|---:|---:|---:|---:|
| Download 4 GiB, with samples checked | 3,056.2 ms | 4,000.7 ms | 1,340.2 MiB/s | 0.67 s | 23.5 MiB |
| Download 1 GiB to disk, with SHA-256 | 1,778.6 ms | 2,514.1 ms | 575.7 MiB/s | 1.66 s | 16.2 MiB |
| Upload 1 GiB ² | 55.5 ms | 61.6 ms | 18,466.1 MiB/s | 0.41 s | 15.9 MiB |
| 64 MiB over encrypted MTProto | 155.9 ms | 189.2 ms | 410.7 MiB/s | 7.04 s | 93.2 MiB |
| Download from two data centers at once | 85.5 ms | 103.0 ms | 374.1 MiB/s | 7.04 s | 69.4 MiB |
| 30 files from 32 KiB to 64 MiB | 245.3 ms | 254.1 ms | 655.8 MiB/s | 0.70 s | 22.2 MiB |
| 16 MiB through a SOCKS5, HTTP, or HTTPS proxy | 80.3–95.3 ms | 88.8–349.3 ms | 167.9–199.3 MiB/s | 10.2–19.8 s | 45.3–53.7 MiB |
| 16 MiB from the CDN, decrypted and verified | 152.5 ms | 155.6 ms | 104.9 MiB/s | 12.16 s | 42.3 MiB |
| Resume a 16 MiB download with 4.5 MiB done ³ | 36.9 ms | 42.2 ms | 434.2 MiB/s | 5.76 s | 43.9 MiB |
| 16 range requests of 256 KiB to `dl --serve` | 24.6 ms | 25.9 ms | 163.0 MiB/s | 33.28 s | 48.4 MiB |
| Draw the TUI with 100 tasks ⁴ | 190.7 ms | 219.5 ms | 53,494 events/s | — | 13.9 MiB |

² Measured before uploads computed a digest of their parts. Current versions do more work here.<br>
³ This older test divided the full 16 MiB by the time. The current test counts only the bytes fetched after the interruption.<br>
⁴ A single frame took 0.15 ms (median) and 0.37 ms (95th percentile). At 60 frames per second, 16.67 ms are available. The Queue and History views were still empty in this test.

## Run them yourself

You need macOS or Linux, Rust 1.96 or newer, and Python 3.13 or newer.

1. Build the binaries and run the self-check:

   ```sh
   cargo build --release --locked --target-dir target --bin tdln
   cargo build --release --locked --manifest-path benches/rust_baseline/Cargo.toml --target-dir target --bin tdl-bench
   ./target/release/tdl-bench --sanity
   ```

2. Run the benchmarks and write the reports:

   ```sh
   ./benches/rust_baseline/run_benchmarks.sh --skip-build \
     --json-out ./tdln_bench_results.json \
     --md-out ./tdln_bench_summary.md
   ```

| Option | Description |
|---|---|
| `--filter <REGEX>` | Run only matching tests, such as `'dl_4gib\|sqlite_wal'`. |
| `--rust-iters-override <ID>=<N>` | Change the number of iterations of one test. |
| `--no-hyperfine` | Skip the second measurement of the startup time. |
| `--skip-build` | Use the binaries in `target/release`. |

## Method

- **Correctness first.** `--sanity` checks file digests, range responses, saved progress, export parsing, templates, and the encrypted connection before anything is timed.
- **Separate processes.** Each run is a new process with its own empty `HOME` and `TMPDIR`.
- **Time.** Wall time covers one full iteration. CPU time per operation is the cost of the iteration divided by its number of operations.
- **Throughput.** Rates use the bytes that were really transferred or written. For reading exports and for database writes, the summary shows operations per second, and the JSON report also has MiB/s. The test with a planned failure counts the 9 MiB that finish, not the 10 MiB that were requested.
- **Memory.** Peak memory comes from `time -l` on macOS and GNU `time -v` on Linux. If neither is available, only CPU time is measured. Missing values appear as `null` in JSON and `-` in the summary, and are left out of averages.
- **Startup.** Cold starts use a new home directory each time. If [`hyperfine`](https://github.com/sharkdp/hyperfine) is installed, it measures some warm starts a second time.
- **TUI.** Frames of all measured runs are pooled, 1,400 with the default of seven runs. The test rotates through Transfers, Queue, History, and Network, with 100 active and 100 finished tasks.

## The chart in the README

The chart shows four rows of the first table. It is drawn with [x-cmd draw](https://github.com/x-cmd/draw). Every `docs/assets/img/benchmark*.svg` file contains its data and settings in `<metadata>`. If the numbers change, draw all four files again.
