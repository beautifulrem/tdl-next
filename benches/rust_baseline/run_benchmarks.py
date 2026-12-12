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

try:
    import resource
except ImportError:
    resource = None  # Windows does not provide Unix `resource`
import shlex
import shutil
import statistics
import subprocess
import sys
import tempfile
import time
from dataclasses import asdict, replace
from pathlib import Path
from typing import Any

from bench_scenarios import SCENARIOS, BenchSpec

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


def run_timed_subprocess(
    cmd: list[str], env: dict[str, str], cwd: Path
) -> dict[str, Any]:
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

    ru_before = (
        resource.getrusage(resource.RUSAGE_CHILDREN) if resource is not None else None
    )
    t0 = time.perf_counter()
    proc = subprocess.run(
        wrapped,
        cwd=str(cwd),
        env=env,
        capture_output=True,
        text=True,
        encoding="utf-8",
        errors="replace",
        check=False,
    )
    wall_s = time.perf_counter() - t0
    ru_after = (
        resource.getrusage(resource.RUSAGE_CHILDREN) if resource is not None else None
    )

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
        if ru_before is not None and ru_after is not None:
            user_s = max(0.0, ru_after.ru_utime - ru_before.ru_utime)
            sys_s = max(0.0, ru_after.ru_stime - ru_before.ru_stime)
        else:
            user_s = 0.0
            sys_s = 0.0
        # RUSAGE_CHILDREN.ru_maxrss is cumulative across the process lifetime,
        # not per-command, so report 0.0 when external `time` is unavailable.
        parsed = {
            "real_s": wall_s,
            "cpu_user_s": user_s,
            "cpu_sys_s": sys_s,
            "cpu_total_s": user_s + sys_s,
            "peak_rss_mib": 0.0,
            "footprint_mib": 0.0,
            "instructions": 0.0,
            "cycles": 0.0,
        }

    return {**parsed, "wall_ms": wall_s * 1000.0, "stdout": proc.stdout}


def make_clean_env(home_dir: Path) -> dict[str, str]:
    env = os.environ.copy()
    for k in list(env.keys()):
        if k.startswith(("TDLN_", "TDL_", "XDG_")) or k.upper() in {
            "HTTP_PROXY",
            "HTTPS_PROXY",
            "ALL_PROXY",
            "NO_PROXY",
        }:
            env.pop(k, None)
    env["HOME"] = str(home_dir)
    env["TMPDIR"] = str(home_dir)
    env["TDLN_NO_SYSTEM_PROXY"] = "1"
    env["TDLN_DISABLE_KEYRING"] = "1"
    env["TDLN_NO_UPDATE_CHECK"] = "1"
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
    resumed_samples: list[int] = []
    frame_samples_ms: list[float] = []
    events_delivered = 0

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
            if "frames" in last_extra:
                frame_ns = last_extra.pop("frame_ns_samples", [])
                if not frame_ns or len(frame_ns) != last_extra["frames"]:
                    raise ValueError("Incomplete TUI frame samples. Rebuild tdl-bench.")
                if idx >= spec.warmup:
                    frame_samples_ms.extend(ns / 1e6 for ns in frame_ns)
                    events_delivered += last_extra["events_delivered"]
            payload_bytes = spec.payload_bytes
            if "attempted_bytes" in last_extra:
                payload_bytes = int(data["bytes_per_op"])
                if payload_bytes != spec.payload_bytes:
                    raise ValueError("Completed bytes disagree with the scenario")
            if "resumed_bytes" in last_extra:
                payload_bytes = int(data["bytes_per_op"])
                if payload_bytes + last_extra["resumed_bytes"] != spec.payload_bytes:
                    raise ValueError("Resume byte counts disagree with the file size")
                if idx >= spec.warmup:
                    resumed_samples.append(last_extra["resumed_bytes"])
            op_ms = float(data["ns_per_op"]) / 1e6
            sec_per_op = float(data["ns_per_op"]) / 1e9
            tp_mib_s = (
                (payload_bytes / (1024.0 * 1024.0)) / sec_per_op
                if (payload_bytes > 0 and sec_per_op > 0)
                else 0.0
            )
            ops_s = (spec.ops_per_iter / sec_per_op) if sec_per_op > 0 else 0.0
            cpu_per_op_s = res["cpu_total_s"] / float(spec.iters)
            cpu_per_op_ms = cpu_per_op_s * 1000.0
            cpu_per_gib_s = (
                cpu_per_op_s / (payload_bytes / (1024.0**3))
                if payload_bytes > 0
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
    if resumed_samples:
        last_extra["resumed_bytes"] = statistics.median(resumed_samples)
    if frame_samples_ms:
        frames = stats_summary(frame_samples_ms)
        last_extra.update(
            frames=len(frame_samples_ms),
            events_delivered=events_delivered,
            frame_median_ms=frames["median"],
            frame_p95_ms=frames["p95"],
            frame_max_ms=frames["max"],
        )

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
    scenarios: list[BenchSpec],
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

    quoted_bin = (
        subprocess.list2cmdline([str(rust_tdl)])
        if os.name == "nt"
        else shlex.quote(str(rust_tdl))
    )
    for spec in scenarios:
        name, cli_args = spec.id, spec.rust_target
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
                f"{quoted_bin} {cli_args}",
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
            encoding="utf-8",
            errors="replace",
        ).strip()
    except (OSError, subprocess.SubprocessError):
        return None


