from __future__ import annotations

import json
from pathlib import Path

import pytest

from harness.fixtures import write_media_file
from harness.mock_dc_client import MultiDcMockCluster
from harness.pty_driver import PtySession
from helpers_cluster import (
    bootstrap_authenticated_cluster,
    uploaded_hashes,
)
from helpers_pty import (
    has_ansi_csi,
    make_clean_pty_env,
    seed_download_files,
    strip_ansi,
    wait_for_inline_success,
)

pytestmark = pytest.mark.tier1


def test_f27_t1_inline_progress_renders_during_pty_download(
    runner, tdl_bin: Path, sandbox
) -> None:
    out_dir = sandbox.workdir / "dl_inline"
    out_dir.mkdir(parents=True, exist_ok=True)
    with MultiDcMockCluster() as cluster:
        seeded = seed_download_files(
            cluster,
            [(11, "sample_2m.bin", 2 * 1024 * 1024, 11)],
        )[0]
        bootstrap_authenticated_cluster(runner, cluster)
        cluster.faults.inject_stall("upload.getFile", stall_seconds=0.08, times=2)

        env = make_clean_pty_env(sandbox, cluster.dc_map_env())
        with PtySession(
            [str(tdl_bin), *seeded.download_args(out_dir)],
            env=env,
            cwd=sandbox.workdir,
            cols=100,
        ) as pty_sess:
            rendered = (
                strip_ansi(wait_for_inline_success(pty_sess))
                + "\n"
                + pty_sess.screen.text()
            )
            assert any(
                tok in rendered
                for tok in ("%", "KiB", "MiB", "KB", "MB", seeded.file_name)
            )

    seeded.assert_downloaded(out_dir)


def test_f27_t1_stdout_json_clean_while_stderr_pty_shows_progress(
    runner, tdl_bin: Path, sandbox
) -> None:
    out_dir = sandbox.workdir / "dl_split_pty"
    out_dir.mkdir(parents=True, exist_ok=True)
    with MultiDcMockCluster() as cluster:
        seeded = seed_download_files(
            cluster,
            [(11, "split_1m.bin", 1024 * 1024, 22)],
        )[0]
        bootstrap_authenticated_cluster(runner, cluster)
        cluster.faults.inject_stall("upload.getFile", stall_seconds=0.06, times=2)

        env = make_clean_pty_env(sandbox, cluster.dc_map_env())
        argv = [str(tdl_bin), *seeded.download_args(out_dir), "--json"]
        with PtySession(
            argv, env=env, cwd=sandbox.workdir, cols=100, rows=24, split_stdout=True
        ) as pty_sess:
            wait_for_inline_success(pty_sess)

        stdout_text = pty_sess.stdout.strip()
        assert stdout_text != ""
        assert not has_ansi_csi(stdout_text)
        parsed = json.loads(stdout_text)
        assert len(parsed["completed"]) == 1
        assert parsed["failed"] == []
        assert len(pty_sess.raw_output) > 0

    seeded.assert_downloaded(out_dir)


def test_f27_t1_disable_progress_ps_omits_process_stats(
    runner, tdl_bin: Path, sandbox
) -> None:
    out_dir = sandbox.workdir / "dl_no_ps"
    out_dir.mkdir(parents=True, exist_ok=True)
    with MultiDcMockCluster() as cluster:
        seeded = seed_download_files(
            cluster,
            [(11, "nops_2m.bin", 2 * 1024 * 1024, 33)],
        )[0]
        bootstrap_authenticated_cluster(runner, cluster)
        cluster.faults.inject_stall("upload.getFile", stall_seconds=0.06, times=2)

        env = make_clean_pty_env(sandbox, cluster.dc_map_env())
        with PtySession(
            [str(tdl_bin), *seeded.download_args(out_dir, "--disable-progress-ps")],
            env=env,
            cwd=sandbox.workdir,
            cols=100,
        ) as pty_sess:
            clean_text = (
                strip_ansi(wait_for_inline_success(pty_sess))
                + "\n"
                + pty_sess.screen.text()
            )
            for ps_tok in ("CPU:", "Memory:", "Goroutines:", "RSS:"):
                assert ps_tok not in clean_text

    seeded.assert_downloaded(out_dir)


def test_f27_t1_normal_vs_diagnostic_mode_separation(
    runner, tdl_bin: Path, sandbox
) -> None:
    out1 = sandbox.workdir / "dl_norm"
    out2 = sandbox.workdir / "dl_diag"
    out1.mkdir(parents=True, exist_ok=True)
    out2.mkdir(parents=True, exist_ok=True)
    with MultiDcMockCluster() as cluster:
        seeded = seed_download_files(
            cluster,
            [(11, "mode_1m.bin", 1024 * 1024, 44)],
        )[0]
        bootstrap_authenticated_cluster(runner, cluster)
        env = make_clean_pty_env(sandbox, cluster.dc_map_env())

        def output(out: Path, *options: str) -> str:
            with PtySession(
                [str(tdl_bin), *seeded.download_args(out, *options)],
                env=env,
                cwd=sandbox.workdir,
                cols=100,
            ) as session:
                return strip_ansi(wait_for_inline_success(session))

        norm_text = output(out1)
        diag_text = output(out2, "--debug")
        assert "upload.getFile" not in norm_text
        assert "TRACE" not in norm_text
        assert "DEBUG" not in norm_text
        assert any(
            tok in diag_text.lower()
            for tok in (
                "debug",
                "trace",
                "upload.getfile",
                "rpc",
                "chunk",
                "latency",
                "ms",
            )
        )

    seeded.assert_downloaded(out1)
    seeded.assert_downloaded(out2)


def test_f27_t1_upload_inline_progress_completes(
    runner, tdl_bin: Path, sandbox
) -> None:
    up_path, up_sha = write_media_file(
        sandbox.workdir / "upload_sample.bin", 2 * 1024 * 1024, seed=55
    )
    with MultiDcMockCluster() as cluster:
        bootstrap_authenticated_cluster(runner, cluster)
        cluster.faults.inject_stall("upload.saveFilePart", stall_seconds=0.06, times=2)

        env = make_clean_pty_env(sandbox, cluster.dc_map_env())
        with PtySession(
            [str(tdl_bin), "up", "-p", str(up_path), "-c", "testchannel"],
            env=env,
            cwd=sandbox.workdir,
            cols=100,
        ) as pty_sess:
            rendered = (
                strip_ansi(wait_for_inline_success(pty_sess))
                + "\n"
                + pty_sess.screen.text()
            )
            assert any(
                tok in rendered
                for tok in ("%", "KiB", "MiB", "KB", "MB", "upload_sample.bin")
            )

        assert len(cluster.state.sent_media) >= 1
        assert up_sha in uploaded_hashes(cluster), (
            "Expected uploaded parts on mock cluster to match local file SHA-256"
        )
