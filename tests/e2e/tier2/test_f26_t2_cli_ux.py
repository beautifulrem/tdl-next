from __future__ import annotations

import contextlib
import os
import signal
import subprocess
import time
from pathlib import Path

import pytest

from harness.mock_dc_client import MultiDcMockCluster
from harness.pty_driver import PtySession
from helpers_cluster import (
    authenticated_cluster,
    bootstrap_authenticated_cluster,
    free_tcp_port,
)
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
    for args in invalid_invocations:
        res = runner.run(args, input_text="").assert_exit(2)
        assert res.stdout == "", f"Expected empty stdout on usage error for {args!r}"
        assert res.stderr.strip() != "", f"Expected diagnostic stderr for {args!r}"
        assert not has_ansi_csi(res.stderr), (
            f"Unexpected ANSI in piped stderr for {args!r}"
        )
        assert "panicked at" not in res.stderr


def test_f26_t2_unauthenticated_and_unreachable_endpoint_exit_codes(
    runner, sandbox
) -> None:
    closed_port = free_tcp_port()
    res_unauth = runner.run(
        ["chat", "ls", "-o", "json"],
        env={"TDLN_MTPROTO_ENDPOINT": f"127.0.0.1:{closed_port}"},
    )
    res_unauth.assert_exit(3)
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
    res_net.assert_exit(4)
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
        res = runner.collect(proc, sig=signal.SIGINT, timeout=5.0)
        assert res.returncode == 130, (
            f"Expected SIGINT exit 130, got {res.returncode}:\n{res.stderr}"
        )
        assert res.duration_s < 5.0
        assert "panicked at" not in res.stderr
        assert not (out_dir / seeded.file_name).exists()


def full_pipe() -> tuple[int, int]:
    """A pipe that holds all it can, so the next write to it blocks."""
    read_end, write_end = os.pipe()
    os.set_blocking(write_end, False)
    for size in (4096, 1):
        with contextlib.suppress(BlockingIOError):
            while True:
                os.write(write_end, b"x" * size)
    os.set_blocking(write_end, True)
    return read_end, write_end


@pytest.mark.parametrize(
    ("args", "stream", "sig", "rpc"),
    [
        (["chat", "ls"], "stdout", signal.SIGINT, "messages.getDialogs"),
        (
            ["dl", "-u", "https://t.me/testchannel/11", "--progress-jsonl"],
            "stderr",
            signal.SIGTERM,
            "channels.getMessages",
        ),
        # With `RUST_LOG` below, this one writes a log line when it connects.
        (["chat", "ls", "--debug"], "stderr", signal.SIGHUP, None),
    ],
)
def test_f26_t2_signal_ends_a_command_whose_output_nobody_reads(
    runner, sandbox, args, stream, sig, rpc
) -> None:
    with authenticated_cluster(runner) as (cluster, env):
        seed_download_files(cluster, [(11, "a.bin", 2 * 1024 * 1024, 72)])
        read_end, write_end = full_pipe()
        streams = {"stdout": subprocess.DEVNULL, "stderr": subprocess.DEVNULL}
        proc = subprocess.Popen(
            [str(runner.bin_path), *args],
            stdin=subprocess.DEVNULL,
            **{**streams, stream: write_end},
            cwd=sandbox.workdir,
            env={**sandbox.env(env), "RUST_LOG": "grammers_mtsender=info"},
        )
        try:
            assert rpc is None or wait_for_cluster_rpc(cluster, rpc)
            time.sleep(1.0)
            assert proc.poll() is None, "the command did not wait for a reader"
            proc.send_signal(sig)
            assert proc.wait(timeout=10.0) == 128 + sig
        finally:
            proc.kill()
            proc.wait()
            os.close(read_end)
            os.close(write_end)


def test_f26_t2_invalid_completion_shell_and_broken_pipe(
    runner,
) -> None:
    bad = runner.run(["completion", "invalid_shell"])
    bad.assert_exit(2)
    assert bad.stdout == ""
    assert bad.stderr.strip() != ""
    assert "panicked at" not in bad.stderr

    proc = runner.spawn(["completion", "bash"])
    assert proc.stdout is not None and proc.stderr is not None
    assert proc.stdout.read(16)
    proc.stdout.close()
    rc = proc.wait(timeout=5)
    stderr_text = proc.stderr.read().decode("utf-8", errors="replace")
    assert rc == 0, f"expected BrokenPipe to exit 0, got {rc}; stderr={stderr_text!r}"
    assert stderr_text == "", (
        f"expected silent BrokenPipe handling, got stderr={stderr_text!r}"
    )


@pytest.mark.parametrize(("options", "expected"), [([], 0), (["--strict"], 1)])
def test_f26_t2_doctor_redacts_proxy_secrets_and_reports_degraded_endpoint(
    runner, options, expected
) -> None:
    target = f"127.0.0.1:{free_tcp_port()}"
    res = runner.run(
        ["doctor", "--json", *options],
        env={
            "TDLN_PROXY": f"socks5://docuser:supersecretpw99@{target}",
            "TDLN_MTPROTO_ENDPOINT": "127.0.0.1:1",
        },
        timeout=15.0,
    ).assert_exit(expected)
    assert "supersecretpw99" not in res.stdout + res.stderr
    doc = res.json()
    assert doc["healthy"] is False
    probe = doc["network_probe"]
    assert probe["mtproto_endpoint"] is None
    proxy = probe["proxy_endpoint"]
    assert proxy["target"] == target
    assert proxy["reachable"] is False
    assert "unreachable" in proxy["error"]


def test_f26_t2_animated_version_settles_on_the_static_banner(
    tdl_bin: Path, sandbox
) -> None:
    env = sandbox.env({"NO_COLOR": "", "TERM": "xterm-256color"})
    frames = []
    for flags in ([], ["--no-animation"]):
        with PtySession(
            [str(tdl_bin), "version", *flags],
            env=env,
            cwd=sandbox.workdir,
            cols=100,
            rows=40,
        ) as session:
            assert session.wait(timeout=10) == 0
            assert has_sgr_color(session.raw_output)
            assert ("┃" in session.raw_output.decode()) == (not flags)
            frames.append(session.screen.text())
    assert frames[0] == frames[1]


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
