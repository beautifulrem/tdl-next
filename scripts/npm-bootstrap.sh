#!/usr/bin/env bash
# One-time npm trusted-publishing bootstrap for tdl-next (run by a package owner).
#
# npm only lets you attach a trusted publisher to a package that already exists, and
# `npm trust` needs an interactive login with 2FA. This script therefore:
#   1. publishes any staged package from ./npm_stage that is not on the registry yet;
#   2. trusts .github/workflows/npm-publish.yml in beautifulrem/tdl-next for every package.
# Already-published versions and already-trusted packages are skipped, so it is safe to
# re-run. Stage packages first, e.g.:
#   gh release download v0.1.0-rc.1 --dir dist --pattern 'tdl_*'
#   python3 scripts/stage-npm.py --version v0.1.0-rc.1 --artifacts-dir dist --out-dir npm_stage
#
# NOTE: a new trusted-publisher config expires unless a publish through it succeeds
# within 2 days, so publish the next release via CI soon after running step 2.
set -euo pipefail

REPO="beautifulrem/tdl-next"
WORKFLOW="npm-publish.yml"
STAGE_DIR="${STAGE_DIR:-npm_stage}"
# Platform packages first so the launcher's optionalDependencies resolve on install.
PACKAGES=(
  tdl-next-darwin-arm64
  tdl-next-darwin-x64
  tdl-next-linux-x64-gnu
  tdl-next-linux-arm64-gnu
  tdl-next-win32-x64-msvc
  tdl-next
)

npm_ver="$(npm --version)"
if ! printf '11.15.0\n%s\n' "$npm_ver" | sort -V -C; then
  echo "npm >= 11.15.0 is required for 'npm trust' (found $npm_ver)." >&2
  exit 1
fi

if ! user="$(npm whoami 2>/dev/null)"; then
  echo "Not logged in to npm. Run 'npm login' first (an account with 2FA enabled)." >&2
  exit 1
fi
echo "npm user: $user"

echo "== 1/2 First publish of packages missing from the registry"
for pkg in "${PACKAGES[@]}"; do
  dir="$STAGE_DIR/$pkg"
  if npm view "$pkg" name >/dev/null 2>&1; then
    echo "$pkg already exists on npm; skipping publish."
    continue
  fi
  if [[ ! -f "$dir/package.json" ]]; then
    echo "$dir/package.json not found; stage packages first (see header)." >&2
    exit 1
  fi
  # A first publish always becomes `latest`. npm >= 11 refuses pre-release versions
  # without an explicit --tag, so pass it explicitly.
  echo "Publishing $pkg $(node -p "require('./$dir/package.json').version") (dist-tag: latest)..."
  npm publish "./$dir" --access public --tag latest
done

echo "== 2/2 Trust $REPO / $WORKFLOW as the publisher"
for pkg in "${PACKAGES[@]}"; do
  if npm trust list "$pkg" 2>/dev/null | grep -q "$WORKFLOW"; then
    echo "$pkg already trusts $WORKFLOW; skipping."
    continue
  fi
  npm trust github "$pkg" --file "$WORKFLOW" --repository "$REPO" --allow-publish --yes
done

echo "Done. Verify with: npm view tdl-next dist-tags"
