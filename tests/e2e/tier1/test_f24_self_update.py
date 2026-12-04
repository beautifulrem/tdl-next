from __future__ import annotations

import os
import shutil
import subprocess
import time
from pathlib import Path
from typing import TYPE_CHECKING

import pytest

from harness.cli import TdlRunner
from harness.mock_dc_client import MockUpdateServer
from helpers_cluster import copy_tdl_to_sandbox
from helpers_update import (
    LATEST_PATH,
    PROMPT,
    notice_env,
    read_notice,
    request_paths,
    run_pty,
    seed_notice,
    wait_for_notice,
)

if TYPE_CHECKING:
    from conftest import Sandbox

pytestmark = pytest.mark.tier1

_REPO_ROOT = Path(__file__).resolve().parents[3]


def test_f24_t1_update_dry_run_targets_beautifulrem_latest(
    runner: TdlRunner, sandbox: Sandbox
) -> None:
    """`tdl update --dry-run` queries `/repos/beautifulrem/tdl-next/releases/latest` without downloading."""
    with MockUpdateServer(tag_name="v9.9.9") as srv:
        res = runner.run(
            ["update", "--dry-run"],
            env={"TDLN_UPDATE_BASE_URL": srv.base_url},
            check=True,
        )

        combined = f"{res.stdout}\n{res.stderr}"
        assert "Latest: 9.9.9" in combined
        paths = [path for _method, path in srv.requests]
        assert "/repos/beautifulrem/tdl-next/releases/latest" in paths
        assert not any(p.startswith("/downloads/") for p in paths)


def test_f24_t1_upgrade_alias_updates_user_writable_binary_without_root(
    runner: TdlRunner, sandbox: Sandbox
) -> None:
    """`tdl upgrade --yes` updates a user-writable sandbox binary without requiring root."""
    new_payload = b"#!/bin/sh\necho mock-tdl-upgraded-v9.9.9\n"
    local_bin, local_runner = copy_tdl_to_sandbox(runner, "upgrade_bin")
    try:
        with MockUpdateServer(tag_name="v9.9.9", payload_bytes=new_payload) as srv:
            local_runner.run(
                ["upgrade", "--yes"],
                env={"TDLN_UPDATE_BASE_URL": srv.base_url},
                check=True,
            )

            paths = [path for _method, path in srv.requests]
            assert "/repos/beautifulrem/tdl-next/releases/latest" in paths
            assert "/downloads/tdln_checksums.txt" in paths
            assert local_bin.read_bytes() == new_payload
    finally:
        local_runner.cleanup()


def test_f24_t1_version_flag_fetches_specific_tag(
    runner: TdlRunner, sandbox: Sandbox
) -> None:
    """`tdl update --version v1.2.3 --yes` fetches `/releases/tags/v1.2.3` and replaces binary."""
    tagged_payload = b"#!/bin/sh\necho mock-tdl-v1.2.3\n"
    local_bin, local_runner = copy_tdl_to_sandbox(runner, "tag_bin")
    try:
        with MockUpdateServer(tag_name="v1.2.3", payload_bytes=tagged_payload) as srv:
            local_runner.run(
                ["update", "--version", "v1.2.3", "--yes"],
                env={"TDLN_UPDATE_BASE_URL": srv.base_url},
                check=True,
            )

            paths = [path for _method, path in srv.requests]
            assert "/repos/beautifulrem/tdl-next/releases/tags/v1.2.3" in paths
            assert "/downloads/tdln_checksums.txt" in paths
            assert local_bin.read_bytes() == tagged_payload
    finally:
        local_runner.cleanup()


def test_f24_t1_force_flag_reinstalls_verified_release(
    runner: TdlRunner, sandbox: Sandbox
) -> None:
    """`tdl update --force --yes` forces verified download and replacement even if current."""
    forced_payload = b"#!/bin/sh\necho mock-tdl-forced\n"
    local_bin, local_runner = copy_tdl_to_sandbox(runner, "force_bin")
    try:
        with MockUpdateServer(tag_name="v9.9.9", payload_bytes=forced_payload) as srv:
            local_runner.run(
                ["update", "--force", "--yes"],
                env={"TDLN_UPDATE_BASE_URL": srv.base_url},
                check=True,
            )

            paths = [path for _method, path in srv.requests]
            assert "/downloads/tdln_checksums.txt" in paths
            assert any(
                p.startswith("/downloads/tdln_") and p != "/downloads/tdln_checksums.txt"
                for p in paths
            )
            assert local_bin.read_bytes() == forced_payload
    finally:
        local_runner.cleanup()


