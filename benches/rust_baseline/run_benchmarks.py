#!/usr/bin/env python3
"""Reproducible cross-platform Rust benchmark suite for TDL Next.

Runs:
  - Synthetic & Fault-Injection Scenarios (S1-S13, F1-F4)
  - Extended Matrix (R5-1..R5-7: 1 MiB-4 GiB, small-file bursts, mixed sizes,
    multi-DC/multi-ns, SOCKS5/HTTP/HTTPS proxies, fault injection, and TUI render load).

Every scenario executes in an isolated subprocess with clean temporary `HOME` and
`TMPDIR`, cross-platform resource timing (BSD `time -l` on macOS, GNU `time -v`
on Linux, or Python `resource` fallback), and mandatory `--sanity` SHA-256
verification prior to timing.
"""

from __future__ import annotations

import argparse
import json
import math
import os
import platform
import re
import resource
import shutil
import statistics
import subprocess
import sys
import tempfile
import time
from dataclasses import asdict, dataclass
from pathlib import Path
from typing import Any

TIME_BSD_REAL_USER_SYS_RE = re.compile(
    r"^\s*([0-9.]+)\s+real\s+([0-9.]+)\s+user\s+([0-9.]+)\s+sys\s*$",
    re.MULTILINE,
)
TIME_BSD_MAX_RSS_RE = re.compile(
    r"^\s*(\d+)\s+maximum resident set size\s*$", re.MULTILINE
)
TIME_BSD_FOOTPRINT_RE = re.compile(
    r"^\s*(\d+)\s+peak memory footprint\s*$", re.MULTILINE
)
TIME_BSD_INSTR_RE = re.compile(r"^\s*(\d+)\s+instructions retired\s*$", re.MULTILINE)
TIME_BSD_CYCLES_RE = re.compile(r"^\s*(\d+)\s+cycles elapsed\s*$", re.MULTILINE)

TIME_GNU_USER_RE = re.compile(
    r"^\s*User time \(seconds\):\s*([0-9.]+)\s*$", re.MULTILINE
)
TIME_GNU_SYS_RE = re.compile(
    r"^\s*System time \(seconds\):\s*([0-9.]+)\s*$", re.MULTILINE
)
TIME_GNU_MAX_RSS_KIB_RE = re.compile(
    r"^\s*Maximum resident set size \(kbytes\):\s*(\d+)\s*$", re.MULTILINE
)


@dataclass
class BenchSpec:
    id: str
    tier: str  # "synthetic" | "fault" | "r5"
    kind: str  # "cli_cold" | "cli_warm" | "rust_bench"
    rust_target: str
    iters: int = 1
    warmup: int = 1
    runs: int = 7
    payload_bytes: int = 0
    ops_per_iter: int = 1
    description: str = ""


