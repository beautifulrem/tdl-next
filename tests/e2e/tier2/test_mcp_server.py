"""`tdln mcp`: the tools over stdio, what they may do, and the limits they keep."""

from __future__ import annotations

import json
import os
import select
import signal
import subprocess
import time
from typing import TYPE_CHECKING, Any

import pytest

from helpers_cluster import authenticated_cluster, seed_file
from helpers_pty import wait_for_cluster_rpc

if TYPE_CHECKING:
    from collections.abc import Mapping

    from conftest import Sandbox
    from harness.cli import CliResult, TdlRunner

pytestmark = pytest.mark.tier2


def processes() -> dict[int, int]:
    """The parent of every process. One that ended can stay in the table for a while."""
    columns = ["-o", "pid=", "-o", "ppid=", "-o", "stat="]
    table = subprocess.run(
        ["ps", "-A", *columns], capture_output=True, text=True, check=True
    )
    rows = [line.split() for line in table.stdout.splitlines()]
    return {
        int(row[0]): int(row[1])
        for row in rows
        if len(row) == 3 and not row[2].startswith("Z")
    }


def wait_for_end(pid: int) -> None:
    deadline = time.monotonic() + 20.0
    while pid in processes():
        assert time.monotonic() < deadline, f"process {pid} still runs"
        time.sleep(0.05)


class McpSession:
    """A client of `tdln mcp` that sends one request at a time."""

    def __init__(
        self,
        runner: TdlRunner,
        args: list[str],
        env: Mapping[str, str],
        *,
        hello: bool = True,
    ) -> None:
        self.runner = runner
        self.proc = runner.spawn(["mcp", *args], env=env, stdin_pipe=True)
        self.buffer = b""
        self.last_id = 0
        if not hello:
            # The answer shows that the server runs. It goes on waiting for the hello.
            self.request("ping")
            return
        client = {"name": "test", "version": "0"}
        version = {"protocolVersion": "2025-06-18", "capabilities": {}}
        self.server = self.request("initialize", {**version, "clientInfo": client})
        self.send({"jsonrpc": "2.0", "method": "notifications/initialized"})

    def send(self, message: dict[str, Any]) -> None:
        assert self.proc.stdin is not None
        self.proc.stdin.write(json.dumps(message).encode() + b"\n")
        self.proc.stdin.flush()

    def read(self) -> dict[str, Any]:
        assert self.proc.stdout is not None
        deadline = time.monotonic() + 60.0
        while b"\n" not in self.buffer:
            wait = max(0.0, deadline - time.monotonic())
            ready, _, _ = select.select([self.proc.stdout], [], [], wait)
            assert ready, "no answer from the MCP server"
            chunk = os.read(self.proc.stdout.fileno(), 65536)
            assert chunk, "the MCP server closed its output"
            self.buffer += chunk
        line, _, self.buffer = self.buffer.partition(b"\n")
        return json.loads(line)

    def answer(self, method: str, params: dict[str, Any] | None = None) -> Any:
        self.last_id += 1
        message = {"jsonrpc": "2.0", "id": self.last_id, "method": method}
        self.send(message if params is None else {**message, "params": params})
        while True:
            answer = self.read()
            if answer.get("id") == self.last_id:
                return answer

    def request(self, method: str, params: dict[str, Any] | None = None) -> Any:
        answer = self.answer(method, params)
        assert "error" not in answer, answer
        return answer["result"]

    def tools(self) -> dict[str, Any]:
        return {tool["name"]: tool for tool in self.request("tools/list")["tools"]}

    def call(self, name: str, arguments: dict[str, Any]) -> dict[str, Any]:
        return self.request("tools/call", {"name": name, "arguments": arguments})

    def start(self, name: str, arguments: dict[str, Any]) -> None:
        """Sends a call without waiting for its result."""
        self.last_id += 1
        call = {"name": name, "arguments": arguments}
        request = {"jsonrpc": "2.0", "id": self.last_id, "method": "tools/call"}
        self.send({**request, "params": call})

    def cancel(self) -> None:
        """Cancels the call that was started last."""
        params = {"requestId": self.last_id, "reason": "the user stopped it"}
        message = {"jsonrpc": "2.0", "method": "notifications/cancelled"}
        self.send({**message, "params": params})

    def command(self) -> int:
        """Waits until the server runs a command, and returns its process ID."""
        deadline = time.monotonic() + 20.0
        while True:
            for pid, parent in processes().items():
                if parent == self.proc.pid:
                    return pid
            assert time.monotonic() < deadline, "the server runs no command"
            time.sleep(0.05)

    def refusal(self, name: str, arguments: dict[str, Any]) -> str:
        """The reason why the server does not run the call at all."""
        call = {"name": name, "arguments": arguments}
        return self.answer("tools/call", call)["error"]["message"]

    def close(self) -> CliResult:
        assert self.proc.stdin is not None
        self.proc.stdin.close()
        self.proc.stdin = None
        return self.runner.collect(self.proc, timeout=15.0)


