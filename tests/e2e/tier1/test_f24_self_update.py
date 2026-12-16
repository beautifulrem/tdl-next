from __future__ import annotations

import hashlib
import io
import platform
import shutil
import subprocess
import tarfile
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
    """Dry run uses the release API without downloading or creating temporary state."""
    unusable_temp = sandbox.root / "not-a-directory"
    unusable_temp.write_text("not a directory", encoding="utf-8")
    with MockUpdateServer(tag_name="v9.9.9") as srv:
        res = runner.run(
            ["update", "--dry-run"],
            env={
                "TDLN_UPDATE_BASE_URL": srv.base_url,
                "TMPDIR": str(unusable_temp),
                "TMP": str(unusable_temp),
                "TEMP": str(unusable_temp),
            },
            check=True,
        )

        combined = f"{res.stdout}\n{res.stderr}"
        assert "Latest: 9.9.9" in combined
        paths = [path for _method, path in srv.requests]
        assert "/repos/beautifulrem/tdl-next/releases/latest" in paths
        assert not any(p.startswith("/downloads/") for p in paths)


@pytest.mark.parametrize("action", ["--dry-run", "--yes"])
def test_managed_updates_keep_the_requested_stable_tag(
    runner: TdlRunner, action: str
) -> None:
    local_bin, local_runner = copy_tdl_to_sandbox(runner, "container_bin")
    try:
        original = local_bin.stat()
        with MockUpdateServer(tag_name="v9.9.9") as srv:
            env = {
                "TDLN_UPDATE_BASE_URL": srv.base_url,
                "TDLN_INSTALL_CHANNEL": "docker",
            }
            pinned = local_runner.run(
                ["update", action, "-v", "9.9.9"], env=env, check=True
            )
            assert "docker pull ghcr.io/beautifulrem/tdl-next:v9.9.9" in pinned.stdout
            if action == "--yes":
                assert "tdln update -v 9.9.9 --force" in pinned.stdout
            default = local_runner.run(["update", action], env=env, check=True)
            assert "docker pull ghcr.io/beautifulrem/tdl-next:latest" in default.stdout
            env["TDLN_INSTALL_CHANNEL"] = "homebrew"
            brew = local_runner.run(
                ["update", action, "-v", "v9.9.9"], env=env, check=True
            )
            assert "brew upgrade" not in brew.stdout
            assert "release archive for 9.9.9" in brew.stdout
            assert not any(p.startswith("/downloads/") for _, p in srv.requests)
            assert local_bin.stat().st_ino == original.st_ino
            assert local_bin.stat().st_mtime_ns == original.st_mtime_ns
    finally:
        local_runner.cleanup()


def test_f24_t1_upgrade_alias_updates_user_writable_binary_without_root(
    runner: TdlRunner, sandbox: Sandbox
) -> None:
    """`tdl upgrade --yes` updates a user-writable sandbox binary without requiring root."""
    new_payload = b"#!/bin/sh\necho mock-tdl-upgraded-v9.9.9\n"
    local_bin, local_runner = copy_tdl_to_sandbox(runner, "upgrade_bin")
    try:
        with MockUpdateServer(tag_name="v9.9.9", payload_bytes=new_payload) as srv:
            installed = local_runner.run(
                ["upgrade", "--yes", "--json"],
                env={"TDLN_UPDATE_BASE_URL": srv.base_url},
                check=True,
            ).json()
            assert installed["updated"] is True
            assert installed["check"]["update_available"] is True
            assert "update_available" not in installed

            paths = [path for _method, path in srv.requests]
            assert "/repos/beautifulrem/tdl-next/releases/latest" in paths
            assert "/downloads/tdln_checksums.txt" in paths
            assert local_bin.read_bytes() == new_payload
    finally:
        local_runner.cleanup()


