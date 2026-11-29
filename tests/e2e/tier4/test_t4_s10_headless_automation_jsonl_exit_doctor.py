"""Tier 4 Scenario 10: Headless automation pipeline with piped stdin, NO_COLOR=1, TERM=dumb, JSONL & exit codes."""

from __future__ import annotations

import pytest
from conftest import Sandbox
from harness.cli import TdlRunner
from harness.mock_dc_client import MultiDcMockCluster
from helpers_cluster import sha256_file
from helpers_m4 import (
    find_unused_localhost_port,
    has_ansi_csi,
    has_inline_redraw_ansi,
    provision_mock_session,
    seed_download_files,
    seed_m4_channels,
)
from helpers_media import non_part_files

pytestmark = pytest.mark.tier4


def test_t4_s10_headless_automation_piped_nocolor_jsonl_doctor_and_exit_codes(
    tdl_bin,
    runner: TdlRunner,
    sandbox: Sandbox,
) -> None:
    """E2E S10: Piped stdin + NO_COLOR=1 + TERM=dumb -> doctor --json, chat ls -o jsonl, dl --jsonl, deterministic exits."""
    out_dir = sandbox.workdir / "s10_dl"
    out_dir.mkdir(parents=True, exist_ok=True)
    pipe_base = {"NO_COLOR": "1", "TERM": "dumb"}

    with MultiDcMockCluster() as cluster:
        seed_m4_channels(cluster)
        seeded = seed_download_files(
            cluster,
            [(11, "auto_pipe.bin", 256 * 1024, 1001)],
        )[0]
        provision_mock_session(runner, sandbox, cluster)

        pipe_env = {**cluster.dc_map_env(), **pipe_base}

        # 1. doctor --json under piped stdin & NO_COLOR=1.
        doc_res = runner.run(["doctor", "--json"], input_text="", env=pipe_env, check=True)
        assert not has_ansi_csi(doc_res.stdout)
        assert not has_ansi_csi(doc_res.stderr)
        doc_obj = doc_res.json()
        assert isinstance(doc_obj, dict) and len(doc_obj) > 0

        # 2. chat ls -o jsonl under piped stdin & NO_COLOR=1.
        ls_res = runner.run(
            ["chat", "ls", "-o", "jsonl"], input_text="", env=pipe_env, check=True
        )
        assert not has_ansi_csi(ls_res.stdout)
        assert not has_ansi_csi(ls_res.stderr)
        ls_rows = ls_res.jsonl()
        assert len(ls_rows) >= 2
        assert any(row.get("id") == 2001 for row in ls_rows)

        # 3. dl --jsonl emits valid JSONL with zero ANSI redraws and exact SHA-256.
        dl_res = runner.run(
            ["dl", "-u", seeded.url, "-d", str(out_dir), "--jsonl"],
            input_text="",
            env=pipe_env,
            check=True,
        )
        assert not has_ansi_csi(dl_res.stdout)
        assert not has_inline_redraw_ansi(dl_res.stdout)
        assert not has_inline_redraw_ansi(dl_res.stderr)
        dl_events = dl_res.jsonl()
        assert len(dl_events) >= 1
        finals = non_part_files(out_dir)
        assert len(finals) == 1
        assert sha256_file(finals[0]) == seeded.sha256

    # 4. Deterministic exit codes for invalid CLI usage vs unauthenticated vs unreachable endpoint.
    usage_codes: set[int] = set()
    for bad_args in (["dl", "--nonexistent-flag"], ["chat", "export", "-T", "bogus"]):
        bad_res = runner.run(bad_args, input_text="", env=pipe_base)
        assert bad_res.returncode != 0
        assert bad_res.stdout == ""
        assert bad_res.stderr.strip() != ""
        assert not has_ansi_csi(bad_res.stderr)
        usage_codes.add(bad_res.returncode)
    assert len(usage_codes) == 1
    usage_code = next(iter(usage_codes))

    closed_port = find_unused_localhost_port()
    unauth_sb = Sandbox.create(sandbox.root / "s10_unauth")
    unauth_runner = TdlRunner(tdl_bin, unauth_sb)
    try:
        res_unauth = unauth_runner.run(
            ["chat", "ls", "-o", "json"],
            input_text="",
            env={**pipe_base, "TDLN_MTPROTO_ENDPOINT": f"127.0.0.1:{closed_port}"},
        )
        assert res_unauth.returncode != 0
        assert res_unauth.returncode != usage_code
        assert res_unauth.stdout == ""
    finally:
        unauth_runner.cleanup()

    res_net = runner.run(
        ["chat", "ls", "-o", "json", "--reconnect-timeout", "2s"],
        input_text="",
        env={**pipe_base, "TDLN_MTPROTO_ENDPOINT": f"127.0.0.1:{closed_port}"},
        timeout=15.0,
    )
    assert res_net.returncode != 0
    assert res_net.returncode != usage_code
    assert res_net.stdout == ""
