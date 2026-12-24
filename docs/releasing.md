# Releasing

**English** · [简体中文](zh/releasing.md)

For maintainers: how to publish a version of `tdln`, and what the workflows [`release.yml`](../.github/workflows/release.yml) and [`npm-publish.yml`](../.github/workflows/npm-publish.yml) do.

- [Channels](#channels)
- [Publish a release](#publish-a-release)
- [Check the release](#check-the-release)
- [Submit to winget](#submit-to-winget)
- [If something goes wrong](#if-something-goes-wrong)
- [What release.yml does](#what-releaseyml-does)
- [What npm-publish.yml does](#what-npm-publishyml-does)
- [Add an npm platform package](#add-an-npm-platform-package)

## Channels

Versions follow [Semantic Versioning](https://semver.org/).

| | Stable `vX.Y.Z` | Pre-release `vX.Y.Z-rc.N` | Nightly |
|---|---|---|---|
| Created by | Pushing a tag | Pushing a tag | Every tested commit on `main` |
| GitHub Release | Yes. The newest is `latest`. | Pre-release | One pre-release called `nightly`, replaced each time |
| Docker tags | `vX.Y.Z`. The newest is also `latest`. | `vX.Y.Z-rc.N` | `edge` |
| npm | `latest`, or `backfill` for an older version | No | No |
| Homebrew, Scoop | The newest | No | No |
| Install scripts | Default | With `--version` | With `--version nightly` |
| `tdln update` | Default | With `--version` | No |

If there is no stable release at all, `tdln update` offers a pre-release.

## Publish a release

1. Set the new version in three files:

   - `Cargo.toml`, under `[workspace.package]`;
   - `benches/rust_baseline/Cargo.toml`, under `[package]`;
   - `npm/tdl-next/package.json`, as `version` and for every entry in `optionalDependencies`.

   Then update the lock files:

   ```sh
   cargo update -w
   cargo update -w --manifest-path benches/rust_baseline/Cargo.toml
   ```

2. In [`CHANGELOG.md`](../CHANGELOG.md), move the notes from `[Unreleased]` to a new section `## [X.Y.Z] - YYYY-MM-DD`.
3. Run the [full local check suite](testing.md#full-local-check-suite).
4. Merge the change into `main` and wait until CI passes.
5. Create and push the tag. The script stops if the tag does not match the root `Cargo.toml`. It does not check the other two files:

   ```sh
   TAG="$(cargo metadata --format-version 1 --no-deps --locked | jq -er '.packages[] | select(.name == "tdl-cli") | "v" + .version')"
   python3 scripts/stage-npm.py --check-release-tag "$TAG" &&
     git tag -a "$TAG" -m "Release $TAG" &&
     git push origin "$TAG"
   ```

To test the build without publishing anything, start `release.yml` by hand:

```sh
gh workflow run release.yml --ref main
```

The optional input `tag` sets the label of this preview. It must be the version in `Cargo.toml` or `nightly`.

## Check the release

```sh
gh release view "$TAG"
gh release download "$TAG" --pattern tdln_Linux_64bit.tar.gz
gh attestation verify tdln_Linux_64bit.tar.gz --repo beautifulrem/tdl-next
docker run --rm "ghcr.io/beautifulrem/tdl-next:$TAG" version
npm view tdl-next dist-tags
```

## Submit to winget

`release.yml` updates the manifests in [`packaging/winget`](../packaging/winget), but it does not send them to Microsoft. After a release, on Windows with [`wingetcreate`](https://github.com/microsoft/winget-create):

```powershell
git pull
winget validate packaging\winget
wingetcreate submit packaging\winget
```

This opens a pull request in [`microsoft/winget-pkgs`](https://github.com/microsoft/winget-pkgs). Users can install the package with `winget` once it is merged.

## If something goes wrong

**npm publishing failed.** Run it again. Packages that are already published are skipped:

```sh
gh workflow run npm-publish.yml --ref main -f tag=v0.2.4
```

Add `-f dry_run=true` to check everything without publishing.

**Homebrew or Scoop still has the old version.** The job that updates the manifests pushes to `main`, and fails if `main` changed at the same moment. Run the failed job again.

**The nightly did not change.** This is intended if the tested commit is older than the current nightly, or if the workflow files on `main` have changed since. The next commit on `main` that runs CI creates a new one. Commits that change only documentation do not.

**The container check fails after a Debian update.** Both the [`Dockerfile`](../Dockerfile) and [`scripts/Dockerfile.release`](../scripts/Dockerfile.release) pin the same series of `ca-certificates`. If Debian replaces it, update both files together.

## What release.yml does

1. **Build** five programs with `cargo build --release --locked`. Linux builds use `cargo-zigbuild` for glibc 2.28, and a check makes sure that no newer symbol is needed.
2. **Pack** each program with the two READMEs, `LICENSE`, and `NOTICE`, and create the checksums.
3. **Attest** the build provenance of all archives.
4. **Publish** the GitHub Release.
5. **Build the container** for x86-64 and arm64 from `scripts/Dockerfile.release`, start it once as a test, and push it.
6. **Start `npm-publish.yml`,** for stable releases only. It has to be a workflow of its own, because npm's trusted publishing checks the name of the top-level workflow.
7. **Update the manifests** for Homebrew (`Formula`), Scoop (`bucket`), and winget (`packaging/winget`) on `main` with `scripts/update-packages.py`. They always point at the newest stable release.

Tag releases wait for each other, and so do nightly builds. A new run never cancels a publication that is in progress.

| File | Rust target |
|---|---|
| `tdln_MacOS_arm64.tar.gz` | `aarch64-apple-darwin` |
| `tdln_MacOS_64bit.tar.gz` | `x86_64-apple-darwin` |
| `tdln_Linux_64bit.tar.gz` | `x86_64-unknown-linux-gnu` |
| `tdln_Linux_arm64.tar.gz` | `aarch64-unknown-linux-gnu` |
| `tdln_Windows_64bit.zip` | `x86_64-pc-windows-msvc` |
| `tdln_checksums.txt` | SHA-256 checksums of the five archives |

## What npm-publish.yml does

`tdl-next` on npm is a small launcher. The programs are in five packages, one for each system, that it lists as `optionalDependencies`:

| Package | System |
|---|---|
| `tdl-next` | All: the launcher `bin/tdln.js` |
| `tdl-next-darwin-arm64` | macOS on Apple Silicon |
| `tdl-next-darwin-x64` | macOS on Intel |
| `tdl-next-linux-x64-gnu` | Linux on x86-64, with glibc |
| `tdl-next-linux-arm64-gnu` | Linux on arm64, with glibc |
| `tdl-next-windows-x64` | Windows on x86-64 |

The workflow:

1. checks that the tag is a published stable release;
2. checks out that tag, and downloads and verifies its archives;
3. builds the packages and tests the launcher on Linux;
4. publishes the platform packages that are missing, and then the launcher;
5. waits until the registry shows them.

It uses [trusted publishing](https://docs.npmjs.com/trusted-publishers), so no npm token is stored. If it cannot look up the published versions, it stops. An older version is published as `backfill` and does not replace `latest`. Release `v0.1.0` uses the older names `tdl_*` and `bin/tdl.js`, which the workflow knows.

Runs wait for each other, across all versions. A dry run does not hold up a real one.

## Add an npm platform package

The build matrix in `release.yml` decides the platforms. These lists must match it. `stage-npm.py --self-test` and the unit tests fail if they do not:

- `scripts/stage-npm.py`, `scripts/npm-bootstrap.sh`, and `npm-publish.yml`
- `scripts/install.sh` and `scripts/install.ps1`
- `npm/tdl-next/bin/tdln.js` and `npm/tdl-next/package.json`
- `crates/tdl-engine/src/services/update/verify.rs` and `crates/tdl-testkit/src/mock_update.rs`

Trusted publishing works only for packages that already exist, so an owner has to publish the first version:

1. In a checkout of the release tag, prepare the packages:

   ```sh
   gh release download "$TAG" --dir dist --pattern 'tdln_*'
   python3 scripts/stage-npm.py --version "$TAG" --artifacts-dir dist --out-dir npm_stage
   ```

2. Sign in with `npm login` as an owner with two-factor authentication. You need npm 11.15 or newer and `jq`.
3. Run `scripts/npm-bootstrap.sh`.
4. Publish the next release through CI within two days. Otherwise, npm drops the new publisher setting.

The script checks the names and versions, publishes only packages that are missing, and registers this repository as their publisher. If a package already has a different publisher, resolve that first.
