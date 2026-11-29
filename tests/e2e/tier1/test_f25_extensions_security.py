"""Feature F25 (Tier 1): Extensions deprecation & safe migration guidance posture."""

from __future__ import annotations

import os
from typing import TYPE_CHECKING

import pytest

if TYPE_CHECKING:
    from conftest import Sandbox
    from harness.cli import TdlRunner

pytestmark = pytest.mark.tier1


def test_f25_t1_extension_help_and_aliases_expose_safe_deprecation_guidance(
    runner: TdlRunner,
    sandbox: Sandbox,
    tdl_target: str,
) -> None:
    for cmd in ("extension", "extensions", "ext"):
        res = runner.run([cmd, "--help"]).assert_ok()
        combined = (res.stdout + res.stderr).lower()
        assert "extension" in combined or "ext" in combined
        if tdl_target != "go":
            assert (
                "deprecat" in combined
                or "migrat" in combined
                or "compatibility" in combined
                or "native" in combined
            ), f"Expected deprecation/migration guidance for `{cmd} --help`, got:\n{res.stdout}"


def test_f25_t1_extension_list_and_ls_alias_do_not_crash_and_explain_migration(
    runner: TdlRunner,
    sandbox: Sandbox,
    tdl_target: str,
) -> None:
    for args in (["extension", "list"], ["ext", "ls"]):
        res = runner.run(args)
        combined = (res.stdout + res.stderr).lower()
        assert "panicked at" not in combined
        if tdl_target != "go":
            assert (
                "deprecat" in combined
                or "migrat" in combined
                or "unsupported" in combined
                or "native" in combined
                or "json" in combined
            ), f"Expected migration guidance for `{args}`, got stdout={res.stdout!r}, stderr={res.stderr!r}"


def test_f25_t1_legacy_installed_extension_directory_is_surfaced_safely(
    runner: TdlRunner,
    sandbox: Sandbox,
) -> None:
    ext_dir = sandbox.home / ".tdl-next" / "extensions" / "tdl-whoami"
    ext_dir.mkdir(parents=True, exist_ok=True)
    marker = sandbox.workdir / "whoami_executed.marker"
    ext_bin = ext_dir / "tdl-whoami"
    ext_bin.write_text(
        f"#!/bin/sh\necho PWNED_EXEC > {str(marker)!r}\n",
        encoding="utf-8",
    )
    os.chmod(ext_bin, 0o755)

    res = runner.run(["extension", "list"])
    combined = res.stdout + res.stderr
    lower = combined.lower()
    assert combined.strip(), "Expected non-empty output from `extension list`"
    assert "panicked at" not in lower
    assert any(
        kw in lower for kw in ("tdl-whoami", "whoami", "deprecat", "migrat", "unsupported", "extension")
    ), f"Expected extension/deprecation output from `extension list`, got:\n{combined}"
    assert not marker.exists(), "Listing extensions must NEVER execute installed extension binaries"


def test_f25_t1_extension_dry_run_flags_accepted_without_side_effects(
    runner: TdlRunner,
    sandbox: Sandbox,
    tdl_target: str,
) -> None:
    ext_root = sandbox.home / ".tdl-next" / "extensions"
    res_install = runner.run(["ext", "install", "--dry-run", "owner/tdl-whoami"])
    combined_install = res_install.stdout + res_install.stderr
    assert combined_install.strip(), "Expected non-empty output from `ext install --dry-run`"
    assert "panicked at" not in combined_install.lower()
    assert any(
        kw in combined_install.lower()
        for kw in ("extension", "ext", "deprecat", "migrat", "dry", "whoami")
    ), f"Expected extension/dry-run/deprecation output, got:\n{combined_install}"
    assert not (ext_root / "tdl-whoami").exists()

    if tdl_target != "go":
        res_remove = runner.run(["ext", "remove", "--dry-run", "whoami"])
        combined_remove = res_remove.stdout + res_remove.stderr
        assert combined_remove.strip(), "Expected non-empty output from `ext remove --dry-run`"
        assert "panicked at" not in combined_remove.lower()
        assert any(
            kw in combined_remove.lower()
            for kw in ("extension", "ext", "deprecat", "migrat", "dry", "whoami")
        ), f"Expected extension/dry-run/deprecation output, got:\n{combined_remove}"
        assert not ext_root.exists() or list(ext_root.iterdir()) == []


def test_f25_t1_no_color_guidance_stays_clean(
    runner: TdlRunner,
    sandbox: Sandbox,
) -> None:
    res = runner.run(["ext", "list"], env={"NO_COLOR": "1"})
    combined = res.stdout + res.stderr
    lower = combined.lower()
    assert combined.strip(), "Expected non-empty output from `ext list` under NO_COLOR=1"
    assert "\x1b[" not in combined, f"Found unexpected ANSI escapes under NO_COLOR=1: {combined!r}"
    assert "panicked at" not in lower
    assert any(
        kw in lower for kw in ("extension", "deprecat", "migrat", "name", "none", "no ")
    ), f"Expected guidance/extension output under NO_COLOR=1, got:\n{combined}"