@pytest.mark.parametrize("tag", ["v0.1.0", "v0.1.0-rc.1", "v0.1.0-rc.2"])
def test_pre_rename_releases_are_identified_before_download(
    runner: TdlRunner, sandbox: Sandbox, tag: str
) -> None:
    install_dir = sandbox.root / "legacy-version"
    install_dir.mkdir()
    target = install_dir / "tdln"
    target.write_bytes(b"existing installation")
    with MockUpdateServer(tag_name=tag) as server:
        env = {
            "TDLN_UPDATE_BASE_URL": server.base_url,
            "TDLN_DOWNLOAD_BASE_URL": server.base_url,
            "TDLN_API_BASE_URL": server.base_url,
        }
        result = runner.run(["update", "--version", tag, "--dry-run"], env=env)
        result.assert_exit(2)
        assert "v0.1.1" in result.stderr and "TDL_DATA_DIR" in result.stderr

        commands = [
            ["sh", "scripts/install.sh", "--version", tag, "--dir", str(install_dir)],
        ]
        if pwsh := shutil.which("pwsh"):
            commands.append(
                [
                    pwsh,
                    "-NoProfile",
                    "-File",
                    "scripts/install.ps1",
                    "-Version",
                    tag,
                    "-InstallDir",
                    str(install_dir),
                ]
            )
        for command in commands:
            proc = subprocess.run(
                command,
                cwd=_REPO_ROOT,
                env={**sandbox.env(), **env},
                capture_output=True,
                text=True,
                timeout=15,
                check=False,
            )
            assert proc.returncode != 0
            message = proc.stdout + proc.stderr
            assert "v0.1.1" in message and "TDL_DATA_DIR" in message, message
        assert not request_paths(server)
    assert target.read_bytes() == b"existing installation"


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


@pytest.mark.parametrize("fmt", ["--json", "--jsonl"])
def test_update_already_current_exposes_check_fields_with_yes(
    runner: TdlRunner, fmt: str
) -> None:
    binary, local = copy_tdl_to_sandbox(runner, "up_to_date")
    try:
        version = local.run(["version", "--json"], check=True).json()["version"]
        original = binary.stat()
        with MockUpdateServer(tag_name=f"v{version}") as srv:
            env = {"TDLN_UPDATE_BASE_URL": srv.base_url}
            check = local.run(["update", fmt], env=env, check=True).json()
            assert check["update_available"] is False
            result = local.run(["update", "--yes", fmt], env=env, check=True)
            if fmt == "--jsonl":
                assert len(result.stdout.splitlines()) == 1
            receipt = result.json()
            assert {key: receipt[key] for key in check} == check
            assert receipt["updated"] is False
            assert receipt["check"] == check
            assert not any(p.startswith("/downloads/") for p in request_paths(srv))
            assert binary.stat().st_ino == original.st_ino
            assert binary.stat().st_mtime_ns == original.st_mtime_ns
    finally:
        local.cleanup()


def test_f24_t1_force_flag_reinstalls_verified_release(
    runner: TdlRunner, sandbox: Sandbox
) -> None:
    """`tdl update --force --yes` forces verified download and replacement even if current."""
    forced_payload = b"#!/bin/sh\necho mock-tdl-forced\n"
    local_bin, local_runner = copy_tdl_to_sandbox(runner, "force_bin")
    orig_bytes = local_bin.read_bytes()
    try:
        current_version = local_runner.run(["version", "--json"], check=True).json()[
            "version"
        ]
        with MockUpdateServer(
            tag_name=f"v{current_version}", payload_bytes=forced_payload
        ) as srv:
            # Without --force, matching the current version must skip download and keep the binary.
            local_runner.run(
                ["update", "--yes"],
                env={"TDLN_UPDATE_BASE_URL": srv.base_url},
                check=True,
            )
            assert not any(
                path.startswith("/downloads/") for _method, path in srv.requests
            )
            assert local_bin.read_bytes() == orig_bytes

            # With --force, the current version is downloaded, verified, and swapped in.
            local_runner.run(
                ["update", "--force", "--yes"],
                env={"TDLN_UPDATE_BASE_URL": srv.base_url},
                check=True,
            )

            paths = [path for _method, path in srv.requests]
            assert "/downloads/tdln_checksums.txt" in paths
            assert any(
                p.startswith("/downloads/tdln_")
                and p != "/downloads/tdln_checksums.txt"
                for p in paths
            )
            assert local_bin.read_bytes() == forced_payload
    finally:
        local_runner.cleanup()


def test_f24_t1_install_scripts_syntax_and_f24_contract() -> None:
    """`scripts/install.{sh,ps1}` pass syntax checks, target `beautifulrem/tdl-next`, and verify SHA-256."""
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


