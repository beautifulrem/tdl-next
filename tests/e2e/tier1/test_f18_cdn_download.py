from __future__ import annotations

from typing import TYPE_CHECKING

import pytest

from helpers_cluster import (
    assert_file_hashes,
    authenticated_cluster,
    download_seeded_file,
    seed_file,
)
from helpers_media import non_part_files

if TYPE_CHECKING:
    from conftest import Sandbox
    from harness.cli import TdlRunner

pytestmark = pytest.mark.tier1


def test_f18_t1_cdn_redirect_aes_ctr_decrypt_and_hash_verify(runner: TdlRunner) -> None:
    """CDN redirect fetches from DC203, decrypts AES-256-CTR, and verifies SHA-256."""

    with authenticated_cluster(runner) as (cluster, env):
        _, expected_sha = seed_file(
            cluster,
            file_id=18001,
            size=512 * 1024,
            seed=50,
            file_name="cdn_ok.bin",
            cdn_enabled=True,
        )
        cluster.clear_audit()

        download_seeded_file(runner, env, expected_sha)
        cdn_gets = [
            e for e in cluster.state.rpc_calls("upload.getCdnFile") if e.dc_id == 203
        ]
        assert cdn_gets, "Expected upload.getCdnFile on CDN DC 203"


def test_f18_t1_cdn_multi_chunk_nonzero_iv_tail_replacement(runner: TdlRunner) -> None:
    """AES-256-CTR replaces iv[12..16] with (offset/16) BE rather than wrapping_add."""
    # Non-zero trailing 4 bytes catches wrapping_add vs replacement bugs across offset=0 and >0.
    explicit_iv = b"\x11" * 12 + b"\xaa\xbb\xcc\xdd"

    with authenticated_cluster(runner) as (cluster, env):
        _, expected_sha = seed_file(
            cluster,
            file_id=18002,
            size=1_572_864,
            seed=51,
            file_name="cdn_iv.bin",
            cdn_enabled=True,
            cdn_iv=explicit_iv,
        )
        cluster.clear_audit()

        download_seeded_file(runner, env, expected_sha)
        assert any(e.dc_id == 203 for e in cluster.state.rpc_calls("upload.getCdnFile"))


def test_f18_t1_cdn_fetches_cdn_config_public_keys(runner: TdlRunner) -> None:
    """CDN downloads query help.getCdnConfig to verify CDN DC RSA public keys."""

    with authenticated_cluster(runner) as (cluster, env):
        _, expected_sha = seed_file(
            cluster,
            file_id=18003,
            size=256 * 1024,
            seed=52,
            file_name="cdn_cfg.bin",
            cdn_enabled=True,
        )
        cluster.clear_audit()

        download_seeded_file(runner, env, expected_sha)
        assert "help.getCdnConfig" in cluster.state.rpc_names


def test_f18_t1_cdn_reupload_needed_recovers_via_master_dc(runner: TdlRunner) -> None:
    """upload.cdnFileReuploadNeeded triggers upload.reuploadCdnFile and retries cleanly."""

    with authenticated_cluster(runner) as (cluster, env):
        _, expected_sha = seed_file(
            cluster,
            file_id=18004,
            size=512 * 1024,
            seed=53,
            file_name="cdn_reup.bin",
            cdn_enabled=True,
        )
        cluster.faults.inject_cdn_reupload_needed(times=1)
        cluster.clear_audit()

        download_seeded_file(runner, env, expected_sha)
        assert "upload.reuploadCdnFile" in cluster.state.rpc_names


def test_f18_t1_cdn_multi_megabyte_fetches_hashes_and_mixed_batch(
    runner: TdlRunner, sandbox: Sandbox
) -> None:
    """2.5 MiB CDN file (>1 MiB initial FileHash window) mixed with direct DC2 file both verify."""
    out_dir = sandbox.workdir / "out"
    out_dir.mkdir(parents=True, exist_ok=True)

    with authenticated_cluster(runner) as (cluster, env):
        _, sha_cdn = seed_file(
            cluster,
            file_id=18005,
            size=2_621_440,
            seed=54,
            msg_id=11,
            file_name="cdn_big.bin",
            cdn_enabled=True,
        )
        _, sha_direct = seed_file(
            cluster,
            file_id=18006,
            size=256 * 1024,
            seed=55,
            msg_id=12,
            file_name="direct.bin",
            cdn_enabled=False,
        )
        cluster.faults.set_partial_cdn_hashes_max_blocks(8)
        cluster.clear_audit()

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

        assert_file_hashes(
            non_part_files(out_dir, recursive=False),
            [
                sha_cdn,
                sha_direct,
            ],
        )
        rpc_names = set(cluster.state.rpc_names)
        assert "upload.getCdnFile" in rpc_names
        assert "upload.getCdnFileHashes" in rpc_names
