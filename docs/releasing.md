# Releasing & Package Distribution

`tdl-next` uses Semantic Versioning (`vMAJOR.MINOR.PATCH` for stable releases and `vMAJOR.MINOR.PATCH-rc.N` / `-beta.N` / `-alpha.N` for pre-releases) driven by [`.github/workflows/release.yml`](../.github/workflows/release.yml).

---

## 1. Pre-Releases vs Stable Releases

Pushing any `v*` tag triggers automated multi-platform builds and publishing:

| Tag Pattern | Example | GitHub Release Mode | Docker Tags (`ghcr.io/beautifulrem/tdl-next`) | npm Dist-Tag | `tdl update` Default Behavior |
|---|---|---|---|---|---|
| `vX.Y.Z-alpha.N`, `-beta.N`, `-rc.N` | `v0.1.0-rc.1` | **Pre-release** (`prerelease: true`) | `:v0.1.0-rc.1` | `next` (`npm i -g tdl-next@next`); `latest` while no stable release exists | Opt-in via `tdl update -v v0.1.0-rc.1`; used automatically only while no stable release exists |
| `vX.Y.Z` | `v0.1.0` | **Latest Release** (`prerelease: false`) | `:v0.1.0`, `:latest` | `latest` (`npm i -g tdl-next`) | Picked up automatically by `tdl update` |

### Cutting a Release or Pre-Release

1. Update `version` in `[workspace.package]` and workspace crate entries in `Cargo.toml` (and `Cargo.lock` via `cargo check`), plus `CHANGELOG.md`.
2. Verify local gates (`cargo test --workspace --locked`, `cargo clippy --workspace --all-targets -- -D warnings`, `python3 scripts/stage-npm.py --self-test`).
3. Commit to `main`, create an annotated tag, and push:
   ```sh
   git tag -a v0.1.0-rc.1 -m "Release v0.1.0-rc.1"
   git push origin v0.1.0-rc.1
   ```

---

## 2. Release Artifacts & SLSA Provenance

`release.yml` builds five native release archives (`--release --locked` with thin LTO and stripped symbols):

- `tdl_MacOS_arm64.tar.gz` (`aarch64-apple-darwin`)
- `tdl_MacOS_64bit.tar.gz` (`x86_64-apple-darwin`)
- `tdl_Linux_64bit.tar.gz` (`x86_64-unknown-linux-gnu`)
- `tdl_Linux_arm64.tar.gz` (`aarch64-unknown-linux-gnu`)
- `tdl_Windows_64bit.zip` (`x86_64-pc-windows-msvc`)
- `tdl_checksums.txt` (SHA-256 digests)

All archives and `tdl_checksums.txt` are attested with GitHub SLSA Build Provenance via `actions/attest-build-provenance@v2`.

---

## 3. Container Images (GHCR)

On every `v*` tag push, `release.yml` builds multi-architecture (`linux/amd64`, `linux/arm64`) images from the root [`Dockerfile`](../Dockerfile) using `GITHUB_TOKEN` and pushes them to `ghcr.io/beautifulrem/tdl-next`. No external secrets are required for GHCR publishing.

---

## 4. npm Multi-Platform Distribution (`npm/`)

`tdl-next` uses the platform-specific `optionalDependencies` architecture (the same zero-compile pattern used by `esbuild` and `@biomejs/biome`):

| npm Package | `os` | `cpu` | `libc` | Bundled Binary |
|---|---|---|---|---|
| `tdl-next` *(root launcher)* | any | any | — | `bin/tdl.js` (`tdl` & `tdl-next` shims) |
| `tdl-next-darwin-arm64` | `darwin` | `arm64` | — | `bin/tdl` |
| `tdl-next-darwin-x64` | `darwin` | `x64` | — | `bin/tdl` |
| `tdl-next-linux-x64-gnu` | `linux` | `x64` | `glibc` | `bin/tdl` |
| `tdl-next-linux-arm64-gnu` | `linux` | `arm64` | `glibc` | `bin/tdl` |
| `tdl-next-win32-x64-msvc` | `win32` | `x64` | — | `bin/tdl.exe` |

### Automated npm Publishing (Trusted Publishing, no tokens)

npm publishing lives in [`.github/workflows/npm-publish.yml`](../.github/workflows/npm-publish.yml) and authenticates with [npm trusted publishing](https://docs.npmjs.com/trusted-publishers) (GitHub OIDC). No npm token is stored in the repository. For a given tag it builds the 6 packages from the **assets of the existing GitHub Release**:

1. Downloads `tdl_*` from the release and verifies them against `tdl_checksums.txt`.
2. Runs `scripts/stage-npm.py` to stage all 6 packages with the release's exact SemVer version, then smoke-tests the launcher with the `linux-x64-gnu` binary.
3. Publishes the 5 platform packages first, then `tdl-next`, with `--access public`. Trusted publishing adds provenance attestations automatically.
4. Skips any `package@version` already on the registry, so re-runs are safe, then checks that all 6 are visible.

**Dist-tags:** stable releases get `latest`. Pre-releases get `next`, except while no stable version exists on npm: then they take `latest`, so `npm i -g tdl-next` installs the newest build. This mirrors the installer / `tdl update` fallback.

**Triggers:** after each `v*` tag release, `release.yml` *dispatches* `npm-publish.yml` (rather than calling it with `workflow_call`), so `npm-publish.yml` is always the top-level workflow that npm validates. It can also be run by hand to backfill or retry a release:

```sh
gh workflow run npm-publish.yml -f tag=v0.1.0-rc.1
gh workflow run npm-publish.yml -f tag=v0.1.0-rc.1 -f dry_run=true   # stage + npm publish --dry-run only
```

#### One-time bootstrap (package owner, local machine)

npm only allows a trusted publisher on packages that already exist, and `npm trust` requires an interactive login on a 2FA-enabled account. Do this once, and again for any newly added platform package:

```sh
npm login
gh release download v0.1.0-rc.1 --dir dist --pattern 'tdl_*'
python3 scripts/stage-npm.py --version v0.1.0-rc.1 --artifacts-dir dist --out-dir npm_stage
scripts/npm-bootstrap.sh
```

[`scripts/npm-bootstrap.sh`](../scripts/npm-bootstrap.sh) needs npm `>= 11.15.0`. It first-publishes any missing package, then runs `npm trust github <pkg> --file npm-publish.yml --repository beautifulrem/tdl-next --allow-publish` for each one. It is idempotent.

> A new trusted-publisher config **expires unless a publish through it succeeds within 2 days**, so ship the next release through CI soon after bootstrapping. The CI `npm` CLI also needs `>= 11.5.1` (the workflow installs npm 11), and each package's `repository.url` must match `https://github.com/beautifulrem/tdl-next`.


