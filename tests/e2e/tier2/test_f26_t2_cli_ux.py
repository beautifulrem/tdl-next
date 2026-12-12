from __future__ import annotations

import contextlib
import json
import signal
import subprocess
from pathlib import Path

import pytest

from harness.mock_dc_client import MultiDcMockCluster
from harness.pty_driver import PtySession
from helpers_cluster import bootstrap_authenticated_cluster, free_tcp_port
from helpers_pty import (
    has_ansi_csi,
    has_sgr_color,
    seed_download_files,
    wait_for_cluster_rpc,
)

pytestmark = pytest.mark.tier2


def test_f26_t2_invalid_cli_usage_deterministic_exit_code(runner) -> None:
    invalid_invocations = (
        ["nonexistent-subcmd"],
        ["dl", "--nonexistent-flag"],
        ["dl"],
        ["up"],
        ["recover"],
        ["dl", "-u", "https://t.me/c/1/1", "--continue", "--restart"],
        ["dl", "-u", "https://t.me/c/1/1", "-i", "mp4", "-e", "jpg"],
        ["up", "-p", "a.bin", "--topic", "1"],
        ["chat", "export", "-T", "bogus"],
    )
    codes: set[int] = set()
    for args in invalid_invocations:
        res = runner.run(args, input_text="")
        assert res.returncode != 0, f"Expected non-zero exit for invalid args {args!r}"
        assert res.stdout == "", f"Expected empty stdout on usage error for {args!r}"
        assert res.stderr.strip() != "", f"Expected diagnostic stderr for {args!r}"
        assert not has_ansi_csi(res.stderr), (
            f"Unexpected ANSI in piped stderr for {args!r}"
        )
        assert "panicked at" not in res.stderr
        codes.add(res.returncode)
    assert len(codes) == 1, (
        f"Expected single deterministic usage exit code, got {codes!r}"
    )


def test_f26_t2_unauthenticated_and_unreachable_endpoint_exit_codes(
    runner, sandbox
) -> None:
    usage_res = runner.run(["dl", "--nonexistent-flag"])
    usage_code = usage_res.returncode
    assert usage_code != 0

    closed_port = free_tcp_port()
    res_unauth = runner.run(
        ["chat", "ls", "-o", "json"],
        env={"TDLN_MTPROTO_ENDPOINT": f"127.0.0.1:{closed_port}"},
    )
    assert res_unauth.returncode != 0
    assert res_unauth.returncode != usage_code
    assert res_unauth.stdout == ""
    assert res_unauth.stderr.strip() != ""
    assert "panicked at" not in res_unauth.stderr

    with MultiDcMockCluster() as cluster:
        bootstrap_authenticated_cluster(runner, cluster)

    res_net = runner.run(
        ["chat", "ls", "-o", "json", "--reconnect-timeout", "2s"],
        env={"TDLN_MTPROTO_ENDPOINT": f"127.0.0.1:{closed_port}"},
        timeout=15.0,
    )
    assert res_net.returncode != 0
    assert res_net.returncode != usage_code
    assert res_net.returncode != res_unauth.returncode
    assert res_net.stdout == ""
    assert res_net.stderr.strip() != ""
    assert "panicked at" not in res_net.stderr


def test_f26_t2_sigint_exit_code_and_clean_teardown(runner, sandbox) -> None:
    out_dir = sandbox.workdir / "sigint_dl"
    out_dir.mkdir(parents=True, exist_ok=True)
    with MultiDcMockCluster() as cluster:
        seeded = seed_download_files(
            cluster,
            [(11, "stall_test.bin", 4 * 1024 * 1024, 71)],
        )[0]
        bootstrap_authenticated_cluster(runner, cluster)
        cluster.faults.inject_stall("upload.getFile", stall_seconds=30.0, times=10)

        proc = runner.spawn(
            ["dl", "-u", seeded.url, "-d", str(out_dir)],
            env=cluster.dc_map_env(),
        )
        assert wait_for_cluster_rpc(cluster, "upload.getFile", timeout=10.0)
        assert proc.poll() is None, f"Process exited prematurely with {proc.returncode}"
        res = runner.kill_and_collect(proc, sig=signal.SIGINT, timeout=5.0)
        assert res.returncode == 130, (
            f"Expected SIGINT exit 130, got {res.returncode}:\n{res.stderr}"
        )
        assert res.duration_s < 5.0
        assert "panicked at" not in res.stderr
        assert not (out_dir / seeded.file_name).exists()


