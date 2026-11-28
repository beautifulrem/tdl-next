"""Print the npm dist-tag for a pre-release, given `npm view tdl-next versions --json`.

Reads the JSON from $VERSIONS_JSON. Prints `latest` when the package does not exist yet
or has no stable (non-pre-release) version, `next` otherwise. Exits non-zero on any
other registry error so the workflow never guesses.
"""

import json
import os
import sys

raw = os.environ.get("VERSIONS_JSON", "").strip()
if not raw:
    sys.exit("npm view returned no output")
try:
    data = json.loads(raw)
except json.JSONDecodeError as exc:
    sys.exit(f"unparseable npm view output: {exc}")

if isinstance(data, dict):
    code = (data.get("error") or {}).get("code")
    if code == "E404":
        print("latest")
        sys.exit(0)
    sys.exit(f"npm view failed: {data}")

versions = [data] if isinstance(data, str) else data
print("next" if any("-" not in v for v in versions) else "latest")
