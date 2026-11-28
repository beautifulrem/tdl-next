from __future__ import annotations

import os
import shutil
import subprocess
from collections.abc import Iterator, Mapping
from dataclasses import dataclass
from pathlib import Path

import pytest
from harness.cli import TdlRunner

E2E_ROOT = Path(__file__).resolve().parent
REPO_ROOT = E2E_ROOT.parent.parent

_BLOCKED_LIVE_KEY = pytest.StashKey[list[str]]()


@dataclass(frozen=True)
class Sandbox:
    root: Path
    home: Path
    xdg_config: Path
    xdg_data: Path
    xdg_state: Path
    xdg_cache: Path
    workdir: Path

    @classmethod
    def create(cls, base: Path) -> Sandbox:
        home = base / "home"
        xdg_config = base / "xdg_config"
        xdg_data = base / "xdg_data"
        xdg_state = base / "xdg_state"
        xdg_cache = base / "xdg_cache"
        workdir = base / "workdir"
        for p in (home, xdg_config, xdg_data, xdg_state, xdg_cache, workdir):
            p.mkdir(parents=True, exist_ok=True)
        return cls(
            root=base,
            home=home,
            xdg_config=xdg_config,
            xdg_data=xdg_data,
            xdg_state=xdg_state,
            xdg_cache=xdg_cache,
            workdir=workdir,
        )

    def env(
        self,
        extra: Mapping[str, str] | None = None,
        *,
        strip_tdl: bool = True,
    ) -> dict[str, str]:
        env = os.environ.copy()
        if strip_tdl:
            for k in list(env.keys()):
                if k.startswith("TDL_"):
                    del env[k]
        env.update(
            {
                "HOME": str(self.home),
                "XDG_CONFIG_HOME": str(self.xdg_config),
                "XDG_DATA_HOME": str(self.xdg_data),
                "XDG_STATE_HOME": str(self.xdg_state),
                "XDG_CACHE_HOME": str(self.xdg_cache),
                "NO_COLOR": "1",
                "TERM": "xterm-256color",
                "LC_ALL": "C.UTF-8",
                "LANG": "C.UTF-8",
            }
        )
        if extra:
            env.update(extra)
        return env


@pytest.fixture
def sandbox(tmp_path: Path) -> Sandbox:
    return Sandbox.create(tmp_path)


@pytest.fixture(scope="session")
def tdl_target() -> str:
    target = os.environ.get("TDL_E2E_TARGET", "rust").strip().lower()
    if target not in ("rust", "go"):
        pytest.fail(f"Invalid TDL_E2E_TARGET={target!r}; expected 'rust' or 'go'")
    return target


@pytest.fixture(scope="session")
def tdl_go_bin(tmp_path_factory: pytest.TempPathFactory) -> Path:
    explicit = os.environ.get("TDL_GO_BIN")
    if explicit:
        p = Path(explicit).expanduser().resolve()
        if not (p.is_file() and os.access(p, os.X_OK)):
            pytest.fail(f"TDL_GO_BIN={explicit!r} does not exist or is not executable")
        return p

    go_exe = shutil.which("go")
    if not go_exe:
        pytest.fail(
            "TDL_GO_BIN is not set and 'go' was not found in PATH to build the Go baseline binary"
        )

    out_dir = tmp_path_factory.mktemp("tdl_go_bin")
    bin_name = "tdl-go.exe" if os.name == "nt" else "tdl-go"
    out_path = out_dir / bin_name
    proc = subprocess.run(
        [go_exe, "build", "-o", str(out_path), "."],
        cwd=str(REPO_ROOT),
        capture_output=True,
        text=True,
        timeout=180,
        check=False,
    )
    if proc.returncode != 0:
        pytest.fail(
            f"Failed to build Go baseline binary (`go build -o {out_path} .`):\n"
            f"stdout:\n{proc.stdout}\nstderr:\n{proc.stderr}"
        )
    return out_path


@pytest.fixture(scope="session")
def tdl_bin(
    tdl_target: str, request: pytest.FixtureRequest
) -> Path:
    if tdl_target == "go":
        return request.getfixturevalue("tdl_go_bin")

    explicit = os.environ.get("TDL_BIN")
    if explicit:
        p = Path(explicit).expanduser().resolve()
        if not (p.is_file() and os.access(p, os.X_OK)):
            pytest.fail(f"TDL_BIN={explicit!r} does not exist or is not executable")
        return p

    exe_name = "tdl.exe" if os.name == "nt" else "tdl"
    candidates = [
        REPO_ROOT / "target" / "debug" / exe_name,
        REPO_ROOT / "target" / "release" / exe_name,
    ]
    for cand in candidates:
        if cand.is_file() and os.access(cand, os.X_OK):
            return cand

    pytest.fail(
        "TDL_BIN is not set and no Rust binary was found at "
        f"{candidates[0]} or {candidates[1]}. "
        "Build the Rust binary (`cargo build`) or set TDL_BIN=/path/to/tdl."
    )


@pytest.fixture
def runner(tdl_bin: Path, sandbox: Sandbox) -> Iterator[TdlRunner]:
    r = TdlRunner(tdl_bin, sandbox)
    try:
        yield r
    finally:
        r.cleanup()


@pytest.fixture
def go_runner(tdl_go_bin: Path, sandbox: Sandbox) -> Iterator[TdlRunner]:
    r = TdlRunner(tdl_go_bin, sandbox)
    try:
        yield r
    finally:
        r.cleanup()


def pytest_configure(config: pytest.Config) -> None:
    config.stash[_BLOCKED_LIVE_KEY] = []


def pytest_runtest_setup(item: pytest.Item) -> None:
    if "live_telegram" in item.keywords:
        live_enabled = os.environ.get("TDL_LIVE_TESTS") == "1"
        has_creds = bool(os.environ.get("TDL_API_ID")) and bool(
            os.environ.get("TDL_API_HASH")
        )
        if not (live_enabled and has_creds):
            blocked = item.config.stash.get(_BLOCKED_LIVE_KEY, None)
            if blocked is not None:
                blocked.append(item.nodeid)
            pytest.skip(
                "Not Run / Blocked: set TDL_LIVE_TESTS=1, TDL_API_ID, and "
                "TDL_API_HASH to run live Telegram tests"
            )


def pytest_terminal_summary(
    terminalreporter: pytest.TerminalReporter,
    exitstatus: int,
    config: pytest.Config,
) -> None:
    blocked = config.stash.get(_BLOCKED_LIVE_KEY, [])
    if blocked:
        terminalreporter.write_sep(
            "-",
            f"LIVE_TELEGRAM: Not Run / Blocked ({len(blocked)} test(s))",
        )
