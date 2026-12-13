#!/usr/bin/env python3
"""Stage multi-platform npm packages (`tdl-next` + 5 platform packages) from release archives."""

from __future__ import annotations

import argparse
import io
import json
import os
import platform
import re
import shutil
import signal
import stat
import subprocess
import sys
import tarfile
import tempfile
import tomllib
import zipfile
from dataclasses import dataclass
from pathlib import Path

REPO_ROOT = Path(__file__).resolve().parent.parent


@dataclass(frozen=True)
class PlatformSpec:
    pkg_name: str
    archive_name: str
    bin_name: str
    os_name: str
    cpu_name: str
    libc_name: str | None = None


PLATFORMS: tuple[PlatformSpec, ...] = (
    PlatformSpec(
        pkg_name="tdl-next-darwin-arm64",
        archive_name="tdln_MacOS_arm64.tar.gz",
        bin_name="tdln",
        os_name="darwin",
        cpu_name="arm64",
    ),
    PlatformSpec(
        pkg_name="tdl-next-darwin-x64",
        archive_name="tdln_MacOS_64bit.tar.gz",
        bin_name="tdln",
        os_name="darwin",
        cpu_name="x64",
    ),
    PlatformSpec(
        pkg_name="tdl-next-linux-x64-gnu",
        archive_name="tdln_Linux_64bit.tar.gz",
        bin_name="tdln",
        os_name="linux",
        cpu_name="x64",
        libc_name="glibc",
    ),
    PlatformSpec(
        pkg_name="tdl-next-linux-arm64-gnu",
        archive_name="tdln_Linux_arm64.tar.gz",
        bin_name="tdln",
        os_name="linux",
        cpu_name="arm64",
        libc_name="glibc",
    ),
    PlatformSpec(
        pkg_name="tdl-next-windows-x64",
        archive_name="tdln_Windows_64bit.zip",
        bin_name="tdln.exe",
        os_name="win32",
        cpu_name="x64",
    ),
)


SEMVER_RE = re.compile(
    r"^(0|[1-9]\d*)\.(0|[1-9]\d*)\.(0|[1-9]\d*)"
    r"(?:-[0-9A-Za-z-]+(?:\.[0-9A-Za-z-]+)*)?"
    r"(?:\+[0-9A-Za-z-]+(?:\.[0-9A-Za-z-]+)*)?$"
)


def normalize_version(raw: str) -> str:
    ver = raw.strip().removeprefix("v")
    if not SEMVER_RE.match(ver):
        raise ValueError(f"invalid semver version: {raw!r}")
    return ver


def check_release_tag(tag: str, version: str) -> None:
    """The binary, release archive and container must identify the same version."""
    if tag != f"v{version}" or normalize_version(tag) != version:
        raise ValueError(f"expected release tag v{version}, got {tag!r}")
    if not re.fullmatch(r"v[A-Za-z0-9._-]{1,127}", tag):
        raise ValueError(f"release tag cannot be used as a container tag: {tag!r}")


def preview_tag(raw: str, version: str) -> str:
    """Label a manual dry run of the selected commit."""
    if raw == "nightly":
        return raw
    tag = f"v{normalize_version(raw) if raw else version}"
    check_release_tag(tag, version)
    return tag


MAX_BINARY_BYTES = 128 * 1024 * 1024