SCENARIOS: list[BenchSpec] = [
    # --- CLI Startup (S1-S3b) ---
    BenchSpec(
        id="S1_cli_version_warm",
        tier="synthetic",
        kind="cli_warm",
        rust_target="version",
        warmup=2,
        runs=9,
        description="`tdln version` with pre-warmed isolated temp HOME",
    ),
    BenchSpec(
        id="S2_cli_help_cold",
        tier="synthetic",
        kind="cli_cold",
        rust_target="--help",
        warmup=1,
        runs=7,
        description="`tdln --help` with fresh empty temp HOME per run",
    ),
    BenchSpec(
        id="S3_cli_help_warm",
        tier="synthetic",
        kind="cli_warm",
        rust_target="--help",
        warmup=2,
        runs=9,
        description="`tdln --help` with pre-warmed isolated temp HOME",
    ),
    BenchSpec(
        id="S3b_cli_dl_help_warm",
        tier="synthetic",
        kind="cli_warm",
        rust_target="dl --help",
        warmup=2,
        runs=9,
        description="`tdln dl --help` with pre-warmed isolated temp HOME",
    ),
    # --- Synthetic Local Tier (S4-S13) ---
    BenchSpec(
        id="S4_dl_1mib",
        tier="synthetic",
        kind="rust_bench",
        rust_target="S4_dl_1mib",
        iters=200,
        warmup=2,
        runs=7,
        payload_bytes=1 << 20,
        description="1 x 1 MiB download (threads=4, limit=2)",
    ),
    BenchSpec(
        id="S5_dl_50x64kib",
        tier="synthetic",
        kind="rust_bench",
        rust_target="S5_dl_50x64kib",
        iters=1,
        warmup=1,
        runs=7,
        payload_bytes=50 * 64 * 1024,
        ops_per_iter=50,
        description="50 x 64 KiB (<1 MiB) files (threads=4, limit=2)",
    ),
    BenchSpec(
        id="S6_dl_64mib",
        tier="synthetic",
        kind="rust_bench",
        rust_target="S6_dl_64mib",
        iters=1,
        warmup=1,
        runs=7,
        payload_bytes=64 << 20,
        description="1 x 64 MiB download (threads=4, limit=2)",
    ),
    BenchSpec(
        id="S7_dl_100mib_plus_tail",
        tier="synthetic",
        kind="rust_bench",
        rust_target="S7_dl_100mib_plus_tail",
        iters=1,
        warmup=1,
        runs=7,
        payload_bytes=(100 << 20) + (512 << 10),
        description="1 x (100 MiB + 512 KiB) download (threads=8, limit=2)",
    ),
    BenchSpec(
        id="S8a_serve_http_full_16mib",
        tier="synthetic",
        kind="rust_bench",
        rust_target="S8a_serve_http_full_16mib",
        iters=1,
        warmup=1,
        runs=7,
        payload_bytes=16 << 20,
        description="HTTP serve full 16 MiB GET (200 OK)",
    ),
    BenchSpec(
        id="S8b_serve_http_range_16x256kib",
        tier="synthetic",
        kind="rust_bench",
        rust_target="S8b_serve_http_range_16x256kib",
        iters=1,
        warmup=1,
        runs=7,
        payload_bytes=16 * 256 * 1024,
        ops_per_iter=16,
        description="HTTP serve 16 x 256 KiB Range GETs (206)",
    ),
    BenchSpec(
        id="S9_sqlite_wal_200ops",
        tier="synthetic",
        kind="rust_bench",
        rust_target="S9_sqlite_wal_200ops",
        iters=1,
        warmup=1,
        runs=7,
        payload_bytes=200 * 512 * 2,
        ops_per_iter=400,
        description="StorageHandle SQLite WAL: 200 Set + 200 Get (512 B)",
    ),
    BenchSpec(
        id="S10a_tmessage_parse_2000",
        tier="synthetic",
        kind="rust_bench",
        rust_target="S10a_tmessage_parse_2000",
        iters=50,
        warmup=1,
        runs=7,
        ops_per_iter=2000,
        description="ExportStreamParser on 2,000-msg result.json",
    ),
    BenchSpec(
        id="S10b_tmessage_parse_10000",
        tier="synthetic",
        kind="rust_bench",
        rust_target="S10b_tmessage_parse_10000",
        iters=20,
        warmup=1,
        runs=7,
        ops_per_iter=10000,
        description="ExportStreamParser on 10,000-msg result.json",
    ),
    BenchSpec(
        id="S12_tplfunc_render_1000",
        tier="synthetic",
        kind="rust_bench",
        rust_target="S12_tplfunc_render_1000",
        iters=200,
        warmup=2,
        runs=7,
        ops_per_iter=1000,
        description="TemplateRenderer + filenamify across 1,000 ASCII+CJK filenames",
    ),
    BenchSpec(
        id="S13_chat_export_encode_5000",
        tier="synthetic",
        kind="rust_bench",
        rust_target="S13_chat_export_encode_5000",
        iters=100,
        warmup=1,
        runs=7,
        ops_per_iter=5000,
        description="Chat export encoding 5,000 messages to JSON file",
    ),
    # --- Fault-Injection Tier (F1-F4) ---
    BenchSpec(
        id="F1_downloader_error_swallow",
        tier="fault",
        kind="rust_bench",
        rust_target="F1_downloader_error_swallow",
        iters=1,
        warmup=1,
        runs=7,
        payload_bytes=10 << 20,
        ops_per_iter=10,
        description="10 x 1 MiB where file #3 fails offset 0 (error propagated)",
    ),
    BenchSpec(
        id="F2a_slow_stalled_chunks_threads1",
        tier="fault",
        kind="rust_bench",
        rust_target="F2a_slow_stalled_chunks_threads1",
        iters=1,
        warmup=1,
        runs=7,
        payload_bytes=8 << 20,
        description="8 MiB with 50ms/chunk + 150ms stall every 4th chunk (threads=1)",
    ),
    BenchSpec(
        id="F2b_slow_stalled_chunks_threads4",
        tier="fault",
        kind="rust_bench",
        rust_target="F2b_slow_stalled_chunks_threads4",
        iters=1,
        warmup=1,
        runs=7,
        payload_bytes=8 << 20,
        description="8 MiB with 50ms/chunk + 150ms stall every 4th chunk (threads=4)",
    ),
    BenchSpec(
        id="F3a_small_file_200ms_stall_limit1",
        tier="fault",
        kind="rust_bench",
        rust_target="F3a_small_file_200ms_stall_limit1",
        iters=1,
        warmup=1,
        runs=7,
        payload_bytes=20 * 64 * 1024,
        ops_per_iter=20,
        description="20 x 64 KiB (<1 MiB) files at limit=1 (zero artificial stall)",
    ),
    BenchSpec(
        id="F3b_small_file_200ms_stall_limit2",
        tier="fault",
        kind="rust_bench",
        rust_target="F3b_small_file_200ms_stall_limit2",
        iters=1,
        warmup=1,
        runs=7,
        payload_bytes=20 * 64 * 1024,
        ops_per_iter=20,
        description="20 x 64 KiB (<1 MiB) files at limit=2",
    ),
    BenchSpec(
        id="F3c_small_file_200ms_stall_limit8",
        tier="fault",
        kind="rust_bench",
        rust_target="F3c_small_file_200ms_stall_limit8",
        iters=1,
        warmup=1,
        runs=7,
        payload_bytes=20 * 64 * 1024,
        ops_per_iter=20,
        description="20 x 64 KiB (<1 MiB) files at limit=8",
    ),
    BenchSpec(
        id="F4a_kv_file_rewrite_50keys",
        tier="fault",
        kind="rust_bench",
        rust_target="F4a_kv_file_rewrite_50keys",
        iters=1000,
        warmup=1,
        runs=7,
        description="SQLite WAL upsert latency at 50 existing keys",
    ),
    BenchSpec(
        id="F4b_kv_file_rewrite_250keys",
        tier="fault",
        kind="rust_bench",
        rust_target="F4b_kv_file_rewrite_250keys",
        iters=200,
        warmup=1,
        runs=7,
        description="SQLite WAL upsert latency at 250 existing keys",
    ),
    BenchSpec(
        id="F4c_kv_file_rewrite_500keys",
        tier="fault",
        kind="rust_bench",
        rust_target="F4c_kv_file_rewrite_500keys",
        iters=100,
        warmup=1,
        runs=7,
        description="SQLite WAL upsert latency at 500 existing keys",
    ),
    BenchSpec(
        id="F4d_kv_concurrent8",
        tier="fault",
        kind="rust_bench",
        rust_target="F4d_kv_concurrent8",
        iters=100,
        warmup=1,
        runs=7,
        ops_per_iter=8,
        description="8-task concurrent StorageHandle Set (zero lost updates)",
    ),
    # --- Extended Matrix (R5) ---
    BenchSpec(
        id="S8b_mid_range_16x256kib",
        tier="r5",
        kind="rust_bench",
        rust_target="S8b_mid_range_16x256kib",
        iters=1,
        warmup=1,
        runs=7,
        payload_bytes=16 * 256 * 1024,
        ops_per_iter=16,
        description="tdl-serve 16 x 256 KiB mid-file closed-end Range GETs (206)",
    ),
    BenchSpec(
        id="S9_sqlite_bitmap_200ops",
        tier="r5",
        kind="rust_bench",
        rust_target="S9_sqlite_bitmap_200ops",
        iters=1,
        warmup=1,
        runs=7,
        payload_bytes=200 * 512 * 1024,
        ops_per_iter=200,
        description="StorageHandle 200x mark_chunk_done + flush + get_resume_bitmap",
    ),
    BenchSpec(
        id="R5_1a_mtproto_1mib",
        tier="r5",
        kind="rust_bench",
        rust_target="R5_1a_mtproto_1mib",
        iters=5,
        warmup=1,
        runs=7,
        payload_bytes=1 << 20,
        description="MockTelegramCluster encrypted MTProto 2.0 loopback 1 MiB",
    ),
    BenchSpec(
        id="R5_1a_mtproto_16mib",
        tier="r5",
        kind="rust_bench",
        rust_target="R5_1a_mtproto_16mib",
        iters=1,
        warmup=1,
        runs=7,
        payload_bytes=16 << 20,
        description="MockTelegramCluster encrypted MTProto 2.0 loopback 16 MiB",
    ),
    BenchSpec(
        id="R5_1a_mtproto_64mib",
        tier="r5",
        kind="rust_bench",
        rust_target="R5_1a_mtproto_64mib",
        iters=1,
        warmup=1,
        runs=7,
        payload_bytes=64 << 20,
        description="MockTelegramCluster encrypted MTProto 2.0 loopback 64 MiB",
    ),
    BenchSpec(
        id="R5_1a_mtproto_256mib",
        tier="r5",
        kind="rust_bench",
        rust_target="R5_1a_mtproto_256mib",
        iters=1,
        warmup=1,
        runs=7,
        payload_bytes=256 << 20,
        description="MockTelegramCluster encrypted MTProto 2.0 loopback 256 MiB",
    ),
    BenchSpec(
        id="R5_1b_dl_1gib",
        tier="r5",
        kind="rust_bench",
        rust_target="R5_1b_dl_1gib",
        iters=1,
        warmup=1,
        runs=7,
        payload_bytes=1 << 30,
        description="1 GiB download via TransferKernel + BoundedDiskWriter + SHA-256",
    ),
    BenchSpec(
        id="R5_1b_ul_1gib",
        tier="r5",
        kind="rust_bench",
        rust_target="R5_1b_ul_1gib",
        iters=1,
        warmup=1,
        runs=5,
        payload_bytes=1 << 30,
        description="1 GiB upload via TransferKernel + BoundedDiskReader + saveBigFilePart",
    ),
    BenchSpec(
        id="R5_1c_dl_4gib",
        tier="r5",
        kind="rust_bench",
        rust_target="R5_1c_dl_4gib",
        iters=1,
        warmup=1,
        runs=5,
        payload_bytes=4 * (1 << 30),
        description="4 GiB (8,192 x 512 KiB) download + ChunkBitmap + >u32::MAX boundary",
    ),
    BenchSpec(
        id="R5_2a_small_50x64kib",
        tier="r5",
        kind="rust_bench",
        rust_target="R5_2a_small_50x64kib",
        iters=1,
        warmup=1,
        runs=7,
        payload_bytes=50 * 64 * 1024,
        ops_per_iter=50,
        description="50 x 64 KiB SHA-256 verified batch (limit=2, threads=4)",
    ),
    BenchSpec(
        id="R5_2b_small_100x64kib",
        tier="r5",
        kind="rust_bench",
        rust_target="R5_2b_small_100x64kib",
        iters=1,
        warmup=1,
        runs=7,
        payload_bytes=100 * 64 * 1024,
        ops_per_iter=100,
        description="100 x 64 KiB SHA-256 verified batch (limit=4, threads=4)",
    ),
    BenchSpec(
        id="R5_2c_small_100x128kib",
        tier="r5",
        kind="rust_bench",
        rust_target="R5_2c_small_100x128kib",
        iters=1,
        warmup=1,
        runs=7,
        payload_bytes=100 * 128 * 1024,
        ops_per_iter=100,
        description="100 x 128 KiB SHA-256 verified batch (limit=8, threads=4)",
    ),
    BenchSpec(
        id="R5_3_mixed_sizes",
        tier="r5",
        kind="rust_bench",
        rust_target="R5_3_mixed_sizes",
        iters=1,
        warmup=1,
        runs=7,
        payload_bytes=20 * 32 * 1024 + 8 * (4 << 20) + 2 * ((64 << 20) + (123 << 10)),
        ops_per_iter=30,
        description="Mixed 30 files: 20x32KiB + 8x4MiB + 2x(64MiB+123KiB)",
    ),
    BenchSpec(
        id="R5_4a_multi_dc",
        tier="r5",
        kind="rust_bench",
        rust_target="R5_4a_multi_dc",
        iters=1,
        warmup=1,
        runs=7,
        payload_bytes=2 * (16 << 20),
        ops_per_iter=2,
        description="Multi-DC (DC1 + DC2 media_only) concurrent 2x16 MiB",
    ),
    BenchSpec(
        id="R5_4b_multi_ns",
        tier="r5",
        kind="rust_bench",
        rust_target="R5_4b_multi_ns",
        iters=1,
        warmup=1,
        runs=7,
        payload_bytes=3 * (16 << 20),
        ops_per_iter=3,
        description="Multi-account 3 isolated namespaces concurrent 3x16 MiB",
    ),
    BenchSpec(
        id="R5_5a_proxy_socks5",
        tier="r5",
        kind="rust_bench",
        rust_target="R5_5a_proxy_socks5",
        iters=1,
        warmup=1,
        runs=7,
        payload_bytes=16 << 20,
        description="SOCKS5 proxy (MockSocks5Proxy) 16 MiB encrypted MTProto download",
    ),
    BenchSpec(
        id="R5_5b_proxy_http_connect",
        tier="r5",
        kind="rust_bench",
        rust_target="R5_5b_proxy_http_connect",
        iters=1,
        warmup=1,
        runs=7,
        payload_bytes=16 << 20,
        description="HTTP CONNECT proxy (MockHttpProxy) 16 MiB encrypted MTProto download",
    ),
    BenchSpec(
        id="R5_5c_proxy_https_connect",
        tier="r5",
        kind="rust_bench",
        rust_target="R5_5c_proxy_https_connect",
        iters=1,
        warmup=1,
        runs=7,
        payload_bytes=16 << 20,
        description="HTTPS CONNECT proxy (MockHttpsProxy + TLS verify) 16 MiB download",
    ),
    BenchSpec(
        id="R5_6a_fault_tcp_drop",
        tier="r5",
        kind="rust_bench",
        rust_target="R5_6a_fault_tcp_drop",
        iters=1,
        warmup=1,
        runs=7,
        payload_bytes=16 << 20,
        description="Fault injection: transient TCP drop after 8 getFile requests (16 MiB)",
    ),
    BenchSpec(
        id="R5_6b_fault_flood_wait",
        tier="r5",
        kind="rust_bench",
        rust_target="R5_6b_fault_flood_wait",
        iters=1,
        warmup=1,
        runs=5,
        payload_bytes=16 << 20,
        description="Fault injection: FLOOD_WAIT_1 recovery (16 MiB)",
    ),
    BenchSpec(
        id="R5_6c_fault_file_ref_expired",
        tier="r5",
        kind="rust_bench",
        rust_target="R5_6c_fault_file_ref_expired",
        iters=1,
        warmup=1,
        runs=7,
        payload_bytes=16 << 20,
        description="Fault injection: FILE_REFERENCE_EXPIRED single-flight refresh (16 MiB)",
    ),
    BenchSpec(
        id="R5_6d_fault_cdn_filehash",
        tier="r5",
        kind="rust_bench",
        rust_target="R5_6d_fault_cdn_filehash",
        iters=1,
        warmup=1,
        runs=7,
        payload_bytes=16 << 20,
        description="Fault injection: CDN DC203 AES-256-CTR + FileHash SHA-256 + reupload",
    ),
    BenchSpec(
        id="R5_6e_fault_crash_resume",
        tier="r5",
        kind="rust_bench",
        rust_target="R5_6e_fault_crash_resume",
        iters=1,
        warmup=1,
        runs=7,
        payload_bytes=16 << 20,
        description="Fault injection: ~50% cancel/pause + fresh EngineHandle bitmap resume",
    ),
    BenchSpec(
        id="R5_7_tui_render_burst",
        tier="r5",
        kind="rust_bench",
        rust_target="R5_7_tui_render_burst",
        iters=1,
        warmup=1,
        runs=7,
        ops_per_iter=10200,
        description="TUI load: 100 tasks + 10,000 EngineEvent burst + 200 TestBackend frames",
    ),
]


