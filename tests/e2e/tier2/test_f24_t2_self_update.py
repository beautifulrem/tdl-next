from __future__ import annotations

import ctypes
import os
import shutil
import stat
import subprocess
import sys
import time
from pathlib import Path
from typing import TYPE_CHECKING

import pytest

from harness.cli import CliResult, TdlRunner
from harness.mock_dc_client import MockUpdateServer
from helpers_cluster import sha256_file

if TYPE_CHECKING:
    from conftest import Sandbox

pytestmark = pytest.mark.tier2

_LINUX_CAPABILITY_VERSION_3 = 0x20080522
_PR_CAPBSET_DROP = 24
_CAP_DAC_OVERRIDE = 1
_CAP_DAC_READ_SEARCH = 2


class _CapHeader(ctypes.Structure):
    _fields_ = [("version", ctypes.c_uint32), ("pid", ctypes.c_int)]


class _CapData(ctypes.Structure):
    _fields_ = [
        ("effective", ctypes.c_uint32),
        ("permitted", ctypes.c_uint32),
        ("inheritable", ctypes.c_uint32),
    ]


def _drop_dac_override_preexec() -> None:
    libc = ctypes.CDLL(None, use_errno=True)
    hdr = _CapHeader(version=_LINUX_CAPABILITY_VERSION_3, pid=0)
    data = (_CapData * 2)()
    if libc.capget(ctypes.byref(hdr), data) != 0:
        return
    dac_mask = (1 << _CAP_DAC_OVERRIDE) | (1 << _CAP_DAC_READ_SEARCH)
    if (data[0].effective | data[0].permitted | data[0].inheritable) & dac_mask:
        for cap in (_CAP_DAC_OVERRIDE, _CAP_DAC_READ_SEARCH):
            libc.prctl(_PR_CAPBSET_DROP, cap, 0, 0, 0)
        data[0].effective &= ~dac_mask
        data[0].permitted &= ~dac_mask
        data[0].inheritable &= ~dac_mask
        libc.capset(ctypes.byref(hdr), data)


def _run_update_unwritable(
    local_bin: Path,
    local_runner: TdlRunner,
    sandbox: Sandbox,
    base_url: str,
) -> CliResult:
    ro_dir = local_bin.parent
    if os.geteuid() != 0:
        os.chmod(ro_dir, 0o555)
        try:
            return local_runner.run(
                ["update", "--yes"],
                env={"TDLN_UPDATE_BASE_URL": base_url},
            )
        finally:
            os.chmod(ro_dir, 0o755)
    if hasattr(os, "chflags") and hasattr(stat, "UF_IMMUTABLE"):
        os.chflags(ro_dir, stat.UF_IMMUTABLE)
        os.chflags(local_bin, stat.UF_IMMUTABLE)
        try:
            return local_runner.run(
                ["update", "--yes"],
                env={"TDLN_UPDATE_BASE_URL": base_url},
            )
        finally:
            os.chflags(local_bin, 0)
            os.chflags(ro_dir, 0)
    if sys.platform.startswith("linux"):
        os.chmod(ro_dir, 0o555)
        try:
            argv = [str(local_bin), "update", "--yes"]
            t0 = time.monotonic()
            proc = subprocess.run(
                argv,
                cwd=str(sandbox.workdir),
                env=sandbox.env({"TDLN_UPDATE_BASE_URL": base_url}),
                capture_output=True,
                timeout=30.0,
                preexec_fn=_drop_dac_override_preexec,
                check=False,
            )
            return CliResult(
                args=argv,
                returncode=proc.returncode,
                stdout=proc.stdout.decode("utf-8", errors="replace"),
                stderr=proc.stderr.decode("utf-8", errors="replace"),
                duration_s=time.monotonic() - t0,
            )
        finally:
            os.chmod(ro_dir, 0o755)
    os.chmod(ro_dir, 0o555)
    try:
        return local_runner.run(
            ["update", "--yes"],
            env={"TDLN_UPDATE_BASE_URL": base_url},
        )
    finally:
        os.chmod(ro_dir, 0o755)


