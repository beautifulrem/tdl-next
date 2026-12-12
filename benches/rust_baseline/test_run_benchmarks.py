"""Exercise report calculations with deterministic subprocess measurements."""

import json
import unittest
from dataclasses import replace
from pathlib import Path
from tempfile import TemporaryDirectory
from unittest.mock import patch

import run_benchmarks as runner


def measure(scenario, *outputs):
    spec = next(s for s in runner.SCENARIOS if s.id == scenario)
    spec = replace(spec, warmup=1, runs=len(outputs) - 1)
    records = [
        {
            "stdout": json.dumps(
                {"ns_per_op": 1e9, "bytes_per_op": size, "extra": extra}
            ),
            "cpu_total_s": 1,
            "wall_ms": 1000,
            "peak_rss_mib": 1,
            "footprint_mib": 1,
            "instructions": 0,
            "cycles": 0,
        }
        for size, extra in outputs
    ]
    with (
        TemporaryDirectory() as tmp,
        patch.object(runner, "run_timed_subprocess", side_effect=records),
    ):
        root = Path(tmp)
        return runner.run_rust_scenario(spec, root, root, root, root)


class ReportTests(unittest.TestCase):
    def test_batch_cpu_uses_operations_for_latency_and_full_payload_for_cost(self):
        output = 200 * 512 * 2, {}
        result = measure("S9_sqlite_wal_200ops", output, output)
        self.assertEqual(result["ops_per_s"]["median"], 400)
        self.assertEqual(result["cpu_per_op_ms"]["median"], 2.5)
        self.assertEqual(result["cpu_per_gib_s"]["median"], 1024**3 / output[0])

    def test_cpu_per_operation_accounts_for_repeated_batches(self):
        result = measure("S10a_tmessage_parse_2000", (0, {}), (0, {}))
        self.assertEqual(result["cpu_per_op_ms"]["median"], 1000 / (50 * 2000))

    def test_frame_report_rejects_old_binaries_with_only_summary_statistics(self):
        output = 0, {"frames": 200, "frame_max_ms": 1}
        with self.assertRaisesRegex(ValueError, "Rebuild tdl-bench"):
            measure("R5_7_tui_render_burst", output, output)

    def test_frame_distribution_includes_every_measured_run(self):
        def frames(ms):
            return 0, {
                "frames": len(ms),
                "events_delivered": 5,
                "frame_ns_samples": [value * 1e6 for value in ms],
                "frame_max_ms": max(ms),
            }

        result = measure(
            "R5_7_tui_render_burst", frames([999, 999]), frames([2, 90]), frames([1, 1])
        )
        extra = result["extra"]
        self.assertEqual(extra["frames"], 4)
        self.assertEqual(extra["events_delivered"], 10)
        self.assertEqual(extra["frame_median_ms"], 1.5)
        self.assertAlmostEqual(extra["frame_p95_ms"], 76.8)
        self.assertEqual(extra["frame_max_ms"], 90)
        self.assertNotIn("frame_ns_samples", extra)
        self.assertIn("max=90.000ms", runner.format_markdown_table([result], "r5"))

    def test_resume_throughput_uses_new_bytes_in_each_run(self):
        result = measure(
            "R5_6e_fault_crash_resume",
            *[((16 - n) << 20, {"resumed_bytes": n << 20}) for n in (1, 4, 5, 6)],
        )
        self.assertEqual(result["throughput_mib_s"]["median"], 11)
        self.assertEqual(result["extra"]["resumed_bytes"], 5 << 20)
        self.assertAlmostEqual(result["cpu_per_gib_s"]["median"], 1024 / 11)
