#!/usr/bin/env python3
"""Reproducible Rust vs Go benchmark suite for TDL Next.

Runs:
  - Track 1: Go Baseline Parity (S1-S13, F1-F4) with normalized `-benchtime=Kx`
    for Go's 11 duration-probing scenarios (without modifying
    `benches/go_baseline/*.go`).
  - Track 2: R5 Extended Matrix (R5-1..R5-7: 1 MiB-4 GiB, small-file bursts,
    mixed sizes, multi-DC/multi-ns, SOCKS5/HTTP/HTTPS proxies, fault injection,
    and TUI render load).

Every scenario executes in an isolated subprocess under `/usr/bin/time -l` with
clean temporary `HOME` and `TMPDIR`, zero leftover temp artifacts, and mandatory
`--sanity` SHA-256 verification prior to timing.
"""

from __future__ import annotations

import argparse
import json
import math
import os
import platform
import re
import shutil
import statistics
import subprocess
import sys
import tempfile
import time
from dataclasses import asdict, dataclass
from pathlib import Path
from typing import Any


TIME_REAL_USER_SYS_RE = re.compile(
    r"^\s*([0-9.]+)\s+real\s+([0-9.]+)\s+user\s+([0-9.]+)\s+sys\s*$",
    re.MULTILINE,
)
TIME_MAX_RSS_RE = re.compile(r"^\s*(\d+)\s+maximum resident set size\s*$", re.MULTILINE)
TIME_FOOTPRINT_RE = re.compile(r"^\s*(\d+)\s+peak memory footprint\s*$", re.MULTILINE)
TIME_INSTR_RE = re.compile(r"^\s*(\d+)\s+instructions retired\s*$", re.MULTILINE)
TIME_CYCLES_RE = re.compile(r"^\s*(\d+)\s+cycles elapsed\s*$", re.MULTILINE)
GO_BENCH_RE = re.compile(
    r"^(Benchmark\S+)\s+(\d+)\s+([0-9.]+)\s+ns/op"
    r"(?:\s+([0-9.]+)\s+MB/s)?"
    r"(?:\s+(\d+)\s+B/op\s+(\d+)\s+allocs/op)?",
    re.MULTILINE,
)


@dataclass
class ParitySpec:
    id: str
    tier: str  # "synthetic" | "fault" | "r5"
    kind: str  # "cli_cold" | "cli_warm" | "rust_bench"
    rust_target: str
    go_id: str | None = None
    go_target: str | None = None
    iters: int = 1
    warmup: int = 1
    runs: int = 7
    payload_bytes: int = 0
    ops_per_iter: int = 1
    description: str = ""


