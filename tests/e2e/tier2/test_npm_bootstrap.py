"""Exercise the owner bootstrap with only a local registry stub on PATH."""

import json
import shutil
import subprocess
from pathlib import Path

import pytest

pytestmark = pytest.mark.tier2
SCRIPT = Path(__file__).resolve().parents[3] / "scripts" / "npm-bootstrap.sh"


def bootstrap(
    tmp_path: Path, name: str, version: str, trust: str = "configured"
) -> tuple[int, list[str]]:
    tools = tmp_path / "bin"
    tools.mkdir()
    for tool in ("jq", "sort", "grep"):
        binary = shutil.which(tool)
        if not binary:
            pytest.skip(f"npm bootstrap needs {tool}")
        (tools / tool).symlink_to(binary)
    npm = tools / "npm"
    npm.write_text(
        """#!/bin/bash
case "$1" in
  --version) echo 11.21.3 ;;
  whoami) echo owner ;;
  view)
    if [[ "$2" == tdl-next && "$TRUST" == configured ]]; then echo E404 >&2; exit 1; fi
    echo "$2" ;;
  publish) echo "publish $2" >> changes ;;
  trust)
    if [[ "$2" == list ]]; then
      case "$TRUST" in
        offline) exit 1 ;;
        malformed) echo invalid; exit 0 ;;
        mismatched)
          echo '{"type":"github","repository":"wrong/repo","file":"npm-publish.yml","permissions":["createPackage"]}'
          exit 0 ;;
        staging)
          echo '{"type":"github","repository":"beautifulrem/tdl-next","file":"npm-publish.yml","permissions":["createStagedPackage"]}'
          exit 0 ;;
      esac
      if [[ "$3" == tdl-next ]]; then exit 0; fi
      echo '{"type":"github","repository":"beautifulrem/tdl-next","file":"npm-publish.yml","permissions":["createPackage"]}'
    else
      echo "trust $3" >> changes
    fi ;;
  *) exit 10 ;;
esac
"""
    )
    npm.chmod(0o755)
    package = tmp_path / "stage" / "tdl-next"
    package.mkdir(parents=True)
    (package / "package.json").write_text(
        json.dumps({"name": name, "version": version})
    )
    changes = tmp_path / "changes"
    changes.touch()
    result = subprocess.run(
        ["/bin/bash", str(SCRIPT)],
        cwd=tmp_path,
        env={"PATH": str(tools), "STAGE_DIR": str(package.parent), "TRUST": trust},
        timeout=10,
        check=False,
    )
    return result.returncode, changes.read_text().splitlines()


@pytest.mark.parametrize(
    ("name", "version"),
    [("tdl-next", "1.2.0-rc.1"), ("other", "1.2.0"), ("tdl-next", "1.02.0")],
)
def test_invalid_first_publish_is_refused(tmp_path: Path, name: str, version: str):
    status, changes = bootstrap(tmp_path, name, version)
    assert status != 0
    assert changes == []


def test_first_publish_only_creates_missing_packages(tmp_path: Path):
    assert bootstrap(tmp_path, "tdl-next", "1.2.0") == (
        0,
        [f"publish {tmp_path}/stage/tdl-next", "trust tdl-next"],
    )


@pytest.mark.parametrize("trust", ["offline", "malformed", "mismatched", "staging"])
def test_unverified_publisher_prevents_changes(tmp_path: Path, trust: str):
    status, changes = bootstrap(tmp_path, "tdl-next", "1.2.0", trust)
    assert status != 0
    assert changes == []
