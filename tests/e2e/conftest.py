from __future__ import annotations

import contextlib
import locale
import os
import sys
from collections.abc import Iterator, Mapping
from dataclasses import dataclass
from pathlib import Path

import pytest
from harness.cli import TdlRunner
from harness.mock_dc_client import MultiDcMockCluster, shutdown_mock_dc_pool

E2E_ROOT = Path(__file__).resolve().parent
REPO_ROOT = E2E_ROOT.parent.parent

_BLOCKED_LIVE_KEY = pytest.StashKey[list[str]]()


def _detect_utf8_locale() -> str:
    prev = locale.setlocale(locale.LC_CTYPE)
    try:
        for candidate in ("C.UTF-8", "en_US.UTF-8", "UTF-8"):
            try:
                locale.setlocale(locale.LC_CTYPE, candidate)
            except locale.Error:
                continue
            return candidate
    finally:
        with contextlib.suppress(locale.Error):
            locale.setlocale(locale.LC_CTYPE, prev)
    return "en_US.UTF-8" if sys.platform == "darwin" else "C.UTF-8"


UTF8_LOCALE = _detect_utf8_locale()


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
                if k.startswith(("TDLN_", "TDL_")):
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
                "LC_ALL": UTF8_LOCALE,
                "LANG": UTF8_LOCALE,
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
    target = os.environ.get("TDLN_E2E_TARGET", "rust").strip().lower()
    if target != "rust":
        pytest.fail(f"Invalid TDLN_E2E_TARGET={target!r}; expected 'rust'")
    return target


@pytest.fixture(scope="session")
def tdl_bin(tdl_target: str) -> Path:
    del tdl_target
    explicit = os.environ.get("TDLN_BIN")
    if explicit:
        p = Path(explicit).expanduser().resolve()
        if not (p.is_file() and os.access(p, os.X_OK)):
            pytest.fail(f"TDLN_BIN={explicit!r} does not exist or is not executable")
        return p

    exe_name = "tdln.exe" if os.name == "nt" else "tdln"
    candidates = [
        REPO_ROOT / "target" / "debug" / exe_name,
        REPO_ROOT / "target" / "release" / exe_name,
    ]
    for cand in candidates:
        if cand.is_file() and os.access(cand, os.X_OK):
            return cand

    pytest.fail(
        "TDLN_BIN is not set and no Rust binary was found at "
        f"{candidates[0]} or {candidates[1]}. "
        "Build the Rust binary (`cargo build --bin tdln`) or set TDLN_BIN=/path/to/tdln."
    )


@pytest.fixture(scope="session")
def tdl_mock_dc_bin(tdl_target: str) -> Path:
    del tdl_target
    explicit = os.environ.get("TDLN_MOCK_DC_BIN") or os.environ.get("TDL_MOCK_DC_BIN")
    if explicit:
        p = Path(explicit).expanduser().resolve()
        if not (p.is_file() and os.access(p, os.X_OK)):
            pytest.fail(
                f"TDL_MOCK_DC_BIN={explicit!r} does not exist or is not executable"
            )
        return p

    exe_name = "tdl-mock-dc.exe" if os.name == "nt" else "tdl-mock-dc"
    candidates = [
        REPO_ROOT / "target" / "debug" / exe_name,
        REPO_ROOT / "target" / "release" / exe_name,
    ]
    for cand in candidates:
        if cand.is_file() and os.access(cand, os.X_OK):
            return cand

    pytest.fail(
        "TDL_MOCK_DC_BIN is not set and no binary was found at "
        f"{candidates[0]} or {candidates[1]}. "
        "Build it (`cargo build --bin tdl-mock-dc`) or set TDL_MOCK_DC_BIN=/path/to/tdl-mock-dc."
    )


@pytest.fixture
def runner(tdl_bin: Path, sandbox: Sandbox) -> Iterator[TdlRunner]:
    r = TdlRunner(tdl_bin, sandbox)
    try:
        yield r
    finally:
        r.cleanup()


@pytest.fixture
def cluster() -> Iterator[MultiDcMockCluster]:
    with MultiDcMockCluster() as c:
        yield c


def pytest_configure(config: pytest.Config) -> None:
    config.stash[_BLOCKED_LIVE_KEY] = []


def pytest_sessionfinish(session: pytest.Session, exitstatus: int) -> None:
    del session, exitstatus
    shutdown_mock_dc_pool()


def pytest_runtest_setup(item: pytest.Item) -> None:
    if "live_telegram" in item.keywords:
        live_enabled = os.environ.get("TDLN_LIVE_TESTS") == "1"
        has_creds = bool(os.environ.get("TDLN_API_ID")) and bool(
            os.environ.get("TDLN_API_HASH")
        )
        if not (live_enabled and has_creds):
            blocked = item.config.stash.get(_BLOCKED_LIVE_KEY, None)
            if blocked is not None:
                blocked.append(item.nodeid)
            pytest.skip(
                "Not Run / Blocked: set TDLN_LIVE_TESTS=1, TDLN_API_ID, and "
                "TDLN_API_HASH to run live Telegram tests"
            )


def pytest_terminal_summary(
    terminalreporter: pytest.TerminalReporter,
    exitstatus: int,
    config: pytest.Config,
) -> None:
    del exitstatus
    blocked = config.stash.get(_BLOCKED_LIVE_KEY, [])
    if blocked:
        terminalreporter.write_sep(
            "-",
            f"LIVE_TELEGRAM: Not Run / Blocked ({len(blocked)} test(s))",
        )