def percentile(values: list[float], pct: float) -> float:
    if not values:
        return 0.0
    s = sorted(values)
    if len(s) == 1:
        return s[0]
    k = (len(s) - 1) * (pct / 100.0)
    f = math.floor(k)
    c = math.ceil(k)
    if f == c:
        return s[int(k)]
    return s[f] + (k - f) * (s[c] - s[f])


def stats_summary(values: list[float]) -> dict[str, float]:
    if not values:
        return {
            "median": 0.0,
            "p95": 0.0,
            "mean": 0.0,
            "stddev": 0.0,
            "min": 0.0,
            "max": 0.0,
        }
    return {
        "median": statistics.median(values),
        "p95": percentile(values, 95.0),
        "mean": statistics.mean(values),
        "stddev": statistics.stdev(values) if len(values) > 1 else 0.0,
        "min": min(values),
        "max": max(values),
    }


def parse_bsd_time(stderr_text: str) -> dict[str, float] | None:
    m_time = TIME_BSD_REAL_USER_SYS_RE.search(stderr_text)
    m_rss = TIME_BSD_MAX_RSS_RE.search(stderr_text)
    if not m_time or not m_rss:
        return None
    m_fp = TIME_BSD_FOOTPRINT_RE.search(stderr_text)
    m_ins = TIME_BSD_INSTR_RE.search(stderr_text)
    m_cyc = TIME_BSD_CYCLES_RE.search(stderr_text)
    real_s = float(m_time.group(1))
    user_s = float(m_time.group(2))
    sys_s = float(m_time.group(3))
    return {
        "real_s": real_s,
        "cpu_user_s": user_s,
        "cpu_sys_s": sys_s,
        "cpu_total_s": user_s + sys_s,
        "peak_rss_mib": int(m_rss.group(1)) / (1024.0 * 1024.0),
        "footprint_mib": int(m_fp.group(1)) / (1024.0 * 1024.0) if m_fp else 0.0,
        "instructions": float(int(m_ins.group(1))) if m_ins else 0.0,
        "cycles": float(int(m_cyc.group(1))) if m_cyc else 0.0,
    }


