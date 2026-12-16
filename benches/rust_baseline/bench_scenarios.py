"""Declarative benchmark scenario definitions for TDL Next."""

from __future__ import annotations

from dataclasses import dataclass


@dataclass(frozen=True, slots=True)
class BenchSpec:
    id: str
    tier: str  # "synthetic" | "fault" | "r5"
    kind: str = "rust_bench"  # "cli_cold" | "cli_warm" | "rust_bench"
    rust_target: str = ""
    iters: int = 1
    warmup: int = 1
    runs: int = 7
    payload_bytes: int = 0
    ops_per_iter: int = 1
    description: str = ""

    def __post_init__(self) -> None:
        # Native scenario names double as runner targets and are recorded in the report.
        if self.kind == "rust_bench" and not self.rust_target:
            object.__setattr__(self, "rust_target", self.id)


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
        iters=200,
        warmup=2,
        payload_bytes=1 << 20,
        description="1 x 1 MiB download (threads=4, limit=2)",
    ),
    BenchSpec(
        id="S5_dl_50x64kib",
        tier="synthetic",
        payload_bytes=50 * 64 * 1024,
        ops_per_iter=50,
        description="50 x 64 KiB (<1 MiB) files (threads=4, limit=2)",
    ),
    BenchSpec(
        id="S6_dl_64mib",
        tier="synthetic",
        payload_bytes=64 << 20,
        description="1 x 64 MiB download (threads=4, limit=2)",
    ),
    BenchSpec(
        id="S7_dl_100mib_plus_tail",
        tier="synthetic",
        payload_bytes=(100 << 20) + (512 << 10),
        description="1 x (100 MiB + 512 KiB) download (threads=8, limit=2)",
    ),
    BenchSpec(
        id="S8a_serve_http_full_16mib",
        tier="synthetic",
        payload_bytes=16 << 20,
        description="HTTP serve full 16 MiB GET (200 OK)",
    ),
    BenchSpec(
        id="S8b_serve_http_range_16x256kib",
        tier="synthetic",
        payload_bytes=16 * 256 * 1024,
        ops_per_iter=16,
        description="HTTP serve 16 x 256 KiB Range GETs (206)",
    ),
    BenchSpec(
        id="S9_sqlite_wal_200ops",
        tier="synthetic",
        payload_bytes=200 * 512 * 2,
        ops_per_iter=400,
        description="StorageHandle SQLite WAL: 200 Set + 200 Get (512 B)",
    ),
    BenchSpec(
        id="S10a_tmessage_parse_2000",
        tier="synthetic",
        iters=50,
        ops_per_iter=2000,
        description="ExportStreamParser on 2,000-msg result.json",
    ),
    BenchSpec(
        id="S10b_tmessage_parse_10000",
        tier="synthetic",
        iters=20,
        ops_per_iter=10000,
        description="ExportStreamParser on 10,000-msg result.json",
    ),
    BenchSpec(
        id="S12_tplfunc_render_1000",
        tier="synthetic",
        iters=200,
        warmup=2,
        ops_per_iter=1000,
        description="TemplateRenderer + filenamify across 1,000 ASCII+CJK filenames",
    ),
    BenchSpec(
        id="S13_chat_export_encode_5000",
        tier="synthetic",
        iters=100,
        ops_per_iter=5000,
        description="Chat export encoding 5,000 messages to JSON file",
    ),
    # --- Fault-Injection Tier (F1-F4) ---
    BenchSpec(
        id="F1_downloader_error_swallow",
        tier="fault",
        payload_bytes=9 << 20,
        ops_per_iter=10,
        description="10 x 1 MiB attempted, 9 MiB completed; file #3 fails at offset 0",
    ),
    BenchSpec(
        id="F2a_slow_stalled_chunks_threads1",
        tier="fault",
        payload_bytes=8 << 20,
        description="8 MiB with 50ms/chunk + 150ms stall every 4th chunk (threads=1)",
    ),
    BenchSpec(
        id="F2b_slow_stalled_chunks_threads4",
        tier="fault",
        payload_bytes=8 << 20,
        description="8 MiB with 50ms/chunk + 150ms stall every 4th chunk (threads=4)",
    ),
    BenchSpec(
        id="F3a_small_file_200ms_stall_limit1",
        tier="fault",
        payload_bytes=20 * 64 * 1024,
        ops_per_iter=20,
        description="20 x 64 KiB (<1 MiB) files at limit=1 (zero artificial stall)",
    ),
    BenchSpec(
        id="F3b_small_file_200ms_stall_limit2",
        tier="fault",
        payload_bytes=20 * 64 * 1024,
        ops_per_iter=20,
        description="20 x 64 KiB (<1 MiB) files at limit=2",
    ),
    BenchSpec(
        id="F3c_small_file_200ms_stall_limit8",
        tier="fault",
        payload_bytes=20 * 64 * 1024,
        ops_per_iter=20,
        description="20 x 64 KiB (<1 MiB) files at limit=8",
    ),
    BenchSpec(
        id="F4a_kv_file_rewrite_50keys",
        tier="fault",
        iters=1000,
        description="SQLite WAL updates alternating 512-byte values at 50 existing keys",
    ),
    BenchSpec(
        id="F4b_kv_file_rewrite_250keys",
        tier="fault",
        iters=200,
        description="SQLite WAL updates alternating 512-byte values at 250 existing keys",
    ),
    BenchSpec(
        id="F4c_kv_file_rewrite_500keys",
        tier="fault",
        iters=100,
        description="SQLite WAL updates alternating 512-byte values at 500 existing keys",
    ),
    BenchSpec(
        id="F4d_kv_concurrent8",
        tier="fault",
        iters=100,
        ops_per_iter=8,
        description="8-task concurrent StorageHandle Set (zero lost updates)",
    ),
    # --- Extended Matrix (R5) ---
    BenchSpec(
        id="S8b_mid_range_16x256kib",
        tier="r5",
        payload_bytes=16 * 256 * 1024,
        ops_per_iter=16,
        description="tdl-serve 16 x 256 KiB mid-file closed-end Range GETs (206)",
    ),
    BenchSpec(
        id="S9_sqlite_bitmap_200ops",
        tier="r5",
        payload_bytes=200 * 512 * 1024,
        ops_per_iter=200,
        description="StorageHandle 200x mark_chunk_done + flush + get_resume_bitmap",
    ),
    BenchSpec(
        id="R5_1a_mtproto_1mib",
        tier="r5",
        iters=5,
        payload_bytes=1 << 20,
        description="MockTelegramCluster encrypted MTProto 2.0 loopback 1 MiB",
    ),
    BenchSpec(
        id="R5_1a_mtproto_16mib",
        tier="r5",
        payload_bytes=16 << 20,
        description="MockTelegramCluster encrypted MTProto 2.0 loopback 16 MiB",
    ),
    BenchSpec(
        id="R5_1a_mtproto_64mib",
        tier="r5",
        payload_bytes=64 << 20,
        description="MockTelegramCluster encrypted MTProto 2.0 loopback 64 MiB",
    ),
    BenchSpec(
        id="R5_1a_mtproto_256mib",
        tier="r5",
        payload_bytes=256 << 20,
        description="MockTelegramCluster encrypted MTProto 2.0 loopback 256 MiB",
    ),
    BenchSpec(
        id="R5_1b_dl_1gib",
        tier="r5",
        payload_bytes=1 << 30,
        description="1 GiB download via TransferKernel + BoundedDiskWriter + SHA-256",
    ),
    BenchSpec(
        id="R5_1b_ul_1gib",
        tier="r5",
        runs=5,
        payload_bytes=1 << 30,
        description="1 GiB upload via TransferKernel + BoundedDiskReader + saveBigFilePart",
    ),
    BenchSpec(
        id="R5_1c_dl_4gib",
        tier="r5",
        runs=5,
        payload_bytes=4 * (1 << 30),
        description="4 GiB (8,192 x 512 KiB) download + ChunkBitmap + >u32::MAX boundary",
    ),
    BenchSpec(
        id="R5_2a_small_50x64kib",
        tier="r5",
        payload_bytes=50 * 64 * 1024,
        ops_per_iter=50,
        description="50 x 64 KiB SHA-256 verified batch (limit=2, threads=4)",
    ),
    BenchSpec(
        id="R5_2b_small_100x64kib",
        tier="r5",
        payload_bytes=100 * 64 * 1024,
        ops_per_iter=100,
        description="100 x 64 KiB SHA-256 verified batch (limit=4, threads=4)",
    ),
    BenchSpec(
        id="R5_2c_small_100x128kib",
        tier="r5",
        payload_bytes=100 * 128 * 1024,
        ops_per_iter=100,
        description="100 x 128 KiB SHA-256 verified batch (limit=8, threads=4)",
    ),
    BenchSpec(
        id="R5_3_mixed_sizes",
        tier="r5",
        payload_bytes=20 * 32 * 1024 + 8 * (4 << 20) + 2 * ((64 << 20) + (123 << 10)),
        ops_per_iter=30,
        description="Mixed 30 files: 20x32KiB + 8x4MiB + 2x(64MiB+123KiB)",
    ),
    BenchSpec(
        id="R5_4a_multi_dc",
        tier="r5",
        payload_bytes=2 * (16 << 20),
        ops_per_iter=2,
        description="Multi-DC (DC1 + DC2 media_only) concurrent 2x16 MiB",
    ),
    BenchSpec(
        id="R5_4b_multi_ns",
        tier="r5",
        payload_bytes=3 * (16 << 20),
        ops_per_iter=3,
        description="Multi-account 3 isolated namespaces concurrent 3x16 MiB",
    ),
    BenchSpec(
        id="R5_5a_proxy_socks5",
        tier="r5",
        payload_bytes=16 << 20,
        description="SOCKS5 proxy (MockSocks5Proxy) 16 MiB encrypted MTProto download",
    ),
    BenchSpec(
        id="R5_5b_proxy_http_connect",
        tier="r5",
        payload_bytes=16 << 20,
        description="HTTP CONNECT proxy (MockHttpProxy) 16 MiB encrypted MTProto download",
    ),
    BenchSpec(
        id="R5_5c_proxy_https_connect",
        tier="r5",
        payload_bytes=16 << 20,
        description="HTTPS CONNECT proxy (MockHttpsProxy + TLS verify) 16 MiB download",
    ),
    BenchSpec(
        id="R5_6a_fault_tcp_drop",
        tier="r5",
        payload_bytes=16 << 20,
        description="Fault injection: transient TCP drop after 8 getFile requests (16 MiB)",
    ),
    BenchSpec(
        id="R5_6b_fault_flood_wait",
        tier="r5",
        runs=5,
        payload_bytes=16 << 20,
        description="Fault injection: FLOOD_WAIT_1 recovery (16 MiB)",
    ),
    BenchSpec(
        id="R5_6c_fault_file_ref_expired",
        tier="r5",
        payload_bytes=16 << 20,
        description="Fault injection: FILE_REFERENCE_EXPIRED single-flight refresh (16 MiB)",
    ),
    BenchSpec(
        id="R5_6d_fault_cdn_filehash",
        tier="r5",
        payload_bytes=16 << 20,
        description="Fault injection: CDN DC203 AES-256-CTR + FileHash SHA-256 + reupload",
    ),
    BenchSpec(
        id="R5_6e_fault_crash_resume",
        tier="r5",
        payload_bytes=16 << 20,
        description="Cancel at 25%, then reopen and resume; throughput counts newly fetched bytes",
    ),
    BenchSpec(
        id="R5_7_tui_render_burst",
        tier="r5",
        ops_per_iter=10200,
        description="100 active tasks, 100 history entries, 10,000 progress events and 200 frames",
    ),
]
