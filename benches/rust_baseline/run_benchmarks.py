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
import os
import platform
import re

try:
    import resource
except ImportError:
    resource = None  # Windows does not provide Unix `resource`
import shlex
import shutil
import subprocess
import sys
import tempfile
import time
from contextlib import nullcontext
from dataclasses import replace
from pathlib import Path
from typing import Any

from bench_report import format_markdown_table, format_median, measure_sample, summarize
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


def parse_bsd_time(stderr_text: str) -> dict[str, float | None] | None:
    m_time = TIME_BSD_REAL_USER_SYS_RE.search(stderr_text)
    m_rss = TIME_BSD_MAX_RSS_RE.search(stderr_text)
    if not m_time:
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
        "peak_rss_mib": int(m_rss.group(1)) / 1024**2 if m_rss else None,
        "footprint_mib": int(m_fp.group(1)) / 1024**2 if m_fp else None,
        "instructions": float(m_ins.group(1)) if m_ins else None,
        "cycles": float(m_cyc.group(1)) if m_cyc else None,
    }


def parse_gnu_time(stderr_text: str, wall_s: float) -> dict[str, float | None] | None:
    m_user = TIME_GNU_USER_RE.search(stderr_text)
    m_sys = TIME_GNU_SYS_RE.search(stderr_text)
    m_rss = TIME_GNU_MAX_RSS_KIB_RE.search(stderr_text)
    if not m_user or not m_sys:
        return None
    user_s = float(m_user.group(1))
    sys_s = float(m_sys.group(1))
    return {
        "real_s": wall_s,
        "cpu_user_s": user_s,
        "cpu_sys_s": sys_s,
        "cpu_total_s": user_s + sys_s,
        "peak_rss_mib": int(m_rss.group(1)) / 1024.0 if m_rss else None,
        "footprint_mib": None,
        "instructions": None,
        "cycles": None,
    }