def _detect_os_and_hardware() -> tuple[str, str, str]:
    ncpu = os.cpu_count() or 1
    if sys.platform == "darwin":
        os_desc = (_safe_cmd_output(["sw_vers"]) or platform.platform()).replace(
            "\n", "; "
        )
        cpu_brand = _safe_cmd_output(["sysctl", "-n", "machdep.cpu.brand_string"]) or (
            platform.processor() or platform.machine()
        )
        mem_s = _safe_cmd_output(["sysctl", "-n", "hw.memsize"])
        mem_gib = (
            f"{int(mem_s) / (1024**3):.1f} GiB"
            if mem_s and mem_s.isdigit()
            else "unknown"
        )
        return os_desc, f"{cpu_brand} ({ncpu} cores)", mem_gib

    if sys.platform.startswith("linux"):
        os_desc = platform.platform()
        os_release = Path("/etc/os-release")
        if os_release.is_file():
            for line in os_release.read_text(
                encoding="utf-8", errors="replace"
            ).splitlines():
                if line.startswith("PRETTY_NAME="):
                    os_desc = line.split("=", 1)[1].strip().strip('"')
                    break
        cpu_brand = platform.processor() or platform.machine()
        cpuinfo = Path("/proc/cpuinfo")
        if cpuinfo.is_file():
            for line in cpuinfo.read_text(
                encoding="utf-8", errors="replace"
            ).splitlines():
                if line.lower().startswith("model name"):
                    cpu_brand = line.split(":", 1)[1].strip()
                    break
        mem_gib = "unknown"
        meminfo = Path("/proc/meminfo")
        if meminfo.is_file():
            for line in meminfo.read_text(
                encoding="utf-8", errors="replace"
            ).splitlines():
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
                f"{extra['frames']} frames, med={extra['frame_median_ms']:.3f}ms "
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
    parser.add_argument(
        "--skip-build", action="store_true", help="Skip cargo build --release"
    )
    parser.add_argument(
        "--rust-iters-override",
        default="",
        help="Comma-separated ID=N overrides for Rust iters (e.g. S12_tplfunc_render_1000=1)",
    )
    parser.add_argument("--json-out", default="", help="Write JSON results")
    parser.add_argument("--md-out", default="", help="Write Markdown tables")
    parser.add_argument(
        "--no-hyperfine", action="store_true", help="Skip hyperfine CLI check"
    )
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
        print(
            "[build] Building release binaries: tdln + tdl-bench",
            file=sys.stderr,
            flush=True,
        )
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

        warm_cli = [s for s in selected if s.kind == "cli_warm"]
        if not args.no_hyperfine and warm_cli:
            print(
                "[hyperfine] Cross-checking CLI startup...", file=sys.stderr, flush=True
            )
            hyperfine_results = run_hyperfine_cli_check(
                rust_tdl, tmp_dir, repo_root, warm_cli
            )

        for idx, s in enumerate(selected, 1):
            if s.id in iters_overrides:
                s = replace(s, iters=iters_overrides[s.id])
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
