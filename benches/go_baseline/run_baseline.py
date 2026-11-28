#!/usr/bin/env python3
"""Reproducible Go baseline benchmark runner for TDL Next.

Builds `tdl` and `go_baseline.test` into an isolated temporary directory, executes
each CLI and Go benchmark scenario in an isolated subprocess under macOS
`/usr/bin/time -l` with isolated temporary `HOME` (never touching `~/.tdl`), and
aggregates Median, P95, Mean, Stddev, throughput, CPU (user + sys), Peak RSS,
and Go `-benchmem` allocation metrics across >= 7 timed runs.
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
GO_BENCH_RE = re.compile(
    r"^(Benchmark\S+)\s+(\d+)\s+([0-9.]+)\s+ns/op"
    r"(?:\s+([0-9.]+)\s+MB/s)?"
    r"(?:\s+(\d+)\s+B/op\s+(\d+)\s+allocs/op)?",
    re.MULTILINE,
)


@dataclass
class ScenarioSpec:
    id: str
    tier: str
    kind: str  # "cli_cold", "cli_warm", "go_bench"
    target: str  # CLI args or Go Benchmark name
    benchtime: str = "300ms"
    warmup: int = 2
    runs: int = 7
    payload_bytes: int = 0
    ops_per_iter: int = 1
    description: str = ""


SCENARIOS: list[ScenarioSpec] = [
    # Tier 1: Synthetic Local Tier (CLI)
    ScenarioSpec(
        id="S1_cli_version_warm",
        tier="synthetic",
        kind="cli_warm",
        target="version",
        warmup=2,
        runs=9,
        description="`tdl version` with pre-warmed isolated temp HOME",
    ),
    ScenarioSpec(
        id="S2_cli_help_cold",
        tier="synthetic",
        kind="cli_cold",
        target="--help",
        warmup=1,
        runs=7,
        description="`tdl --help` with fresh empty temp HOME per run",
    ),
    ScenarioSpec(
        id="S3_cli_help_warm",
        tier="synthetic",
        kind="cli_warm",
        target="--help",
        warmup=2,
        runs=9,
        description="`tdl --help` with pre-warmed isolated temp HOME",
    ),
    ScenarioSpec(
        id="S3b_cli_dl_help_warm",
        tier="synthetic",
        kind="cli_warm",
        target="dl --help",
        warmup=2,
        runs=9,
        description="`tdl dl --help` with pre-warmed isolated temp HOME",
    ),
    # Tier 1: Synthetic Local Tier (Go Benchmarks)
    ScenarioSpec(
        id="S4_dl_1mib",
        tier="synthetic",
        kind="go_bench",
        target="BenchmarkDL_1MiB",
        benchtime="500ms",
        warmup=2,
        runs=7,
        payload_bytes=1 << 20,
        description="1 x 1 MiB download (Threads=4, Limit=2) to temp file",
    ),
    ScenarioSpec(
        id="S5_dl_50x64kib",
        tier="synthetic",
        kind="go_bench",
        target="BenchmarkDL_50x64KiB",
        benchtime="1x",
        warmup=1,
        runs=7,
        payload_bytes=50 * 64 * 1024,
        ops_per_iter=50,
        description="50 x 64 KiB (<1 MiB) files (Threads=4, Limit=2; hits 200ms progress.go stall)",
    ),
    ScenarioSpec(
        id="S6_dl_64mib",
        tier="synthetic",
        kind="go_bench",
        target="BenchmarkDL_64MiB",
        benchtime="1x",
        warmup=1,
        runs=7,
        payload_bytes=64 << 20,
        description="1 x 64 MiB download (Threads=4, Limit=2) to temp file",
    ),
    ScenarioSpec(
        id="S7_dl_100mib_plus_tail",
        tier="synthetic",
        kind="go_bench",
        target="BenchmarkDL_100MiB_PlusTail",
        benchtime="1x",
        warmup=1,
        runs=7,
        payload_bytes=(100 << 20) + (512 << 10),
        description="1 x (100 MiB + 512 KiB) download (Threads=8, Limit=2; exercises tail <1MiB)",
    ),
    ScenarioSpec(
        id="S8a_serve_http_full_16mib",
        tier="synthetic",
        kind="go_bench",
        target="BenchmarkServe_HTTPRange_Full16MiB",
        benchtime="1x",
        warmup=1,
        runs=7,
        payload_bytes=16 << 20,
        description="HTTP serve pipeline (partio+tg_io+http_io) full 16 MiB GET",
    ),
    ScenarioSpec(
        id="S8b_serve_http_range_16x256kib",
        tier="synthetic",
        kind="go_bench",
        target="BenchmarkServe_HTTPRange_16x256KiB",
        benchtime="1x",
        warmup=1,
        runs=7,
        payload_bytes=16 * 256 * 1024,
        ops_per_iter=16,
        description="HTTP serve pipeline 16 x 256 KiB Range GET requests",
    ),
    ScenarioSpec(
        id="S9a_kv_bolt_200ops",
        tier="synthetic",
        kind="go_bench",
        target="BenchmarkKV_Bolt_200Ops",
        benchtime="1x",
        warmup=1,
        runs=7,
        payload_bytes=200 * 512 * 2,
        ops_per_iter=400,
        description="pkg/kv DriverBolt: 200 Set + 200 Get on 512 B payloads",
    ),
    ScenarioSpec(
        id="S9b_kv_file_200ops",
        tier="synthetic",
        kind="go_bench",
        target="BenchmarkKV_File_200Ops",
        benchtime="1x",
        warmup=1,
        runs=7,
        payload_bytes=200 * 512 * 2,
        ops_per_iter=400,
        description="pkg/kv DriverFile: 200 Set + 200 Get on 512 B payloads",
    ),
    ScenarioSpec(
        id="S9c_kv_legacy_200ops",
        tier="synthetic",
        kind="go_bench",
        target="BenchmarkKV_Legacy_200Ops",
        benchtime="1x",
        warmup=1,
        runs=7,
        payload_bytes=200 * 512 * 2,
        ops_per_iter=400,
        description="pkg/kv DriverLegacy: 200 Set + 200 Get on 512 B payloads",
    ),
    ScenarioSpec(
        id="S10a_tmessage_parse_2000",
        tier="synthetic",
        kind="go_bench",
        target="BenchmarkTMessage_Parse_2000",
        benchtime="300ms",
        warmup=1,
        runs=7,
        ops_per_iter=2000,
        description="pkg/tmessage.FromFile parsing 2,000-message Desktop result.json",
    ),
    ScenarioSpec(
        id="S10b_tmessage_parse_10000",
        tier="synthetic",
        kind="go_bench",
        target="BenchmarkTMessage_Parse_10000",
        benchtime="500ms",
        warmup=1,
        runs=7,
        ops_per_iter=10000,
        description="pkg/tmessage.FromFile parsing 10,000-message Desktop result.json",
    ),
    ScenarioSpec(
        id="S11_texpr_eval_10000",
        tier="synthetic",
        kind="go_bench",
        target="BenchmarkTExpr_Eval_10000",
        benchtime="300ms",
        warmup=2,
        runs=7,
        ops_per_iter=10000,
        description="pkg/texpr.Run evaluating filter across 10,000 EnvMessage structs",
    ),
    ScenarioSpec(
        id="S12_tplfunc_render_1000",
        tier="synthetic",
        kind="go_bench",
        target="BenchmarkTplFunc_Render_1000",
        benchtime="300ms",
        warmup=2,
        runs=7,
        ops_per_iter=1000,
        description="pkg/tplfunc + text/template rendering 1,000 ASCII+CJK filenames",
    ),
    ScenarioSpec(
        id="S13_chat_export_encode_5000",
        tier="synthetic",
        kind="go_bench",
        target="BenchmarkChatExport_Encode_5000",
        benchtime="500ms",
        warmup=1,
        runs=7,
        ops_per_iter=5000,
        description="app/chat export encoding 5,000 messages via texpr+json+jx",
    ),
    # Tier 2: Simulated Fault-Injection Tier
    ScenarioSpec(
        id="F1_downloader_error_swallow",
        tier="fault",
        kind="go_bench",
        target="BenchmarkFault_F1_DownloaderErrorSwallow",
        benchtime="1x",
        warmup=1,
        runs=7,
        payload_bytes=10 << 20,
        ops_per_iter=10,
        description="10 x 1 MiB where file #3 fails chunk #1; Download() returns nil",
    ),
    ScenarioSpec(
        id="F2a_slow_stalled_chunks_threads1",
        tier="fault",
        kind="go_bench",
        target="BenchmarkFault_F2_SlowStalledChunks_Threads1",
        benchtime="1x",
        warmup=1,
        runs=7,
        payload_bytes=8 << 20,
        description="8 MiB with 50ms/chunk + 150ms stall every 4th chunk (Threads=1)",
    ),
    ScenarioSpec(
        id="F2b_slow_stalled_chunks_threads4",
        tier="fault",
        kind="go_bench",
        target="BenchmarkFault_F2_SlowStalledChunks_Threads4",
        benchtime="1x",
        warmup=1,
        runs=7,
        payload_bytes=8 << 20,
        description="8 MiB with 50ms/chunk + 150ms stall every 4th chunk (Threads=4)",
    ),
    ScenarioSpec(
        id="F3a_small_file_200ms_stall_limit1",
        tier="fault",
        kind="go_bench",
        target="BenchmarkFault_F3_SmallFile200msStall_Limit1",
        benchtime="1x",
        warmup=1,
        runs=7,
        payload_bytes=20 * 64 * 1024,
        ops_per_iter=20,
        description="20 x 64 KiB (<1 MiB) files at Limit=1 (~4.0s floor)",
    ),
    ScenarioSpec(
        id="F3b_small_file_200ms_stall_limit2",
        tier="fault",
        kind="go_bench",
        target="BenchmarkFault_F3_SmallFile200msStall_Limit2",
        benchtime="1x",
        warmup=1,
        runs=7,
        payload_bytes=20 * 64 * 1024,
        ops_per_iter=20,
        description="20 x 64 KiB (<1 MiB) files at Limit=2 (~2.0s floor)",
    ),
    ScenarioSpec(
        id="F3c_small_file_200ms_stall_limit8",
        tier="fault",
        kind="go_bench",
        target="BenchmarkFault_F3_SmallFile200msStall_Limit8",
        benchtime="1x",
        warmup=1,
        runs=7,
        payload_bytes=20 * 64 * 1024,
        ops_per_iter=20,
        description="20 x 64 KiB (<1 MiB) files at Limit=8 (~0.6s floor)",
    ),
    ScenarioSpec(
        id="F4a_kv_file_rewrite_50keys",
        tier="fault",
        kind="go_bench",
        target="BenchmarkFault_F4_KVFileRewrite_50Keys",
        benchtime="200ms",
        warmup=1,
        runs=7,
        description="pkg/kv DriverFile Set latency at 50 existing keys",
    ),
    ScenarioSpec(
        id="F4b_kv_file_rewrite_250keys",
        tier="fault",
        kind="go_bench",
        target="BenchmarkFault_F4_KVFileRewrite_250Keys",
        benchtime="200ms",
        warmup=1,
        runs=7,
        description="pkg/kv DriverFile Set latency at 250 existing keys",
    ),
    ScenarioSpec(
        id="F4c_kv_file_rewrite_500keys",
        tier="fault",
        kind="go_bench",
        target="BenchmarkFault_F4_KVFileRewrite_500Keys",
        benchtime="200ms",
        warmup=1,
        runs=7,
        description="pkg/kv DriverFile Set latency at 500 existing keys",
    ),
    ScenarioSpec(
        id="F4d_kv_file_concurrent8",
        tier="fault",
        kind="go_bench",
        target="BenchmarkFault_F4_KVFileConcurrent8",
        benchtime="200ms",
        warmup=1,
        runs=7,
        ops_per_iter=8,
        description="pkg/kv DriverFile 8-goroutine concurrent Set",
    ),
    ScenarioSpec(
        id="F4e_kv_bolt_concurrent8",
        tier="fault",
        kind="go_bench",
        target="BenchmarkFault_F4_KVBoltConcurrent8",
        benchtime="200ms",
        warmup=1,
        runs=7,
        ops_per_iter=8,
        description="pkg/kv DriverBolt 8-goroutine concurrent Set",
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
        return {"median": 0.0, "p95": 0.0, "mean": 0.0, "stddev": 0.0, "min": 0.0, "max": 0.0}
    return {
        "median": statistics.median(values),
        "p95": percentile(values, 95.0),
        "mean": statistics.mean(values),
        "stddev": statistics.stdev(values) if len(values) > 1 else 0.0,
        "min": min(values),
        "max": max(values),
    }


def parse_time_l(stderr_text: str) -> tuple[float, float, float, int]:
    """Return (real_s, user_s, sys_s, max_rss_bytes) from macOS `/usr/bin/time -l`."""
    m_time = TIME_REAL_USER_SYS_RE.search(stderr_text)
    if not m_time:
        raise RuntimeError(f"Failed to parse `/usr/bin/time -l` timing from:\n{stderr_text}")
    real_s = float(m_time.group(1))
    user_s = float(m_time.group(2))
    sys_s = float(m_time.group(3))

    m_rss = TIME_MAX_RSS_RE.search(stderr_text)
    if not m_rss:
        raise RuntimeError(f"Failed to parse `/usr/bin/time -l` RSS from:\n{stderr_text}")
    max_rss_bytes = int(m_rss.group(1))
    return real_s, user_s, sys_s, max_rss_bytes


def run_timed_subprocess(cmd: list[str], env: dict[str, str], cwd: str) -> dict[str, Any]:
    wrapped = ["/usr/bin/time", "-l", *cmd]
    t0 = time.perf_counter()
    proc = subprocess.run(
        wrapped,
        cwd=cwd,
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
    _real_s, user_s, sys_s, max_rss_bytes = parse_time_l(proc.stderr)
    return {
        "wall_ms": wall_s * 1000.0,
        "cpu_user_s": user_s,
        "cpu_sys_s": sys_s,
        "cpu_total_s": user_s + sys_s,
        "peak_rss_mib": max_rss_bytes / (1024.0 * 1024.0),
        "stdout": proc.stdout,
    }


def parse_go_bench_stdout(stdout_text: str) -> dict[str, float]:
    m = GO_BENCH_RE.search(stdout_text)
    if not m:
        raise RuntimeError(f"Failed to parse Go benchmark output:\n{stdout_text}")
    return {
        "iters": float(m.group(2)),
        "ns_per_op": float(m.group(3)),
        "go_mb_s": float(m.group(4)) if m.group(4) else 0.0,
        "b_per_op": float(m.group(5)) if m.group(5) else 0.0,
        "allocs_per_op": float(m.group(6)) if m.group(6) else 0.0,
    }


def run_scenario(
    spec: ScenarioSpec,
    tdl_bin: Path,
    bench_bin: Path,
    repo_root: Path,
    base_tmp: Path,
) -> dict[str, Any]:
    warm_home = base_tmp / f"home_warm_{spec.id}"
    warm_home.mkdir(parents=True, exist_ok=True)
    if spec.kind == "cli_warm":
        env_init = os.environ.copy()
        env_init["HOME"] = str(warm_home)
        subprocess.run([str(tdl_bin), "version"], env=env_init, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, check=True)

    total_iters = spec.warmup + spec.runs
    samples: list[dict[str, float]] = []

    for idx in range(total_iters):
        env = os.environ.copy()
        cold_home: Path | None = None
        if spec.kind == "cli_cold":
            cold_home = base_tmp / f"home_cold_{spec.id}_{idx}"
            cold_home.mkdir(parents=True, exist_ok=True)
            env["HOME"] = str(cold_home)
        elif spec.kind == "cli_warm":
            env["HOME"] = str(warm_home)
        else:
            bench_home = base_tmp / f"home_bench_{spec.id}_{idx}"
            bench_home.mkdir(parents=True, exist_ok=True)
            env["HOME"] = str(bench_home)
            env["TMPDIR"] = str(bench_home)

        if spec.kind in ("cli_cold", "cli_warm"):
            args = [str(tdl_bin), *spec.target.split()]
            res = run_timed_subprocess(args, env=env, cwd=str(repo_root))
            op_ms = res["wall_ms"]
            throughput_mib_s = 0.0
            ops_per_s = 1000.0 / op_ms if op_ms > 0 else 0.0
            b_per_op = 0.0
            allocs_per_op = 0.0
        else:
            args = [
                str(bench_bin),
                "-test.run=^$",
                f"-test.bench=^{spec.target}$",
                f"-test.benchtime={spec.benchtime}",
                "-test.benchmem",
            ]
            res = run_timed_subprocess(args, env=env, cwd=str(repo_root))
            gb = parse_go_bench_stdout(res["stdout"])
            op_ms = gb["ns_per_op"] / 1e6
            sec_per_op = gb["ns_per_op"] / 1e9
            throughput_mib_s = (
                (spec.payload_bytes / (1024.0 * 1024.0)) / sec_per_op
                if (spec.payload_bytes > 0 and sec_per_op > 0)
                else 0.0
            )
            ops_per_s = (spec.ops_per_iter / sec_per_op) if sec_per_op > 0 else 0.0
            b_per_op = gb["b_per_op"]
            allocs_per_op = gb["allocs_per_op"]

        if cold_home is not None:
            shutil.rmtree(cold_home, ignore_errors=True)
        elif spec.kind == "go_bench":
            shutil.rmtree(Path(env["HOME"]), ignore_errors=True)

        if idx >= spec.warmup:
            samples.append(
                {
                    "op_ms": op_ms,
                    "subproc_wall_ms": res["wall_ms"],
                    "throughput_mib_s": throughput_mib_s,
                    "ops_per_s": ops_per_s,
                    "cpu_total_s": res["cpu_total_s"],
                    "cpu_user_s": res["cpu_user_s"],
                    "cpu_sys_s": res["cpu_sys_s"],
                    "peak_rss_mib": res["peak_rss_mib"],
                    "b_per_op": b_per_op,
                    "allocs_per_op": allocs_per_op,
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
        "peak_rss_mib": stats_summary([s["peak_rss_mib"] for s in samples]),
        "b_per_op_median": statistics.median([s["b_per_op"] for s in samples]),
        "allocs_per_op_median": statistics.median([s["allocs_per_op"] for s in samples]),
    }


def collect_metadata(repo_root: Path) -> dict[str, str]:
    git_sha = subprocess.check_output(["git", "rev-parse", "HEAD"], cwd=repo_root, text=True).strip()
    go_ver = subprocess.check_output(["go", "version"], cwd=repo_root, text=True).strip()
    sw_vers = subprocess.check_output(["sw_vers"], text=True).strip().replace("\n", "; ")
    cpu_brand = subprocess.check_output(["sysctl", "-n", "machdep.cpu.brand_string"], text=True).strip()
    ncpu = subprocess.check_output(["sysctl", "-n", "hw.ncpu"], text=True).strip()
    mem_bytes = int(subprocess.check_output(["sysctl", "-n", "hw.memsize"], text=True).strip())
    return {
        "git_sha": git_sha,
        "go_version": go_ver,
        "os": sw_vers,
        "arch": platform.machine(),
        "cpu": f"{cpu_brand} ({ncpu} cores)",
        "memory_gib": f"{mem_bytes / (1024**3):.1f} GiB",
    }


def format_markdown_table(results: list[dict[str, Any]], tier: str) -> str:
    rows = [r for r in results if r["spec"]["tier"] == tier]
    lines = [
        "| Scenario | Runs | Median (ms) | P95 (ms) | Stddev (ms) | Throughput (MiB/s or ops/s) | CPU Median (s) | Peak RSS Median (MiB) | Go B/op | Go allocs/op |",
        "|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|",
    ]
    for r in rows:
        spec = r["spec"]
        tp_mib = r["throughput_mib_s"]["median"]
        ops_s = r["ops_per_s"]["median"]
        if tp_mib > 0:
            tp_str = f"{tp_mib:.2f} MiB/s"
        elif ops_s > 0:
            tp_str = f"{ops_s:.1f} ops/s"
        else:
            tp_str = "-"
        b_op = f"{r['b_per_op_median']:.0f}" if spec["kind"] == "go_bench" else "-"
        allocs = f"{r['allocs_per_op_median']:.0f}" if spec["kind"] == "go_bench" else "-"
        lines.append(
            f"| `{spec['id']}` | {r['runs']} | "
            f"{r['op_ms']['median']:.2f} | {r['op_ms']['p95']:.2f} | {r['op_ms']['stddev']:.2f} | "
            f"{tp_str} | {r['cpu_total_s']['median']:.3f} | {r['peak_rss_mib']['median']:.2f} | "
            f"{b_op} | {allocs} |"
        )
    return "\n".join(lines)


def main() -> int:
    parser = argparse.ArgumentParser(description="Run TDL Next Go baseline benchmarks.")
    parser.add_argument("--filter", default="", help="Regex filter on scenario id")
    parser.add_argument("--json-out", default="", help="Optional path to write full JSON results")
    parser.add_argument("--md-out", default="", help="Optional path to write Markdown summary tables")
    args = parser.parse_args()

    repo_root = Path(__file__).resolve().parents[2]
    meta = collect_metadata(repo_root)

    selected = [s for s in SCENARIOS if not args.filter or re.search(args.filter, s.id)]
    if not selected:
        print(f"No scenarios matched --filter={args.filter!r}", file=sys.stderr)
        return 1

    with tempfile.TemporaryDirectory(prefix="tdl_go_baseline_") as tmp_str:
        tmp_dir = Path(tmp_str)
        tdl_bin = tmp_dir / "tdl"
        bench_bin = tmp_dir / "go_baseline.test"

        print(f"[build] Building tdl CLI -> {tdl_bin}", file=sys.stderr)
        subprocess.run(["go", "build", "-o", str(tdl_bin), "."], cwd=repo_root, check=True)

        print(f"[build] Compiling go_baseline.test -> {bench_bin}", file=sys.stderr)
        subprocess.run(
            ["go", "test", "-c", "-o", str(bench_bin), "./benches/go_baseline"],
            cwd=repo_root,
            check=True,
        )

        # Sanity check before running benchmarks
        print("[sanity] Running TestBenchSanity", file=sys.stderr)
        sanity_env = os.environ.copy()
        sanity_home = tmp_dir / "sanity_home"
        sanity_home.mkdir(parents=True, exist_ok=True)
        sanity_env["HOME"] = str(sanity_home)
        sanity_env["TMPDIR"] = str(sanity_home)
        subprocess.run(
            [str(bench_bin), "-test.v", "-test.run=^TestBenchSanity$"],
            cwd=repo_root,
            env=sanity_env,
            check=True,
        )
        shutil.rmtree(sanity_home, ignore_errors=True)

        results: list[dict[str, Any]] = []
        for idx, spec in enumerate(selected, 1):
            print(
                f"[{idx}/{len(selected)}] Running {spec.id} (warmup={spec.warmup}, runs={spec.runs})...",
                file=sys.stderr,
                flush=True,
            )
            res = run_scenario(spec, tdl_bin, bench_bin, repo_root, tmp_dir)
            results.append(res)
            print(
                f"    median={res['op_ms']['median']:.2f}ms p95={res['op_ms']['p95']:.2f}ms "
                f"rss={res['peak_rss_mib']['median']:.2f}MiB cpu={res['cpu_total_s']['median']:.3f}s",
                file=sys.stderr,
                flush=True,
            )

    payload = {"metadata": meta, "results": results}
    md_summary = (
        "### Synthetic Local Tier (S1–S13)\n\n"
        + format_markdown_table(results, "synthetic")
        + "\n\n### Simulated Fault-Injection Tier (F1–F4)\n\n"
        + format_markdown_table(results, "fault")
        + "\n"
    )

    if args.json_out:
        Path(args.json_out).write_text(json.dumps(payload, indent=2) + "\n", encoding="utf-8")
    if args.md_out:
        Path(args.md_out).write_text(md_summary, encoding="utf-8")

    print(md_summary)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