def parse_gnu_time(stderr_text: str, wall_s: float) -> dict[str, float] | None:
    m_user = TIME_GNU_USER_RE.search(stderr_text)
    m_sys = TIME_GNU_SYS_RE.search(stderr_text)
    m_rss = TIME_GNU_MAX_RSS_KIB_RE.search(stderr_text)
    if not m_user or not m_sys or not m_rss:
        return None
    user_s = float(m_user.group(1))
    sys_s = float(m_sys.group(1))
    return {
        "real_s": wall_s,
        "cpu_user_s": user_s,
        "cpu_sys_s": sys_s,
        "cpu_total_s": user_s + sys_s,
        "peak_rss_mib": int(m_rss.group(1)) / 1024.0,
        "footprint_mib": 0.0,
        "instructions": 0.0,
        "cycles": 0.0,
    }


def run_timed_subprocess(cmd: list[str], env: dict[str, str], cwd: Path) -> dict[str, Any]:
    time_bin = Path("/usr/bin/time")
    mode = "none"
    wrapped = cmd
    if time_bin.is_file() and os.access(time_bin, os.X_OK):
        if sys.platform == "darwin":
            mode = "bsd"
            wrapped = ["/usr/bin/time", "-l", *cmd]
        elif sys.platform.startswith("linux"):
            mode = "gnu"
            wrapped = ["/usr/bin/time", "-v", *cmd]

    ru_before = resource.getrusage(resource.RUSAGE_CHILDREN)
    t0 = time.perf_counter()
    proc = subprocess.run(
        wrapped,
        cwd=str(cwd),
        env=env,
        capture_output=True,
        text=True,
        check=False,
    )
    wall_s = time.perf_counter() - t0
    ru_after = resource.getrusage(resource.RUSAGE_CHILDREN)

    if proc.returncode != 0:
        raise RuntimeError(
            f"Command failed (exit={proc.returncode}): {' '.join(cmd)}\n"
            f"STDOUT:\n{proc.stdout}\nSTDERR:\n{proc.stderr}"
        )

    parsed = None
    if mode == "bsd":
        parsed = parse_bsd_time(proc.stderr)
    elif mode == "gnu":
        parsed = parse_gnu_time(proc.stderr, wall_s)

    if parsed is None:
        user_s = max(0.0, ru_after.ru_utime - ru_before.ru_utime)
        sys_s = max(0.0, ru_after.ru_stime - ru_before.ru_stime)
        rss_div = (1024.0 * 1024.0) if sys.platform == "darwin" else 1024.0
        parsed = {
            "real_s": wall_s,
            "cpu_user_s": user_s,
            "cpu_sys_s": sys_s,
            "cpu_total_s": user_s + sys_s,
            "peak_rss_mib": float(ru_after.ru_maxrss) / rss_div,
            "footprint_mib": 0.0,
            "instructions": 0.0,
            "cycles": 0.0,
        }

    parsed["wall_ms"] = wall_s * 1000.0
    parsed["stdout"] = proc.stdout
    return parsed


