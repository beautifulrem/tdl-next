# Releasing

This page describes how tdl-next versions are cut and what the release automation publishes. It is for maintainers with push access to the repository. Owner access to the npm packages is only needed when adding a new package.

Two workflows do the work: [`release.yml`](../.github/workflows/release.yml) builds and publishes the binaries, the GitHub Release and the container image, and [`npm-publish.yml`](../.github/workflows/npm-publish.yml) publishes the npm packages.

## Contents

- [Versioning](#versioning)
- [Cutting a release](#cutting-a-release)
- [What the release workflow does](#what-the-release-workflow-does)
- [npm packages](#npm-packages)
- [Verifying a release](#verifying-a-release)

## Versioning

tdl-next follows [Semantic Versioning](https://semver.org/). The tag name decides how a release is published:

| Tag | Example | Kind |
|---|---|---|
| `vX.Y.Z` | `v0.1.0` | Stable release |
| `vX.Y.Z-rc.N`, `vX.Y.Z-beta.N`, `vX.Y.Z-alpha.N` | `v0.1.0-rc.2` | Pre-release |

Any tag with a `-` suffix after the version is treated as a pre-release. Each kind ends up in these places:

| Channel | Stable release | Pre-release |
|---|---|---|
| GitHub Release | Published and marked as latest | Published and flagged as a pre-release |
| GHCR (`ghcr.io/beautifulrem/tdl-next`) | `:vX.Y.Z` and `:latest` | `:vX.Y.Z-rc.N` only |
| npm dist-tag | `latest` | `next` |
| Install scripts and `tdl update` | Installed by default | Installed only when no stable release exists, or when requested by tag |

The install scripts and `tdl update` ask GitHub for the latest stable release, and fall back to the newest pre-release only when no stable release exists. To install a specific pre-release, pass its tag, for example `tdl update -v v0.1.0-rc.2`.

On npm, `latest` only ever points at a stable version:

```sh
npm install -g tdl-next        # newest stable release
npm install -g tdl-next@next   # newest pre-release
```

## Cutting a release

1. Bump the version in `Cargo.toml`: `version` under `[workspace.package]`, and the `version` of each internal crate under `[workspace.dependencies]` (`tdl-core`, `tdl-protocol`, `tdl-storage`, `tdl-engine`, `tdl-serve`, `tdl-tui`, `tdl-testkit`), plus `benches/rust_baseline/Cargo.toml` when updating benchmark crate versions.
2. Update `Cargo.lock`:

   ```sh
   cargo update -w
   ```

3. Add the release to [`CHANGELOG.md`](../CHANGELOG.md).
4. Run the local gates:

   ```sh
   cargo fmt --all -- --check
   cargo fmt --manifest-path benches/rust_baseline/Cargo.toml -- --check
   cargo clippy --workspace --all-targets -- -D warnings
   cargo clippy -p tdl-cli --no-default-features --all-targets -- -D warnings
   cargo clippy -p tdl-cli --no-default-features --features tui --all-targets -- -D warnings
   cargo clippy -p tdl-cli --no-default-features --features serve --all-targets -- -D warnings
   cargo clippy -p tdl-cli --all-features --all-targets -- -D warnings
   cargo clippy --manifest-path benches/rust_baseline/Cargo.toml --locked --target-dir target --all-targets -- -D warnings
   cargo test --workspace --locked
   python3 scripts/stage-npm.py --self-test
   ```

   [Testing](testing.md) lists the full set of checks, including the end-to-end suite.
5. Commit to `main`, push, and wait for CI to pass.
6. Create an annotated tag and push it:

   ```sh
   git tag -a v0.1.0 -m "Release v0.1.0"
   git push origin v0.1.0
   ```

7. When the workflows finish, check the results as described in [Verifying a release](#verifying-a-release).

## What the release workflow does

Pushing a `v*` tag runs `release.yml`, which:

1. Builds `tdl` with `cargo build --release --locked` for five targets, and packages each binary with `README.md`, `README_zh.md`, `LICENSE` and `NOTICE`.
2. Writes the SHA-256 digests of all archives to `tdl_checksums.txt` and checks them.
3. Attests build provenance for the archives and the checksum file with `actions/attest-build-provenance`.
4. Creates the GitHub Release with generated release notes and uploads the files. Pre-releases are flagged as such; stable releases are marked as the latest release.
5. Builds a multi-arch (`linux/amd64`, `linux/arm64`) image from [`scripts/Dockerfile.release`](../scripts/Dockerfile.release) using the Linux binaries from the release archives, and pushes it to GHCR. Stable releases also get `:latest`. The push uses `GITHUB_TOKEN`; no other secrets are needed.
6. Dispatches `npm-publish.yml` for the tag.

The release files are:

| File | Target |
|---|---|
| `tdl_MacOS_arm64.tar.gz` | `aarch64-apple-darwin` |
| `tdl_MacOS_64bit.tar.gz` | `x86_64-apple-darwin` |
| `tdl_Linux_64bit.tar.gz` | `x86_64-unknown-linux-gnu` |
| `tdl_Linux_arm64.tar.gz` | `aarch64-unknown-linux-gnu` |
| `tdl_Windows_64bit.zip` | `x86_64-pc-windows-msvc` |
| `tdl_checksums.txt` | SHA-256 digests of the archives |

`release.yml` can also be started by hand. A manual run is a dry run: it builds and checksums the archives and builds the container image, but it does not attest, create a GitHub Release, push to GHCR or publish to npm. Those steps only run for tag pushes.

## npm packages

On npm, tdl-next is a small launcher package plus one package per platform. The platform packages are optional dependencies of the launcher, so npm installs only the one that matches the user's OS and CPU.

| Package | `os` | `cpu` | `libc` | Contents |
|---|---|---|---|---|
| `tdl-next` | any | any | | `bin/tdl.js` launcher, installed as `tdl` and `tdl-next` |
| `tdl-next-darwin-arm64` | `darwin` | `arm64` | | `bin/tdl` |
| `tdl-next-darwin-x64` | `darwin` | `x64` | | `bin/tdl` |
| `tdl-next-linux-x64-gnu` | `linux` | `x64` | `glibc` | `bin/tdl` |
| `tdl-next-linux-arm64-gnu` | `linux` | `arm64` | `glibc` | `bin/tdl` |
| `tdl-next-windows-x64` | `win32` | `x64` | | `bin/tdl.exe` |

The Windows package used to be called `tdl-next-win32-x64-msvc`. It was renamed because npm's spam filter blocked that name.

The launcher template lives in [`npm/tdl-next`](../npm/tdl-next). [`scripts/stage-npm.py`](../scripts/stage-npm.py) builds all six packages from the release archives.

### How npm publishing works

`npm-publish.yml` uses [npm trusted publishing](https://docs.npmjs.com/trusted-publishers): it authenticates to npm through GitHub OIDC, and no npm token is stored anywhere. For a given tag it:

1. Picks the dist-tag: `latest` for a stable version, `next` for a pre-release.
2. Downloads the `tdl_*` files from the existing GitHub Release and verifies them against `tdl_checksums.txt`.
3. Stages the six packages with `scripts/stage-npm.py` and smoke-tests the launcher with the `linux-x64-gnu` binary.
4. Publishes the five platform packages first, then `tdl-next`, with `--access public`. Trusted publishing adds provenance automatically.
5. Skips any `package@version` that is already on the registry.
6. Waits up to 10 minutes for all six versions to show up on the registry, then prints the dist-tags.

`release.yml` starts this workflow with `gh workflow run` instead of calling it as a reusable workflow (`workflow_call`). npm checks the top-level workflow against the trusted publisher configuration, so `npm-publish.yml` has to be the workflow that runs.

### Retrying or backfilling a release

Run the workflow by hand with the release tag:

```sh
gh workflow run npm-publish.yml -f tag=v0.1.0
```

To stage the packages and run `npm publish --dry-run` without uploading anything:

```sh
gh workflow run npm-publish.yml -f tag=v0.1.0 -f dry_run=true
```

Re-runs are safe because versions that are already published are skipped. The GitHub Release for the tag must already exist.

### Trusted publisher configuration

All six packages already trust the workflow `npm-publish.yml` in the repository `beautifulrem/tdl-next`, so a normal release needs no npm setup.

A brand-new package (for example, a new platform) needs a one-time bootstrap, because npm only allows a trusted publisher on a package that already exists, and the first publish has to come from a logged-in owner:

1. Add the package everywhere the existing platform packages are listed: `scripts/stage-npm.py`, `scripts/npm-bootstrap.sh`, the package lists in `npm-publish.yml`, and the launcher in `npm/tdl-next` (`bin/tdl.js` and `package.json`).
2. Log in to npm as a package owner. The account must have 2FA enabled.

   ```sh
   npm login
   ```

3. Stage the packages from an existing release:

   ```sh
   gh release download v0.1.0 --dir dist --pattern 'tdl_*'
   python3 scripts/stage-npm.py --version v0.1.0 --artifacts-dir dist --out-dir npm_stage
   ```

4. Run the bootstrap script, which needs npm 11.15.0 or later:

   ```sh
   scripts/npm-bootstrap.sh
   ```

   The script publishes any package that is missing from the registry, using the `latest` dist-tag. It then runs `npm trust github <pkg> --file npm-publish.yml --repository beautifulrem/tdl-next --allow-publish` for each package. Packages that already exist or are already trusted are skipped, so it is safe to re-run.

5. Publish the next release through CI soon afterwards. A new trusted publisher configuration expires if no publish uses it within 2 days.

Publishing through CI needs npm 11.5.1 or later; the workflow installs npm 11. Each package's `repository.url` must point at `github.com/beautifulrem/tdl-next`.

## Verifying a release

After the workflows for the tag finish:

1. Check that the GitHub Release has the five archives and `tdl_checksums.txt`, and is marked as latest or as a pre-release as expected:

   ```sh
   gh release view v0.1.0
   ```

2. Verify the provenance attestation of a downloaded archive:

   ```sh
   gh attestation verify tdl_Linux_64bit.tar.gz --repo beautifulrem/tdl-next
   ```

3. Run the container image:

   ```sh
   docker run --rm ghcr.io/beautifulrem/tdl-next:v0.1.0 version
   ```

4. Check the npm dist-tags:

   ```sh
   npm view tdl-next dist-tags
   ```

## See also

- [Installation](installation.md)
- [Testing](testing.md)
- [`CHANGELOG.md`](../CHANGELOG.md)
- [`CONTRIBUTING.md`](../CONTRIBUTING.md)
