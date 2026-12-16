"""Records the README demos (`docs/assets/demo/{cli,tui}.gif` and the TUI stills)
against a mock Telegram cluster, so they can be re-shot after UI changes.

    cargo build -p tdl-cli -p tdl-testkit --bin tdln --bin tdl-mock-dc
    uv run --project tests/e2e --with pillow python scripts/demo/record.py [cli|tui|all]

Pillow is not an E2E dependency, so `--with pillow` adds it for this run only.
Also needs tmux, ffmpeg, JetBrains Mono and WenQuanYi Zen Hei.
"""

from __future__ import annotations

import os
import shlex
import shutil
import subprocess
import sys
import tempfile
import threading
import time
from collections.abc import Sequence
from pathlib import Path
from typing import Self

sys.path.insert(0, str(Path(__file__).resolve().parent))

import render
import seed
from seed import REPO, MultiDcMockCluster

TDLN = REPO / "target" / "debug" / "tdln"
OUT = REPO / "docs" / "assets" / "demo"
SOCKET = f"tdln-demo-{os.getpid()}"
FPS = 12


def tmux(*args: str) -> str:
    res = subprocess.run(
        ["tmux", "-L", SOCKET, *args], check=True, capture_output=True, text=True
    )
    return res.stdout


class Recorder:
    """Snapshots the tmux pane at a fixed rate while a scene plays."""

    def __init__(self, cols: int, rows: int, title: str, show_cursor: bool) -> None:
        self.cols, self.rows, self.title = cols, rows, title
        self.show_cursor = show_cursor
        self.frames: list[tuple[float, str, tuple[int, int] | None]] = []
        self._stop = threading.Event()
        self._error: Exception | None = None
        self._thread = threading.Thread(target=self._run, daemon=True)

    def _snap(self) -> tuple[str, tuple[int, int] | None]:
        text = tmux("capture-pane", "-p", "-e", "-t", "demo")
        cursor = None
        if self.show_cursor:
            x, y, flag = tmux("display", "-p", "-t", "demo",
                              "#{cursor_x},#{cursor_y},#{cursor_flag}").strip().split(",")
            if flag == "1":
                cursor = (int(x), int(y))
        return text, cursor

    def _run(self) -> None:
        start = time.monotonic()
        while not self._stop.is_set():
            t = time.monotonic() - start
            try:
                text, cursor = self._snap()
            except (OSError, ValueError, subprocess.SubprocessError) as exc:
                self._error = exc
                return
            self.frames.append((t, text, cursor))
            self._stop.wait(max(0.0, 1 / FPS - (time.monotonic() - start - t)))

    def __enter__(self) -> Self:
        self._thread.start()
        return self

    def __exit__(self, exc_type, exc, tb) -> None:
        self._stop.set()
        self._thread.join()
        if exc_type is None:
            if self._error is not None:
                raise self._error
            if not self.frames:
                raise RuntimeError("No terminal frames captured")

    def write_gif(self, path: Path, hold_last: float = 2.5) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            tmpdir = Path(tmp)
            # Collapse identical consecutive snapshots into one longer frame.
            kept: list[tuple[float, str, tuple[int, int] | None]] = []
            for frame in self.frames:
                if kept and kept[-1][1:] == frame[1:]:
                    continue
                kept.append(frame)
            lines = []
            for i, (t, text, cursor) in enumerate(kept):
                grid = render.parse(text, self.cols, self.rows)
                img = render.render(grid, self.title, cursor)
                name = f"f{i:05d}.png"
                img.save(tmpdir / name)
                end = kept[i + 1][0] if i + 1 < len(kept) else t + hold_last
                lines.append(f"file '{name}'\nduration {max(end - t, 0.02):.3f}\n")
            lines.append(f"file 'f{len(kept) - 1:05d}.png'\n")
            (tmpdir / "list.txt").write_text("".join(lines))
            subprocess.run(
                ["ffmpeg", "-v", "error", "-y", "-f", "concat", "-safe", "0", "-i", "list.txt",
                 "-vf", "split[a][b];[a]palettegen=max_colors=256:stats_mode=full[p];"
                        "[b][p]paletteuse=dither=none:diff_mode=rectangle",
                 "-loop", "0", str(path.resolve())],
                cwd=tmpdir, check=True,
            )
        print(f"rendered {path.name} ({len(kept)} frames)")

    def still(self, path: Path, index: int = -1) -> None:
        _, text, cursor = self.frames[index]
        render.render(render.parse(text, self.cols, self.rows), self.title, cursor).save(path)


def start_session(
    cols: int, rows: int, env: dict[str, str], cwd: Path, command: Sequence[str]
) -> None:
    conf = cwd / "tmux.conf"
    conf.write_text(
        "set -g status off\nset -g default-terminal tmux-256color\n"
        "set -ga terminal-overrides ',*:Tc'\nset -g escape-time 0\n"
    )
    args = ["tmux", "-L", SOCKET, "-f", str(conf), "new-session", "-d", "-s", "demo",
            "-x", str(cols), "-y", str(rows), "-c", str(cwd)]
    for k, v in env.items():
        args += ["-e", f"{k}={v}"]
    subprocess.run([*args, shlex.join(command)], check=True, env=env)


def type_text(text: str, delay: float = 0.045) -> None:
    for ch in text:
        tmux("send-keys", "-t", "demo", "-l", ch)
        time.sleep(delay)