def _wait4_peak_rss_mib(ru_maxrss: int) -> float | None:
    if ru_maxrss <= 0:
        return None
    if sys.platform == "darwin":
        return ru_maxrss / (1024.0 * 1024.0)
    return ru_maxrss / 1024.0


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

    if mode == "none" and resource is not None and hasattr(os, "wait4"):
        with (
            tempfile.TemporaryFile(mode="w+b") as out_f,
            tempfile.TemporaryFile(mode="w+b") as err_f,
        ):
            t0 = time.perf_counter()
            proc = subprocess.Popen(
                wrapped,
                cwd=str(cwd),
                env=env,
                stdout=out_f,
                stderr=err_f,
            )
            try:
                _, status, rusage = os.wait4(proc.pid, 0)
            except BaseException:
                # Match subprocess.run when only the parent receives an interrupt.
                proc.kill()
                proc.wait()
                raise
            wall_s = time.perf_counter() - t0
            returncode = os.waitstatus_to_exitcode(status)
            proc.returncode = returncode
            out_f.seek(0)
            err_f.seek(0)
            stdout = out_f.read().decode("utf-8", errors="replace")
            stderr = err_f.read().decode("utf-8", errors="replace")

        if returncode != 0:
            raise RuntimeError(
                f"Command failed (exit={returncode}): {' '.join(cmd)}\n"
                f"STDOUT:\n{stdout}\nSTDERR:\n{stderr}"
            )
        user_s = max(0.0, float(rusage.ru_utime))
        sys_s = max(0.0, float(rusage.ru_stime))
        parsed = {
            "real_s": wall_s,
            "cpu_user_s": user_s,
            "cpu_sys_s": sys_s,
            "cpu_total_s": user_s + sys_s,
            "peak_rss_mib": _wait4_peak_rss_mib(int(rusage.ru_maxrss)),
            "footprint_mib": None,
            "instructions": None,
            "cycles": None,
        }
        return {**parsed, "wall_ms": wall_s * 1000.0, "stdout": stdout}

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
        user_s = sys_s = cpu_s = None
        if ru_before is not None and ru_after is not None:
            user_s = max(0.0, ru_after.ru_utime - ru_before.ru_utime)
            sys_s = max(0.0, ru_after.ru_stime - ru_before.ru_stime)
            cpu_s = user_s + sys_s
        # RUSAGE_CHILDREN.ru_maxrss includes earlier children. It cannot
        # provide a separate high-water mark for this particular command.
        parsed = {
            "real_s": wall_s,
            "cpu_user_s": user_s,
            "cpu_sys_s": sys_s,
            "cpu_total_s": cpu_s,
            "peak_rss_mib": None,
            "footprint_mib": None,
            "instructions": None,
            "cycles": None,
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
    env["LC_ALL"] = "C"
    env["TDLN_NO_SYSTEM_PROXY"] = "1"
    env["TDLN_DISABLE_KEYRING"] = "1"
    env["TDLN_NO_UPDATE_CHECK"] = "1"
    return env


def prime_cli(binary: Path, home: Path) -> None:
    subprocess.run(
        [str(binary), "version"],
        env=make_clean_env(home),
        stdout=subprocess.DEVNULL,
        stderr=subprocess.DEVNULL,
        check=True,
    )


def run_rust_scenario(
    spec: BenchSpec,
    tdl_bin: Path,
    bench_bin: Path,
    repo_root: Path,
    base_tmp: Path,
) -> dict[str, Any]:
    warm = spec.kind == "cli_warm"
    if spec.kind == "rust_bench":
        cmd = [
            str(bench_bin),
            "--scenario",
            spec.rust_target,
            "--iters",
            str(spec.iters),
        ]
    else:
        cmd = [str(tdl_bin), *spec.rust_target.split()]
    samples = []
    extras = []

    with tempfile.TemporaryDirectory(dir=base_tmp) as scenario_home:
        if warm:
            prime_cli(tdl_bin, Path(scenario_home))
        for idx in range(spec.warmup + spec.runs):
            # Only warm CLI runs share HOME. Clean up on subprocess and parsing errors too.
            home = (
                nullcontext(scenario_home)
                if warm
                else tempfile.TemporaryDirectory(dir=scenario_home)
            )
            with home as path:
                res = run_timed_subprocess(cmd, make_clean_env(Path(path)), repo_root)
            sample, extra = measure_sample(spec, res)
            if idx >= spec.warmup:
                samples.append(sample)
                extras.append(extra)

    return summarize(spec, samples, extras)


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
    prime_cli(rust_tdl, warm_home)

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


def parse_iterations(value: str) -> dict[str, int]:
    overrides = {}
    known = {s.id for s in SCENARIOS}
    for pair in value.split(","):
        key, _, count = pair.strip().partition("=")
        if key.strip() not in known or not count.strip().isdecimal() or int(count) < 1:
            raise argparse.ArgumentTypeError(
                f"expected scenario ID=N with N >= 1, got {pair!r}"
            )
        overrides[key.strip()] = int(count)
    return overrides


def parse_args() -> tuple[argparse.Namespace, list[BenchSpec]]:
    parser = argparse.ArgumentParser(description="Run TDL Next Rust benchmark suite.")
    parser.add_argument("--filter", default="", help="Regex filter on scenario id")
    parser.add_argument("--track", choices=["all", "parity", "r5"], default="all")
    parser.add_argument(
        "--skip-build", action="store_true", help="Skip cargo build --release"
    )
    parser.add_argument(
        "--rust-iters-override",
        default={},
        type=parse_iterations,
        help="Comma-separated ID=N overrides for Rust iters (e.g. S12_tplfunc_render_1000=1)",
    )
    parser.add_argument("--json-out", default="", help="Write JSON results")
    parser.add_argument("--md-out", default="", help="Write Markdown tables")
    parser.add_argument(
        "--no-hyperfine", action="store_true", help="Skip hyperfine CLI check"
    )
    args = parser.parse_args()
    try:
        pattern = re.compile(args.filter)
    except re.error as err:
        parser.error(f"invalid --filter: {err}")
    tiers = {"parity": ("synthetic", "fault"), "r5": ("r5",)}
    selected = []
    for spec in SCENARIOS:
        if args.track != "all" and spec.tier not in tiers[args.track]:
            continue
        if pattern.search(spec.id):
            if spec.id in args.rust_iters_override:
                spec = replace(spec, iters=args.rust_iters_override[spec.id])
            selected.append(spec)
    return args, selected


def build_binaries(repo_root: Path, target_dir: Path) -> None:
    print(
        "[build] Building release binaries: tdln + tdl-bench",
        file=sys.stderr,
        flush=True,
    )
    build = ["cargo", "build", "--release", "--locked", "--target-dir", str(target_dir)]
    subprocess.run([*build, "--bin", "tdln"], cwd=repo_root, check=True)
    subprocess.run(
        [
            *build,
            "--manifest-path",
            "benches/rust_baseline/Cargo.toml",
            "--bin",
            "tdl-bench",
        ],
        cwd=repo_root,
        check=True,
    )


def main() -> int:
    args, selected = parse_args()
    if not selected:
        print(f"No scenarios matched --filter={args.filter!r}", file=sys.stderr)
        return 1

    repo_root = Path(__file__).resolve().parents[2]
    meta = collect_metadata(repo_root)
    exe_ext = ".exe" if os.name == "nt" else ""
    target_dir = repo_root / "target"
    rust_tdl = target_dir / "release" / f"tdln{exe_ext}"
    rust_bench = target_dir / "release" / f"tdl-bench{exe_ext}"
    if not args.skip_build:
        build_binaries(repo_root, target_dir)

    if not rust_tdl.exists() or not rust_bench.exists():
        print(f"Missing release binaries: {rust_tdl} / {rust_bench}", file=sys.stderr)
        return 1

    hyperfine_results: dict[str, Any] = {}
    rust_results: list[dict[str, Any]] = []

    with tempfile.TemporaryDirectory(prefix="tdl_rust_bench_") as tmp_str:
        tmp_dir = Path(tmp_str)

        print("[sanity] Running tdl-bench --sanity", file=sys.stderr, flush=True)
        with tempfile.TemporaryDirectory(dir=tmp_dir) as sanity_home:
            subprocess.run(
                [str(rust_bench), "--sanity"],
                cwd=repo_root,
                env=make_clean_env(Path(sanity_home)),
                check=True,
            )

        warm_cli = [s for s in selected if s.kind == "cli_warm"]
        if not args.no_hyperfine and warm_cli:
            print(
                "[hyperfine] Cross-checking CLI startup...", file=sys.stderr, flush=True
            )
            hyperfine_results = run_hyperfine_cli_check(
                rust_tdl, tmp_dir, repo_root, warm_cli
            )

        for idx, s in enumerate(selected, 1):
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
                f"cpu/op={format_median(r_res['cpu_per_op_ms'], 3, 'ms')} "
                f"rss={format_median(r_res['peak_rss_mib'], 2, 'MiB')}",
                file=sys.stderr,
                flush=True,
            )

    payload = {
        "metadata": meta,
        "rust_results": rust_results,
        "hyperfine": hyperfine_results,
    }

    md_parts = []
    for tier, name in [
        ("synthetic", "Synthetic"),
        ("fault", "Fault-Injection"),
        ("r5", "Extended"),
    ]:
        if table := format_markdown_table(rust_results, tier):
            md_parts.append(f"### {name} Scenarios\n\n{table}")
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