def extract_binary(
    archive_path: Path,
    bin_name: str,
    dest_bin: Path,
    *,
    max_bytes: int = MAX_BINARY_BYTES,
) -> None:
    dest_bin.parent.mkdir(parents=True, exist_ok=True)
    if archive_path.name.endswith(".zip"):
        with zipfile.ZipFile(archive_path, "r") as zf:
            info = zf.getinfo(bin_name)
            if info.is_dir():
                raise ValueError(
                    f"archive entry {bin_name} in {archive_path} is a directory"
                )
            if stat.S_ISLNK(info.external_attr >> 16):
                raise ValueError(
                    f"archive entry {bin_name} in {archive_path} is a symlink"
                )
            if info.file_size > max_bytes:
                raise ValueError(
                    f"archive entry {bin_name} ({info.file_size} bytes) exceeds limit ({max_bytes} bytes)"
                )
            with zf.open(info, "r") as fobj:
                data = fobj.read(max_bytes + 1)
    elif archive_path.name.endswith(".tar.gz"):
        with tarfile.open(archive_path, "r:gz") as tf:
            member = tf.getmember(bin_name)
            if not member.isfile():
                raise ValueError(
                    f"archive entry {bin_name} in {archive_path} is not a regular file"
                )
            if member.size > max_bytes:
                raise ValueError(
                    f"archive entry {bin_name} ({member.size} bytes) exceeds limit ({max_bytes} bytes)"
                )
            fobj = tf.extractfile(member)
            if fobj is None:
                raise RuntimeError(f"failed to extract {bin_name} from {archive_path}")
            data = fobj.read(max_bytes + 1)
    else:
        raise ValueError(f"unsupported archive format: {archive_path}")

    if len(data) > max_bytes:
        raise ValueError(
            f"extracted payload for {bin_name} exceeds limit ({max_bytes} bytes)"
        )

    dest_bin.write_bytes(data)
    if not bin_name.endswith(".exe"):
        dest_bin.chmod(0o755)


def stage_packages(version: str, artifacts_dir: Path, out_dir: Path) -> list[Path]:
    ver = normalize_version(version)
    if out_dir.exists():
        raise ValueError(
            f"output directory already exists; choose a new --out-dir: {out_dir}"
        )
    out_dir.parent.mkdir(parents=True, exist_ok=True)
    tmp_stage = Path(
        tempfile.mkdtemp(prefix=f".{out_dir.name}.staging.", dir=out_dir.parent)
    )
    try:
        _populate_stage_dir(ver, artifacts_dir, tmp_stage)
        if out_dir.exists():
            raise ValueError(
                f"output directory already exists; choose a new --out-dir: {out_dir}"
            )
        tmp_stage.rename(out_dir)
    except Exception:
        shutil.rmtree(tmp_stage, ignore_errors=True)
        raise
    return [*(out_dir / spec.pkg_name for spec in PLATFORMS), out_dir / "tdl-next"]


def _populate_stage_dir(ver: str, artifacts_dir: Path, stage_dir: Path) -> None:
    license_src = REPO_ROOT / "LICENSE"
    notice_src = REPO_ROOT / "NOTICE"

    for spec in PLATFORMS:
        archive_path = artifacts_dir / spec.archive_name
        if not archive_path.is_file():
            raise FileNotFoundError(f"missing release archive: {archive_path}")

        pkg_dir = stage_dir / spec.pkg_name
        extract_binary(archive_path, spec.bin_name, pkg_dir / "bin" / spec.bin_name)

        pkg_json: dict[str, object] = {
            "name": spec.pkg_name,
            "version": ver,
            "description": f"Prebuilt {spec.os_name}-{spec.cpu_name} native binary for tdl-next.",
            "license": "AGPL-3.0-only",
            "homepage": "https://github.com/beautifulrem/tdl-next#readme",
            "repository": {
                "type": "git",
                "url": "git+https://github.com/beautifulrem/tdl-next.git",
            },
            "os": [spec.os_name],
            "cpu": [spec.cpu_name],
            "files": [f"bin/{spec.bin_name}", "README.md", "LICENSE", "NOTICE"],
        }
        if spec.libc_name:
            pkg_json["libc"] = [spec.libc_name]

        (pkg_dir / "package.json").write_text(
            json.dumps(pkg_json, indent=2) + "\n", encoding="utf-8"
        )
        (pkg_dir / "README.md").write_text(
            f"# `{spec.pkg_name}`\n\n"
            f"Platform-specific `{spec.os_name}-{spec.cpu_name}` binary package for "
            "[`tdl-next`](https://www.npmjs.com/package/tdl-next).\n",
            encoding="utf-8",
        )
        shutil.copy2(license_src, pkg_dir / "LICENSE")
        shutil.copy2(notice_src, pkg_dir / "NOTICE")

    root_template = REPO_ROOT / "npm" / "tdl-next"
    root_dir = stage_dir / "tdl-next"
    shutil.copytree(root_template, root_dir)
    launcher = root_dir / "bin" / "tdln.js"
    launcher.chmod(launcher.stat().st_mode | stat.S_IXUSR | stat.S_IXGRP | stat.S_IXOTH)

    root_pkg = json.loads((root_dir / "package.json").read_text(encoding="utf-8"))
    root_pkg["version"] = ver
    root_pkg["optionalDependencies"] = {spec.pkg_name: ver for spec in PLATFORMS}
    (root_dir / "package.json").write_text(
        json.dumps(root_pkg, indent=2) + "\n", encoding="utf-8"
    )
    shutil.copy2(license_src, root_dir / "LICENSE")
    shutil.copy2(notice_src, root_dir / "NOTICE")
    skill_dir = REPO_ROOT / "skills" / "tdl-next"
    if not (skill_dir / "SKILL.md").is_file():
        raise FileNotFoundError(f"missing agent skill: {skill_dir / 'SKILL.md'}")
    shutil.copytree(skill_dir, root_dir / "skills" / "tdl-next")


