from __future__ import annotations

from typing import TYPE_CHECKING

import pytest
from harness.fixtures import write_media_file
from harness.mock_mtproto import FaultRule, MultiDcMockCluster
from helpers_cluster import (
    bootstrap_authenticated_cluster,
    reassemble_uploaded_parts,
    sha256_bytes,
    sha256_file,
)

if TYPE_CHECKING:
    from conftest import Sandbox
    from harness.cli import TdlRunner

pytestmark = pytest.mark.tier2


def test_f20_t2_rm_preserves_local_files_when_send_fails_single_and_group(
    runner: TdlRunner, sandbox: Sandbox
) -> None:
    """`--rm` must NOT delete local files when sendMedia or sendMultiMedia fails (Go uploader.go:71 fix)."""
    single_file, single_sha = write_media_file(
        sandbox.workdir / "keep_single.bin", 64 * 1024, seed=210
    )
    grp_dir = sandbox.workdir / "keep_group"
    grp_a, sha_a = write_media_file(grp_dir / "a.bin", 32 * 1024, seed=211)
    grp_b, sha_b = write_media_file(grp_dir / "b.bin", 32 * 1024, seed=212)

    with MultiDcMockCluster() as cluster:
        env = bootstrap_authenticated_cluster(runner, cluster)

        # Single-file send failure must preserve source and exit non-zero.
        cluster.faults.add_rule(
            FaultRule(
                rpc_name="messages.sendMedia",
                action="rpc_error",
                error_code=403,
                error_message="CHAT_WRITE_FORBIDDEN",
                remaining=None,
            )
        )
        res_single = runner.run(
            ["up", "-p", str(single_file), "-c", "testchannel", "--rm"],
            env=env,
        )
        assert res_single.returncode != 0
        assert single_file.exists()
        assert sha256_file(single_file) == single_sha

        # Grouped sendMultiMedia failure must also preserve all source files and exit non-zero.
        cluster.faults.clear()
        cluster.faults.add_rule(
            FaultRule(
                rpc_name="messages.sendMultiMedia",
                action="rpc_error",
                error_code=403,
                error_message="CHAT_WRITE_FORBIDDEN",
                remaining=None,
            )
        )
        res_group = runner.run(
            ["up", "-p", str(grp_dir), "-c", "testchannel", "--group", "--rm"],
            env=env,
        )
        assert res_group.returncode != 0
        assert grp_a.exists() and sha256_file(grp_a) == sha_a
        assert grp_b.exists() and sha256_file(grp_b) == sha_b


def test_f20_t2_flood_wait_on_save_file_part_retries_and_succeeds(
    runner: TdlRunner, sandbox: Sandbox
) -> None:
    """FLOOD_WAIT_1 on upload.saveFilePart waits/retries and completes upload intact."""
    src_path, expected_sha = write_media_file(
        sandbox.workdir / "fw_up.bin", 256 * 1024, seed=213
    )

    with MultiDcMockCluster() as cluster:
        env = bootstrap_authenticated_cluster(runner, cluster)
        cluster.faults.inject_flood_wait("upload.saveFilePart", seconds=1, times=1)

        runner.run(
            ["up", "-p", str(src_path), "-c", "testchannel"],
            env=env,
            timeout=20.0,
            check=True,
        )

        assert any("FLOOD_WAIT_1" in item for item in cluster.faults.triggered_history)
        assert len(cluster.state.sent_media) == 1
        fid = next(iter(cluster.state.uploaded_parts))
        assert sha256_bytes(reassemble_uploaded_parts(cluster, fid)) == expected_sha


def test_f20_t2_conflicting_flags_rejected(runner: TdlRunner, sandbox: Sandbox) -> None:
    """Conflicting upload flags (--topic without --chat, --chat + --to, -i + -e) exit non-zero."""
    src_path, _ = write_media_file(sandbox.workdir / "flags.bin", 16 * 1024, seed=214)

    with MultiDcMockCluster() as cluster:
        env = bootstrap_authenticated_cluster(runner, cluster)

        bad_invocations = (
            ["up", "-p", str(src_path), "--topic", "42"],
            ["up", "-p", str(src_path), "--chat", "testchannel", "--to", "testchannel"],
            ["up", "-p", str(src_path), "-i", "jpg", "-e", "png"],
        )
        for args in bad_invocations:
            res = runner.run(args, env=env)
            assert res.returncode != 0, f"Expected failure for conflicting args: {args!r}"
            assert "panicked at" not in res.stderr

        assert not cluster.state.sent_media