def key(name: str, pause: float = 0.0) -> None:
    tmux("send-keys", "-t", "demo", name)
    time.sleep(pause)


def screen() -> str:
    return tmux("capture-pane", "-p", "-t", "demo")


def wait_for(text: str, timeout: float = 30.0) -> None:
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        if text in screen():
            return
        time.sleep(0.05)
    raise TimeoutError(f"{text!r} not on screen:\n{screen()}")


def wait_prompt(timeout: float = 60.0) -> None:
    """Waits until the shell prompt is back on the last non-empty line."""
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        lines = [line for line in screen().splitlines() if line.strip()]
        if lines and lines[-1].rstrip() == "~/media ❯":
            return
        time.sleep(0.05)
    raise TimeoutError(f"prompt not back:\n{screen()}")


def throttle(cluster: MultiDcMockCluster, seconds: float) -> None:
    cluster.faults.inject_stall("upload.getFile", stall_seconds=seconds, times=100_000)


def scene_cli(
    env: dict[str, str], home: Path, cluster: MultiDcMockCluster, output: Path
) -> None:
    cols, rows = 100, 30
    media = home / "media"
    media.mkdir(exist_ok=True)
    bindir = home / "bin"
    bindir.mkdir(exist_ok=True)
    (bindir / "tdln").symlink_to(TDLN)
    env = {**env, "PATH": f"{bindir}:{env['PATH']}"}
    rc = home / "demo.bashrc"
    rc.write_text("PS1='\\n\\[\\e[1;36m\\]~/media\\[\\e[0m\\] \\[\\e[35m\\]❯\\[\\e[0m\\] '\n")
    start_session(cols, rows, env, media, ["bash", "--rcfile", str(rc), "--noprofile"])
    time.sleep(0.5)
    tmux("send-keys", "-t", "demo", "clear", "Enter")
    time.sleep(0.2)
    tmux("send-keys", "-t", "demo", "C-l")
    time.sleep(0.4)
    throttle(cluster, 0.22)
    with Recorder(cols, rows, "bash — tdln", show_cursor=True) as rec:
        time.sleep(0.8)
        type_text("tdln version")
        key("Enter")
        wait_prompt()
        time.sleep(1.4)
        type_text("tdln chat ls")
        key("Enter")
        wait_prompt()
        time.sleep(1.8)
        type_text("tdln dl -u https://t.me/walls/13 -u https://t.me/lectures/21 -u https://t.me/synthwave/8")
        # A slow first reply shows the "Connecting to Telegram…" line.
        cluster.faults.inject_stall("help.getConfig", stall_seconds=2.4, times=1)
        time.sleep(0.3)
        key("Enter")
        wait_prompt(timeout=120)
        time.sleep(0.5)
    rec.write_gif(output / "cli.gif", hold_last=4.0)


def scene_tui(
    env: dict[str, str], home: Path, cluster: MultiDcMockCluster, output: Path
) -> None:
    cols, rows = 120, 34
    throttle(cluster, 0.5)
    start_session(cols, rows, env, home, [str(TDLN), "tui"])
    with Recorder(cols, rows, "tdln tui", show_cursor=False) as rec:
        wait_for("Transfers", timeout=20)
        time.sleep(2.6)                      # banner, then the empty view's plasma
        key("4", 1.2)                        # Chats
        key("Enter", 1.0)                    # open Wallpapers 4K
        key("l", 0.6)                        # media pane
        for _ in range(3):                   # queue three files
            key("d", 0.5)
            key("j", 0.4)
        key("1", 4.5)                        # Transfers: live progress
        rec_transfers = len(rec.frames) - 1
        key("j", 2.0)
        key("5", 3.5)                        # Network chart
        rec_network = len(rec.frames) - 1
        key("6", 2.2)                        # Accounts
        key("3", 2.0)                        # History
        key("?", 3.0)                        # keyboard overlay
        key("Escape", 1.5)
    rec.write_gif(output / "tui.gif", hold_last=1.5)
    rec.still(output / "transfers.png", rec_transfers)
    rec.still(output / "network.png", rec_network)
    key("4", 1.0)
    with Recorder(cols, rows, "tdln tui", show_cursor=False) as rec:
        time.sleep(0.6)
    rec.still(output / "chats.png")
    key("q", 0.5)


def main() -> None:
    which = sys.argv[1] if len(sys.argv) > 1 else "all"
    scenes = {"cli": scene_cli, "tui": scene_tui}
    if which != "all" and which not in scenes:
        sys.exit("expected cli, tui, or all")
    for tool in ("tmux", "ffmpeg"):
        if not shutil.which(tool):
            sys.exit(f"{tool} is required")
    # Do not replace the README assets if capture or rendering fails.
    with tempfile.TemporaryDirectory(dir=OUT) as staging:
        output = Path(staging)
        for name in scenes if which == "all" else [which]:
            with (
                tempfile.TemporaryDirectory(prefix="tdln-demo-") as tmp_home,
                MultiDcMockCluster() as cluster,
            ):
                home = Path(tmp_home)
                seed.seed(cluster)
                env = seed.demo_env(home, cluster)
                seed.login(TDLN, env, cluster)
                try:
                    scenes[name](env, home, cluster, output)
                finally:
                    subprocess.run(
                        ["tmux", "-L", SOCKET, "kill-server"],
                        check=False,
                        capture_output=True,
                    )
        for path in output.iterdir():
            path.replace(OUT / path.name)


if __name__ == "__main__":
    main()