def make_clean_env(home_dir: Path) -> dict[str, str]:
    env = os.environ.copy()
    for k in list(env.keys()):
        if k.startswith(("TDLN_", "TDL_")):
            env.pop(k, None)
    env["HOME"] = str(home_dir)
    env["TMPDIR"] = str(home_dir)
    return env


def run_rust_scenario(
    spec: BenchSpec,
    tdl_bin: Path,
    bench_bin: Path,
    repo_root: Path,
    base_tmp: Path,
) -> dict[str, Any]:
    warm_home = base_tmp / f"rust_warm_{spec.id}"
    warm_home.mkdir(parents=True, exist_ok=True)
    if spec.kind == "cli_warm":
        subprocess.run(
            [str(tdl_bin), "version"],
            env=make_clean_env(warm_home),
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
            check=True,
        )

    total_runs = spec.warmup + spec.runs
    samples: list[dict[str, float]] = []
    last_extra: dict[str, Any] = {}

    for idx in range(total_runs):
        run_home: Path | None = None
        if spec.kind == "cli_warm":
            env = make_clean_env(warm_home)
        else:
            run_home = base_tmp / f"rust_run_{spec.id}_{idx}"
            run_home.mkdir(parents=True, exist_ok=True)
            env = make_clean_env(run_home)

        if spec.kind in ("cli_cold", "cli_warm"):
            cmd = [str(tdl_bin), *spec.rust_target.split()]
            res = run_timed_subprocess(cmd, env, repo_root)
            op_ms = res["wall_ms"]
            sec_per_op = op_ms / 1000.0
            tp_mib_s = 0.0
            ops_s = 1.0 / sec_per_op if sec_per_op > 0 else 0.0
            cpu_per_op_ms = res["cpu_total_s"] * 1000.0
            cpu_per_gib_s = 0.0
        else:
            cmd = [
                str(bench_bin),
                "--scenario",
                spec.rust_target,
                "--iters",
                str(spec.iters),
            ]
            res = run_timed_subprocess(cmd, env, repo_root)
            data = json.loads(res["stdout"].strip().splitlines()[-1])
            last_extra = data.get("extra", {})
            op_ms = float(data["ns_per_op"]) / 1e6
            sec_per_op = float(data["ns_per_op"]) / 1e9
            tp_mib_s = (
                (spec.payload_bytes / (1024.0 * 1024.0)) / sec_per_op
                if (spec.payload_bytes > 0 and sec_per_op > 0)
                else 0.0
            )
            ops_s = (spec.ops_per_iter / sec_per_op) if sec_per_op > 0 else 0.0
            cpu_per_op_s = res["cpu_total_s"] / float(spec.iters)
            cpu_per_op_ms = cpu_per_op_s * 1000.0
            cpu_per_gib_s = (
                cpu_per_op_s / (spec.payload_bytes / (1024.0**3))
                if spec.payload_bytes > 0
                else 0.0
            )

        if run_home is not None:
            shutil.rmtree(run_home, ignore_errors=True)

        if idx >= spec.warmup:
            samples.append(
                {
                    "op_ms": op_ms,
                    "subproc_wall_ms": res["wall_ms"],
                    "throughput_mib_s": tp_mib_s,
                    "ops_per_s": ops_s,
                    "cpu_total_s": res["cpu_total_s"],
                    "cpu_per_op_ms": cpu_per_op_ms,
                    "cpu_per_gib_s": cpu_per_gib_s,
                    "peak_rss_mib": res["peak_rss_mib"],
                    "footprint_mib": res["footprint_mib"],
                    "instructions": res["instructions"],
                    "cycles": res["cycles"],
                }
            )

    shutil.rmtree(warm_home, ignore_errors=True)

    return {
        "spec": asdict(spec),
        "runs": len(samples),
        "op_ms": stats_summary([s["op_ms"] for s in samples]),
        "subproc_wall_ms": stats_summary([s["subproc_wall_ms"] for s in samples]),
        "throughput_mib_s": stats_summary([s["throughput_mib_s"] for s in samples]),
        "ops_per_s": stats_summary([s["ops_per_s"] for s in samples]),
        "cpu_total_s": stats_summary([s["cpu_total_s"] for s in samples]),
        "cpu_per_op_ms": stats_summary([s["cpu_per_op_ms"] for s in samples]),
        "cpu_per_gib_s": stats_summary([s["cpu_per_gib_s"] for s in samples]),
        "peak_rss_mib": stats_summary([s["peak_rss_mib"] for s in samples]),
        "footprint_mib": stats_summary([s["footprint_mib"] for s in samples]),
        "instructions_median": statistics.median([s["instructions"] for s in samples]),
        "cycles_median": statistics.median([s["cycles"] for s in samples]),
        "extra": last_extra,
    }


