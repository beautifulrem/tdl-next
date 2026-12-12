#!/usr/bin/env bash
# One-time npm trusted-publishing bootstrap for tdl-next (requires npm and jq).
#
# npm only lets you attach a trusted publisher to a package that already exists, and
# `npm trust` needs an interactive login with 2FA. This script therefore:
#   1. publishes any staged package from ./npm_stage that is not on the registry yet;
#   2. trusts .github/workflows/npm-publish.yml in beautifulrem/tdl-next for every package.
# Already-published versions and already-trusted packages are skipped, so it is safe to
# re-run. Stage packages from a checkout of the matching release tag first, e.g.:
#   gh release download v0.1.6 --dir dist --pattern 'tdln_*'
#   python3 scripts/stage-npm.py --version v0.1.6 --artifacts-dir dist --out-dir npm_stage
#
# NOTE: a new trusted-publisher config expires unless a publish through it succeeds
# within 2 days, so publish the next release via CI soon after running step 2.
set -euo pipefail

REPO="beautifulrem/tdl-next"
WORKFLOW="npm-publish.yml"
STAGE_DIR="${STAGE_DIR:-npm_stage}"
[[ "$STAGE_DIR" = /* ]] || STAGE_DIR="$PWD/$STAGE_DIR"

# Platform packages first so the launcher's optionalDependencies resolve on install.
PACKAGES=(
  tdl-next-darwin-arm64
  tdl-next-darwin-x64
  tdl-next-linux-x64-gnu
  tdl-next-linux-arm64-gnu
  tdl-next-windows-x64
  tdl-next
)

npm_ver="$(npm --version)"
if ! printf '11.15.0\n%s\n' "$npm_ver" | sort -V -C; then
  echo "npm >= 11.15.0 is required for 'npm trust' (found $npm_ver)." >&2
  exit 1
fi
if ! command -v jq >/dev/null; then
  echo "jq is required to validate the staged packages." >&2
  exit 1
fi

if ! user="$(npm whoami 2>/dev/null)"; then
  echo "Not logged in to npm. Run 'npm login' first (an account with 2FA enabled)." >&2
  exit 1
fi
echo "npm user: $user"

# npm prints one JSON object per configured publisher, or nothing for a new one.
publisher_status() {
  npm trust list "$1" --json | jq -sr --arg repo "$REPO" --arg file "$WORKFLOW" '
    flatten |
    if length == 0 then "missing"
    elif any(.type == "github" and .repository == $repo and .file == $file
             and (.environment // "") == ""
             and (.permissions | arrays | index("createPackage") != null))
    then "configured"
    else "conflict"
    end'
}

echo "== Check staged packages and existing publishers"
missing=()
unconfigured=()
version=""
for pkg in "${PACKAGES[@]}"; do
  dir="$STAGE_DIR/$pkg"
  if view_out="$(npm view "$pkg" name 2>&1)"; then
    echo "$pkg already exists on npm; skipping publish."
    publisher="$(publisher_status "$pkg")"
    case "$publisher" in
      configured) echo "$pkg already trusts $REPO / $WORKFLOW." ;;
      missing) unconfigured+=("$pkg") ;;
      *)
        echo "Check the existing publisher with npm trust list $pkg before retrying." >&2
        exit 1
        ;;
    esac
    continue
  elif ! grep -Fq "E404" <<< "$view_out"; then
    echo "Failed to query npm registry for $pkg:" >&2
    printf '%s\n' "$view_out" >&2
    exit 1
  fi
  if [[ ! -f "$dir/package.json" ]]; then
    echo "$dir/package.json not found; stage packages first (see header)." >&2
    exit 1
  fi
  if ! staged="$(jq -er --arg pkg "$pkg" 'select(.name == $pkg) | .version | strings' "$dir/package.json")" ||
    [[ ! "$staged" =~ ^(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)$ ]]; then
    echo "Expected a stable version of $pkg in $dir/package.json." >&2
    exit 1
  fi
  if [[ -n "$version" && "$version" != "$staged" ]]; then
    echo "All packages being published must use the same version." >&2
    exit 1
  fi
  version="$staged"
  missing+=("$pkg")
  unconfigured+=("$pkg")
done

echo "== 1/2 First publish of packages missing from the registry"
if (( ${#missing[@]} )); then
  for pkg in "${missing[@]}"; do
    echo "Publishing $pkg@$version..."
    npm publish "$STAGE_DIR/$pkg" --access public
  done
fi

echo "== 2/2 Trust $REPO / $WORKFLOW as the publisher"
if (( ${#unconfigured[@]} )); then
  for pkg in "${unconfigured[@]}"; do
    npm trust github "$pkg" --file "$WORKFLOW" --repository "$REPO" --allow-publish --yes
  done
fi

echo "Done. Verify with: npm view tdl-next dist-tags"
