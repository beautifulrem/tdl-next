from __future__ import annotations

from pathlib import Path
from typing import TYPE_CHECKING

import pytest

from harness.mock_dc_client import MultiDcMockCluster
from helpers_cluster import bootstrap_authenticated_cluster, seed_file, sha256_file

if TYPE_CHECKING:
    from conftest import Sandbox
    from harness.cli import TdlRunner

pytestmark = pytest.mark.tier1


def _non_part_files(directory: Path) -> list[Path]:
    return sorted(
        p for p in directory.iterdir() if p.is_file() and not p.name.endswith((".part", ".tmp"))
    )


def test_f18_t1_cdn_redirect_aes_ctr_decrypt_and_hash_verify(
    runner: TdlRunner, sandbox: Sandbox
) -> None:
    """CDN redirect fetches from DC203, decrypts AES-256-CTR, and verifies SHA-256."""
    out_dir = sandbox.workdir / "out"
    out_dir.mkdir(parents=True, exist_ok=True)

    with MultiDcMockCluster() as cluster:
        env = bootstrap_authenticated_cluster(runner, cluster)
        _, expected_sha = seed_file(
            cluster,
            file_id=18001,
            dc_id=2,
            size=512 * 1024,
            seed=50,
            file_name="cdn_ok.bin",
            cdn_enabled=True,
        )
        cluster.state.audit_log.clear()

        runner.run(
            ["dl", "-u", "https://t.me/c/2001/11", "-d", str(out_dir)],
            env=env,
            check=True,
        )

        files = _non_part_files(out_dir)
        assert len(files) == 1
        assert sha256_file(files[0]) == expected_sha
        cdn_gets = [
            e
            for e in cluster.state.audit_log
            if e.rpc_name == "upload.getCdnFile" and e.dc_id == 203
        ]
        assert cdn_gets, "Expected upload.getCdnFile on CDN DC 203"


def test_f18_t1_cdn_multi_chunk_nonzero_iv_tail_replacement(
    runner: TdlRunner, sandbox: Sandbox
) -> None:
    """AES-256-CTR replaces iv[12..16] with (offset/16) BE rather than wrapping_add."""
    out_dir = sandbox.workdir / "out"
    out_dir.mkdir(parents=True, exist_ok=True)
    # Non-zero trailing 4 bytes catches wrapping_add vs replacement bugs across offset=0 and >0.
    explicit_iv = b"\x11" * 12 + b"\xaa\xbb\xcc\xdd"

    with MultiDcMockCluster() as cluster:
        env = bootstrap_authenticated_cluster(runner, cluster)
        _, expected_sha = seed_file(
            cluster,
            file_id=18002,
            dc_id=2,
            size=1_572_864,
            seed=51,
            file_name="cdn_iv.bin",
            cdn_enabled=True,
            cdn_iv=explicit_iv,
        )
        cluster.state.audit_log.clear()

        runner.run(
            ["dl", "-u", "https://t.me/c/2001/11", "-d", str(out_dir)],
            env=env,
            check=True,
        )

        files = _non_part_files(out_dir)
        assert len(files) == 1
        assert sha256_file(files[0]) == expected_sha
        assert any(
            e.rpc_name == "upload.getCdnFile" and e.dc_id == 203
            for e in cluster.state.audit_log
        )


def test_f18_t1_cdn_fetches_cdn_config_public_keys(
    runner: TdlRunner, sandbox: Sandbox
) -> None:
    """CDN downloads query help.getCdnConfig to verify CDN DC RSA public keys."""
    out_dir = sandbox.workdir / "out"
    out_dir.mkdir(parents=True, exist_ok=True)

    with MultiDcMockCluster() as cluster:
        env = bootstrap_authenticated_cluster(runner, cluster)
        _, expected_sha = seed_file(
            cluster,
            file_id=18003,
            dc_id=2,
            size=256 * 1024,
            seed=52,
            file_name="cdn_cfg.bin",
            cdn_enabled=True,
        )
        cluster.state.audit_log.clear()

        runner.run(
            ["dl", "-u", "https://t.me/c/2001/11", "-d", str(out_dir)],
            env=env,
            check=True,
        )

        files = _non_part_files(out_dir)
        assert len(files) == 1
        assert sha256_file(files[0]) == expected_sha
        assert any(e.rpc_name == "help.getCdnConfig" for e in cluster.state.audit_log)


def test_f18_t1_cdn_reupload_needed_recovers_via_master_dc(
    runner: TdlRunner, sandbox: Sandbox
) -> None:
    """upload.cdnFileReuploadNeeded triggers upload.reuploadCdnFile and retries cleanly."""
    out_dir = sandbox.workdir / "out"
    out_dir.mkdir(parents=True, exist_ok=True)

    with MultiDcMockCluster() as cluster:
        env = bootstrap_authenticated_cluster(runner, cluster)
        _, expected_sha = seed_file(
            cluster,
            file_id=18004,
            dc_id=2,
            size=512 * 1024,
            seed=53,
            file_name="cdn_reup.bin",
            cdn_enabled=True,
        )
        cluster.faults.inject_cdn_reupload_needed(times=1)
        cluster.state.audit_log.clear()

        runner.run(
            ["dl", "-u", "https://t.me/c/2001/11", "-d", str(out_dir)],
            env=env,
            check=True,
        )

        files = _non_part_files(out_dir)
        assert len(files) == 1
        assert sha256_file(files[0]) == expected_sha
        assert any(e.rpc_name == "upload.reuploadCdnFile" for e in cluster.state.audit_log)


def test_f18_t1_cdn_multi_megabyte_fetches_hashes_and_mixed_batch(
    runner: TdlRunner, sandbox: Sandbox
) -> None:
    """2.5 MiB CDN file (>1 MiB initial FileHash window) mixed with direct DC2 file both verify."""
    out_dir = sandbox.workdir / "out"
    out_dir.mkdir(parents=True, exist_ok=True)

    with MultiDcMockCluster() as cluster:
        env = bootstrap_authenticated_cluster(runner, cluster)
        _, sha_cdn = seed_file(
            cluster,
            file_id=18005,
            dc_id=2,
            size=2_621_440,
            seed=54,
            msg_id=11,
            file_name="cdn_big.bin",
            cdn_enabled=True,
        )
        _, sha_direct = seed_file(
            cluster,
            file_id=18006,
            dc_id=2,
            size=256 * 1024,
            seed=55,
            msg_id=12,
            file_name="direct.bin",
            cdn_enabled=False,
        )
        cluster.faults.set_partial_cdn_hashes_max_blocks(8)
        cluster.state.audit_log.clear()

        runner.run(
            [
                "dl",
                "-u",
                "https://t.me/c/2001/11",
                "-u",
                "https://t.me/c/2001/12",
                "-d",
                str(out_dir),
            ],
            env=env,
            check=True,
        )

        assert {sha256_file(p) for p in _non_part_files(out_dir)} == {sha_cdn, sha_direct}
        rpc_names = {e.rpc_name for e in cluster.state.audit_log}
        assert "upload.getCdnFile" in rpc_names
        assert "upload.getCdnFileHashes" in rpc_names
