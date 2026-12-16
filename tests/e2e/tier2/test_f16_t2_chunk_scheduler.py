from __future__ import annotations

import time
from typing import TYPE_CHECKING

import pytest

from harness.mock_dc_client import FaultRule
from helpers_cluster import (
    authenticated_cluster,
    download_seeded_file,
    seed_file,
)
from helpers_media import non_part_files

if TYPE_CHECKING:
    from conftest import Sandbox
    from harness.cli import TdlRunner

pytestmark = pytest.mark.tier2


@pytest.mark.parametrize(
    ("premium", "message"),
    [(False, "FLOOD_WAIT_1"), (True, "FLOOD_PREMIUM_WAIT_1")],
)
def test_f16_t2_flood_wait_delays_the_retry(
    runner: TdlRunner, premium: bool, message: str
) -> None:
    with authenticated_cluster(runner) as (cluster, env):
        _, expected_sha = seed_file(
            cluster, file_id=16101, size=512 * 1024, seed=110, file_name="fw.bin"
        )
        inject = (
            cluster.faults.inject_flood_premium_wait
            if premium
            else cluster.faults.inject_flood_wait
        )
        inject("upload.getFile", seconds=1, times=1)
        started = time.monotonic()
        download_seeded_file(runner, env, expected_sha, timeout=20)
        assert time.monotonic() - started >= 0.95
        assert any(message in item for item in cluster.faults.triggered_history)


@pytest.mark.parametrize(
    ("code", "message", "attempts"),
    [(500, "RPC_CALL_FAIL", 1), (420, "FLOOD_WAIT_1", 6)],
    ids=["non-retryable-rpc", "five-flood-retries"],
)
def test_f16_t2_permanent_failure_never_finalizes_output(
    runner: TdlRunner, sandbox: Sandbox, code: int, message: str, attempts: int
) -> None:
    out_dir = sandbox.workdir / "out"
    out_dir.mkdir(parents=True, exist_ok=True)

    with authenticated_cluster(runner) as (cluster, env):
        seed_file(
            cluster,
            file_id=16105,
            size=256 * 1024,
            seed=114,
            file_name="exhaust.bin",
        )
        cluster.faults.add_rule(
            FaultRule(
                rpc_name="upload.getFile",
                action="rpc_error",
                error_code=code,
                error_message=message,
                remaining=None,
            )
        )

        res = runner.run(
            [
                "dl",
                "-u",
                "https://t.me/c/2001/11",
                "-d",
                str(out_dir),
                "--reconnect-timeout",
                "2s",
            ],
            env=env,
            timeout=20.0,
        )

        res.assert_exit(4)
        assert (
            sum(message in item for item in cluster.faults.triggered_history)
            == attempts
        )
        assert not non_part_files(out_dir, recursive=False)
