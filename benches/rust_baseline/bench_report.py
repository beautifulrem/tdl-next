"""Summarize measured samples and render the benchmark tables."""

from __future__ import annotations

import json
import math
import statistics
from dataclasses import asdict
from typing import Any

from bench_scenarios import BenchSpec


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


def measure_sample(
    spec: BenchSpec, result: dict[str, Any]
) -> tuple[dict[str, float | None], dict[str, Any]]:
    """Check one result, including warmups, before computing per-iteration metrics."""
    cpu = result["cpu_total_s"]
    payload_bytes = 0
    op_ms = result["wall_ms"]
    extra = {}
    if spec.kind == "rust_bench":
        data = json.loads(result["stdout"].strip().splitlines()[-1])
        op_ms = float(data["ns_per_op"]) / 1e6
        payload_bytes = int(data["bytes_per_op"])
        if cpu is not None:
            cpu /= spec.iters
        extra = data.get("extra", {})
        if "frames" in extra:
            frames = extra.get("frame_ns_samples")
            if not frames or len(frames) != extra["frames"]:
                raise ValueError("Incomplete TUI frame samples. Rebuild tdl-bench.")
        if "resumed_bytes" in extra:
            if payload_bytes + extra["resumed_bytes"] != spec.payload_bytes:
                raise ValueError("Resume byte counts disagree with the file size")
        elif spec.payload_bytes and payload_bytes != spec.payload_bytes:
            raise ValueError("Completed bytes disagree with the scenario")

    seconds = op_ms / 1000.0
    measurements = {
        "op_ms": op_ms,
        "subproc_wall_ms": result["wall_ms"],
        "throughput_mib_s": payload_bytes / 2**20 / seconds if seconds > 0 else 0.0,
        "ops_per_s": spec.ops_per_iter / seconds if seconds > 0 else 0.0,
        "cpu_total_s": result["cpu_total_s"],
        "cpu_per_op_ms": cpu * 1000.0 / spec.ops_per_iter if cpu is not None else None,
        "cpu_per_gib_s": cpu / (payload_bytes / 2**30)
        if cpu is not None and payload_bytes > 0
        else None,
        "peak_rss_mib": result["peak_rss_mib"],
        "footprint_mib": result["footprint_mib"],
        "instructions": result["instructions"],
        "cycles": result["cycles"],
    }
    return measurements, extra


def _scenario_totals(extras: list[dict[str, Any]]) -> dict[str, Any]:
    last_extra = extras[-1].copy()
    for key in (
        "resumed_bytes",
        "phase1_rpcs",
        "phase2_rpcs",
        "duplicate_rpcs",
        "actual_bytes_served",
        "total_bytes_served",
        "retransmitted_bytes",
        "storage_bitmap_flushes",
    ):
        samples = [e[key] for e in extras if key in e]
        if samples:
            last_extra[key] = statistics.median(samples)
    frames_by_run = [e for e in extras if "frames" in e]
    frame_samples_ms = [ns / 1e6 for e in frames_by_run for ns in e["frame_ns_samples"]]
    if frame_samples_ms:
        last_extra.pop("frame_ns_samples", None)
        frames = stats_summary(frame_samples_ms)
        last_extra.update(
            frames=len(frame_samples_ms),
            events_delivered=sum(e["events_delivered"] for e in frames_by_run),
            frame_median_ms=frames["median"],
            frame_p95_ms=frames["p95"],
            frame_max_ms=frames["max"],
        )

    return last_extra


def summarize(
    spec: BenchSpec,
    samples: list[dict[str, float | None]],
    extras: list[dict[str, Any]],
) -> dict[str, Any]:
    result: dict[str, Any] = {
        "spec": asdict(spec),
        "runs": len(samples),
        "extra": _scenario_totals(extras),
    }
    for key in samples[0]:
        values = [v for sample in samples if (v := sample[key]) is not None]
        if key in ("instructions", "cycles"):
            result[f"{key}_median"] = statistics.median(values) if values else None
        else:
            result[key] = stats_summary(values) if values else None
    return result


def format_median(stats: dict[str, float] | None, decimals: int, unit: str = "") -> str:
    return "-" if stats is None else f"{stats['median']:.{decimals}f}{unit}"


def format_markdown_table(rust_results: list[dict[str, Any]], tier: str) -> str:
    rows = [r for r in rust_results if r["spec"]["tier"] == tier]
    if not rows:
        return ""
    lines = [
        "| Scenario | Runs | Median (ms/iter) | P95 (ms/iter) | Stddev (ms/iter) | Throughput | CPU/op (ms) | CPU/GiB (s) | Peak RSS (MiB) | Notes |",
        "|---|---:|---:|---:|---:|---:|---:|---:|---:|---|",
    ]
    for r in rows:
        spec = r["spec"]
        tp_mib = r["throughput_mib_s"]["median"]
        ops_s = r["ops_per_s"]["median"]
        tp_str = (
            f"{tp_mib:.2f} MiB/s"
            if spec["payload_bytes"] and tp_mib > 0
            else (f"{ops_s:.0f} ops/s" if ops_s > 0 else "-")
        )
        cpu_gib = format_median(r["cpu_per_gib_s"], 3)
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
            f"{format_median(r['cpu_per_op_ms'], 3)} | {cpu_gib} | "
            f"{format_median(r['peak_rss_mib'], 2)} | {notes} |"
        )
    return "\n".join(lines)