def _make_mock_archive(path: Path, bin_name: str, payload: bytes) -> None:
    if path.name.endswith(".zip"):
        with zipfile.ZipFile(path, "w", compression=zipfile.ZIP_DEFLATED) as zf:
            zf.writestr(bin_name, payload)
    else:
        with tarfile.open(path, "w:gz") as tf:
            info = tarfile.TarInfo(name=bin_name)
            info.size = len(payload)
            info.mode = 0o755
            tf.addfile(info, io.BytesIO(payload))


def release_workflow_assets() -> set[tuple[str, str]]:
    """`(archive, binary)` pairs from the release matrix, read the same way as
    `tdl_testkit::release_workflow_assets` reads them."""
    pairs: set[tuple[str, str]] = set()
    pending_asset: str | None = None
    workflow = REPO_ROOT / ".github" / "workflows" / "release.yml"
    for line in workflow.read_text(encoding="utf-8").splitlines():
        trimmed = line.strip()
        if trimmed.startswith("asset:"):
            pending_asset = trimmed.removeprefix("asset:").strip()
        elif trimmed.startswith("bin:") and pending_asset is not None:
            pairs.add((pending_asset, trimmed.removeprefix("bin:").strip()))
            pending_asset = None
    return pairs


def check_platform_tables() -> None:
    """Every hand-written platform list must name exactly the assets `release.yml` builds."""
    released = release_workflow_assets()
    assert released, "no asset/bin pairs found in release.yml"
    staged = {(spec.archive_name, spec.bin_name) for spec in PLATFORMS}
    assert staged == released, (
        f"PLATFORMS {sorted(staged)} != release.yml {sorted(released)}"
    )
    pkg_bins = {(spec.pkg_name, spec.bin_name) for spec in PLATFORMS}

    launcher = (REPO_ROOT / "npm" / "tdl-next" / "bin" / "tdln.js").read_text(
        encoding="utf-8"
    )
    table = launcher.split("const PLATFORM_PACKAGES = {", 1)[1].split("};", 1)[0]
    launcher_pkgs = set(re.findall(r'pkg:\s*"([^"]+)",\s*bin:\s*"([^"]+)"', table))
    assert launcher_pkgs == pkg_bins, (
        f"tdln.js PLATFORM_PACKAGES {sorted(launcher_pkgs)} != {sorted(pkg_bins)}"
    )

    bootstrap = (REPO_ROOT / "scripts" / "npm-bootstrap.sh").read_text(encoding="utf-8")
    listed = bootstrap.split("PACKAGES=(", 1)[1].split(")", 1)[0].split()
    expected_pkgs = {spec.pkg_name for spec in PLATFORMS} | {"tdl-next"}
    assert set(listed) == expected_pkgs, (
        f"npm-bootstrap.sh PACKAGES {sorted(listed)} != {sorted(expected_pkgs)}"
    )

    committed = json.loads(
        (REPO_ROOT / "npm" / "tdl-next" / "package.json").read_text(encoding="utf-8")
    )
    optional = set(committed.get("optionalDependencies", {}))
    assert optional == expected_pkgs - {"tdl-next"}, (
        f"package.json optionalDependencies {sorted(optional)}"
    )

    # install.sh builds `tdln_${OS}_${ARCH}.tar.gz` from two case statements.
    install_sh = (REPO_ROOT / "scripts" / "install.sh").read_text(encoding="utf-8")
    unix_names = {
        f"tdln_{os_name}_{arch}.tar.gz"
        for os_name in re.findall(r'^\s*OS="([^"]+)"', install_sh, re.MULTILINE)
        for arch in re.findall(r'^\s*ARCH="([^"]+)"', install_sh, re.MULTILINE)
    }
    released_tars = {archive for archive, _ in released if archive.endswith(".tar.gz")}
    assert unix_names == released_tars, (
        f"install.sh can fetch {sorted(unix_names)}, release.yml has {sorted(released_tars)}"
    )

    # install.ps1 builds `${BinName}_Windows_${Arch}.zip`.
    install_ps1 = (REPO_ROOT / "scripts" / "install.ps1").read_text(encoding="utf-8")
    bin_name = re.search(r'^\$BinName = "([^"]+)"', install_ps1, re.MULTILINE)
    assert bin_name, "install.ps1 no longer sets $BinName"
    win_names = {
        f"{bin_name.group(1)}_Windows_{arch}.zip"
        for arch in re.findall(r'\$Arch = "([^"]+)"', install_ps1)
        if arch
    }
    released_zips = {archive for archive, _ in released if archive.endswith(".zip")}
    assert win_names == released_zips, (
        f"install.ps1 can fetch {sorted(win_names)}, release.yml has {sorted(released_zips)}"
    )