def run_hyperfine_cli_check(
    rust_tdl: Path,
    base_tmp: Path,
    repo_root: Path,
) -> dict[str, Any]:
    if not shutil.which("hyperfine"):
        return {}
    out: dict[str, Any] = {}
    warm_home = base_tmp / "hf_warm_home"
    warm_home.mkdir(parents=True, exist_ok=True)
    subprocess.run(
        [str(rust_tdl), "version"],
        env=make_clean_env(warm_home),
        stdout=subprocess.DEVNULL,
        stderr=subprocess.DEVNULL,
        check=True,
    )

    for name, cli_args in [
        ("S1_cli_version_warm", "version"),
        ("S3_cli_help_warm", "--help"),
        ("S3b_cli_dl_help_warm", "dl --help"),
    ]:
        json_path = base_tmp / f"hf_{name}.json"
        subprocess.run(
            [
                "hyperfine",
                "--warmup",
                "2",
                "--runs",
                "9",
                "--export-json",
                str(json_path),
                f"{rust_tdl} {cli_args}",
            ],
            cwd=str(repo_root),
            env=make_clean_env(warm_home),
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
            check=True,
        )
        hf_data = json.loads(json_path.read_text(encoding="utf-8"))
        res_list = hf_data.get("results", [])
        if res_list:
            entry = res_list[0]
            out[name] = {
                "wall_median_ms": float(entry.get("median") or 0.0) * 1000.0,
                "wall_stddev_ms": float(entry.get("stddev") or 0.0) * 1000.0,
            }
    shutil.rmtree(warm_home, ignore_errors=True)
    return out


