from __future__ import annotations

import hashlib
import os

import pytest

from harness.fixtures import write_media_file

pytestmark = pytest.mark.live_telegram

_XDG_ENV_KEYS = (
    "XDG_CONFIG_HOME",
    "XDG_DATA_HOME",
    "XDG_STATE_HOME",
    "XDG_CACHE_HOME",
)


def _live_env(sandbox) -> dict[str, str]:
    env = sandbox.env(hermetic=False)
    for key in ("TDLN_API_ID", "TDLN_API_HASH", "TDLN_PROXY"):
        val = os.environ.get(key)
        if val:
            env[key] = val
    live_data_dir = os.environ.get("TDLN_LIVE_DATA_DIR")
    if live_data_dir:
        env["TDLN_DATA_DIR"] = live_data_dir
    live_home = os.environ.get("TDLN_LIVE_HOME")
    if live_home:
        env["HOME"] = live_home
        host_home = os.environ.get("HOME")
        same_as_host_home = bool(
            host_home and os.path.abspath(live_home) == os.path.abspath(host_home)
        )
        for xdg_key in _XDG_ENV_KEYS:
            env.pop(xdg_key, None)
            if same_as_host_home:
                host_val = os.environ.get(xdg_key)
                if host_val:
                    env[xdg_key] = host_val
    return env


def _common_live_flags() -> list[str]:
    flags: list[str] = []
    ns = os.environ.get("TDLN_LIVE_NS")
    if ns:
        flags.extend(["-n", ns])
    return flags


def test_live_auth_and_doctor(runner, sandbox) -> None:
    env = _live_env(sandbox)
    doc = runner.run(
        ["doctor", "--json", *_common_live_flags()],
        env=env,
        replace_env=True,
        timeout=30.0,
    ).assert_ok()
    doc_json = doc.json()
    assert isinstance(doc_json, dict)

    acct = runner.run(
        ["account", "ls", "--json", *_common_live_flags()],
        env=env,
        replace_env=True,
        timeout=30.0,
    ).assert_ok()
    acct_json = acct.json()
    assert acct_json


def test_live_chat_ls_json(runner, sandbox) -> None:
    env = _live_env(sandbox)
    res = runner.run(
        ["chat", "ls", "-o", "json", *_common_live_flags()],
        env=env,
        replace_env=True,
        timeout=60.0,
    ).assert_ok()
    chats = res.json()
    assert isinstance(chats, list)


def test_live_small_download_and_upload(runner, sandbox) -> None:
    env = _live_env(sandbox)
    common = _common_live_flags()

    up_path, _ = write_media_file(
        sandbox.workdir / "tdl_live_probe.bin", 4096, seed=777
    )
    upload_chat = os.environ.get("TDLN_LIVE_UPLOAD_CHAT", "me")
    up_res = runner.run(
        ["up", "-p", str(up_path), "-c", upload_chat, "--json", *common],
        env=env,
        replace_env=True,
        timeout=90.0,
    ).assert_ok()
    assert "panicked at" not in up_res.stderr
    up_stdout = up_res.stdout.strip()
    assert up_stdout != "" or up_res.stderr.strip() != ""
    if up_stdout:
        try:
            up_payload: object = up_res.json()
        except ValueError:
            up_payload = up_res.jsonl()
        assert up_payload is not None

    dl_url = os.environ.get("TDLN_LIVE_DL_URL")
    if dl_url:
        dl_dir = sandbox.workdir / "live_dl"
        dl_dir.mkdir(parents=True, exist_ok=True)
        dl_res = runner.run(
            ["dl", "-u", dl_url, "-d", str(dl_dir), *common],
            env=env,
            replace_env=True,
            timeout=90.0,
        ).assert_ok()
        assert "panicked at" not in dl_res.stderr
        files = [
            p for p in dl_dir.iterdir() if p.is_file() and not p.name.endswith(".part")
        ]
        assert files and files[0].stat().st_size > 0
        expected_sha = os.environ.get("TDLN_LIVE_DL_SHA256")
        if expected_sha:
            actual_sha = hashlib.sha256(files[0].read_bytes()).hexdigest()
            assert actual_sha == expected_sha.strip().lower()


def test_live_forward_dry_run(runner, sandbox) -> None:
    from_url = os.environ.get("TDLN_LIVE_FORWARD_FROM")
    if not from_url:
        pytest.skip("Set TDLN_LIVE_FORWARD_FROM=<t.me/...> to run live forward dry-run")
    env = _live_env(sandbox)
    res = runner.run(
        [
            "forward",
            "--from",
            from_url,
            "--to",
            "me",
            "--dry-run",
            *_common_live_flags(),
        ],
        env=env,
        replace_env=True,
        timeout=60.0,
    ).assert_ok()
    assert res.stdout.strip() != "" or res.stderr.strip() != ""
