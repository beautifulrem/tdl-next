#!/usr/bin/env bash
# One-time npm trusted-publishing bootstrap for tdl-next (run by a package owner).
#
# npm only lets you attach a trusted publisher to a package that already exists, and
# `npm trust` needs an interactive login with 2FA. This script therefore:
#   1. publishes any staged package from ./npm_stage that is not on the registry yet;
#   2. trusts .github/workflows/npm-publish.yml in beautifulrem/tdl-next for every package.
# Already-published versions and already-trusted packages are skipped, so it is safe to
# re-run. Stage packages first, e.g.:
#   gh release download v0.1.0 --dir dist --pattern 'tdln_*'
#   python3 scripts/stage-npm.py --version v0.1.0 --artifacts-dir dist --out-dir npm_stage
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

if ! user="$(npm whoami 2>/dev/null)"; then
  echo "Not logged in to npm. Run 'npm login' first (an account with 2FA enabled)." >&2
  exit 1
fi
echo "npm user: $user"

echo "== 1/2 First publish of packages missing from the registry"
for pkg in "${PACKAGES[@]}"; do
  dir="$STAGE_DIR/$pkg"
  if view_out="$(npm view "$pkg" name 2>&1)"; then
    echo "$pkg already exists on npm; skipping publish."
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
  # A first publish always becomes `latest`. npm >= 11 refuses pre-release versions
  # without an explicit --tag, so pass it explicitly.
  echo "Publishing $pkg (dist-tag: latest)..."
  npm publish "$dir" --access public --tag latest
done

echo "== 2/2 Trust $REPO / $WORKFLOW as the publisher"
for pkg in "${PACKAGES[@]}"; do
  trust_out="$(npm trust list "$pkg" 2>/dev/null || true)"
  if grep -Fq -- "$WORKFLOW" <<< "$trust_out"; then
    echo "$pkg already trusts $WORKFLOW; skipping."
    continue
  fi
  npm trust github "$pkg" --file "$WORKFLOW" --repository "$REPO" --allow-publish --yes
done

echo "Done. Verify with: npm view tdl-next dist-tags"