SCENARIOS: list[ParitySpec] = [
    # --- Track 1: CLI Startup (S1-S3b) ---
    ParitySpec(
        id="S1_cli_version_warm",
        tier="synthetic",
        kind="cli_warm",
        rust_target="version",
        go_id="S1_cli_version_warm",
        go_target="version",
        warmup=2,
        runs=9,
        description="`tdl version` with pre-warmed isolated temp HOME",
    ),
    ParitySpec(
        id="S2_cli_help_cold",
        tier="synthetic",
        kind="cli_cold",
        rust_target="--help",
        go_id="S2_cli_help_cold",
        go_target="--help",
        warmup=1,
        runs=7,
        description="`tdl --help` with fresh empty temp HOME per run",
    ),
    ParitySpec(
        id="S3_cli_help_warm",
        tier="synthetic",
        kind="cli_warm",
        rust_target="--help",
        go_id="S3_cli_help_warm",
        go_target="--help",
        warmup=2,
        runs=9,
        description="`tdl --help` with pre-warmed isolated temp HOME",
    ),
    ParitySpec(
        id="S3b_cli_dl_help_warm",
        tier="synthetic",
        kind="cli_warm",
        rust_target="dl --help",
        go_id="S3b_cli_dl_help_warm",
        go_target="dl --help",
        warmup=2,
        runs=9,
        description="`tdl dl --help` with pre-warmed isolated temp HOME",
    ),
    # --- Track 1: Synthetic Local Tier (S4-S13) ---
    ParitySpec(
        id="S4_dl_1mib",
        tier="synthetic",
        kind="rust_bench",
        rust_target="S4_dl_1mib",
        go_id="S4_dl_1mib",
        go_target="BenchmarkDL_1MiB",
        iters=200,
        warmup=2,
        runs=7,
        payload_bytes=1 << 20,
        description="1 x 1 MiB download (threads=4, limit=2)",
    ),
    ParitySpec(
        id="S5_dl_50x64kib",
        tier="synthetic",
        kind="rust_bench",
        rust_target="S5_dl_50x64kib",
        go_id="S5_dl_50x64kib",
        go_target="BenchmarkDL_50x64KiB",
        iters=1,
        warmup=1,
        runs=7,
        payload_bytes=50 * 64 * 1024,
        ops_per_iter=50,
        description="50 x 64 KiB (<1 MiB) files (threads=4, limit=2)",
    ),
    ParitySpec(
        id="S6_dl_64mib",
        tier="synthetic",
        kind="rust_bench",
        rust_target="S6_dl_64mib",
        go_id="S6_dl_64mib",
        go_target="BenchmarkDL_64MiB",
        iters=1,
        warmup=1,
        runs=7,
        payload_bytes=64 << 20,
        description="1 x 64 MiB download (threads=4, limit=2)",
    ),
    ParitySpec(
        id="S7_dl_100mib_plus_tail",
        tier="synthetic",
        kind="rust_bench",
        rust_target="S7_dl_100mib_plus_tail",
        go_id="S7_dl_100mib_plus_tail",
        go_target="BenchmarkDL_100MiB_PlusTail",
        iters=1,
        warmup=1,
        runs=7,
        payload_bytes=(100 << 20) + (512 << 10),
        description="1 x (100 MiB + 512 KiB) download (threads=8, limit=2)",
    ),
    ParitySpec(
        id="S8a_serve_http_full_16mib",
        tier="synthetic",
        kind="rust_bench",
        rust_target="S8a_serve_http_full_16mib",
        go_id="S8a_serve_http_full_16mib",
        go_target="BenchmarkServe_HTTPRange_Full16MiB",
        iters=1,
        warmup=1,
        runs=7,
        payload_bytes=16 << 20,
        description="HTTP serve full 16 MiB GET (200 OK)",
    ),
    ParitySpec(
        id="S8b_serve_http_range_16x256kib",
        tier="synthetic",
        kind="rust_bench",
        rust_target="S8b_serve_http_range_16x256kib",
        go_id="S8b_serve_http_range_16x256kib",
        go_target="BenchmarkServe_HTTPRange_16x256KiB",
        iters=1,
        warmup=1,
        runs=7,
        payload_bytes=16 * 256 * 1024,
        ops_per_iter=16,
        description="HTTP serve 16 x 256 KiB Range GETs (206)",
    ),
    ParitySpec(
        id="S9_sqlite_wal_200ops",
        tier="synthetic",
        kind="rust_bench",
        rust_target="S9_sqlite_wal_200ops",
        go_id="S9b_kv_file_200ops",
        go_target="BenchmarkKV_File_200Ops",
        iters=1,
        warmup=1,
        runs=7,
        payload_bytes=200 * 512 * 2,
        ops_per_iter=400,
        description="StorageHandle SQLite WAL: 200 Set + 200 Get (512 B)",
    ),
    ParitySpec(
        id="S10a_tmessage_parse_2000",
        tier="synthetic",
        kind="rust_bench",
        rust_target="S10a_tmessage_parse_2000",
        go_id="S10a_tmessage_parse_2000",
        go_target="BenchmarkTMessage_Parse_2000",
        iters=50,
        warmup=1,
        runs=7,
        ops_per_iter=2000,
        description="ExportStreamParser on 2,000-msg result.json",
    ),
    ParitySpec(
        id="S10b_tmessage_parse_10000",
        tier="synthetic",
        kind="rust_bench",
        rust_target="S10b_tmessage_parse_10000",
        go_id="S10b_tmessage_parse_10000",
        go_target="BenchmarkTMessage_Parse_10000",
        iters=20,
        warmup=1,
        runs=7,
        ops_per_iter=10000,
        description="ExportStreamParser on 10,000-msg result.json",
    ),
    ParitySpec(
        id="S11_texpr_eval_10000",
        tier="synthetic",
        kind="rust_bench",
        rust_target="S11_texpr_eval_10000",
        go_id="S11_texpr_eval_10000",
        go_target="BenchmarkTExpr_Eval_10000",
        iters=100,
        warmup=2,
        runs=7,
        ops_per_iter=10000,
        description="ExprEvaluator filter across 10,000 messages (pre-converted env)",
    ),
    ParitySpec(
        id="S12_tplfunc_render_1000",
        tier="synthetic",
        kind="rust_bench",
        rust_target="S12_tplfunc_render_1000",
        go_id="S12_tplfunc_render_1000",
        go_target="BenchmarkTplFunc_Render_1000",
        iters=200,
        warmup=2,
        runs=7,
        ops_per_iter=1000,
        description="TemplateRenderer + filenamify across 1,000 ASCII+CJK filenames",
    ),
    ParitySpec(
        id="S13_chat_export_encode_5000",
        tier="synthetic",
        kind="rust_bench",
        rust_target="S13_chat_export_encode_5000",
        go_id="S13_chat_export_encode_5000",
        go_target="BenchmarkChatExport_Encode_5000",
        iters=100,
        warmup=1,
        runs=7,
        ops_per_iter=5000,
        description="Chat export encoding 5,000 messages to JSON file",
    ),
    # --- Track 1: Fault-Injection Tier (F1-F4) ---
    ParitySpec(
        id="F1_downloader_error_swallow",
        tier="fault",
        kind="rust_bench",
        rust_target="F1_downloader_error_swallow",
        go_id="F1_downloader_error_swallow",
        go_target="BenchmarkFault_F1_DownloaderErrorSwallow",
        iters=1,
        warmup=1,
        runs=7,
        payload_bytes=10 << 20,
        ops_per_iter=10,
        description="10 x 1 MiB where file #3 fails offset 0 (Rust propagates error)",
    ),
    ParitySpec(
        id="F2a_slow_stalled_chunks_threads1",
        tier="fault",
        kind="rust_bench",
        rust_target="F2a_slow_stalled_chunks_threads1",
        go_id="F2a_slow_stalled_chunks_threads1",
        go_target="BenchmarkFault_F2_SlowStalledChunks_Threads1",
        iters=1,
        warmup=1,
        runs=7,
        payload_bytes=8 << 20,
        description="8 MiB with 50ms/chunk + 150ms stall every 4th chunk (threads=1)",
    ),
    ParitySpec(
        id="F2b_slow_stalled_chunks_threads4",
        tier="fault",
        kind="rust_bench",
        rust_target="F2b_slow_stalled_chunks_threads4",
        go_id="F2b_slow_stalled_chunks_threads4",
        go_target="BenchmarkFault_F2_SlowStalledChunks_Threads4",
        iters=1,
        warmup=1,
        runs=7,
        payload_bytes=8 << 20,
        description="8 MiB with 50ms/chunk + 150ms stall every 4th chunk (threads=4)",
    ),
    ParitySpec(
        id="F3a_small_file_200ms_stall_limit1",
        tier="fault",
        kind="rust_bench",
        rust_target="F3a_small_file_200ms_stall_limit1",
        go_id="F3a_small_file_200ms_stall_limit1",
        go_target="BenchmarkFault_F3_SmallFile200msStall_Limit1",
        iters=1,
        warmup=1,
        runs=7,
        payload_bytes=20 * 64 * 1024,
        ops_per_iter=20,
        description="20 x 64 KiB (<1 MiB) files at limit=1 (zero artificial stall)",
    ),
    ParitySpec(
        id="F3b_small_file_200ms_stall_limit2",
        tier="fault",
        kind="rust_bench",
        rust_target="F3b_small_file_200ms_stall_limit2",
        go_id="F3b_small_file_200ms_stall_limit2",
        go_target="BenchmarkFault_F3_SmallFile200msStall_Limit2",
        iters=1,
        warmup=1,
        runs=7,
        payload_bytes=20 * 64 * 1024,
        ops_per_iter=20,
        description="20 x 64 KiB (<1 MiB) files at limit=2",
    ),
    ParitySpec(
        id="F3c_small_file_200ms_stall_limit8",
        tier="fault",
        kind="rust_bench",
        rust_target="F3c_small_file_200ms_stall_limit8",
        go_id="F3c_small_file_200ms_stall_limit8",
        go_target="BenchmarkFault_F3_SmallFile200msStall_Limit8",
        iters=1,
        warmup=1,
        runs=7,
        payload_bytes=20 * 64 * 1024,
        ops_per_iter=20,
        description="20 x 64 KiB (<1 MiB) files at limit=8",
    ),
    ParitySpec(
        id="F4a_kv_file_rewrite_50keys",
        tier="fault",
        kind="rust_bench",
        rust_target="F4a_kv_file_rewrite_50keys",
        go_id="F4a_kv_file_rewrite_50keys",
        go_target="BenchmarkFault_F4_KVFileRewrite_50Keys",
        iters=1000,
        warmup=1,
        runs=7,
        description="SQLite WAL upsert latency at 50 existing keys",
    ),
    ParitySpec(
        id="F4b_kv_file_rewrite_250keys",
        tier="fault",
        kind="rust_bench",
        rust_target="F4b_kv_file_rewrite_250keys",
        go_id="F4b_kv_file_rewrite_250keys",
        go_target="BenchmarkFault_F4_KVFileRewrite_250Keys",
        iters=200,
        warmup=1,
        runs=7,
        description="SQLite WAL upsert latency at 250 existing keys",
    ),
    ParitySpec(
        id="F4c_kv_file_rewrite_500keys",
        tier="fault",
        kind="rust_bench",
        rust_target="F4c_kv_file_rewrite_500keys",
        go_id="F4c_kv_file_rewrite_500keys",
        go_target="BenchmarkFault_F4_KVFileRewrite_500Keys",
        iters=100,
        warmup=1,
        runs=7,
        description="SQLite WAL upsert latency at 500 existing keys",
    ),
    ParitySpec(
        id="F4d_kv_concurrent8",
        tier="fault",
        kind="rust_bench",
        rust_target="F4d_kv_concurrent8",
        go_id="F4d_kv_file_concurrent8",
        go_target="BenchmarkFault_F4_KVFileConcurrent8",
        iters=100,
        warmup=1,
        runs=7,
        ops_per_iter=8,
        description="8-task concurrent StorageHandle Set (zero lost updates)",
    ),
    # --- Track 2: R5 Extended Matrix ---
    ParitySpec(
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
    ParitySpec(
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
    ParitySpec(
        id="S11b_texpr_eval_env_10000",
        tier="r5",
        kind="rust_bench",
        rust_target="S11b_texpr_eval_env_10000",
        iters=100,
        warmup=2,
        runs=7,
        ops_per_iter=10000,
        description="ExprEvaluator filter across 10,000 EnvMessage structs (end-to-end)",
    ),
    ParitySpec(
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
    ParitySpec(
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
    ParitySpec(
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
    ParitySpec(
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
    ParitySpec(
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
    ParitySpec(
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
    ParitySpec(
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
    ParitySpec(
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
    ParitySpec(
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
    ParitySpec(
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
    ParitySpec(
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
    ParitySpec(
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
    ParitySpec(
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
    ParitySpec(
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
    ParitySpec(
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
    ParitySpec(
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
    ParitySpec(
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
    ParitySpec(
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
    ParitySpec(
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
    ParitySpec(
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
    ParitySpec(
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
    ParitySpec(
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

# Extra Go-only scenarios (e.g. S9a Bolt, S9c Legacy, F4e Bolt) for completeness
EXTRA_GO_SCENARIOS: list[tuple[str, str, str, int, int, int]] = [
    ("S9a_kv_bolt_200ops", "BenchmarkKV_Bolt_200Ops", "1x", 1, 200 * 512 * 2, 400),
    ("S9c_kv_legacy_200ops", "BenchmarkKV_Legacy_200Ops", "1x", 1, 200 * 512 * 2, 400),
    ("F4e_kv_bolt_concurrent8", "BenchmarkFault_F4_KVBoltConcurrent8", "10x", 10, 0, 8),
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
        return {"median": 0.0, "p95": 0.0, "mean": 0.0, "stddev": 0.0, "min": 0.0, "max": 0.0}
    return {
        "median": statistics.median(values),
        "p95": percentile(values, 95.0),
        "mean": statistics.mean(values),
        "stddev": statistics.stdev(values) if len(values) > 1 else 0.0,
        "min": min(values),
        "max": max(values),
    }


def parse_time_l(stderr_text: str) -> dict[str, float]:
    m_time = TIME_REAL_USER_SYS_RE.search(stderr_text)
    if not m_time:
        raise RuntimeError(f"Failed to parse `/usr/bin/time -l` timing from:\n{stderr_text}")
    m_rss = TIME_MAX_RSS_RE.search(stderr_text)
    if not m_rss:
        raise RuntimeError(f"Failed to parse `/usr/bin/time -l` RSS from:\n{stderr_text}")
    m_fp = TIME_FOOTPRINT_RE.search(stderr_text)
    m_ins = TIME_INSTR_RE.search(stderr_text)
    m_cyc = TIME_CYCLES_RE.search(stderr_text)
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


def run_timed_subprocess(cmd: list[str], env: dict[str, str], cwd: Path) -> dict[str, Any]:
    wrapped = ["/usr/bin/time", "-l", *cmd]
    t0 = time.perf_counter()
    proc = subprocess.run(
        wrapped,
        cwd=str(cwd),
        env=env,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
    )
    wall_s = time.perf_counter() - t0
    if proc.returncode != 0:
        raise RuntimeError(
            f"Command failed (exit={proc.returncode}): {' '.join(cmd)}\n"
            f"STDOUT:\n{proc.stdout}\nSTDERR:\n{proc.stderr}"
        )
    tl = parse_time_l(proc.stderr)
    tl["wall_ms"] = wall_s * 1000.0
    tl["stdout"] = proc.stdout
    return tl


def make_clean_env(home_dir: Path) -> dict[str, str]:
    env = os.environ.copy()
    env.pop("TDL_DATA_DIR", None)
    env.pop("TDL_NS", None)
    env["HOME"] = str(home_dir)
    env["TMPDIR"] = str(home_dir)
    return env


def run_rust_scenario(
    spec: ParitySpec,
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


def run_go_normalized_scenario(
    scenario_id: str,
    kind: str,
    target: str,
    iters: int,
    warmup: int,
    runs: int,
    payload_bytes: int,
    ops_per_iter: int,
    go_tdl_bin: Path,
    go_bench_bin: Path,
    repo_root: Path,
    base_tmp: Path,
) -> dict[str, Any]:
    warm_home = base_tmp / f"go_warm_{scenario_id}"
    warm_home.mkdir(parents=True, exist_ok=True)
    if kind == "cli_warm":
        subprocess.run(
            [str(go_tdl_bin), "version"],
            env=make_clean_env(warm_home),
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
            check=True,
        )

    total_runs = warmup + runs
    samples: list[dict[str, float]] = []

    for idx in range(total_runs):
        run_home: Path | None = None
        if kind == "cli_warm":
            env = make_clean_env(warm_home)
        else:
            run_home = base_tmp / f"go_run_{scenario_id}_{idx}"
            run_home.mkdir(parents=True, exist_ok=True)
            env = make_clean_env(run_home)

        if kind in ("cli_cold", "cli_warm"):
            res = run_timed_subprocess([str(go_tdl_bin), *target.split()], env, repo_root)
            op_ms = res["wall_ms"]
            sec_per_op = op_ms / 1000.0
            tp_mib_s = 0.0
            ops_s = 1.0 / sec_per_op if sec_per_op > 0 else 0.0
            cpu_per_op_ms = res["cpu_total_s"] * 1000.0
            cpu_per_gib_s = 0.0
            b_per_op = 0.0
            allocs_per_op = 0.0
        else:
            cmd = [
                str(go_bench_bin),
                "-test.run=^$",
                f"-test.bench=^{target}$",
                f"-test.benchtime={iters}x",
                "-test.benchmem",
            ]
            res = run_timed_subprocess(cmd, env, repo_root)
            m = GO_BENCH_RE.search(res["stdout"])
            if not m:
                raise RuntimeError(f"Failed to parse Go benchmark output:\n{res['stdout']}")
            ns_per_op = float(m.group(3))
            b_per_op = float(m.group(5)) if m.group(5) else 0.0
            allocs_per_op = float(m.group(6)) if m.group(6) else 0.0
            op_ms = ns_per_op / 1e6
            sec_per_op = ns_per_op / 1e9
            tp_mib_s = (
                (payload_bytes / (1024.0 * 1024.0)) / sec_per_op
                if (payload_bytes > 0 and sec_per_op > 0)
                else 0.0
            )
            ops_s = (ops_per_iter / sec_per_op) if sec_per_op > 0 else 0.0
            cpu_per_op_s = res["cpu_total_s"] / float(iters)
            cpu_per_op_ms = cpu_per_op_s * 1000.0
            cpu_per_gib_s = (
                cpu_per_op_s / (payload_bytes / (1024.0**3))
                if payload_bytes > 0
                else 0.0
            )

        if run_home is not None:
            shutil.rmtree(run_home, ignore_errors=True)

        if idx >= warmup:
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
                    "b_per_op": b_per_op,
                    "allocs_per_op": allocs_per_op,
                }
            )

    shutil.rmtree(warm_home, ignore_errors=True)

    return {
        "id": scenario_id,
        "iters": iters,
        "runs": len(samples),
        "op_ms": stats_summary([s["op_ms"] for s in samples]),
        "throughput_mib_s": stats_summary([s["throughput_mib_s"] for s in samples]),
        "ops_per_s": stats_summary([s["ops_per_s"] for s in samples]),
        "cpu_total_s": stats_summary([s["cpu_total_s"] for s in samples]),
        "cpu_per_op_ms": stats_summary([s["cpu_per_op_ms"] for s in samples]),
        "cpu_per_gib_s": stats_summary([s["cpu_per_gib_s"] for s in samples]),
        "peak_rss_mib": stats_summary([s["peak_rss_mib"] for s in samples]),
        "footprint_mib": stats_summary([s["footprint_mib"] for s in samples]),
        "b_per_op_median": statistics.median([s["b_per_op"] for s in samples]),
        "allocs_per_op_median": statistics.median([s["allocs_per_op"] for s in samples]),
    }


def run_hyperfine_cli_check(
    rust_tdl: Path,
    go_tdl: Path | None,
    base_tmp: Path,
    repo_root: Path,
) -> dict[str, Any]:
    if not shutil.which("hyperfine"):
        return {}
    out: dict[str, Any] = {}
    warm_home = base_tmp / "hf_warm_home"
    warm_home.mkdir(parents=True, exist_ok=True)
    subprocess.run([str(rust_tdl), "version"], env=make_clean_env(warm_home), stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, check=True)
    if go_tdl is not None:
        subprocess.run([str(go_tdl), "version"], env=make_clean_env(warm_home), stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, check=True)

    def extract_hf(entry: dict[str, Any]) -> dict[str, float]:
        if "summary" in entry or "measurements" in entry:
            summary = entry.get("summary") if isinstance(entry.get("summary"), dict) else {}
            measurements = entry.get("measurements") if isinstance(entry.get("measurements"), list) else []

            def metric_med_std(metric: str) -> tuple[float, float]:
                if metric in summary and isinstance(summary[metric], dict):
                    med = float(summary[metric].get("median") or 0.0)
                    std = float(summary[metric].get("stddev") or 0.0)
                    return med, std
                vals = [
                    float(row[metric]["value"])
                    for row in measurements
                    if isinstance(row, dict)
                    and isinstance(row.get(metric), dict)
                    and row[metric].get("value") is not None
                ]
                if vals:
                    med = float(statistics.median(vals))
                    std = float(statistics.stdev(vals)) if len(vals) >= 2 else 0.0
                    return med, std
                return 0.0, 0.0

            wall_med_s, wall_std_s = metric_med_std("time_wall_clock")
            cpu_med_s, _ = metric_med_std("time_cpu")
            rss_med_b, _ = metric_med_std("memory_peak_resident")
            return {
                "wall_median_ms": wall_med_s * 1000.0,
                "wall_stddev_ms": wall_std_s * 1000.0,
                "cpu_median_ms": cpu_med_s * 1000.0,
                "rss_median_mib": rss_med_b / (1024.0 * 1024.0),
            }
        if "statistics" in entry:
            st = entry["statistics"]
            return {
                "wall_median_ms": st["time_wall_clock"]["median"] * 1000.0,
                "wall_stddev_ms": (st["time_wall_clock"].get("stddev") or 0.0) * 1000.0,
                "cpu_median_ms": st.get("time_cpu", {}).get("median", 0.0) * 1000.0,
                "rss_median_mib": st.get("memory_peak_resident", {}).get("median", 0.0) / (1024.0 * 1024.0),
            }
        return {
            "wall_median_ms": (entry.get("median") or 0.0) * 1000.0,
            "wall_stddev_ms": (entry.get("stddev") or 0.0) * 1000.0,
            "cpu_median_ms": 0.0,
            "rss_median_mib": 0.0,
        }

    for name, cli_args in [("S1_cli_version_warm", "version"), ("S3_cli_help_warm", "--help"), ("S3b_cli_dl_help_warm", "dl --help")]:
        json_path = base_tmp / f"hf_{name}.json"
        env = make_clean_env(warm_home)
        cmds = [f"{go_tdl} {cli_args}", f"{rust_tdl} {cli_args}"] if go_tdl is not None else [f"{rust_tdl} {cli_args}"]
        subprocess.run(
            [
                "hyperfine",
                "--warmup",
                "2",
                "--runs",
                "9",
                "--export-json",
                str(json_path),
                *cmds,
            ],
            cwd=str(repo_root),
            env=env,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
            check=True,
        )
        hf_data = json.loads(json_path.read_text(encoding="utf-8"))
        res_list = hf_data.get("results", [])
        if go_tdl is not None and len(res_list) == 2:
            out[name] = {
                "go": extract_hf(res_list[0]),
                "rust": extract_hf(res_list[1]),
            }
        elif go_tdl is None and len(res_list) == 1:
            out[name] = {
                "rust": extract_hf(res_list[0]),
            }
    shutil.rmtree(warm_home, ignore_errors=True)
    return out


def collect_metadata(repo_root: Path) -> dict[str, str]:
    git_sha = subprocess.check_output(["git", "rev-parse", "HEAD"], cwd=repo_root, text=True).strip()
    go_ver = subprocess.check_output(["go", "version"], cwd=repo_root, text=True).strip()
    rust_ver = subprocess.check_output(["rustc", "--version"], cwd=repo_root, text=True).strip()
    sw_vers = subprocess.check_output(["sw_vers"], text=True).strip().replace("\n", "; ")
    cpu_brand = subprocess.check_output(["sysctl", "-n", "machdep.cpu.brand_string"], text=True).strip()
    ncpu = subprocess.check_output(["sysctl", "-n", "hw.ncpu"], text=True).strip()
    mem_bytes = int(subprocess.check_output(["sysctl", "-n", "hw.memsize"], text=True).strip())
    return {
        "git_sha": git_sha,
        "go_version": go_ver,
        "rust_version": rust_ver,
        "os": sw_vers,
        "arch": platform.machine(),
        "cpu": f"{cpu_brand} ({ncpu} cores)",
        "memory_gib": f"{mem_bytes / (1024**3):.1f} GiB",
    }


def format_parity_markdown(
    rust_results: list[dict[str, Any]],
    go_by_id: dict[str, dict[str, Any]],
    tier: str,
) -> str:
    rows = [r for r in rust_results if r["spec"]["tier"] == tier]
    if not rows:
        return ""
    lines = [
        "| Scenario | Rust Med (ms) | Go Med (ms) | Wall Δ | Rust P95 | Rust Stddev | Rust Throughput | Rust CPU/op (ms) | Go CPU/op (ms) | Rust CPU/GiB (s) | Go CPU/GiB (s) | Rust RSS (MiB) | Go RSS (MiB) | RSS Δ |",
        "|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|",
    ]
    for r in rows:
        spec = r["spec"]
        gid = spec.get("go_id")
        g = go_by_id.get(gid) if gid else None

        r_med = r["op_ms"]["median"]
        r_p95 = r["op_ms"]["p95"]
        r_std = r["op_ms"]["stddev"]
        tp_mib = r["throughput_mib_s"]["median"]
        ops_s = r["ops_per_s"]["median"]
        tp_str = f"{tp_mib:.2f} MiB/s" if tp_mib > 0 else (f"{ops_s:.0f} ops/s" if ops_s > 0 else "-")
        r_cpu_op = r["cpu_per_op_ms"]["median"]
        r_cpu_gib = r["cpu_per_gib_s"]["median"]
        r_rss = r["peak_rss_mib"]["median"]

        if g:
            g_med = g["op_ms"]["median"]
            wall_delta = ((r_med - g_med) / g_med * 100.0) if g_med > 0 else 0.0
            g_cpu_op = g["cpu_per_op_ms"]["median"]
            g_cpu_gib = g["cpu_per_gib_s"]["median"]
            g_rss = g["peak_rss_mib"]["median"]
            rss_delta = ((r_rss - g_rss) / g_rss * 100.0) if g_rss > 0 else 0.0
            g_med_s = f"{g_med:.2f}"
            wall_d_s = f"{wall_delta:+.1f}%"
            g_cpu_op_s = f"{g_cpu_op:.3f}"
            g_cpu_gib_s = f"{g_cpu_gib:.3f}" if spec["payload_bytes"] > 0 else "-"
            g_rss_s = f"{g_rss:.2f}"
            rss_d_s = f"{rss_delta:+.1f}%"
        else:
            g_med_s = "-"
            wall_d_s = "-"
            g_cpu_op_s = "-"
            g_cpu_gib_s = "-"
            g_rss_s = "-"
            rss_d_s = "-"

        r_cpu_gib_s = f"{r_cpu_gib:.3f}" if spec["payload_bytes"] > 0 else "-"
        lines.append(
            f"| `{spec['id']}` | {r_med:.2f} | {g_med_s} | {wall_d_s} | "
            f"{r_p95:.2f} | {r_std:.2f} | {tp_str} | {r_cpu_op:.3f} | {g_cpu_op_s} | "
            f"{r_cpu_gib_s} | {g_cpu_gib_s} | {r_rss:.2f} | {g_rss_s} | {rss_d_s} |"
        )
    return "\n".join(lines)


def format_r5_markdown(rust_results: list[dict[str, Any]]) -> str:
    rows = [r for r in rust_results if r["spec"]["tier"] == "r5"]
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
        tp_str = f"{tp_mib:.2f} MiB/s" if tp_mib > 0 else (f"{ops_s:.0f} ops/s" if ops_s > 0 else "-")
        cpu_gib = f"{r['cpu_per_gib_s']['median']:.3f}" if spec["payload_bytes"] > 0 else "-"
        extra = r.get("extra", {})
        note_bits = []
        if "frame_median_ms" in extra:
            note_bits.append(
                f"frame med={extra['frame_median_ms']:.3f}ms p95={extra['frame_p95_ms']:.3f}ms max={extra['frame_max_ms']:.3f}ms"
            )
        if "tunneled_connections" in extra:
            note_bits.append(f"tunneled={extra['tunneled_connections']}")
        if "resumed_bytes" in extra:
            note_bits.append(f"resumed={extra['resumed_bytes']/(1024*1024):.1f}MiB")
        notes = "; ".join(note_bits) if note_bits else spec["description"]
        lines.append(
            f"| `{spec['id']}` | {r['runs']} | {r['op_ms']['median']:.2f} | "
            f"{r['op_ms']['p95']:.2f} | {r['op_ms']['stddev']:.2f} | {tp_str} | "
            f"{r['cpu_per_op_ms']['median']:.3f} | {cpu_gib} | {r['peak_rss_mib']['median']:.2f} | {notes} |"
        )
    return "\n".join(lines)


def main() -> int:
    parser = argparse.ArgumentParser(description="Run TDL Next Rust vs Go benchmark suite.")
    parser.add_argument("--filter", default="", help="Regex filter on scenario id")
    parser.add_argument("--track", choices=["all", "parity", "r5", "go"], default="all")
    parser.add_argument("--skip-build", action="store_true", help="Skip cargo build --release")
    parser.add_argument("--skip-go", action="store_true", help="Skip Go normalized baseline runs")
    parser.add_argument("--go-json", default="", help="Reuse normalized Go JSON from prior run")
    parser.add_argument(
        "--rust-iters-override",
        default="",
        help="Comma-separated ID=N overrides for Rust iters (e.g. S11_texpr_eval_10000=1)",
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
            or (args.track == "go" and s.go_id is not None)
        )
    ]
    if not selected:
        print(f"No scenarios matched --filter={args.filter!r}", file=sys.stderr)
        return 1

    rust_tdl = repo_root / "target" / "release" / "tdl"
    rust_bench = repo_root / "target" / "release" / "tdl-bench"
    if not args.skip_build:
        print("[build] Building release binaries: cargo build --release --bin tdl --bin tdl-bench", file=sys.stderr, flush=True)
        subprocess.run(
            ["cargo", "build", "--release", "--bin", "tdl", "--bin", "tdl-bench"],
            cwd=repo_root,
            check=True,
        )

    if not rust_tdl.exists() or not rust_bench.exists():
        print(f"Missing release binaries: {rust_tdl} / {rust_bench}", file=sys.stderr)
        return 1

    go_by_id: dict[str, dict[str, Any]] = {}
    if args.go_json:
        loaded = json.loads(Path(args.go_json).read_text(encoding="utf-8"))
        for g in loaded.get("go_results", []):
            go_by_id[g["id"]] = g

    hyperfine_results: dict[str, Any] = {}

    with tempfile.TemporaryDirectory(prefix="tdl_rust_bench_") as tmp_str:
        tmp_dir = Path(tmp_str)

        # Mandatory Rust --sanity check before any timing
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

        # Normalized Go baseline runs (if requested and Go baseline dir is present)
        go_tdl: Path | None = None
        has_go_baseline = (repo_root / "benches" / "go_baseline").is_dir()
        if not args.skip_go and not args.go_json and has_go_baseline:
            go_tdl = tmp_dir / "go_tdl"
            go_bench = tmp_dir / "go_baseline.test"
            print("[build] Building Go baseline CLI + go_baseline.test", file=sys.stderr, flush=True)
            subprocess.run(["go", "build", "-o", str(go_tdl), "."], cwd=repo_root, check=True)
            subprocess.run(
                ["go", "test", "-c", "-o", str(go_bench), "./benches/go_baseline"],
                cwd=repo_root,
                check=True,
            )
            go_sanity_home = tmp_dir / "go_sanity_home"
            go_sanity_home.mkdir(parents=True, exist_ok=True)
            subprocess.run(
                [str(go_bench), "-test.v", "-test.run=^TestBenchSanity$"],
                cwd=repo_root,
                env=make_clean_env(go_sanity_home),
                check=True,
            )
            shutil.rmtree(go_sanity_home, ignore_errors=True)

            go_specs = [s for s in selected if s.go_id and s.go_target]
            for idx, s in enumerate(go_specs, 1):
                assert s.go_id and s.go_target
                print(
                    f"[go {idx}/{len(go_specs)}] {s.go_id} (benchtime={s.iters}x, runs={s.runs})...",
                    file=sys.stderr,
                    flush=True,
                )
                g_res = run_go_normalized_scenario(
                    s.go_id,
                    s.kind,
                    s.go_target,
                    s.iters,
                    s.warmup,
                    s.runs,
                    s.payload_bytes,
                    s.ops_per_iter,
                    go_tdl,
                    go_bench,
                    repo_root,
                    tmp_dir,
                )
                go_by_id[s.go_id] = g_res
                print(
                    f"    go median={g_res['op_ms']['median']:.2f}ms cpu/op={g_res['cpu_per_op_ms']['median']:.3f}ms rss={g_res['peak_rss_mib']['median']:.2f}MiB",
                    file=sys.stderr,
                    flush=True,
                )

            if args.track in ("all", "go") and not args.filter:
                for gid, gtarget, _, giters, gbytes, gops in EXTRA_GO_SCENARIOS:
                    print(f"[go extra] {gid} (benchtime={giters}x)...", file=sys.stderr, flush=True)
                    go_by_id[gid] = run_go_normalized_scenario(
                        gid, "go_bench", gtarget, giters, 1, 7, gbytes, gops, go_tdl, go_bench, repo_root, tmp_dir
                    )

        if (not args.skip_go or args.track != "go") and not args.no_hyperfine and any(s.kind in ("cli_cold", "cli_warm") for s in selected):
            print("[hyperfine] Cross-checking CLI startup...", file=sys.stderr, flush=True)
            hyperfine_results = run_hyperfine_cli_check(rust_tdl, go_tdl, tmp_dir, repo_root)

        rust_results: list[dict[str, Any]] = []
        if args.track != "go":
            for idx, s in enumerate(selected, 1):
                if s.id in iters_overrides:
                    s = ParitySpec(**{**asdict(s), "iters": iters_overrides[s.id]})
                print(
                    f"[rust {idx}/{len(selected)}] {s.id} (iters={s.iters}, warmup={s.warmup}, runs={s.runs})...",
                    file=sys.stderr,
                    flush=True,
                )
                r_res = run_rust_scenario(s, rust_tdl, rust_bench, repo_root, tmp_dir)
                rust_results.append(r_res)
                print(
                    f"    rust median={r_res['op_ms']['median']:.2f}ms p95={r_res['op_ms']['p95']:.2f}ms "
                    f"cpu/op={r_res['cpu_per_op_ms']['median']:.3f}ms rss={r_res['peak_rss_mib']['median']:.2f}MiB",
                    file=sys.stderr,
                    flush=True,
                )

    payload = {
        "metadata": meta,
        "go_results": list(go_by_id.values()),
        "rust_results": rust_results,
        "hyperfine": hyperfine_results,
    }

    md_parts = []
    syn_md = format_parity_markdown(rust_results, go_by_id, "synthetic")
    if syn_md:
        md_parts.append("### Track 1A: Synthetic Local Parity (S1–S13)\n\n" + syn_md)
    flt_md = format_parity_markdown(rust_results, go_by_id, "fault")
    if flt_md:
        md_parts.append("### Track 1B: Fault-Injection Parity (F1–F4)\n\n" + flt_md)
    r5_md = format_r5_markdown(rust_results)
    if r5_md:
        md_parts.append("### Track 2: R5 Extended Matrix (R5-1 through R5-7)\n\n" + r5_md)
    md_summary = "\n\n".join(md_parts) + "\n"

    if args.json_out:
        Path(args.json_out).write_text(json.dumps(payload, indent=2) + "\n", encoding="utf-8")
    if args.md_out:
        Path(args.md_out).write_text(md_summary, encoding="utf-8")

    print(md_summary)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
