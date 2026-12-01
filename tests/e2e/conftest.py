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

# Host variables that change what tdln (or a crate it uses) does: proxy discovery,
# colour and terminal-size detection, log filtering, and GitHub API auth for `update`.
# A test that needs one passes it explicitly.
_HOST_ENV_STRIPPED = frozenset(
    {
        "ALL_PROXY",
        "all_proxy",
        "HTTPS_PROXY",
        "https_proxy",
        "HTTP_PROXY",
        "http_proxy",
        "NO_PROXY",
        "no_proxy",
        "CI",
        "CLICOLOR",
        "CLICOLOR_FORCE",
        "COLORFGBG",
        "COLORTERM",
        "FORCE_COLOR",
        "COLUMNS",
        "LINES",
        "RUST_LOG",
        "GITHUB_TOKEN",
    }
)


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
        hermetic: bool = True,
    ) -> dict[str, str]:
        """Return the environment for a `tdln` run inside this sandbox.

        A hermetic environment (the default) drops every `TDLN_*`/`TDL_*` and host
        variable that changes tdln's behaviour, keeps secrets in the encrypted file
        vault instead of the OS keychain (`TDLN_DISABLE_KEYRING=1`), and turns off
        system proxy discovery, so a run behaves the same on a developer machine as
        on headless CI. A test that exercises the OS keyring or proxy discovery
        overrides those two variables in `extra`. Live tests pass `hermetic=False`
        to keep the host's account, keyring and proxy settings.
        """
        env = os.environ.copy()
        if hermetic:
            for k in list(env.keys()):
                if k.startswith(("TDLN_", "TDL_")) or k in _HOST_ENV_STRIPPED:
                    del env[k]
            env["TDLN_DISABLE_KEYRING"] = "1"
            env["TDLN_NO_SYSTEM_PROXY"] = "1"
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


# ELF, Mach-O (thin and universal, both byte orders) and PE executables.
_NATIVE_EXECUTABLE_MAGIC = (
    b"\x7fELF",
    b"\xfe\xed\xfa\xce",
    b"\xfe\xed\xfa\xcf",
    b"\xce\xfa\xed\xfe",
    b"\xcf\xfa\xed\xfe",
    b"\xca\xfe\xba\xbe",
    b"\xbe\xba\xfe\xca",
    b"MZ",
)


def _resolve_rust_binary(
    env_vars: tuple[str, ...],
    bin_name: str,
) -> Path:
    for var in env_vars:
        explicit = os.environ.get(var)
        if explicit:
            p = Path(explicit).expanduser().resolve()
            if not (p.is_file() and os.access(p, os.X_OK)):
                pytest.fail(f"{var}={explicit!r} does not exist or is not executable")
            # Self-update tests copy the binary under test and let `tdln update`
            # overwrite the copy; a wrapper script would point them at the build output.
            with p.open("rb") as fh:
                head = fh.read(4)
            if not head.startswith(_NATIVE_EXECUTABLE_MAGIC):
                pytest.fail(
                    f"{var}={explicit!r} is not a compiled executable (starts with {head!r}); "
                    f"point it at the {bin_name} binary itself, not a wrapper script"
                )
            return p

    exe_name = f"{bin_name}.exe" if os.name == "nt" else bin_name
    candidates = [
        REPO_ROOT / "target" / "debug" / exe_name,
        REPO_ROOT / "target" / "release" / exe_name,
    ]
    for cand in candidates:
        if cand.is_file() and os.access(cand, os.X_OK):
            return cand

    primary_env = env_vars[-1]
    pytest.fail(
        f"{primary_env} is not set and no binary was found at "
        f"{candidates[0]} or {candidates[1]}. "
        f"Build it (`cargo build --bin {bin_name}`) or set {primary_env}=/path/to/{bin_name}."
    )


@pytest.fixture(scope="session")
def tdl_bin(tdl_target: str) -> Path:
    del tdl_target
    return _resolve_rust_binary(("TDLN_BIN",), "tdln")


@pytest.fixture(scope="session")
def tdl_mock_dc_bin(tdl_target: str) -> Path:
    del tdl_target
    return _resolve_rust_binary(("TDLN_MOCK_DC_BIN", "TDL_MOCK_DC_BIN"), "tdl-mock-dc")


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


@pytest.hookimpl
def pytest_configure(config: pytest.Config) -> None:
    config.stash[_BLOCKED_LIVE_KEY] = []


@pytest.hookimpl
def pytest_sessionfinish(session: pytest.Session, exitstatus: int) -> None:
    del session, exitstatus
    shutdown_mock_dc_pool()


@pytest.hookimpl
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


@pytest.hookimpl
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
