# Releasing

**English** · [简体中文](zh/releasing.md)

How **tdl-next** (`tdln`) releases are versioned, built, attested, and published by [`release.yml`](../.github/workflows/release.yml) and [`npm-publish.yml`](../.github/workflows/npm-publish.yml).

## Versioning & release channels

`tdl-next` follows [Semantic Versioning](https://semver.org/). Stable `vX.Y.Z` tags publish across GitHub Releases, GHCR, and npm; pre-releases (both automated rolling `nightly` builds from `main` and manual `vX.Y.Z-rc.N` tags) are published to GitHub Releases and GHCR only and are **never published to npm**:

| Channel | Stable tag (`vX.Y.Z`) | Rolling nightly (`main` after CI) | Pre-release tag (`vX.Y.Z-rc.N`) |
|---|---|---|---|
| GitHub Release | `latest` for the newest stable version | Rolling `nightly` (`prerelease`, overwrites assets) | Flagged as `prerelease` |
| GHCR (`ghcr.io/beautifulrem/tdl-next`) | `:vX.Y.Z` and `:latest` for the newest stable version | `:edge` | `:vX.Y.Z-rc.N` only |
| npm (`tdl-next`) | Published (`latest` for new versions, `backfill` for older versions) | Not published | Not published |
| `install.{sh,ps1}` | Default target | Opt-in via `--version nightly` / `-Version nightly` | Opt-in via `--version` / `-Version` |
| `tdln update` | Default target | Not targeted automatically | Opt-in via `--version` (or fallback if no stable release exists) |

## Cutting a release

1. Bump `version` under `[workspace.package]` in the root `Cargo.toml` and under `[package]` in `benches/rust_baseline/Cargo.toml`. Update `version` and `optionalDependencies` in `npm/tdl-next/package.json`, then refresh the lockfiles.

   ```sh
   cargo update -w
   cargo update -w --manifest-path benches/rust_baseline/Cargo.toml
   ```

2. Move `[Unreleased]` notes into a dated `## [X.Y.Z] - YYYY-MM-DD` section in [`CHANGELOG.md`](../CHANGELOG.md).
3. Run the local verification gates from [Testing](testing.md) plus `python3 scripts/stage-npm.py --self-test`.
4. Merge to `main`, wait for CI, then push an annotated tag:

   ```sh
   TAG="$(cargo metadata --format-version 1 --no-deps --locked | jq -er '.packages[] | select(.name == "tdl-cli") | "v" + .version')"
   python3 scripts/stage-npm.py --check-release-tag "$TAG" &&
     git tag -a "$TAG" -m "Release $TAG" &&
     git push origin "$TAG"
   ```

## Release pipeline (`release.yml`)

`release.yml` runs on three triggers:
- **Push to `main` (after `ci` succeeds via `workflow_run`):** Builds the exact tested commit, force-updates the rolling `nightly` tag and GitHub Pre-release with fresh 5-platform archives, `tdln_checksums.txt`, and SLSA provenance, and pushes `ghcr.io/beautifulrem/tdl-next:edge`. Never dispatches `npm-publish.yml`. An in-progress publication finishes before another one starts. If the tested commit predates the current nightly or its workflows differ from `main` at checkout, the tag and assets stay unchanged.
- **Push of a `v*` tag:** Publishes a GitHub Release, SLSA provenance and a versioned GHCR image. Tags containing `-` produce prereleases. The newest published stable version gets both GitHub `latest` and GHCR `:latest`. Older stable versions keep their versioned tags. Only stable `vX.Y.Z` releases trigger `npm-publish.yml`.
- **Manual `workflow_dispatch`** runs build, checksum and container smoke checks on the selected commit without publishing. Choose the source branch or tag with `--ref`. The optional `tag` input labels the preview and defaults to the workspace version. It accepts that version with or without `v`, or `nightly`. A mismatched version fails the preview.

1. **Cross-platform builds (`[profile.release]`: `lto = "thin"`, `strip = "symbols"`, `codegen-units = 1`):**
   - macOS (`aarch64-apple-darwin`, `x86_64-apple-darwin`) and Windows (`x86_64-pc-windows-msvc`) build with `cargo build --release --locked --bin tdln`.
   - Linux (`x86_64-unknown-linux-gnu.2.28`, `aarch64-unknown-linux-gnu.2.28`) builds via `cargo-zigbuild` targeting **glibc 2.28** and verifies with `readelf --version-info` that no symbol requires `GLIBC_ > 2.28`.
2. **Packaging & checksums:** Bundles `tdln` (or `tdln.exe`) with `README.md`, `README_zh.md`, `LICENSE`, and `NOTICE`, then generates and verifies `tdln_checksums.txt`.
3. **Provenance & GitHub Release:** Generates SLSA build provenance attestations (`actions/attest-build-provenance@v4`) for `dist/tdln_*` and publishes or updates the GitHub Release.
4. **Multi-arch GHCR container:** Builds `linux/amd64` and `linux/arm64` images from [`scripts/Dockerfile.release`](../scripts/Dockerfile.release) (using native `$BUILDPLATFORM` rootfs preparation without QEMU emulation and single-layer `COPY --chmod=0755`), runs `docker run --rm <image>:smoke version` to verify binary and glibc ABI compatibility on `debian:bookworm-slim`, and pushes to GHCR.
5. **npm dispatch (stable releases only):** For stable `vX.Y.Z` tags, triggers `npm-publish.yml` via `gh workflow run` so `npm-publish.yml` runs as the top-level workflow required by npm OIDC trusted publishing.

The [source image](../Dockerfile) and [release image](../scripts/Dockerfile.release) use the same Bookworm `ca-certificates` series. The wildcard admits Debian revision updates. When Debian replaces that series, update both Dockerfiles together and check the container smoke tests.

| Release asset | Target |
|---|---|
| `tdln_MacOS_arm64.tar.gz` | `aarch64-apple-darwin` |
| `tdln_MacOS_64bit.tar.gz` | `x86_64-apple-darwin` |
| `tdln_Linux_64bit.tar.gz` | `x86_64-unknown-linux-gnu` (glibc >= 2.28) |
| `tdln_Linux_arm64.tar.gz` | `aarch64-unknown-linux-gnu` (glibc >= 2.28) |
| `tdln_Windows_64bit.zip` | `x86_64-pc-windows-msvc` |
| `tdln_checksums.txt` | SHA-256 digests of the five archives |

## npm publishing (`npm-publish.yml`)

`tdl-next` publishes a lightweight launcher ([`npm/tdl-next`](../npm/tdl-next)) plus five `optionalDependencies` platform packages via [npm trusted publishing](https://docs.npmjs.com/trusted-publishers) (GitHub OIDC, zero stored npm tokens):

| Package | `os` / `cpu` / `libc` | Payload |
|---|---|---|
| `tdl-next` | any | `bin/tdln.js` launcher (`tdln` and `tdl-next` commands) |
| `tdl-next-darwin-arm64` | `darwin` / `arm64` | `bin/tdln` |
| `tdl-next-darwin-x64` | `darwin` / `x64` | `bin/tdln` |
| `tdl-next-linux-x64-gnu` | `linux` / `x64` / `glibc` | `bin/tdln` |
| `tdl-next-linux-arm64-gnu` | `linux` / `arm64` / `glibc` | `bin/tdln` |
| `tdl-next-windows-x64` | `win32` / `x64` | `bin/tdln.exe` |

`npm-publish.yml` strictly validates that `tag` is a stable `vX.Y.Z` GitHub Release (neither draft nor pre-release), checks out the release tag for its packaging script and launcher, verifies the matching release checksums, stages the packages, smoke-tests the tagged launcher on Linux x64, publishes any unpublished platform packages followed by `tdl-next`, and waits for registry propagation. Publishing runs are queued across versions. A dry run uses its own group and cannot displace a pending publish. Each package retains its current `latest` when an older version is published under `backfill`. A failed version lookup stops publication. Release `v0.1.0` uses the legacy `tdl_*` archive names and `bin/tdl.js`. Re-running `gh workflow run npm-publish.yml --ref main -f tag=v0.1.6` (or `-f dry_run=true`) safely skips already-published versions. If a new platform package is ever added, stage a stable release and run `scripts/npm-bootstrap.sh` as a 2FA-authenticated owner with npm 11.15+ and `jq`. It verifies the names and common stable version of missing packages before publishing them and registering `npm trust github`. It skips an existing publisher only if the repository, workflow and publish permission match. Resolve conflicting settings before retrying.

## Post-release verification

```sh
gh release view "$TAG"
gh release download "$TAG" --pattern tdln_Linux_64bit.tar.gz
gh attestation verify tdln_Linux_64bit.tar.gz --repo beautifulrem/tdl-next
docker run --rm "ghcr.io/beautifulrem/tdl-next:$TAG" version
npm view tdl-next dist-tags
```
