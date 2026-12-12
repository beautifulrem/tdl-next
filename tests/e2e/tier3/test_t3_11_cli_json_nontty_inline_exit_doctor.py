"""Tier 3 Pair 11: CLI `--json`/`--jsonl` + Non-TTY/`NO_COLOR` + Inline Progress + Exit Codes + `doctor`."""

from __future__ import annotations

import json
from pathlib import Path
from typing import TYPE_CHECKING

import pytest

from harness.mock_dc_client import MockSocks5Server, MultiDcMockCluster
from harness.pty_driver import PtySession
from helpers_cluster import bootstrap_authenticated_cluster, sha256_file
from helpers_media import non_part_files
from helpers_pty import (
    has_ansi_csi,
    has_sgr_color,
    make_clean_pty_env,
    seed_download_files,
    strip_ansi,
)

if TYPE_CHECKING:
    from conftest import Sandbox
    from harness.cli import TdlRunner

pytestmark = pytest.mark.tier3


def test_t3_split_stdout_jsonl_stderr_pty_inline_progress_and_no_color(
    runner: TdlRunner,
    tdl_bin: Path,
    sandbox: Sandbox,
) -> None:
    """Split stdout(pipe --jsonl) / stderr(PTY inline) stays ANSI-free on stdout and respects NO_COLOR."""
    out_color = sandbox.workdir / "split_color"
    out_nocolor = sandbox.workdir / "split_nocolor"
    out_color.mkdir(parents=True, exist_ok=True)
    out_nocolor.mkdir(parents=True, exist_ok=True)

    with MultiDcMockCluster() as cluster:
        seeded = seed_download_files(
            cluster, [(11, "split_jsonl.bin", 1024 * 1024, 395)]
        )[0]
        bootstrap_authenticated_cluster(runner, cluster)

        for out_dir, extra_env, expect_no_color in (
            (out_color, make_clean_pty_env(sandbox, cluster.dc_map_env()), False),
            (
                out_nocolor,
                sandbox.env({**cluster.dc_map_env(), "NO_COLOR": "1"}),
                True,
            ),
        ):
            cluster.faults.inject_stall("upload.getFile", stall_seconds=0.06, times=2)
            argv = [str(tdl_bin), "dl", "-u", seeded.url, "-d", str(out_dir), "--jsonl"]
            with PtySession(
                argv,
                env=extra_env,
                cwd=sandbox.workdir,
                cols=100,
                rows=24,
                split_stdout=True,
            ) as pty_sess:
                rc = pty_sess.wait(timeout=25.0)
                termios_ok = pty_sess.slave_termios_is_canonical_echo()
            stdout_text, stderr_raw, screen = (
                pty_sess.stdout,
                pty_sess.raw_output,
                pty_sess.screen,
            )
            assert rc == 0
            assert termios_ok is True
            assert screen.showed_cursor_cleanly is True

            assert not has_ansi_csi(stdout_text)
            lines = [ln for ln in stdout_text.splitlines() if ln.strip()]
            assert lines, "Expected JSONL records on stdout"
            parsed = [json.loads(ln) for ln in lines]
            assert all(isinstance(obj, dict) for obj in parsed)

            rendered_err = (
                strip_ansi(stderr_raw.decode("utf-8", errors="replace"))
                + "\n"
                + screen.text()
            )
            assert any(
                tok in rendered_err
                for tok in ("%", "KiB", "MiB", "KB", "MB", "split_jsonl.bin")
            )
            if expect_no_color:
                assert not has_sgr_color(stderr_raw)

            files = non_part_files(out_dir)
            assert len(files) == 1
            assert sha256_file(files[0]) == seeded.sha256


def test_t3_doctor_json_redacts_proxy_flag_credentials(
    runner: TdlRunner,
    sandbox: Sandbox,
) -> None:
    """`doctor --json --proxy` keeps the proxy password out of its output."""
    secret_pw = "topsecret99"
    with (
        MultiDcMockCluster() as cluster,
        MockSocks5Server(auth_credentials=("docu", secret_pw)) as socks,
    ):
        doc_res = runner.run(
            ["--proxy", socks.url, "doctor", "--json"],
            env=cluster.dc_map_env(),
            timeout=15.0,
            check=True,
        )
        assert not has_ansi_csi(doc_res.stdout)
        assert secret_pw not in doc_res.stdout
        assert secret_pw not in doc_res.stderr
        doc = doc_res.json()
        assert isinstance(doc, dict) and len(doc) > 0