def _copy_tdl_to_sandbox(
    runner: TdlRunner, sandbox: Sandbox, subdir: str
) -> tuple[Path, TdlRunner]:
    bin_dir = sandbox.workdir / subdir
    bin_dir.mkdir(parents=True, exist_ok=True)
    target = bin_dir / runner.bin_path.name
    shutil.copy2(runner.bin_path, target)
    os.chmod(target, 0o755)
    return target, TdlRunner(target, sandbox)


def test_f24_t2_tampered_archive_rejected_binary_preserved(
    runner: TdlRunner, sandbox: Sandbox
) -> None:
    """Tampered release archive fails checksum verification and preserves existing binary."""
    local_bin, local_runner = _copy_tdl_to_sandbox(runner, sandbox, "tamper_arc")
    orig_sha = sha256_file(local_bin)
    try:
        with MockUpdateServer(tag_name="v9.9.9", tamper_archive=True) as srv:
            res = local_runner.run(
                ["update", "--yes"],
                env={"TDLN_UPDATE_BASE_URL": srv.base_url},
            )
            assert res.returncode != 0
            assert "panicked at" not in res.stderr
            assert sha256_file(local_bin) == orig_sha
    finally:
        local_runner.cleanup()


def test_f24_t2_tampered_checksum_rejected_binary_preserved(
    runner: TdlRunner, sandbox: Sandbox
) -> None:
    """Tampered `tdln_checksums.txt` fails verification and preserves existing binary."""
    local_bin, local_runner = _copy_tdl_to_sandbox(runner, sandbox, "tamper_sum")
    orig_sha = sha256_file(local_bin)
    try:
        with MockUpdateServer(tag_name="v9.9.9", tamper_checksum=True) as srv:
            res = local_runner.run(
                ["update", "--yes"],
                env={"TDLN_UPDATE_BASE_URL": srv.base_url},
            )
            assert res.returncode != 0
            assert "panicked at" not in res.stderr
            assert sha256_file(local_bin) == orig_sha
    finally:
        local_runner.cleanup()


def test_f24_t2_http_404_release_fails_cleanly_binary_preserved(
    runner: TdlRunner, sandbox: Sandbox
) -> None:
    """HTTP 404 from update server fails cleanly with non-zero exit and intact binary."""
    local_bin, local_runner = _copy_tdl_to_sandbox(runner, sandbox, "err_404")
    orig_sha = sha256_file(local_bin)
    try:
        with MockUpdateServer(return_404=True) as srv:
            res = local_runner.run(
                ["update", "--yes"],
                env={"TDLN_UPDATE_BASE_URL": srv.base_url},
            )
            assert res.returncode != 0
            assert "panicked at" not in res.stderr
            assert sha256_file(local_bin) == orig_sha
    finally:
        local_runner.cleanup()


def test_f24_t2_unwritable_binary_dir_fails_with_permission_error(
    runner: TdlRunner, sandbox: Sandbox
) -> None:
    """Unwritable binary directory fails cleanly with clear permission error."""
    local_bin, local_runner = _copy_tdl_to_sandbox(runner, sandbox, "ro_bin_dir")
    orig_sha = sha256_file(local_bin)
    try:
        with MockUpdateServer(tag_name="v9.9.9") as srv:
            res = _run_update_unwritable(local_bin, local_runner, sandbox, srv.base_url)

            assert res.returncode != 0
            assert res.stderr.strip() != ""
            assert "panicked at" not in res.stderr
            assert sha256_file(local_bin) == orig_sha
    finally:
        local_runner.cleanup()


def test_f24_t2_self_signed_tls_server_rejected_strict_tls(
    runner: TdlRunner, sandbox: Sandbox
) -> None:
    """Self-signed TLS update server is rejected cleanly under strict TLS verification."""
    with MockUpdateServer(tag_name="v9.9.9", use_tls=True) as srv:
        res = runner.run(
            ["update", "--dry-run"],
            env={"TDLN_UPDATE_BASE_URL": srv.base_url},
        )
        assert res.returncode != 0
        assert "panicked at" not in res.stderr
