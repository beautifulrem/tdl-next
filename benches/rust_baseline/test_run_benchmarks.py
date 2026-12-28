"""Exercise report calculations with deterministic subprocess measurements."""

import argparse
import io
import json
import subprocess
import unittest
from dataclasses import replace
from pathlib import Path
from tempfile import TemporaryDirectory
from unittest.mock import patch

import run_benchmarks as runner


def measure(scenario, *outputs, metrics=None):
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
    if metrics is not None:
        for record, overrides in zip(records, metrics, strict=True):
            record.update(overrides)
    with (
        TemporaryDirectory() as tmp,
        patch.object(runner, "run_timed_subprocess", side_effect=records),
    ):
        root = Path(tmp)
        return runner.run_rust_scenario(spec, root, root, root, root)


class ReportTests(unittest.TestCase):
    def test_invalid_filter_fails_before_running_commands(self):
        with (
            patch.object(runner.sys, "argv", ["bench", "--filter", "["]),
            patch.object(runner.sys, "stderr", new_callable=io.StringIO) as err,
            patch.object(runner, "collect_metadata") as collect,
            self.assertRaises(SystemExit) as exit_info,
        ):
            runner.main()
        self.assertEqual(exit_info.exception.code, 2)
        self.assertIn("--filter", err.getvalue())
        collect.assert_not_called()

    def test_iteration_overrides_validate_before_build(self):
        name = "S4_dl_1mib"
        self.assertEqual(runner.parse_iterations(f"{name} = 2"), {name: 2})
        for bad in [name, "unknown=1", f"{name}=0", f"{name}=abc"]:
            with self.subTest(bad=bad), self.assertRaises(argparse.ArgumentTypeError):
                runner.parse_iterations(bad)

    def test_failed_measurement_cleans_its_run_directories(self):
        spec = next(s for s in runner.SCENARIOS if s.kind == "cli_cold")
        with TemporaryDirectory() as tmp:
            root = Path(tmp)
            with (
                patch.object(
                    runner, "run_timed_subprocess", side_effect=RuntimeError("failed")
                ),
                self.assertRaisesRegex(RuntimeError, "failed"),
            ):
                runner.run_rust_scenario(spec, root, root, root, root)
            self.assertEqual(list(root.iterdir()), [])

    def test_unavailable_metrics_do_not_appear_as_zero(self):
        with (
            patch.object(Path, "is_file", return_value=False),
            patch.object(runner, "resource", None),
            patch.object(
                runner.subprocess,
                "run",
                return_value=subprocess.CompletedProcess([], 0, "", ""),
            ),
        ):
            sample = runner.run_timed_subprocess(["bench"], {}, Path("."))
        keys = (
            "cpu_total_s",
            "peak_rss_mib",
            "footprint_mib",
            "instructions",
            "cycles",
        )
        missing = {key: sample[key] for key in keys}
        self.assertTrue(all(value is None for value in missing.values()))
        output = 1 << 20, {}
        result = measure("S4_dl_1mib", output, output, metrics=[{}, missing])
        for key in ("peak_rss_mib", "footprint_mib", "cpu_per_op_ms", "cpu_per_gib_s"):
            self.assertIsNone(result[key])
        self.assertIsNone(result["instructions_median"])
        self.assertIn(
            " | - | - | - | ", runner.format_markdown_table([result], "synthetic")
        )

    def test_missing_rss_is_excluded_from_summary(self):
        result = measure(
            "S4_dl_1mib",
            *((1 << 20, {}),) * 4,
            metrics=[
                {},
                {"peak_rss_mib": 4},
                {"peak_rss_mib": None},
                {"peak_rss_mib": 6},
            ],
        )
        self.assertEqual(result["peak_rss_mib"]["median"], 5)

    def test_incomplete_time_output_preserves_available_measurements(self):
        bsd = runner.parse_bsd_time("1.0 real 0.2 user 0.3 sys")
        if bsd is None:
            self.fail("missing BSD timing data")
        self.assertEqual(bsd["cpu_total_s"], 0.5)
        self.assertIsNone(bsd["peak_rss_mib"])
        gnu = runner.parse_gnu_time(
            "User time (seconds): 0\nSystem time (seconds): 0\n"
            "Maximum resident set size (kbytes): 2048",
            1,
        )
        if gnu is None:
            self.fail("missing GNU timing data")
        self.assertEqual(gnu["cpu_total_s"], 0)
        self.assertEqual(gnu["peak_rss_mib"], 2)
        self.assertIsNone(gnu["footprint_mib"])

    def test_batch_cpu_uses_operations_for_latency_and_full_payload_for_cost(self):
        output = 200 * 512 * 2, {}
        result = measure("S9_sqlite_wal_200ops", output, output)
        self.assertEqual(result["ops_per_s"]["median"], 400)
        self.assertEqual(result["cpu_per_op_ms"]["median"], 2.5)
        self.assertEqual(result["cpu_per_gib_s"]["median"], 1024**3 / output[0])

    def test_cpu_per_operation_accounts_for_repeated_batches(self):
        result = measure("S10a_tmessage_parse_2000", (0, {}), (0, {}))
        self.assertEqual(result["cpu_per_op_ms"]["median"], 1000 / (50 * 2000))

    def test_measured_payload_counts_even_without_a_fixed_scenario_size(self):
        for name, size in [
            ("S10a_tmessage_parse_2000", 1 << 20),
            ("S10b_tmessage_parse_10000", 5 << 20),
            ("F4a_kv_file_rewrite_50keys", 512),
            ("F4b_kv_file_rewrite_250keys", 512),
            ("F4c_kv_file_rewrite_500keys", 512),
            ("F4d_kv_concurrent8", 8 * 256),
        ]:
            with self.subTest(scenario=name):
                result = measure(name, (0, {}), (size, {}))
                spec = result["spec"]
                self.assertEqual(result["throughput_mib_s"]["median"], size / 2**20)
                self.assertAlmostEqual(
                    result["cpu_per_gib_s"]["median"], 2**30 / size / spec["iters"]
                )
                self.assertIn(
                    f"{spec['ops_per_iter']} ops/s",
                    runner.format_markdown_table([result], spec["tier"]),
                )

    def test_fixed_payload_must_match_the_measured_byte_count(self):
        with self.assertRaisesRegex(ValueError, "Completed bytes"):
            measure("S4_dl_1mib", (1 << 20, {}), (1, {}))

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

    def test_wait4_interrupt_terminates_and_reaps_child(self):
        if not hasattr(runner.os, "wait4") or runner.resource is None:
            self.skipTest("os.wait4 is unavailable on this platform")
        with (
            patch.object(Path, "is_file", return_value=False),
            patch.object(runner.subprocess, "Popen") as popen,
            patch.object(runner.os, "wait4", side_effect=KeyboardInterrupt),
            self.assertRaises(KeyboardInterrupt),
        ):
            runner.run_timed_subprocess(["example"], {}, Path("."))
        popen.return_value.kill.assert_called_once_with()
        popen.return_value.wait.assert_called_once_with()

    def test_wait4_fallback_collects_peak_rss_without_usr_bin_time(self):
        if not hasattr(runner.os, "wait4") or runner.resource is None:
            self.skipTest("os.wait4 is unavailable on this platform")
        with patch.object(Path, "is_file", return_value=False):
            sample = runner.run_timed_subprocess(
                [runner.sys.executable, "-c", "print('ok')"],
                runner.os.environ.copy(),
                Path("."),
            )
        self.assertEqual(sample["stdout"].strip(), "ok")
        self.assertIsNotNone(sample["peak_rss_mib"])
        self.assertGreater(sample["peak_rss_mib"], 0.0)
        self.assertIsNotNone(sample["cpu_total_s"])
        self.assertGreaterEqual(sample["cpu_total_s"], 0.0)
