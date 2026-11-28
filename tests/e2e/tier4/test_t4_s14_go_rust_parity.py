"""Tier 4 Scenario 14: Go tdl vs Rust tdl CLI, storage, schema, expr, and template parity."""

from __future__ import annotations

import json
import secrets
from datetime import UTC, datetime
from pathlib import Path

import pytest
import zstandard as zstd
from conftest import Sandbox
from harness.cli import TdlRunner
from harness.fixtures import (
    TdataAccount,
    build_gotd_session_json,
    write_backup_tdl,
    write_bolt_kv,
    write_legacy_kv,
    write_media_file,
    write_tdata,
)
from harness.mock_mtproto import MockChannel, MockForumTopic, MultiDcMockCluster
from harness.pty_driver import PtySession
from helpers_m2 import (
    assert_mode_secure,
    find_sqlite_dbs,
    headless_env,
    inspect_sqlite_wal_and_integrity,
)
from helpers_cluster import bootstrap_authenticated_cluster, seed_file, sha256_file
from helpers_m4 import has_ansi_csi
from helpers_media import non_part_files

pytestmark = pytest.mark.tier4


@pytest.mark.go_parity
def test_t4_s14_offline_cli_validation_completions_and_storage_parity(
    tdl_bin: Path,
    tdl_go_bin: Path,
    tdl_target: str,
    runner: TdlRunner,
    go_runner: TdlRunner,
    sandbox: Sandbox,
) -> None:
    """E2E S14a: Direct TDL_GO_BIN vs TDL_BIN offline CLI, completions, exit codes, backup/recover, migrate, tdata & Rust upgrades."""
    # 1. Go baseline offline version & help across subcommands via `go_runner`.
    go_ver = go_runner.run(["version"]).assert_ok()
    assert "Version:" in go_ver.stdout
    for help_args in (
        ["--help"],
        ["dl", "--help"],
        ["up", "--help"],
        ["forward", "--help"],
        ["chat", "export", "--help"],
        ["login", "--help"],
        ["backup", "--help"],
        ["recover", "--help"],
        ["migrate", "--help"],
        ["update", "--help"],
        ["ext", "--help"],
    ):
        go_runner.run(help_args).assert_ok()

    # 2. Go completion scripts.
    for shell in ("bash", "zsh", "fish", "powershell"):
        comp = go_runner.run(["completion", shell]).assert_ok()
        assert comp.stdout.strip() != "" and "tdl" in comp.stdout

    # 3. Go offline validation exit codes + Go rejection of `chat ls -o jsonl`.
    invalid_cmds = (
        ["nonexistent-subcmd"],
        ["dl", "--nonexistent-flag"],
        ["dl"],
        ["up"],
        ["recover"],
        ["dl", "-u", "https://t.me/c/1/1", "--continue", "--restart"],
        ["dl", "-u", "https://t.me/c/1/1", "-i", "mp4", "-e", "jpg"],
        ["chat", "export", "-T", "bogus"],
        ["chat", "export", "-T", "last", "-i", "1,2"],
        ["chat", "export", "-T", "id", "-i", "1,2,3"],
    )
    for bad in invalid_cmds:
        res_go = go_runner.run(bad)
        assert res_go.returncode != 0, f"Expected Go failure for {bad!r}"
    assert go_runner.run(["chat", "ls", "-o", "jsonl"]).returncode != 0

    # 4. Go .backup.tdl recover/backup roundtrip, bbolt -> file migrate, and desktop tdata import.
    go_sb = Sandbox.create(sandbox.root / "s14_go_sb")
    go_iso = TdlRunner(tdl_go_bin, go_sb)
    try:
        sess_default = build_gotd_session_json(
            1, "127.0.0.1:10443", secrets.token_bytes(256)
        )
        sess_alt = build_gotd_session_json(
            2, "127.0.0.1:10444", secrets.token_bytes(256)
        )
        meta = {
            "default": {"app": b"desktop", "session": sess_default},
            "alt": {"app": b"desktop", "session": sess_alt},
        }
        seed_backup = write_backup_tdl(go_sb.workdir / "seed.backup.tdl", meta)
        go_bolt = go_sb.workdir / "go_bolt"
        go_iso.run(
            ["recover", "-f", str(seed_backup), "--storage", f"type=bolt,path={go_bolt}"]
        ).assert_ok()
        go_backup = go_sb.workdir / "go_out.backup.tdl"
        go_iso.run(
            ["backup", "-d", str(go_backup), "--storage", f"type=bolt,path={go_bolt}"]
        ).assert_ok()
        go_decoded = json.loads(
            zstd.ZstdDecompressor().decompress(go_backup.read_bytes()).decode("utf-8")
        )
        assert {"default", "alt"}.issubset(go_decoded.keys())

        tdata_root = go_sb.workdir / "tgdesktop"
        write_tdata(
            tdata_root / "tdata",
            accounts=[TdataAccount(user_id=778899, main_dc=2)],
            passcode=b"secret",
            suffix="s",
        )
        go_tdata_bolt = go_sb.workdir / "go_tdata_bolt"
        with PtySession(
            [
                str(tdl_go_bin),
                "login",
                "-T",
                "desktop",
                "-d",
                str(tdata_root),
                "-p",
                "secret",
                "--storage",
                f"type=bolt,path={go_tdata_bolt}",
            ],
            env=go_sb.env(),
            cwd=go_sb.workdir,
            cols=100,
            rows=28,
        ) as pty_go_td:
            pty_go_td.read_until("778899", timeout=10.0)
            pty_go_td.drain(idle_ms=80.0, max_s=0.4)
            pty_go_td.send_key("Enter")
            pty_go_td.read_until(r"Do you want to logout.*\(y/N\)", timeout=10.0)
            pty_go_td.drain(idle_ms=80.0, max_s=0.4)
            pty_go_td.send("n\r")
            assert pty_go_td.wait(timeout=10.0) == 0
        assert (go_tdata_bolt / "default").is_file()

        # When running against Rust TDL_BIN (TDL_E2E_TARGET=rust), run full side-by-side Rust parity + upgrades.
        if tdl_target != "go":
            rust_ver = runner.run(["version"]).assert_ok()
            assert "version" in rust_ver.stdout.lower() or "tdl" in rust_ver.stdout.lower()

            for help_args in (
                ["--help"],
                ["dl", "--help"],
                ["up", "--help"],
                ["forward", "--help"],
                ["chat", "export", "--help"],
                ["login", "--help"],
                ["backup", "--help"],
                ["recover", "--help"],
                ["migrate", "--help"],
                ["update", "--help"],
                ["ext", "--help"],
                ["doctor", "--help"],
            ):
                runner.run(help_args).assert_ok()

            dl_help = runner.run(["dl", "--help"]).assert_ok().stdout
            for flag in (
                "-u",
                "--url",
                "-f",
                "--file",
                "-d",
                "--dir",
                "--template",
                "--continue",
                "--restart",
                "--serve",
                "--port",
            ):
                assert flag in dl_help

            up_help = runner.run(["up", "--help"]).assert_ok().stdout
            for flag in ("-p", "--path", "-c", "--chat", "--topic", "--to", "--group", "--photo", "--rm"):
                assert flag in up_help

            shell_markers = {
                "bash": ("complete", "_tdl"),
                "zsh": ("#compdef", "compdef"),
                "fish": ("complete -c tdl",),
                "powershell": ("Register-ArgumentCompleter",),
            }
            for shell, markers in shell_markers.items():
                comp_r = runner.run(["completion", shell]).assert_ok()
                assert comp_r.stderr == ""
                assert any(m in comp_r.stdout for m in markers)

            rust_usage_codes: set[int] = set()
            for bad in invalid_cmds:
                res_r = runner.run(bad)
                assert res_r.returncode != 0
                assert res_r.stdout == ""
                assert res_r.stderr.strip() != ""
                assert "panicked at" not in res_r.stderr
                rust_usage_codes.add(res_r.returncode)
            assert len(rust_usage_codes) == 1

            # Bidirectional .backup.tdl roundtrip: Go -> Rust -> Go.
            rust_env = headless_env(sandbox)
            runner.run(["recover", "-f", str(go_backup)], env=rust_env, check=True)
            rust_backup = sandbox.workdir / "rust_out.backup.tdl"
            runner.run(["backup", "-d", str(rust_backup)], env=rust_env, check=True)
            assert_mode_secure(rust_backup, expected_file_mode=0o600, expected_dir_mode=None)

            go_roundtrip_bolt = go_sb.workdir / "roundtrip_bolt"
            go_iso.run(
                [
                    "recover",
                    "-f",
                    str(rust_backup),
                    "--storage",
                    f"type=bolt,path={go_roundtrip_bolt}",
                ]
            ).assert_ok()
            assert (go_roundtrip_bolt / "default").is_file()
            assert (go_roundtrip_bolt / "alt").is_file()

            # Go bbolt -> Rust migrate & legacy data.kv auto-import.
            mig_sb = Sandbox.create(sandbox.root / "s14_mig_sb")
            mig_runner = TdlRunner(tdl_bin, mig_sb)
            try:
                bolt_src = write_bolt_kv(
                    mig_sb.workdir / "bolt_src", meta, go_bin=tdl_go_bin
                )
                with PtySession(
                    [str(tdl_bin), "migrate", "--storage", f"type=bolt,path={bolt_src}"],
                    env=headless_env(mig_sb),
                    cwd=mig_sb.workdir,
                    cols=100,
                    rows=28,
                ) as pty_mig:
                    pty_mig.read_until(
                        r"(?i)(overwrite|continue|migrate)", timeout=10.0
                    )
                    pty_mig.drain(idle_ms=60.0, max_s=0.3)
                    pty_mig.send("y\r")
                    assert pty_mig.wait(timeout=15.0) == 0
                for db in find_sqlite_dbs(mig_sb):
                    assert_mode_secure(db, expected_file_mode=0o600, expected_dir_mode=0o700)
                    journal, integrity = inspect_sqlite_wal_and_integrity(db)
                    assert journal == "wal" and integrity == "ok"
                assert "alt" in mig_runner.run(
                    ["account", "ls", "--json"], env=headless_env(mig_sb)
                ).assert_ok().stdout
            finally:
                mig_runner.cleanup()

            leg_sb = Sandbox.create(sandbox.root / "s14_legacy_sb")
            leg_runner = TdlRunner(tdl_bin, leg_sb)
            try:
                write_legacy_kv(leg_sb.home / ".tdl" / "data.kv", meta, go_bin=tdl_go_bin)
                leg_acct = leg_runner.run(["account", "ls", "--json"], env=headless_env(leg_sb)).assert_ok()
                assert "default" in leg_acct.stdout
            finally:
                leg_runner.cleanup()

            # Rust login -T desktop PTY import.
            desk_sb = Sandbox.create(sandbox.root / "s14_desk_sb")
            desk_runner = TdlRunner(tdl_bin, desk_sb)
            try:
                with PtySession(
                    [
                        str(tdl_bin),
                        "login",
                        "-T",
                        "desktop",
                        "-d",
                        str(tdata_root),
                        "-p",
                        "secret",
                    ],
                    env=headless_env(desk_sb),
                    cwd=desk_sb.workdir,
                    cols=100,
                    rows=28,
                ) as pty_rust_td:
                    pty_rust_td.read_until("778899", timeout=10.0)
                    pty_rust_td.drain(idle_ms=80.0, max_s=0.4)
                    pty_rust_td.send_key("Enter")
                    pty_rust_td.read_until(r"(?i)logout", timeout=10.0)
                    pty_rust_td.drain(idle_ms=80.0, max_s=0.4)
                    pty_rust_td.send("n\r")
                    assert pty_rust_td.wait(timeout=10.0) == 0
                assert "default" in desk_runner.run(
                    ["account", "ls", "--json"], env=headless_env(desk_sb)
                ).assert_ok().stdout
            finally:
                desk_runner.cleanup()

            # Intentional Rust upgrades: NO_COLOR=1 clean, doctor --json, ext unsigned install block.
            nc_help = runner.run(["--help"], env={"NO_COLOR": "1"}).assert_ok()
            assert not has_ansi_csi(nc_help.stdout)
            doc_json = runner.run(["doctor", "--json"]).assert_ok().json()
            assert isinstance(doc_json, dict) and len(doc_json) > 0
            assert runner.run(["ext", "install", "iyear/tdl-whoami"]).returncode != 0
    finally:
        go_iso.cleanup()