def test_f24_t1_install_scripts_syntax_and_f24_contract() -> None:
    """`scripts/install.{sh,ps1}` pass syntax checks, target `beautifulrem/tdl-next`, and verify SHA-256.

    Note: `scripts/install.sh` and `scripts/install.ps1` remain on the Go baseline (`iyear/tdl`)
    for F24 (`beautifulrem/tdl-next` + `tdln_checksums.txt` SHA-256).
    """
    install_sh = _REPO_ROOT / "scripts" / "install.sh"
    install_ps1 = _REPO_ROOT / "scripts" / "install.ps1"
    assert install_sh.is_file()
    assert install_ps1.is_file()

    syntax = subprocess.run(
        ["bash", "-n", str(install_sh)],
        capture_output=True,
        text=True,
        check=False,
    )
    assert syntax.returncode == 0, f"bash -n failed: {syntax.stderr}"

    sh_text = install_sh.read_text(encoding="utf-8")
    ps1_text = install_ps1.read_text(encoding="utf-8")

    assert "beautifulrem" in sh_text and "tdln" in sh_text
    assert "tdln_checksums.txt" in sh_text
    assert "sha256" in sh_text.lower() or "shasum" in sh_text.lower()

    assert "beautifulrem" in ps1_text and "tdln" in ps1_text
    assert "tdln_checksums.txt" in ps1_text
    assert "sha256" in ps1_text.lower()


def test_f24_t1_install_ps1_powershell_syntax() -> None:
    """`scripts/install.ps1` parses without executing when PowerShell is available."""
    install_ps1 = _REPO_ROOT / "scripts" / "install.ps1"
    pwsh = shutil.which("pwsh") or shutil.which("powershell")
    if pwsh is None:
        pytest.skip("PowerShell is not installed")

    env = os.environ.copy()
    env["TDLN_INSTALL_PS1_UNDER_TEST"] = str(install_ps1)
    ps_syntax = subprocess.run(
        [
            pwsh,
            "-NoProfile",
            "-Command",
            "$errs=$null; "
            "[void][System.Management.Automation.Language.Parser]::ParseFile("
            "$env:TDLN_INSTALL_PS1_UNDER_TEST, [ref]$null, [ref]$errs"
            "); "
            "if ($errs.Count) { $errs | ForEach-Object { $_.Message }; exit 1 }",
        ],
        capture_output=True,
        text=True,
        check=False,
        env=env,
    )
    assert ps_syntax.returncode == 0, (
        f"PowerShell parser failed: {ps_syntax.stdout}\n{ps_syntax.stderr}"
    )


def test_f24_t1_notice_after_a_command_offers_the_release_and_installs_it(
    runner: TdlRunner, sandbox: Sandbox
) -> None:
    """A terminal command checks for a release in the background, then the next one asks
    about it after its own output, and `y` installs that exact tag."""
    payload = b"#!/bin/sh\necho mock-tdl-noticed-v9.9.9\n"
    local_bin, local_runner = copy_tdl_to_sandbox(runner, "notice_bin")
    data_dir = sandbox.root / "notice_data"
    data_dir.mkdir()
    try:
        with MockUpdateServer(tag_name="v9.9.9", payload_bytes=payload) as srv:
            env = notice_env(sandbox, data_dir, srv.base_url)

            # Nothing cached yet: the command ends without waiting on the network.
            rc, out = run_pty([str(local_bin), "account", "ls"], env, sandbox.workdir)
            assert rc == 0, out
            assert "is available" not in out
            state = wait_for_notice(data_dir, lambda s: s.get("latest") == "9.9.9")
            assert state["checked_at"] > 0
            assert request_paths(srv) == [LATEST_PATH]

            rc, out = run_pty(
                [str(local_bin), "account", "ls"], env, sandbox.workdir, answer="y\r"
            )
            assert rc == 0, out
            assert "tdln 9.9.9 is available · you have " in out
            assert (
                "Release notes: https://github.com/beautifulrem/tdl-next/releases/tag/v9.9.9"
                in out
            )
            # The notice follows the command's own output.
            assert out.index("NAMESPACE") < out.index("is available"), out
            assert "/repos/beautifulrem/tdl-next/releases/tags/v9.9.9" in request_paths(srv)
            assert local_bin.read_bytes() == payload
    finally:
        local_runner.cleanup()