def test_f20_t2_invalid_thumb_missing_path_and_zero_byte_file(
    runner: TdlRunner, sandbox: Sandbox
) -> None:
    """Non-image .thumb sidecars, missing -p paths, and 0-byte files fail/handle cleanly."""
    bad_thumb_dir = sandbox.workdir / "bad_thumb"
    bad_thumb_dir.mkdir(parents=True, exist_ok=True)
    write_media_file(bad_thumb_dir / "clip.mp4", 16 * 1024, seed=215)
    (bad_thumb_dir / "clip.thumb").write_bytes(b"NOT_A_VALID_IMAGE_PAYLOAD_123456")

    empty_file = sandbox.workdir / "empty.bin"
    empty_file.write_bytes(b"")

    with MultiDcMockCluster() as cluster:
        env = bootstrap_authenticated_cluster(runner, cluster)

        # Non-image .thumb must be rejected without sending media.
        res_thumb = runner.run(
            ["up", "-p", str(bad_thumb_dir), "-c", "testchannel"],
            env=env,
        )
        assert res_thumb.returncode != 0
        assert not cluster.state.sent_media

        # Missing -p target must fail cleanly.
        res_missing = runner.run(
            ["up", "-p", str(sandbox.workdir / "no_such_file.bin"), "-c", "testchannel"],
            env=env,
        )
        assert res_missing.returncode != 0

        # 0-byte file must not panic (either rejected cleanly or skipped cleanly).
        res_zero = runner.run(
            ["up", "-p", str(empty_file), "-c", "testchannel"],
            env=env,
        )
        assert "panicked at" not in res_zero.stderr
        assert res_zero.returncode >= 0


def test_f20_t2_expr_introspection_filters_and_tcp_reset_idempotency(
    runner: TdlRunner, sandbox: Sandbox
) -> None:
    """`--to -`/`--caption -` introspect Env, `-i` filters files, and tcp_reset retry is idempotent."""
    filter_dir = sandbox.workdir / "filtered"
    txt_path, txt_sha = write_media_file(filter_dir / "keep.txt", 8 * 1024, seed=216)
    write_media_file(filter_dir / "skip.bin", 8 * 1024, seed=217)
    multi_part_path, multi_sha = write_media_file(
        sandbox.workdir / "multipart.bin", 768 * 1024, seed=218
    )

    with MultiDcMockCluster() as cluster:
        env = bootstrap_authenticated_cluster(runner, cluster)

        # --to - and --caption - print Env field names cleanly.
        for flag in ("--to", "--caption"):
            res_intro = runner.run(["up", "-p", str(txt_path), flag, "-"], env=env, check=True)
            for field in ("FilePath", "FileName", "FileExt", "ThumbPath", "MIME"):
                assert field in res_intro.stdout

        # -i txt uploads only keep.txt.
        runner.run(
            ["up", "-p", str(filter_dir), "-c", "testchannel", "-i", "txt"],
            env=env,
            check=True,
        )
        assert len(cluster.state.sent_media) == 1
        assert len(cluster.state.uploaded_parts) == 1
        fid_txt = next(iter(cluster.state.uploaded_parts))
        assert sha256_bytes(reassemble_uploaded_parts(cluster, fid_txt)) == txt_sha

        # tcp_reset on saveFilePart retries cleanly and sends exactly one message (no duplicate).
        cluster.state.sent_media.clear()
        cluster.state.uploaded_parts.clear()
        cluster.faults.inject_tcp_reset("upload.saveFilePart", times=1)
        runner.run(
            ["up", "-p", str(multi_part_path), "-c", "testchannel"],
            env=env,
            timeout=20.0,
            check=True,
        )
        assert any("tcp_reset" in item for item in cluster.faults.triggered_history)
        assert len(cluster.state.sent_media) == 1
        assert len(cluster.state.uploaded_parts) == 1
        fid_mp = next(iter(cluster.state.uploaded_parts))
        assert sha256_bytes(reassemble_uploaded_parts(cluster, fid_mp)) == multi_sha
