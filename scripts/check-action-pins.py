#!/usr/bin/env python3
"""Check remote GitHub Actions and reusable workflow references in this checkout."""

from __future__ import annotations

import json
import re
import subprocess
import sys
from pathlib import Path

try:
    import yaml
except ModuleNotFoundError:
    yaml = None


def load_workflow(path: Path) -> dict:
    if yaml is not None:
        return yaml.safe_load(path.read_text(encoding="utf-8")) or {}
    # The existing release workflow checks already require yq.
    raw = subprocess.check_output(["yq", "-o=json", ".", str(path)], text=True)
    return json.loads(raw) or {}


def references(workflow: dict):
    for name, job in (workflow.get("jobs") or {}).items():
        if not isinstance(job, dict):
            continue
        if "uses" in job:
            yield f"jobs.{name}.uses", job["uses"]
        for index, step in enumerate(job.get("steps") or []):
            if isinstance(step, dict) and "uses" in step:
                yield f"jobs.{name}.steps[{index}].uses", step["uses"]


def main() -> None:
    directory = Path(".github/workflows")
    paths = sorted(
        p for p in directory.iterdir() if p.is_file() and p.suffix in {".yml", ".yaml"}
    )
    if not paths:
        sys.exit(f"No workflow files found in {directory}")

    errors = []
    for path in paths:
        for location, ref in references(load_workflow(path)):
            if not isinstance(ref, str):
                errors.append(f"{path}: {location}: non-string uses value: {ref!r}")
                continue
            ref = ref.strip()
            # Local actions and container images are not remote Git references.
            if ref.startswith(("./", "docker://")):
                continue
            action, _, target = ref.rpartition("@")
            if not action or not re.fullmatch(r"[0-9a-f]{40}", target):
                errors.append(f"{path}: {location}: expected @<40-hex-sha> in {ref}")

    if errors:
        print("Unpinned GitHub Actions references detected:", file=sys.stderr)
        sys.exit("\n".join(errors))


if __name__ == "__main__":
    main()