@pytest.mark.parametrize(
    ("argv", "extra", "pty"),
    [
        pytest.param(["account", "ls"], {}, False, id="piped"),
        pytest.param(["--json", "account", "ls"], {}, True, id="json"),
        pytest.param(["account", "ls", "-o", "jsonl"], {}, True, id="ls-jsonl"),
        pytest.param(["account", "ls"], {"CI": "true"}, True, id="ci"),
        pytest.param(["account", "ls"], {"TDLN_NO_UPDATE_CHECK": "1"}, True, id="env-off"),
        pytest.param(["version"], {}, True, id="version"),
        pytest.param(["update", "--dry-run"], {}, True, id="update"),
    ],
)
def test_f24_t1_notice_stays_out_of_scripts_ci_and_its_own_commands(
    runner: TdlRunner,
    sandbox: Sandbox,
    argv: list[str],
    extra: dict[str, str],
    pty: bool,
) -> None:
    """Pipes, JSON output, CI, the off switch and update/version runs neither show a cached
    notice nor start a check."""
    data_dir = sandbox.root / "quiet_data"
    cache = seed_notice(data_dir, latest="9.9.9")
    before = cache.read_bytes()
    with MockUpdateServer(tag_name="v9.9.9") as srv:
        env = notice_env(sandbox, data_dir, srv.base_url, extra)
        if pty:
            rc, out = run_pty([str(runner.bin_path), *argv], env, sandbox.workdir)
        else:
            res = runner.run(argv, env=env)
            rc, out = res.returncode, f"{res.stdout}\n{res.stderr}"
        assert rc == 0, out
        assert "is available" not in out
        assert PROMPT not in out
        checks = [p for p in request_paths(srv) if p == LATEST_PATH]
        # `update --dry-run` asks GitHub itself, once, and starts no background check.
        assert len(checks) == (1 if argv[0] == "update" else 0), request_paths(srv)
    assert cache.read_bytes() == before


def test_f24_t1_package_manager_installs_get_their_own_command(
    runner: TdlRunner, sandbox: Sandbox
) -> None:
    """An npm install is told the npm command once a day and `tdln update` leaves its binary
    to npm unless forced."""
    local_bin, local_runner = copy_tdl_to_sandbox(runner, "npm_bin")
    orig = local_bin.read_bytes()
    data_dir = sandbox.root / "npm_data"
    seed_notice(data_dir, latest="9.9.9", checked_at=int(time.time()))
    try:
        with MockUpdateServer(tag_name="v9.9.9") as srv:
            env = notice_env(sandbox, data_dir, srv.base_url, {"TDLN_INSTALL_CHANNEL": "npm"})
            rc, out = run_pty([str(local_bin), "account", "ls"], env, sandbox.workdir)
            assert rc == 0, out
            assert "tdln 9.9.9 is available" in out
            assert "Update with: npm install tdl-next@latest" in out
            assert PROMPT not in out
            assert read_notice(data_dir)["reminded"] == "9.9.9"

            rc, out = run_pty([str(local_bin), "account", "ls"], env, sandbox.workdir)
            assert rc == 0 and "is available" not in out, "reminded at most once a day"

            res = local_runner.run(
                ["update", "--yes"],
                env={"TDLN_INSTALL_CHANNEL": "npm", "TDLN_UPDATE_BASE_URL": srv.base_url},
            ).assert_ok()
            assert "tdln 9.9.9 is available" in res.stdout
            assert "npm install tdl-next@latest" in res.stdout
            assert "tdln update --force" in res.stdout
            assert not any(p.startswith("/downloads/") for p in request_paths(srv))
            assert local_bin.read_bytes() == orig
    finally:
        local_runner.cleanup()