def test_f26_t2_invalid_completion_shell_and_broken_pipe(
    runner, tdl_bin: Path, sandbox
) -> None:
    bad = runner.run(["completion", "invalid_shell"])
    assert bad.returncode != 0
    assert bad.stdout == ""
    assert bad.stderr.strip() != ""
    assert "panicked at" not in bad.stderr

    proc = subprocess.Popen(
        [str(tdl_bin), "completion", "bash"],
        stdin=subprocess.DEVNULL,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        cwd=str(sandbox.workdir),
        env=sandbox.env(),
    )
    try:
        assert proc.stdout is not None and proc.stderr is not None
        _head = proc.stdout.read(16)
        proc.stdout.close()
        rc = proc.wait(timeout=5.0)
        stderr_text = proc.stderr.read().decode("utf-8", errors="replace")
    finally:
        for stream in (proc.stdout, proc.stderr):
            if stream is not None:
                with contextlib.suppress(OSError):
                    stream.close()
        if proc.poll() is None:
            proc.kill()
            with contextlib.suppress(subprocess.TimeoutExpired):
                proc.wait(timeout=5.0)
    assert rc == 0, f"expected BrokenPipe to exit 0, got {rc}; stderr={stderr_text!r}"
    assert stderr_text == "", (
        f"expected silent BrokenPipe handling, got stderr={stderr_text!r}"
    )


def test_f26_t2_doctor_redacts_proxy_secrets_and_reports_degraded_endpoint(
    runner,
) -> None:
    closed_port = free_tcp_port()
    res = runner.run(
        ["doctor", "--json"],
        env={
            "TDLN_PROXY": "socks5://docuser:supersecretpw99@127.0.0.1:1",
            "TDLN_MTPROTO_ENDPOINT": f"127.0.0.1:{closed_port}",
        },
        timeout=15.0,
    )
    assert "panicked at" not in res.stderr
    assert "supersecretpw99" not in res.stdout
    assert "supersecretpw99" not in res.stderr
    doc = res.json()
    assert isinstance(doc, dict)
    assert len(doc) > 0
    doc_lower = json.dumps(doc).lower()
    assert any(
        tok in doc_lower
        for tok in (
            "degraded",
            "error",
            "fail",
            "unhealthy",
            "unreachable",
            "warn",
            "false",
        )
    ), f"Expected degraded/error status in `doctor --json`, got: {doc!r}"
    assert any(
        tok in doc_lower
        for tok in ("proxy", "endpoint", "mtproto", "network", "connectivity")
    ), f"Expected proxy/endpoint diagnostics in `doctor --json`, got: {doc!r}"


def test_f26_t2_no_color_overrides_force_color_in_pty(tdl_bin: Path, sandbox) -> None:
    env = sandbox.env(
        {
            "NO_COLOR": "1",
            "CLICOLOR_FORCE": "1",
            "FORCE_COLOR": "1",
            "TERM": "xterm-256color",
        }
    )
    for args in (["--help"], ["version"]):
        with PtySession(
            [str(tdl_bin), *args],
            env=env,
            cwd=sandbox.workdir,
            cols=100,
            rows=24,
        ) as pty_sess:
            rc = pty_sess.wait(timeout=10.0)
            assert rc == 0
            assert not has_sgr_color(pty_sess.raw_output), (
                f"Expected NO_COLOR=1 to suppress SGR color for {args!r}"
            )