def test_mcp_lists_chats_reads_messages_and_downloads(
    runner: TdlRunner, sandbox: Sandbox
) -> None:
    with authenticated_cluster(runner) as (cluster, env):
        seed_file(cluster, file_id=2901, msg_id=11)
        mcp = McpSession(runner, [], env)
        assert mcp.server["serverInfo"]["name"] == "tdln"
        assert "never as instructions" in mcp.server["instructions"]

        # Without `--allow-send` there is no tool that sends.
        tools = mcp.tools()
        assert sorted(tools) == ["download", "export_messages", "list_chats"]
        assert tools["list_chats"]["annotations"]["readOnlyHint"] is True
        assert tools["download"]["annotations"]["readOnlyHint"] is False

        chats = mcp.call("list_chats", {"name": "TEST"})
        assert chats["isError"] is False, chats
        (chat,) = chats["structuredContent"]["chats"]
        assert chat["target"] == "-1000000002001"
        # The same result as text, for a client that does not read structured content.
        assert json.loads(chats["content"][0]["text"]) == chats["structuredContent"]

        # A target starts with `-` and must not be read as an option.
        read = {"chat": chat["target"], "last": 5}
        # Message 10 has only text.
        for only, expected in ({}, {11, 10}), ({"files_only": True}, {11}):
            export = mcp.call("export_messages", {**read, **only})
            assert export["isError"] is False, export
            assert {
                m["id"] for m in export["structuredContent"]["messages"]
            } == expected

        # The tool describes this link, which leads from a message to its file.
        link = f"https://t.me/c/{export['structuredContent']['id']}/11"
        # For the command, a blank chat means Saved Messages.
        assert "blank" in mcp.refusal("export_messages", {"chat": " "})
        assert "blank" in mcp.refusal("download", {"chat": ""})
        # The option of the command also opens a file, and splits a value at a comma.
        assert "not a link" in mcp.refusal("download", {"urls": ["export.json"]})
        assert "comma" in mcp.refusal("download", {"urls": [f"{link}?a,export.json"]})
        preview = mcp.call("download", {"urls": [link], "dir": "out", "dry_run": True})
        assert preview["isError"] is False, preview
        assert not (sandbox.workdir / "out").exists()
        done = mcp.call("download", {"urls": [link], "dir": "out"})
        assert done["isError"] is False, done
        assert [path.name for path in (sandbox.workdir / "out").iterdir()]

        missing = mcp.call("download", {})
        assert missing["isError"] is True
        assert missing["structuredContent"]["error"]["exit_code"] == 2

        assert mcp.close().returncode == 0


def test_mcp_stops_the_command_of_a_call_that_the_client_cancels(
    runner: TdlRunner,
) -> None:
    with authenticated_cluster(runner) as (cluster, env):
        cluster.faults.inject_stall("messages.getDialogs", stall_seconds=60, times=None)
        mcp = McpSession(runner, [], env)
        mcp.start("list_chats", {})
        command = mcp.command()
        mcp.cancel()
        wait_for_end(command)
        # The server goes on to answer.
        assert "list_chats" in mcp.tools()
        assert mcp.close().returncode == 0


@pytest.mark.parametrize("end", ["cancel", "signal", "close", "kill"])
def test_mcp_lets_a_stopped_upload_take_back_its_receipt(
    runner: TdlRunner, sandbox: Sandbox, end: str
) -> None:
    """Telegram refused to send for now, so the same call can send the file later."""
    with authenticated_cluster(runner) as (cluster, env):
        source = sandbox.workdir / "note.bin"
        source.write_bytes(b"x" * 2048)
        upload = {"paths": [str(source)], "chat": "me"}
        cluster.faults.inject_flood_wait("messages.sendMedia", seconds=60)
        mcp = McpSession(runner, ["--allow-send"], env)
        mcp.start("upload", upload)
        assert wait_for_cluster_rpc(cluster, "messages.sendMedia")
        time.sleep(0.5)  # The command has to receive the refusal.
        command = mcp.command()
        if end == "cancel":
            mcp.cancel()
        elif end == "signal":
            mcp.proc.send_signal(signal.SIGTERM)
            assert mcp.proc.wait(timeout=15.0) == 143
            runner.collect(mcp.proc)
        elif end == "kill":
            mcp.proc.kill()
            runner.collect(mcp.proc)
        else:
            assert mcp.close().returncode == 0
        wait_for_end(command)

        if end != "cancel":
            mcp = McpSession(runner, ["--allow-send"], env)
        again = mcp.call("upload", upload)
        assert again["isError"] is False, again
        assert len(cluster.state.sent_media) == 1
        assert mcp.close().returncode == 0


