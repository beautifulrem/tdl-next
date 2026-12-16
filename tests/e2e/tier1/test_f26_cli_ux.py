from __future__ import annotations

import base64

import pytest

from harness.mock_dc_client import MultiDcMockCluster
from helpers_cluster import bootstrap_authenticated_cluster
from helpers_pty import has_ansi_csi, seed_m4_channels

pytestmark = pytest.mark.tier1


def test_f26_t1_help_version_and_command_discovery(runner) -> None:
    root_help = runner.run(["--help"]).assert_ok()
    assert root_help.stderr == ""
    help_cmd = runner.run(["help"]).assert_ok()
    assert help_cmd.stderr == ""

    expected_commands = (
        "download",
        "upload",
        "chat",
        "forward",
        "login",
        "backup",
        "recover",
        "update",
        "doctor",
        "completion",
        "version",
    )
    for out in (root_help.stdout.lower(), help_cmd.stdout.lower()):
        for cmd in expected_commands:
            assert cmd in out, f"Expected subcommand {cmd!r} in help output"

    dl_help = runner.run(["help", "download"]).assert_ok()
    assert dl_help.stderr == ""
    assert "--url" in dl_help.stdout and (
        "--dir" in dl_help.stdout or "-d" in dl_help.stdout
    )

    ver = runner.run(["version"]).assert_ok()
    assert ver.stderr == ""
    ver_lower = ver.stdout.lower()
    assert ver.stdout.strip() != ""
    assert "version" in ver_lower or "tdl" in ver_lower


def test_f26_t1_go_command_and_flag_aliases(runner) -> None:
    dl_help = runner.run(["dl", "--help"]).assert_ok()
    assert dl_help.stderr == ""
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
        "--disable-progress-ps",
    ):
        assert flag in dl_help.stdout, f"Expected {flag!r} in `dl --help`"

    up_help = runner.run(["up", "--help"]).assert_ok()
    assert up_help.stderr == ""
    for flag in (
        "-p",
        "--path",
        "-c",
        "--chat",
        "--topic",
        "--caption",
        "--group",
        "--photo",
        "--rm",
    ):
        assert flag in up_help.stdout, f"Expected {flag!r} in `up --help`"

    upgrade_help = runner.run(["upgrade", "--help"]).assert_ok()
    assert upgrade_help.stderr == ""
    assert (
        "update" in upgrade_help.stdout.lower()
        or "upgrade" in upgrade_help.stdout.lower()
    )

    login_help = runner.run(["login", "--help"]).assert_ok()
    assert login_help.stderr == ""
    for flag in ("-T", "--type"):
        assert flag in login_help.stdout, f"Expected {flag!r} in `login --help`"

    login_code_help = runner.run(["login", "--code", "--help"]).assert_ok()
    assert "panicked at" not in login_code_help.stderr
    assert "login" in login_code_help.stdout.lower()


def test_f26_t1_completion_all_supported_shells(runner) -> None:
    shell_markers = {
        "bash": ("complete", "_tdln"),
        "zsh": ("#compdef", "compdef"),
        "fish": ("complete -c tdln",),
        "powershell": ("Register-ArgumentCompleter",),
    }
    for shell, markers in shell_markers.items():
        res = runner.run(["completion", shell]).assert_ok()
        assert res.stderr == ""
        assert res.stdout.strip() != ""
        assert "tdln" in res.stdout
        assert any(m in res.stdout for m in markers), (
            f"Completion for {shell!r} missing expected markers {markers!r}"
        )


def test_f26_t1_json_and_jsonl_stdout_machine_parseable(runner, sandbox) -> None:
    with MultiDcMockCluster() as cluster:
        seed_m4_channels(cluster)
        bootstrap_authenticated_cluster(runner, cluster)

        res_json = runner.run(
            ["chat", "ls", "-o", "json"],
            env=cluster.dc_map_env(),
        ).assert_ok()
        assert not has_ansi_csi(res_json.stdout)
        chats = res_json.json()
        assert isinstance(chats, list)
        assert len(chats) >= 2
        assert any(
            item.get("id") == 2001 and "Test Channel 测试频道" in str(item)
            for item in chats
            if isinstance(item, dict)
        )

        res_jsonl = runner.run(
            ["chat", "ls", "-o", "jsonl"],
            env=cluster.dc_map_env(),
        ).assert_ok()
        assert not has_ansi_csi(res_jsonl.stdout)
        rows = res_jsonl.jsonl()
        assert rows == chats
        assert all("id" in row for row in rows)


def test_f26_t1_doctor_human_and_json_diagnostics(runner, sandbox) -> None:
    with MultiDcMockCluster() as cluster:
        bootstrap_authenticated_cluster(runner, cluster)
        auth_keys = list(cluster.state.auth_keys.values())
        assert auth_keys, "login must leave an auth key on the mock DC"
        key_texts = [base64.b64encode(k).decode("ascii") for k in auth_keys]
        key_texts += [k.hex() for k in auth_keys]

        res_human = runner.run(["doctor"], env=cluster.dc_map_env()).assert_ok()
        assert res_human.stdout.strip() != ""
        assert not has_ansi_csi(res_human.stdout)
        assert not any(t in res_human.stdout for t in key_texts)

        res_json = runner.run(
            ["doctor", "--json"], env=cluster.dc_map_env()
        ).assert_ok()
        assert not has_ansi_csi(res_json.stdout)
        doc = res_json.json()
        probes = doc["network_probe"]
        assert probes["mtproto_endpoint"]["reachable"] is True
        assert probes["mtproto_endpoint"]["error"] is None
        assert probes["proxy_endpoint"] is None
        assert not any(t in res_json.stdout or t in res_json.stderr for t in key_texts)


def test_f26_t1_no_color_and_non_tty_stdout_stderr_separation(runner) -> None:
    # The closed local endpoint keeps doctor's DC probe off real Telegram DCs.
    pipe_env = {"NO_COLOR": "1", "TERM": "dumb", "TDLN_MTPROTO_ENDPOINT": "127.0.0.1:9"}
    for args in (["--help"], ["version"], ["doctor", "--json"]):
        res = runner.run(args, input_text="", env=pipe_env).assert_ok()
        assert not has_ansi_csi(res.stdout), (
            f"Unexpected ANSI CSI in stdout for {args!r}"
        )
        assert not has_ansi_csi(res.stderr), (
            f"Unexpected ANSI CSI in stderr for {args!r}"
        )
        if args == ["doctor", "--json"]:
            parsed = res.json()
            assert parsed["healthy"] is False
            assert parsed["network_probe"]["mtproto_endpoint"]["reachable"] is False