@pytest.mark.parametrize(
    "case", ["replace-file", "reject-directory", "duplicate", "wrong-name"]
)
def test_f24_t1_unix_installer_replaces_only_a_file(
    sandbox: Sandbox, case: str
) -> None:
    os_name = {"Darwin": "MacOS", "Linux": "Linux"}.get(platform.system())
    machine = platform.machine()
    arch = (
        "64bit"
        if machine in ("x86_64", "amd64")
        else "arm64"
        if machine == "arm64" or machine.startswith("aarch64")
        else None
    )
    if not os_name or not arch or not shutil.which("curl"):
        pytest.skip("requires a supported Unix platform and curl")

    version = "v9.9.9"
    remote = sandbox.root / "release-server"
    assets = remote / "beautifulrem" / "tdl-next" / "releases" / "download" / version
    assets.mkdir(parents=True)
    payload = b"#!/bin/sh\necho mock-tdln\n"
    archive = assets / f"tdln_{os_name}_{arch}.tar.gz"
    with tarfile.open(archive, "w:gz") as tar:
        member = tarfile.TarInfo("tdln")
        member.size = len(payload)
        member.mode = 0o755
        tar.addfile(member, io.BytesIO(payload))
    digest = hashlib.sha256(archive.read_bytes()).hexdigest()
    checksums = f"{digest}  {archive.name}\n"
    if case == "duplicate":
        checksums += f"{'0' * 64} *./{archive.name}\n"
    elif case == "wrong-name":
        checksums = f"{digest}  {archive.name} copy\n"
    (assets / "tdln_checksums.txt").write_text(checksums, encoding="ascii")

    staging = sandbox.root / "installer temp"
    staging.mkdir()
    install_dir = sandbox.root / "install directory"
    install_dir.mkdir()
    target = install_dir / "tdln"
    if case == "reject-directory":
        target.mkdir()
    else:
        target.write_bytes(b"previous executable")
    result = subprocess.run(
        [
            "sh",
            str(_REPO_ROOT / "scripts" / "install.sh"),
            "--version",
            version,
            "--dir",
            str(install_dir),
        ],
        env=sandbox.env(
            {"TDLN_DOWNLOAD_BASE_URL": remote.as_uri(), "TMPDIR": str(staging)}
        ),
        capture_output=True,
        check=False,
        text=True,
        timeout=15,
    )
    if case == "reject-directory":
        assert result.returncode != 0, result.stdout
        assert "is a directory" in result.stderr
        assert target.is_dir()
        assert not list(target.iterdir())
    elif case in {"duplicate", "wrong-name"}:
        assert result.returncode == 1
        assert "Checksum entry" in result.stderr
        assert target.read_bytes() == b"previous executable"
    else:
        assert result.returncode == 0, result.stdout + result.stderr
        assert target.read_bytes() == payload
        assert target.stat().st_mode & 0o777 == 0o755
    assert list(install_dir.iterdir()) == [target]
    assert not list(staging.iterdir())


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
            assert "/repos/beautifulrem/tdl-next/releases/tags/v9.9.9" in request_paths(
                srv
            )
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
        pytest.param(
            ["account", "ls"], {"TDLN_NO_UPDATE_CHECK": "1"}, True, id="env-off"
        ),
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
            env = notice_env(
                sandbox, data_dir, srv.base_url, {"TDLN_INSTALL_CHANNEL": "npm"}
            )
            rc, out = run_pty([str(local_bin), "account", "ls"], env, sandbox.workdir)
            assert rc == 0, out
            assert "tdln 9.9.9 is available" in out
            assert "Update with: npm install tdl-next@9.9.9" in out
            assert PROMPT not in out
            assert read_notice(data_dir)["reminded"] == "9.9.9"

            rc, out = run_pty([str(local_bin), "account", "ls"], env, sandbox.workdir)
            assert rc == 0 and "is available" not in out, "reminded at most once a day"

            res = local_runner.run(
                ["update", "--yes"],
                env={
                    "TDLN_INSTALL_CHANNEL": "npm",
                    "TDLN_UPDATE_BASE_URL": srv.base_url,
                },
            ).assert_ok()
            assert "tdln 9.9.9 is available" in res.stdout
            assert "npm install tdl-next@9.9.9" in res.stdout
            assert "tdln update --force" in res.stdout
            assert not any(p.startswith("/downloads/") for p in request_paths(srv))
            assert local_bin.read_bytes() == orig
    finally:
        local_runner.cleanup()