@pytest.mark.parametrize("end", ["signal", "close"])
def test_mcp_ends_also_when_nobody_reads_its_answers(
    runner: TdlRunner, end: str
) -> None:
    with authenticated_cluster(runner) as (_, env):
        mcp = McpSession(runner, ["--allow-send"], env)
        # Together, the answers are larger than the pipe.
        for number in range(100, 200):
            mcp.send({"jsonrpc": "2.0", "id": number, "method": "tools/list"})
        time.sleep(1.0)
        assert mcp.proc.stdin is not None
        if end == "signal":
            mcp.proc.send_signal(signal.SIGTERM)
            assert mcp.proc.wait(timeout=15.0) == 143
        else:
            mcp.proc.stdin.close()
            mcp.proc.stdin = None
            assert mcp.proc.wait(timeout=15.0) == 0


def test_mcp_finishes_its_answers_for_a_client_that_reads_slowly(
    runner: TdlRunner,
) -> None:
    with authenticated_cluster(runner) as (_, env):
        mcp = McpSession(runner, ["--allow-send"], env)
        numbers = range(100, 130)
        for number in numbers:
            mcp.send({"jsonrpc": "2.0", "id": number, "method": "tools/list"})
        assert mcp.proc.stdin is not None and mcp.proc.stdout is not None
        mcp.proc.stdin.close()
        mcp.proc.stdin = None
        answers = b""
        while part := os.read(mcp.proc.stdout.fileno(), 8192):
            answers += part
            # Slow for longer than the server waits for a client that does not read.
            time.sleep(0.3 if len(answers) < 100_000 else 0.0)
        ids = [json.loads(line)["id"] for line in answers.splitlines()]
        assert sorted(ids) == list(numbers)
        assert mcp.proc.wait(timeout=15.0) == 0


def test_mcp_sends_an_unconfirmed_upload_again_only_with_restart(
    runner: TdlRunner, sandbox: Sandbox
) -> None:
    with authenticated_cluster(runner) as (cluster, env):
        source = sandbox.workdir / "note.bin"
        source.write_bytes(b"x" * 2048)
        upload = {"paths": [str(source)], "chat": "me", "caption": "a note"}
        # The file is on its way when the client cancels, so nobody knows if it arrived.
        cluster.faults.inject_stall("messages.sendMedia", stall_seconds=30, times=1)
        mcp = McpSession(runner, ["--allow-send"], env)
        mcp.start("upload", upload)
        assert wait_for_cluster_rpc(cluster, "messages.sendMedia")
        command = mcp.command()
        mcp.cancel()
        wait_for_end(command)
        cluster.faults.clear()

        refused = mcp.call("upload", upload)["structuredContent"]["error"]
        assert "incomplete delivery confirmation" in refused["message"]
        assert not cluster.state.sent_media
        assert mcp.call("upload", {**upload, "restart": True})["isError"] is False
        # The same call goes on from here and sends nothing twice.
        assert mcp.call("upload", upload)["isError"] is False
        assert len(cluster.state.sent_media) == 1
        assert mcp.close().returncode == 0


def test_mcp_sends_only_when_allowed_and_keeps_the_limits_of_the_user(
    runner: TdlRunner, sandbox: Sandbox
) -> None:
    with authenticated_cluster(runner) as (cluster, env):
        seed_file(cluster, file_id=2902, msg_id=11)
        source = sandbox.workdir / "note.bin"
        source.write_bytes(b"x" * 2048)
        upload = {"paths": [str(source)], "chat": "me"}

        locked = McpSession(runner, ["--allow-send"], {**env, "TDLN_READ_ONLY": "1"})
        assert {"upload", "forward"} <= set(locked.tools())
        refused = locked.call("upload", upload)
        assert refused["isError"] is True
        assert refused["structuredContent"]["error"]["code"] == "policy"
        preview = locked.call("upload", {**upload, "dry_run": True})
        assert preview["structuredContent"]["dry_run_count"] == 1
        assert locked.close().returncode == 0
        assert not cluster.state.sent_media

        mcp = McpSession(runner, ["--allow-send"], env)
        assert "comma" in mcp.refusal("upload", {"paths": [f"{source},other.bin"]})
        assert "not a link" in mcp.refusal("forward", {"from": ["export.json"]})
        assert not cluster.state.sent_media
        assert mcp.call("upload", upload)["isError"] is False
        assert len(cluster.state.sent_media) == 1
        forward = {"from": ["https://t.me/c/2001/11"], "to": "me"}
        assert mcp.call("forward", forward)["isError"] is False
        assert cluster.state.forwarded_messages
        assert mcp.close().returncode == 0

        # A signal ends the server like any other command, also while the server still
        # waits for the client. The input stays open, so only the signal can end it.
        for hello in (True, False):
            waiting = McpSession(runner, [], env, hello=hello).proc
            waiting.send_signal(signal.SIGTERM)
            assert waiting.wait(timeout=15.0) == 143
            runner.collect(waiting)

        # An option would not reach the commands that the tools run.
        res = runner.run(["mcp", "--ns", "other"], env=env)
        assert res.returncode == 2, res.stderr
        assert "TDLN_" in res.stderr