def run_self_test() -> None:
    check_platform_tables()
    for version in ("1.2.3", "1.2.3-rc.1"):
        check_release_tag(f"v{version}", version)
        for label in ("", version, f"v{version}"):
            assert preview_tag(label, version) == f"v{version}"
        assert preview_tag("nightly", version) == "nightly"
    for label in ("1.2.2", "v1.2.2", "latest", "v1.2.3\nother"):
        try:
            preview_tag(label, "1.2.3")
        except ValueError:
            pass
        else:
            raise AssertionError(f"accepted unexpected preview label {label!r}")
    for tag in ("vtest", "v1.2", "1.2.3", "v1.2.4", "v1.2.3-rc.1"):
        try:
            check_release_tag(tag, "1.2.3")
        except ValueError:
            pass
        else:
            raise AssertionError(f"accepted unexpected release tag {tag!r}")
    with tempfile.TemporaryDirectory(prefix="tdln_npm_selftest_") as tmp:
        tmp_path = Path(tmp)
        artifacts = tmp_path / "dist"
        artifacts.mkdir()
        stub_sh = b"""#!/usr/bin/env sh
if [ "$1" = "channel" ]; then
    echo "$TDLN_INSTALL_CHANNEL"
else
    echo '{"name":"tdln","version":"0.1.0"}'
fi
"""
        stub_exe = b"MZ_STUB"

        for spec in PLATFORMS:
            payload = stub_exe if spec.bin_name.endswith(".exe") else stub_sh
            _make_mock_archive(artifacts / spec.archive_name, spec.bin_name, payload)

        out_dir = tmp_path / "npm_stage"
        staged = stage_packages("v0.1.0", artifacts, out_dir)
        assert len(staged) == 6

        root_pkg = json.loads(
            (out_dir / "tdl-next" / "package.json").read_text(encoding="utf-8")
        )
        assert root_pkg["version"] == "0.1.0"
        assert "tdl" not in root_pkg["bin"]
        assert root_pkg["bin"]["tdln"] == "bin/tdln.js"
        assert "skills/" in root_pkg["files"]
        staged_skill = out_dir / "tdl-next" / "skills" / "tdl-next" / "SKILL.md"
        assert staged_skill.is_file(), "expected staged SKILL.md inside npm package"
        assert (
            staged_skill.read_bytes()
            == (REPO_ROOT / "skills" / "tdl-next" / "SKILL.md").read_bytes()
        )
        assert len(root_pkg["optionalDependencies"]) == 5

        sentinel = out_dir / "keep.txt"
        sentinel.write_text("keep me", encoding="utf-8")
        try:
            stage_packages("v0.1.0", artifacts, out_dir)
        except ValueError as exc:
            assert "choose a new --out-dir" in str(exc)
        else:
            raise AssertionError(
                "expected staging to refuse an existing output directory"
            )
        assert sentinel.read_text(encoding="utf-8") == "keep me"

        if os.name != "nt" and shutil.which("node"):
            # Wire a node_modules layout so require.resolve('<pkg>/package.json') resolves naturally
            nm = out_dir / "tdl-next" / "node_modules"
            nm.mkdir()
            for spec in PLATFORMS:
                shutil.copytree(out_dir / spec.pkg_name, nm / spec.pkg_name)
            sys_os = platform.system().lower()
            if sys_os in ("darwin", "linux"):
                clean_env = {
                    k: v for k, v in os.environ.items() if k != "TDLN_BINARY_PATH"
                }
                proc = subprocess.run(
                    [
                        "node",
                        str(out_dir / "tdl-next" / "bin" / "tdln.js"),
                        "version",
                        "--json",
                    ],
                    env=clean_env,
                    capture_output=True,
                    text=True,
                    timeout=10,
                    check=True,
                )
                parsed = json.loads(proc.stdout)
                assert parsed["name"] == "tdln"
                launcher = out_dir / "tdl-next" / "bin" / "tdln.js"
                for marker, expected in (
                    ("", "node"),
                    ("npm", "npm"),
                    (" pnPM ", "pnpm"),
                    ("bun", "bun"),
                    ("yarn", "yarn"),
                    ("standalone", "node"),
                ):
                    output = subprocess.check_output(
                        ["node", launcher, "channel"],
                        env={**clean_env, "TDLN_INSTALL_CHANNEL": marker},
                        text=True,
                        timeout=10,
                    )
                    assert output.strip() == expected, (marker, output)
                proc = subprocess.run(
                    [
                        "node",
                        str(out_dir / "tdl-next" / "bin" / "tdln.js"),
                        "-c",
                        "kill -HUP $$",
                    ],
                    env={**os.environ, "TDLN_BINARY_PATH": "/bin/sh"},
                    capture_output=True,
                    timeout=10,
                    check=False,
                )
                assert proc.returncode == 128 + signal.SIGHUP, proc
                override = tmp_path / "local-tdln-override"
                override.write_bytes(stub_sh.replace(b'"tdln"', b'"override"'))
                override.chmod(0o755)
                override_channel = subprocess.check_output(
                    ["node", launcher, "channel"],
                    env={
                        **clean_env,
                        "TDLN_BINARY_PATH": str(override),
                        "TDLN_INSTALL_CHANNEL": "source",
                    },
                    text=True,
                    timeout=10,
                )
                assert override_channel.strip() == "source"
                proc = subprocess.run(
                    [
                        "node",
                        str(out_dir / "tdl-next" / "bin" / "tdln.js"),
                        "version",
                        "--json",
                    ],
                    cwd=tmp_path,
                    env={**os.environ, "TDLN_BINARY_PATH": override.name},
                    capture_output=True,
                    text=True,
                    timeout=10,
                    check=False,
                )
                assert proc.returncode == 0, proc
                assert json.loads(proc.stdout)["name"] == "override"
                proc = subprocess.run(
                    ["node", str(out_dir / "tdl-next" / "bin" / "tdln.js"), "version"],
                    env={
                        **os.environ,
                        "TDLN_BINARY_PATH": str(tmp_path / "does-not-exist"),
                    },
                    capture_output=True,
                    text=True,
                    timeout=10,
                    check=False,
                )
                assert (
                    proc.returncode != 0
                    and "does not point to an existing file" in proc.stderr
                ), proc

        oversized_tar = tmp_path / "oversized.tar.gz"
        _make_mock_archive(oversized_tar, "tdln", b"x" * 64)
        try:
            extract_binary(oversized_tar, "tdln", tmp_path / "out_tdln", max_bytes=32)
        except ValueError as exc:
            assert "exceeds limit" in str(exc)
        else:
            raise AssertionError("expected oversized tar member to be rejected")

        oversized_zip = tmp_path / "oversized.zip"
        _make_mock_archive(oversized_zip, "tdln.exe", b"x" * 64)
        try:
            extract_binary(
                oversized_zip, "tdln.exe", tmp_path / "out_tdln.exe", max_bytes=32
            )
        except ValueError as exc:
            assert "exceeds limit" in str(exc)
        else:
            raise AssertionError("expected oversized zip member to be rejected")

        symlink_zip = tmp_path / "symlink.zip"
        with zipfile.ZipFile(symlink_zip, "w") as zf:
            zi = zipfile.ZipInfo("tdln.exe")
            zi.external_attr = (stat.S_IFLNK | 0o777) << 16
            zf.writestr(zi, "/etc/passwd")
        try:
            extract_binary(symlink_zip, "tdln.exe", tmp_path / "out_sym.exe")
        except ValueError as exc:
            assert "symlink" in str(exc)
        else:
            raise AssertionError("expected zip symlink member to be rejected")

        for bad_ver in ("", "v", "not-semver", "1.2", "../0.1.0"):
            try:
                normalize_version(bad_ver)
            except ValueError:
                pass
            else:
                raise AssertionError(
                    f"expected invalid version to be rejected: {bad_ver!r}"
                )
    print("stage-npm self-test OK")


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--version", help="Release version or tag (e.g. v0.1.0-rc.1)")
    tags = parser.add_mutually_exclusive_group()
    tags.add_argument(
        "--check-release-tag", help="Check a pushed tag against Cargo.toml and exit"
    )
    tags.add_argument(
        "--preview-tag", help="Print the validated dry-run tag for this checkout"
    )
    parser.add_argument(
        "--artifacts-dir", type=Path, help="Directory holding release archives"
    )
    parser.add_argument(
        "--out-dir",
        type=Path,
        default=REPO_ROOT / "npm_stage",
        help="New staging directory (must not already exist)",
    )
    parser.add_argument(
        "--self-test",
        action="store_true",
        help="Run synthetic staging & Node launcher self-test",
    )
    args = parser.parse_args()

    if args.self_test:
        run_self_test()
        return 0

    if args.check_release_tag is not None or args.preview_tag is not None:
        with (REPO_ROOT / "Cargo.toml").open("rb") as manifest:
            version = tomllib.load(manifest)["workspace"]["package"]["version"]
        try:
            if args.preview_tag is not None:
                print(preview_tag(args.preview_tag, version))
            else:
                check_release_tag(args.check_release_tag, version)
        except ValueError as exc:
            parser.error(str(exc))
        return 0

    if not args.version or not args.artifacts_dir:
        parser.error(
            "--version and --artifacts-dir are required unless --self-test is passed"
        )

    try:
        staged = stage_packages(args.version, args.artifacts_dir, args.out_dir)
    except ValueError as exc:
        parser.error(str(exc))
    for d in staged:
        print(f"staged: {d}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