def test_t4_s14_mock_cluster_go_schema_and_expr_template_parity(
    runner: TdlRunner,
    sandbox: Sandbox,
) -> None:
    """E2E S14b: Mock-cluster Go-schema parity on TDL_BIN for chat ls/export, dl --template/tplfunc, and expr -."""
    out_dir = sandbox.workdir / "s14_tmpl"
    export_path = sandbox.workdir / "s14_export.json"
    out_dir.mkdir(parents=True, exist_ok=True)
    msg_ts = 1700000100
    expected_date = datetime.fromtimestamp(msg_ts, tz=UTC).strftime("%Y-%m-%d")

    with MultiDcMockCluster() as cluster:
        cluster.state.channels[2003] = MockChannel(
            id=2003,
            access_hash=444455556666,
            title="Forum Parity",
            username="forumparity",
            megagroup=True,
            broadcast=False,
            forum=True,
            topics=[MockForumTopic(id=10, title="General Parity")],
        )
        env = bootstrap_authenticated_cluster(runner, cluster)
        env["TZ"] = "UTC"

        _, expected_sha = seed_file(
            cluster,
            file_id=41401,
            dc_id=2,
            size=65_536,
            seed=1401,
            msg_id=11,
            file_name="My Report:Final?.bin",
            date=msg_ts,
            text="schema parity msg",
        )

        # 1. Go Dialog schema in chat ls -o json + Rust jsonl upgrade.
        ls_json = runner.run(["chat", "ls", "-o", "json"], env=env, check=True).json()
        assert isinstance(ls_json, list)
        by_id = {d["id"]: d for d in ls_json}
        assert {2001, 2003}.issubset(by_id.keys())
        for field in ("id", "type", "visible_name", "username"):
            assert field in by_id[2001]
        assert isinstance(by_id[2003].get("topics"), list) and len(by_id[2003]["topics"]) >= 1

        jsonl_rows = runner.run(["chat", "ls", "-o", "jsonl"], env=env, check=True).jsonl()
        assert {r["id"] for r in jsonl_rows} >= {2001, 2003}

        # 2. Go Message schema in chat export --with-content --raw.
        runner.run(
            [
                "chat",
                "export",
                "-c",
                "testchannel",
                "-T",
                "id",
                "-i",
                "10,20",
                "--with-content",
                "--raw",
                "--all",
                "-o",
                str(export_path),
            ],
            env=env,
            check=True,
        )
        exported = json.loads(export_path.read_text(encoding="utf-8"))
        assert exported["id"] in (2001, -1002001)
        exp_by_id = {m["id"]: m for m in exported["messages"]}
        assert 11 in exp_by_id
        m11 = exp_by_id[11]
        for key in ("id", "type", "file", "date", "text", "raw"):
            assert key in m11
        assert isinstance(m11["raw"], dict)

        # 3. Go text/template + tplfunc filename parity.
        runner.run(
            [
                "dl",
                "-u",
                "https://t.me/c/2001/11",
                "-d",
                str(out_dir),
                "--template",
                '{{ .DialogID }}_{{ .MessageID }}_{{ formatDate .MessageDate "2006-01-02" }}_{{ filenamify (lower (replace .FileName " " "_")) }}',
            ],
            env=env,
            check=True,
        )
        files = non_part_files(out_dir)
        assert len(files) == 1
        fname = files[0].name
        assert fname.startswith(("2001_11_", "-1002001_11_"))
        assert f"_{expected_date}_my_report" in fname
        for bad_ch in (":", "?", " "):
            assert bad_ch not in fname
        assert sha256_file(files[0]) == expected_sha

        # 4. expr `-` introspection parity across commands.
        dummy_in, _ = write_media_file(sandbox.workdir / "intro.bin", 1024, seed=1)
        for args, expected_tokens in (
            (["chat", "ls", "-f", "-"], ("ID", "Type", "VisibleName", "Username", "Topics")),
            (["chat", "export", "-f", "-"], ("ID", "Date", "Message", "Media")),
            (["up", "-p", str(dummy_in), "--to", "-"], ("FileName", "MIME")),
            (["forward", "--from", "https://t.me/c/2001/11", "--to", "-"], ("From", "Message")),
        ):
            res = runner.run(args, env=env, check=True)
            for tok in expected_tokens:
                assert tok in res.stdout, f"Missing {tok!r} in `{args}` introspection output"
