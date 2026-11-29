"""Tier 3 Pair 11: CLI `--json`/`--jsonl` + Non-TTY/`NO_COLOR` + Inline Progress + Exit Codes + `doctor`."""

from __future__ import annotations

import json
from pathlib import Path
from typing import TYPE_CHECKING

import pytest
from harness.mock_dc_client import MockSocks5Server, MultiDcMockCluster
from helpers_cluster import sha256_file
from helpers_m4 import (
    find_unused_localhost_port,
    has_ansi_csi,
    has_sgr_color,
    make_clean_pty_env,
    provision_mock_session,
    run_split_stdout_stderr_pty,
    seed_download_files,
    strip_ansi,
)
from helpers_media import non_part_files

if TYPE_CHECKING:
    from conftest import Sandbox
    from harness.cli import TdlRunner

pytestmark = pytest.mark.tier3


@pytest.mark.feature("F19", "F26", "F27")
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
        provision_mock_session(runner, sandbox, cluster)

        for out_dir, extra_env, expect_no_color in (
            (out_color, make_clean_pty_env(sandbox, cluster.dc_map_env()), False),
            (
                out_nocolor,
                sandbox.env({**cluster.dc_map_env(), "NO_COLOR": "1"}),
                True,
            ),
        ):
            cluster.faults.inject_stall("upload.getFile", stall_seconds=0.06, times=2)
            rc, stdout_text, stderr_raw, screen, termios_ok = (
                run_split_stdout_stderr_pty(
                    tdl_bin,
                    sandbox,
                    ["dl", "-u", seeded.url, "-d", str(out_dir), "--jsonl"],
                    extra_env,
                )
            )
            assert rc == 0
            assert termios_ok is True
            assert screen.showed_cursor_cleanly is True

            assert not has_ansi_csi(stdout_text)
            lines = [ln for ln in stdout_text.splitlines() if ln.strip()]
            assert lines, "Expected JSONL records on stdout"
            parsed = [json.loads(ln) for ln in lines]
            assert all(isinstance(obj, dict) for obj in parsed)

            rendered_err = strip_ansi(stderr_raw.decode("utf-8", errors="replace")) + "\n" + screen.text()
            assert any(
                tok in rendered_err for tok in ("%", "KiB", "MiB", "KB", "MB", "split_jsonl.bin")
            )
            if expect_no_color:
                assert not has_sgr_color(stderr_raw)

            files = non_part_files(out_dir)
            assert len(files) == 1
            assert sha256_file(files[0]) == seeded.sha256


@pytest.mark.feature("F15", "F26")
def test_t3_doctor_json_proxy_redaction_and_deterministic_exit_codes(
    runner: TdlRunner,
    sandbox: Sandbox,
) -> None:
    """`doctor --json --proxy` redacts credentials and CLI returns distinct deterministic exit codes."""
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

        usage_res = runner.run(["dl", "--bogus-flag"])
        usage_code = usage_res.returncode
        assert usage_code != 0
        assert usage_res.stdout == "" and usage_res.stderr.strip() != ""
        assert "panicked at" not in usage_res.stderr

        closed_port = find_unused_localhost_port()
        unauth_res = runner.run(
            ["chat", "ls", "-o", "json"],
            env={"TDLN_MTPROTO_ENDPOINT": f"127.0.0.1:{closed_port}"},
        )
        assert unauth_res.returncode != 0
        assert unauth_res.returncode != usage_code
        assert unauth_res.stdout == "" and unauth_res.stderr.strip() != ""
        assert "panicked at" not in unauth_res.stderr

        provision_mock_session(runner, sandbox, cluster)

    net_res = runner.run(
        ["chat", "ls", "-o", "json", "--reconnect-timeout", "2s"],
        env={"TDLN_MTPROTO_ENDPOINT": f"127.0.0.1:{closed_port}"},
        timeout=15.0,
    )
    assert net_res.returncode != 0
    assert net_res.returncode != usage_code
    assert net_res.stdout == "" and net_res.stderr.strip() != ""
    assert "panicked at" not in net_res.stderr
