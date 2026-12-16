from __future__ import annotations

import json
import os
import signal
import subprocess
import time
from collections.abc import Mapping, Sequence
from contextlib import suppress
from dataclasses import dataclass
from pathlib import Path
from typing import TYPE_CHECKING, Any, Self

if TYPE_CHECKING:
    from conftest import Sandbox


@dataclass(frozen=True)
class CliResult:
    args: list[str]
    returncode: int
    stdout: str
    stderr: str
    duration_s: float

    def json(self) -> Any:
        return json.loads(self.stdout)

    def jsonl(self) -> list[dict[str, Any]]:
        return [json.loads(line) for line in self.stdout.splitlines() if line.strip()]

    def assert_ok(self) -> CliResult:
        return self.assert_exit(0)

    def assert_exit(self, code: int) -> CliResult:
        if self.returncode != code:
            raise AssertionError(
                f"Expected exit code {code}, got {self.returncode} for {self.args!r}\n"
                f"stdout:\n{self.stdout}\nstderr:\n{self.stderr}"
            )
        return self


class TdlRunner:
    def __init__(
        self,
        bin_path: Path,
        sandbox: Sandbox,
        base_env: Mapping[str, str] | None = None,
    ) -> None:
        self.bin_path = Path(bin_path)
        self.sandbox = sandbox
        self.base_env = dict(base_env) if base_env else {}
        self._spawned: list[subprocess.Popen[bytes]] = []

    def _build_env(
        self,
        env: Mapping[str, str] | None,
        *,
        replace_env: bool = False,
    ) -> dict[str, str]:
        if replace_env and env is not None:
            return dict(env)
        merged = self.sandbox.env(self.base_env)
        if env:
            merged.update(env)
        return merged

    @staticmethod
    def _signal_group(proc: subprocess.Popen[bytes], sig: int) -> None:
        if os.name != "posix":
            if sig == signal.SIGKILL:
                proc.kill()
            else:
                proc.terminate()
            return
        try:
            os.killpg(proc.pid, sig)
        except ProcessLookupError:
            pass
        except PermissionError:
            proc.send_signal(sig)

    def run(
        self,
        args: Sequence[str],
        *,
        input_text: str | None = None,
        env: Mapping[str, str] | None = None,
        replace_env: bool = False,
        cwd: Path | None = None,
        timeout: float = 30.0,
        check: bool = False,
    ) -> CliResult:
        data = input_text.encode("utf-8") if input_text is not None else None
        start = time.monotonic()
        proc = self.spawn(
            args, env=env, replace_env=replace_env, cwd=cwd, stdin_pipe=data is not None
        )
        result = self.collect(proc, timeout=timeout, data=data, start=start)
        return result.assert_ok() if check else result

    def spawn(
        self,
        args: Sequence[str],
        *,
        env: Mapping[str, str] | None = None,
        replace_env: bool = False,
        cwd: Path | None = None,
        stdin_pipe: bool = False,
    ) -> subprocess.Popen[bytes]:
        argv = [str(self.bin_path), *args]
        run_cwd = str(cwd if cwd is not None else self.sandbox.workdir)
        run_env = self._build_env(env, replace_env=replace_env)
        proc = subprocess.Popen(
            argv,
            stdin=subprocess.PIPE if stdin_pipe else subprocess.DEVNULL,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            cwd=run_cwd,
            env=run_env,
            start_new_session=True,
        )
        self._spawned.append(proc)
        return proc

    def collect(
        self,
        proc: subprocess.Popen[bytes],
        sig: int | None = None,
        timeout: float = 10.0,
        *,
        allow_timeout: bool = False,
        data: bytes | None = None,
        start: float | None = None,
    ) -> CliResult:
        """Optionally signal the child, then drain it and unregister it from cleanup."""
        if start is None:
            start = time.monotonic()
        expired = None
        try:
            if sig is not None and proc.poll() is None:
                self._signal_group(proc, sig)
            try:
                stdout, stderr = proc.communicate(input=data, timeout=timeout)
            except subprocess.TimeoutExpired as exc:
                expired = exc
                self._signal_group(proc, signal.SIGKILL)
                stdout, stderr = proc.communicate(timeout=5.0)
        except BaseException as error:
            try:
                self._reap(proc)
            except (OSError, subprocess.TimeoutExpired) as cleanup:
                error.add_note(f"Failed to reap child {proc.pid}: {cleanup}")
            raise

        if proc in self._spawned:
            self._spawned.remove(proc)
        if expired is not None and sig is None:
            raise subprocess.TimeoutExpired(
                proc.args, timeout, output=stdout, stderr=stderr
            ) from expired

        args = proc.args if isinstance(proc.args, (list, tuple)) else [proc.args]
        result = CliResult(
            args=[str(a) for a in args],
            returncode=proc.returncode if proc.returncode is not None else -1,
            stdout=stdout.decode("utf-8", errors="replace"),
            stderr=stderr.decode("utf-8", errors="replace"),
            duration_s=time.monotonic() - start,
        )
        if expired is not None and sig != signal.SIGKILL and not allow_timeout:
            raise TimeoutError(
                f"Process {proc.pid} did not exit within {timeout}s after signal {sig} "
                f"(force-killed with SIGKILL)\nstdout:\n{result.stdout}\nstderr:\n{result.stderr}"
            ) from expired
        return result

    def _reap(self, proc: subprocess.Popen[bytes]) -> None:
        try:
            if proc.poll() is None:
                self._signal_group(proc, signal.SIGKILL)
            proc.wait(timeout=3.0)
        finally:
            for stream in (proc.stdin, proc.stdout, proc.stderr):
                if stream is not None:
                    with suppress(OSError):
                        stream.close()
        if proc in self._spawned:
            self._spawned.remove(proc)

    def cleanup(self) -> None:
        failures = []
        for proc in self._spawned.copy():
            try:
                self._reap(proc)
            except (OSError, subprocess.TimeoutExpired) as error:
                failures.append(error)
        if failures:
            raise ExceptionGroup("Could not reap CLI processes", failures)

    def __enter__(self) -> Self:
        return self

    def __exit__(self, exc_type, exc, tb) -> None:
        try:
            self.cleanup()
        except ExceptionGroup as cleanup:
            if exc is None:
                raise
            exc.add_note(f"Child process cleanup failed: {cleanup.exceptions!r}")
