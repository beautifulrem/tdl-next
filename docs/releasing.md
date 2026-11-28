# Releasing & Package Distribution

`tdl-next` uses Semantic Versioning (`vMAJOR.MINOR.PATCH` for stable releases and `vMAJOR.MINOR.PATCH-rc.N` / `-beta.N` / `-alpha.N` for pre-releases) driven by [`.github/workflows/release.yml`](../.github/workflows/release.yml).

---

## 1. Pre-Releases vs Stable Releases

Pushing any `v*` tag triggers automated multi-platform builds and publishing:

| Tag Pattern | Example | GitHub Release Mode | Docker Tags (`ghcr.io/beautifulrem/tdl-next`) | npm Dist-Tag | `tdl update` Default Behavior |
|---|---|---|---|---|---|
| `vX.Y.Z-alpha.N`, `-beta.N`, `-rc.N` | `v0.1.0-rc.1` | **Pre-release** (`prerelease: true`) | `:v0.1.0-rc.1` | `next` (`npm i -g tdl-next@next`) | Opt-in via `tdl update -v v0.1.0-rc.1`; used automatically only while no stable release exists |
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

### Automated npm Publishing

npm publishing lives in [`.github/workflows/npm-publish.yml`](../.github/workflows/npm-publish.yml), a reusable workflow that builds the 6 packages from the **assets of an existing GitHub Release**:

1. Downloads `tdl_*` from the release and verifies them against `tdl_checksums.txt`.
2. Runs `scripts/stage-npm.py` to stage all 6 packages with the release's exact SemVer version, then smoke-tests the launcher with the `linux-x64-gnu` binary.
3. Publishes the 5 platform packages first, then `tdl-next`, with `--provenance --access public` (`--tag next` for pre-releases, `--tag latest` for stable releases; the first-ever publish also becomes `latest`).
4. Skips any `package@version` already on the registry, so re-runs are safe, then checks that all 6 are visible.

It runs automatically as the last job of `release.yml` on every `v*` tag, and can be run by hand to backfill or retry a release:

```sh
gh workflow run npm-publish.yml -f tag=v0.1.0-rc.1
gh workflow run npm-publish.yml -f tag=v0.1.0-rc.1 -f dry_run=true   # stage + npm publish --dry-run only
```

**Authentication.** The job uses the `NPM_TOKEN` repository secret when it is set; otherwise it uses [npm trusted publishing](https://docs.npmjs.com/trusted-publishers) (GitHub OIDC). If neither is configured the publish step fails visibly.

- **Token setup:** create an npm **Granular Access Token** with *Read and write* for **all packages** (a token scoped to specific packages cannot create new ones) and "Bypass 2FA" enabled, then store it without echoing it to the terminal: `gh secret set NPM_TOKEN --repo beautifulrem/tdl-next` (paste at the prompt).
- **Moving to tokenless publishing (recommended after the first publish):** on npmjs.com, open each of the 6 packages → *Settings* → *Trusted Publisher* → GitHub Actions, repository `beautifulrem/tdl-next`, workflow **`release.yml`** (npm matches the *calling* workflow, and tag releases call `npm-publish.yml` from `release.yml`). Then delete the `NPM_TOKEN` secret and revoke the token. Manual `npm-publish.yml` runs are a different caller, so backfills/retries then need a temporary `NPM_TOKEN` again.

