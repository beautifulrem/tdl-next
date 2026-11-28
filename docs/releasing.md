# Releasing & Package Distribution

`tdl-next` uses Semantic Versioning (`vMAJOR.MINOR.PATCH` for stable releases and `vMAJOR.MINOR.PATCH-rc.N` / `-beta.N` / `-alpha.N` for pre-releases) driven by [`.github/workflows/release.yml`](../.github/workflows/release.yml).

---

## 1. Pre-Releases vs Stable Releases

Pushing any `v*` tag triggers automated multi-platform builds and publishing:

| Tag Pattern | Example | GitHub Release Mode | Docker Tags (`ghcr.io/beautifulrem/tdl-next`) | npm Dist-Tag | `tdl update` Default Behavior |
|---|---|---|---|---|---|
| `vX.Y.Z-alpha.N`, `-beta.N`, `-rc.N` | `v0.1.0-rc.1` | **Pre-release** (`prerelease: true`) | `:0.1.0-rc.1`, `:sha-<short>` | `next` (`npm i -g tdl-next@next`) | Opt-in via `tdl update -v v0.1.0-rc.1` |
| `vX.Y.Z` | `v0.1.0` | **Latest Release** (`prerelease: false`) | `:0.1.0`, `:0.1`, `:latest` | `latest` (`npm i -g tdl-next`) | Picked up automatically by `tdl update` |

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

### Enabling Automated npm Publishing

1. Generate an **npm Granular Access Token** (with publish permissions and "Bypass 2FA for automation" enabled) on [npmjs.com](https://www.npmjs.com/).
2. Add it to your GitHub repository secrets (`Settings -> Secrets and variables -> Actions -> New repository secret`) named **`NPM_TOKEN`**.
3. On every `v*` tag push:
   - `scripts/stage-npm.py` extracts the 5 compiled release archives into `npm_stage/` and synchronizes the exact SemVer version across all 6 `package.json` manifests.
   - If `NPM_TOKEN` is configured, `release.yml` publishes all 5 platform packages first followed by `tdl-next` with `--provenance --access public` (`--tag next` for pre-releases, `--tag latest` for stable releases).
   - If `NPM_TOKEN` is not yet set, `release.yml` still stages, smoke-tests, and uploads the ready-to-publish npm package directory as a GitHub Actions workflow artifact without failing the release.