def _safe_cmd_output(cmd: list[str], cwd: Path | None = None) -> str | None:
    try:
        return subprocess.check_output(
            cmd,
            cwd=str(cwd) if cwd else None,
            stderr=subprocess.DEVNULL,
            text=True,
        ).strip()
    except (OSError, subprocess.SubprocessError):
        return None


def _detect_os_and_hardware() -> tuple[str, str, str]:
    ncpu = os.cpu_count() or 1
    if sys.platform == "darwin":
        os_desc = (
            _safe_cmd_output(["sw_vers"]) or platform.platform()
        ).replace("\n", "; ")
        cpu_brand = _safe_cmd_output(["sysctl", "-n", "machdep.cpu.brand_string"]) or (
            platform.processor() or platform.machine()
        )
        mem_s = _safe_cmd_output(["sysctl", "-n", "hw.memsize"])
        mem_gib = f"{int(mem_s) / (1024**3):.1f} GiB" if mem_s and mem_s.isdigit() else "unknown"
        return os_desc, f"{cpu_brand} ({ncpu} cores)", mem_gib

    if sys.platform.startswith("linux"):
        os_desc = platform.platform()
        os_release = Path("/etc/os-release")
        if os_release.is_file():
            for line in os_release.read_text(encoding="utf-8", errors="replace").splitlines():
                if line.startswith("PRETTY_NAME="):
                    os_desc = line.split("=", 1)[1].strip().strip('"')
                    break
        cpu_brand = platform.processor() or platform.machine()
        cpuinfo = Path("/proc/cpuinfo")
        if cpuinfo.is_file():
            for line in cpuinfo.read_text(encoding="utf-8", errors="replace").splitlines():
                if line.lower().startswith("model name"):
                    cpu_brand = line.split(":", 1)[1].strip()
                    break
        mem_gib = "unknown"
        meminfo = Path("/proc/meminfo")
        if meminfo.is_file():
            for line in meminfo.read_text(encoding="utf-8", errors="replace").splitlines():
                if line.startswith("MemTotal:"):
                    parts = line.split()
                    if len(parts) >= 2 and parts[1].isdigit():
                        mem_gib = f"{int(parts[1]) / (1024**2):.1f} GiB"
                    break
        return os_desc, f"{cpu_brand} ({ncpu} cores)", mem_gib

    return (
        platform.platform(),
        f"{platform.processor() or platform.machine()} ({ncpu} cores)",
        "unknown",
    )


def collect_metadata(repo_root: Path) -> dict[str, str]:
    git_sha = _safe_cmd_output(["git", "rev-parse", "HEAD"], cwd=repo_root) or "unknown"
    rust_ver = _safe_cmd_output(["rustc", "--version"], cwd=repo_root) or "unknown"
    os_desc, cpu_desc, mem_gib = _detect_os_and_hardware()
    return {
        "git_sha": git_sha,
        "rust_version": rust_ver,
        "os": os_desc,
        "arch": platform.machine(),
        "cpu": cpu_desc,
        "memory_gib": mem_gib,
    }


def format_markdown_table(rust_results: list[dict[str, Any]], tier: str) -> str:
    rows = [r for r in rust_results if r["spec"]["tier"] == tier]
    if not rows:
        return ""
    lines = [
        "| Scenario | Runs | Median (ms) | P95 (ms) | Stddev (ms) | Throughput | CPU/op (ms) | CPU/GiB (s) | Peak RSS (MiB) | Notes |",
        "|---|---:|---:|---:|---:|---:|---:|---:|---:|---|",
    ]
    for r in rows:
        spec = r["spec"]
        tp_mib = r["throughput_mib_s"]["median"]
        ops_s = r["ops_per_s"]["median"]
        tp_str = (
            f"{tp_mib:.2f} MiB/s"
            if tp_mib > 0
            else (f"{ops_s:.0f} ops/s" if ops_s > 0 else "-")
        )
        cpu_gib = (
            f"{r['cpu_per_gib_s']['median']:.3f}" if spec["payload_bytes"] > 0 else "-"
        )
        extra = r.get("extra", {})
        note_bits = []
        if "frame_median_ms" in extra:
            note_bits.append(
                f"frame med={extra['frame_median_ms']:.3f}ms "
                f"p95={extra['frame_p95_ms']:.3f}ms max={extra['frame_max_ms']:.3f}ms"
            )
        if "tunneled_connections" in extra:
            note_bits.append(f"tunneled={extra['tunneled_connections']}")
        if "resumed_bytes" in extra:
            note_bits.append(f"resumed={extra['resumed_bytes'] / (1024 * 1024):.1f}MiB")
        notes = "; ".join(note_bits) if note_bits else spec["description"]
        lines.append(
            f"| `{spec['id']}` | {r['runs']} | {r['op_ms']['median']:.2f} | "
            f"{r['op_ms']['p95']:.2f} | {r['op_ms']['stddev']:.2f} | {tp_str} | "
            f"{r['cpu_per_op_ms']['median']:.3f} | {cpu_gib} | "
            f"{r['peak_rss_mib']['median']:.2f} | {notes} |"
        )
    return "\n".join(lines)


