# 发布流程

[English](../releasing.md) · **简体中文**

> 本文译自英文版，如有出入以[英文版](../releasing.md)为准。

本文说明 **tdl-next**（`tdln`）的各个版本如何编号，以及如何由 [`release.yml`](../../.github/workflows/release.yml) 和 [`npm-publish.yml`](../../.github/workflows/npm-publish.yml) 构建、生成来源证明并发布。

## 版本号与发布渠道

`tdl-next` 遵循[语义化版本](https://semver.org/)。稳定版 `vX.Y.Z` 标签会发布到 GitHub Releases、GHCR 和 npm；预发布版本（包括从 `main` 自动构建、滚动更新的 `nightly`，以及手动打出的 `vX.Y.Z-rc.N` 标签）只发布到 GitHub Releases 和 GHCR，**绝不发布到 npm**：

| 渠道 | 稳定版标签（`vX.Y.Z`） | 滚动 nightly（CI 通过后的 `main`） | 预发布标签（`vX.Y.Z-rc.N`） |
|---|---|---|---|
| GitHub Release | 仅最新稳定版标记为 `latest` | 滚动更新的 `nightly`（`prerelease`，覆盖原有文件） | 标记为 `prerelease` |
| GHCR（`ghcr.io/beautifulrem/tdl-next`） | `:vX.Y.Z`，最新稳定版另加 `:latest` | `:edge` | 仅 `:vX.Y.Z-rc.N` |
| npm（`tdl-next`） | 发布（新版使用 `latest`，补发旧版使用 `backfill`） | 不发布 | 不发布 |
| `install.{sh,ps1}` | 默认目标 | 通过 `--version nightly` / `-Version nightly` 主动选用 | 通过 `--version` / `-Version` 主动选用 |
| `tdln update` | 默认目标 | 不会自动选为目标 | 通过 `--version` 主动选用（没有稳定版时也会作为回退） |

## 发布新版本

1. 更新以下位置的版本号：根目录 `Cargo.toml` 中 `[workspace.package]` 下和 `benches/rust_baseline/Cargo.toml` 中 `[package]` 下的 `version`，`npm/tdl-next/package.json` 中的 `version` 和 `optionalDependencies` 字符串，以及 `.github/workflows/release.yml` 中试运行使用的默认标签（`workflow_dispatch` 输入项和 `INPUT_TAG` 回退值），然后刷新锁文件：

   ```sh
   cargo update -w
   cargo update -w --manifest-path benches/rust_baseline/Cargo.toml
   ```

2. 把 [`CHANGELOG.md`](../../CHANGELOG.md) 中 `[Unreleased]` 下的条目移到一个带日期的 `## [X.Y.Z] - YYYY-MM-DD` 小节。
3. 运行[测试](testing.md)中列出的本地验证关卡，再运行 `python3 scripts/stage-npm.py --self-test`。
4. 合并到 `main`，等待 CI 完成，然后推送一个附注标签：

   ```sh
   TAG="$(cargo metadata --format-version 1 --no-deps --locked | jq -er '.packages[] | select(.name == "tdl-cli") | "v" + .version')"
   python3 scripts/stage-npm.py --check-release-tag "$TAG" &&
     git tag -a "$TAG" -m "Release $TAG" &&
     git push origin "$TAG"
   ```

## 发布流水线（`release.yml`）

`release.yml` 有三种触发方式：
- **推送到 `main`（`ci` 成功后经由 `workflow_run` 触发）**：构建经过测试的那个确切提交，用新构建的 5 个平台的压缩包、`tdln_checksums.txt` 和 SLSA 来源证明强制更新滚动的 `nightly` 标签和 GitHub 预发布版本，并推送 `ghcr.io/beautifulrem/tdl-next:edge`。从不触发 `npm-publish.yml`。 正在发布的任务会先运行完毕。若通过 CI 的提交早于现有的 `nightly`，或其工作流与检出时的 `main` 不同，将保留现有标签与发布文件。
- **推送 `v*` 标签**：发布 GitHub Release、SLSA 来源证明和带版本标签的 GHCR 镜像。包含 `-` 的标签为预发布版。GitHub 的 `latest` 和 GHCR 的 `:latest` 均指向最新稳定版，补发旧版只保留版本标签。仅稳定版 `vX.Y.Z` 触发 `npm-publish.yml`。
- **手动 `workflow_dispatch`**：以试运行方式执行构建、校验和核对与容器冒烟检查，不发布任何内容。

1. **跨平台构建（`[profile.release]`：`lto = "thin"`、`strip = "symbols"`、`codegen-units = 1`）**：
   - macOS（`aarch64-apple-darwin`、`x86_64-apple-darwin`）和 Windows（`x86_64-pc-windows-msvc`）使用 `cargo build --release --locked --bin tdln` 构建。
   - Linux（`x86_64-unknown-linux-gnu.2.28`、`aarch64-unknown-linux-gnu.2.28`）通过 `cargo-zigbuild` 以 **glibc 2.28** 为目标构建，并用 `readelf --version-info` 确认没有任何符号要求 `GLIBC_ > 2.28`。
2. **打包与校验和**：把 `tdln`（或 `tdln.exe`）与 `README.md`、`README_zh.md`、`LICENSE` 和 `NOTICE` 打包在一起，然后生成并校验 `tdln_checksums.txt`。
3. **来源证明与 GitHub Release**：为 `dist/tdln_*` 生成 SLSA 构建来源证明（`actions/attest-build-provenance@v4`），并发布或更新 GitHub Release。
4. **多架构 GHCR 容器**：用 [`scripts/Dockerfile.release`](../../scripts/Dockerfile.release) 构建 `linux/amd64` 和 `linux/arm64` 镜像（在原生 `$BUILDPLATFORM` 上准备 rootfs，不借助 QEMU 模拟，并用单层 `COPY --chmod=0755` 复制），运行 `docker run --rm <image>:smoke version`，在 `debian:bookworm-slim` 上验证二进制和 glibc ABI 的兼容性，然后推送到 GHCR。
5. **触发 npm 发布（仅限稳定版）**：对于稳定版 `vX.Y.Z` 标签，通过 `gh workflow run` 触发 `npm-publish.yml`，使 `npm-publish.yml` 作为 npm OIDC 可信发布所要求的顶层工作流运行。

[源码构建镜像](../../Dockerfile)和[发布镜像](../../scripts/Dockerfile.release)使用同一系列的 Bookworm `ca-certificates`，通配符允许安装 Debian 发布的后续修订版。当 Debian 更换该系列时，同步更新两份 Dockerfile，并检查容器冒烟测试结果。

| 发布文件 | 目标平台 |
|---|---|
| `tdln_MacOS_arm64.tar.gz` | `aarch64-apple-darwin` |
| `tdln_MacOS_64bit.tar.gz` | `x86_64-apple-darwin` |
| `tdln_Linux_64bit.tar.gz` | `x86_64-unknown-linux-gnu`（glibc >= 2.28） |
| `tdln_Linux_arm64.tar.gz` | `aarch64-unknown-linux-gnu`（glibc >= 2.28） |
| `tdln_Windows_64bit.zip` | `x86_64-pc-windows-msvc` |
| `tdln_checksums.txt` | 五个压缩包的 SHA-256 摘要 |

## npm 发布（`npm-publish.yml`）

`tdl-next` 通过 [npm 可信发布](https://docs.npmjs.com/trusted-publishers)（GitHub OIDC，不存储任何 npm 令牌）发布一个轻量的启动器（[`npm/tdl-next`](../../npm/tdl-next)），以及作为 `optionalDependencies` 的五个平台包：

| 包 | `os` / `cpu` / `libc` | 内容 |
|---|---|---|
| `tdl-next` | 任意 | `bin/tdln.js` 启动器（提供 `tdln` 和 `tdl-next` 命令） |
| `tdl-next-darwin-arm64` | `darwin` / `arm64` | `bin/tdln` |
| `tdl-next-darwin-x64` | `darwin` / `x64` | `bin/tdln` |
| `tdl-next-linux-x64-gnu` | `linux` / `x64` / `glibc` | `bin/tdln` |
| `tdl-next-linux-arm64-gnu` | `linux` / `arm64` / `glibc` | `bin/tdln` |
| `tdl-next-windows-x64` | `win32` / `x64` | `bin/tdln.exe` |

`npm-publish.yml` 会严格校验 `tag` 是否为稳定版 `vX.Y.Z` 的 GitHub Release（既不是草稿，也不是预发布），然后检出该标签对应的打包脚本和启动器，校验对应版本的归档，暂存各个包，并在 Linux x64 上对启动器做冒烟测试，先发布尚未发布的平台包、再发布 `tdl-next`，最后等待 registry 同步完成。不同版本的发布任务排队串行执行，预演在单独的组内运行，不会挤掉等待中的发布任务。对每个包单独检查当前 `latest` 版本，旧版本使用 `backfill` 标签补发，保留原有的 `latest`。查询版本失败时会停止发布。`v0.1.0` 沿用旧版的 `tdl_*` 归档名和 `bin/tdl.js`。重新运行 `gh workflow run npm-publish.yml --ref main -f tag=v0.1.6`（或 `-f dry_run=true`）会安全地跳过已经发布的版本。新增平台包时，先暂存稳定版，再由已通过 2FA 认证的所有者使用 npm 11.15+ 和 `jq` 运行 `scripts/npm-bootstrap.sh`。脚本会先校验所有待发布包的名称和稳定版本号，确认版本一致后再发布并注册 `npm trust github`。 仅当仓库、工作流及发布权限均匹配时才跳过已有发布配置。遇到配置冲突时请核对后重试。

## 发布后验证

```sh
gh release view "$TAG"
gh release download "$TAG" --pattern tdln_Linux_64bit.tar.gz
gh attestation verify tdln_Linux_64bit.tar.gz --repo beautifulrem/tdl-next
docker run --rm "ghcr.io/beautifulrem/tdl-next:$TAG" version
npm view tdl-next dist-tags
```
