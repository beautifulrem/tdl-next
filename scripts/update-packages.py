#!/usr/bin/env python3
"""Point the Homebrew, Scoop and winget manifests at a published release."""

import re
import sys
from pathlib import Path

REPO_ROOT = Path(__file__).resolve().parent.parent
MANIFESTS = [
    REPO_ROOT / "Formula/tdln.rb",
    REPO_ROOT / "bucket/tdln.json",
    *sorted((REPO_ROOT / "packaging/winget").glob("*.yaml")),
]
VERSION_FIELD = re.compile(
    r'((?:"version": "|^PackageVersion: ))\d+\.\d+\.\d+', re.MULTILINE
)
# In all three formats the checksum is the first one after the download link.
DOWNLOAD = re.compile(
    r"(/releases/download/v)\d+\.\d+\.\d+/(tdln_\w+\.(?:tar\.gz|zip))(.*?)\b[0-9a-f]{64}\b",
    re.DOTALL,
)


def main(tag: str, checksums: Path) -> None:
    if not re.fullmatch(r"v\d+\.\d+\.\d+", tag):
        sys.exit(f"expected a stable release tag such as v1.2.3, got {tag!r}")
    lines = checksums.read_text(encoding="utf-8").splitlines()
    hashes = {name: digest for digest, name in (line.split() for line in lines)}
    used = set()

    def download(match: re.Match[str]) -> str:
        prefix, name, between = match.groups()
        used.add(name)
        return f"{prefix}{tag[1:]}/{name}{between}{hashes[name]}"

    for path in MANIFESTS:
        text = VERSION_FIELD.sub(rf"\g<1>{tag[1:]}", path.read_text(encoding="utf-8"))
        path.write_text(DOWNLOAD.sub(download, text), encoding="utf-8")
    if used != hashes.keys():
        sys.exit(f"no manifest uses {sorted(hashes.keys() - used)}")


if __name__ == "__main__":
    if len(sys.argv) != 3:
        sys.exit("usage: update-packages.py TAG CHECKSUMS_FILE")
    main(sys.argv[1], Path(sys.argv[2]))