def main() -> int:
    parser = argparse.ArgumentParser(description="Run TDL Next Rust benchmark suite.")
    parser.add_argument("--filter", default="", help="Regex filter on scenario id")
    parser.add_argument("--track", choices=["all", "parity", "r5"], default="all")
    parser.add_argument("--skip-build", action="store_true", help="Skip cargo build --release")
    parser.add_argument(
        "--skip-go",
        action="store_true",
        help="Deprecated no-op flag retained for CLI compatibility",
    )
    parser.add_argument(
        "--rust-iters-override",
        default="",
        help="Comma-separated ID=N overrides for Rust iters (e.g. S12_tplfunc_render_1000=1)",
    )
    parser.add_argument("--json-out", default="", help="Write JSON results")
    parser.add_argument("--md-out", default="", help="Write Markdown tables")
    parser.add_argument("--no-hyperfine", action="store_true", help="Skip hyperfine CLI check")
    args = parser.parse_args()

    iters_overrides: dict[str, int] = {}
    if args.rust_iters_override:
        for pair in args.rust_iters_override.split(","):
            pair = pair.strip()
            if "=" in pair:
                k, v = pair.split("=", 1)
                iters_overrides[k.strip()] = int(v.strip())

    repo_root = Path(__file__).resolve().parents[2]
    meta = collect_metadata(repo_root)

    selected = [
        s
        for s in SCENARIOS
        if (not args.filter or re.search(args.filter, s.id))
        and (
            args.track == "all"
            or (args.track == "parity" and s.tier in ("synthetic", "fault"))
            or (args.track == "r5" and s.tier == "r5")
        )
    ]
    if not selected:
        print(f"No scenarios matched --filter={args.filter!r}", file=sys.stderr)
        return 1

    exe_ext = ".exe" if os.name == "nt" else ""
    rust_tdl = repo_root / "target" / "release" / f"tdln{exe_ext}"
    rust_bench = repo_root / "target" / "release" / f"tdl-bench{exe_ext}"
    if not args.skip_build:
        print("[build] Building release binaries: tdln + tdl-bench", file=sys.stderr, flush=True)
        subprocess.run(
            ["cargo", "build", "--release", "--locked", "--bin", "tdln"],
            cwd=repo_root,
            check=True,
        )
        subprocess.run(
            [
                "cargo",
                "build",
                "--release",
                "--locked",
                "--manifest-path",
                "benches/rust_baseline/Cargo.toml",
                "--target-dir",
                str(repo_root / "target"),
                "--bin",
                "tdl-bench",
            ],
            cwd=repo_root,
            check=True,
        )

    if not rust_tdl.exists() or not rust_bench.exists():
        print(f"Missing release binaries: {rust_tdl} / {rust_bench}", file=sys.stderr)
        return 1

    hyperfine_results: dict[str, Any] = {}
    rust_results: list[dict[str, Any]] = []

    with tempfile.TemporaryDirectory(prefix="tdl_rust_bench_") as tmp_str:
        tmp_dir = Path(tmp_str)

        print("[sanity] Running tdl-bench --sanity", file=sys.stderr, flush=True)
        sanity_home = tmp_dir / "rust_sanity_home"
        sanity_home.mkdir(parents=True, exist_ok=True)
        subprocess.run(
            [str(rust_bench), "--sanity"],
            cwd=repo_root,
            env=make_clean_env(sanity_home),
            check=True,
        )
        shutil.rmtree(sanity_home, ignore_errors=True)

        if not args.no_hyperfine and any(
            s.kind in ("cli_cold", "cli_warm") for s in selected
        ):
            print("[hyperfine] Cross-checking CLI startup...", file=sys.stderr, flush=True)
            hyperfine_results = run_hyperfine_cli_check(rust_tdl, tmp_dir, repo_root)

        for idx, s in enumerate(selected, 1):
            if s.id in iters_overrides:
                s = BenchSpec(**{**asdict(s), "iters": iters_overrides[s.id]})
            print(
                f"[rust {idx}/{len(selected)}] {s.id} "
                f"(iters={s.iters}, warmup={s.warmup}, runs={s.runs})...",
                file=sys.stderr,
                flush=True,
            )
            r_res = run_rust_scenario(s, rust_tdl, rust_bench, repo_root, tmp_dir)
            rust_results.append(r_res)
            print(
                f"    rust median={r_res['op_ms']['median']:.2f}ms "
                f"p95={r_res['op_ms']['p95']:.2f}ms "
                f"cpu/op={r_res['cpu_per_op_ms']['median']:.3f}ms "
                f"rss={r_res['peak_rss_mib']['median']:.2f}MiB",
                file=sys.stderr,
                flush=True,
            )

    payload = {
        "metadata": meta,
        "rust_results": rust_results,
        "hyperfine": hyperfine_results,
    }

    md_parts = []
    syn_md = format_markdown_table(rust_results, "synthetic")
    if syn_md:
        md_parts.append("### Synthetic Scenarios\n\n" + syn_md)
    flt_md = format_markdown_table(rust_results, "fault")
    if flt_md:
        md_parts.append("### Fault-Injection Scenarios\n\n" + flt_md)
    r5_md = format_markdown_table(rust_results, "r5")
    if r5_md:
        md_parts.append("### Extended Scenarios\n\n" + r5_md)
    md_summary = "\n\n".join(md_parts) + "\n"

    if args.json_out:
        Path(args.json_out).write_text(
            json.dumps(payload, indent=2) + "\n", encoding="utf-8"
        )
    if args.md_out:
        Path(args.md_out).write_text(md_summary, encoding="utf-8")

    print(md_summary)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
