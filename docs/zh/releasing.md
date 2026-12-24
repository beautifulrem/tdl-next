# 发布流程

[English](../releasing.md) · **简体中文**

> 本文译自英文版，如有出入以[英文版](../releasing.md)为准。

面向维护者：如何发布 `tdln` 的新版本，以及 [`release.yml`](../../.github/workflows/release.yml) 和 [`npm-publish.yml`](../../.github/workflows/npm-publish.yml) 两个工作流做了什么。

- [发布渠道](#发布渠道)
- [发布新版本](#发布新版本)
- [检查发布结果](#检查发布结果)
- [提交到 winget](#提交到-winget)
- [出现问题时](#出现问题时)
- [release.yml 的步骤](#releaseyml-的步骤)
- [npm-publish.yml 的步骤](#npm-publishyml-的步骤)
- [新增 npm 平台包](#新增-npm-平台包)

## 发布渠道

版本号遵循[语义化版本](https://semver.org/lang/zh-CN/)。

| | 稳定版 `vX.Y.Z` | 预发布版 `vX.Y.Z-rc.N` | 滚动构建（nightly） |
|---|---|---|---|
| 触发方式 | 推送标签 | 推送标签 | `main` 上每个通过测试的提交 |
| GitHub Release | 有，最新的标为 `latest` | 标为预发布 | 名为 `nightly` 的预发布版，每次替换 |
| Docker 标签 | `vX.Y.Z`，最新的同时是 `latest` | `vX.Y.Z-rc.N` | `edge` |
| npm | `latest`，旧版本为 `backfill` | 无 | 无 |
| Homebrew、Scoop | 最新的一个 | 无 | 无 |
| 安装脚本 | 默认 | 使用 `--version` | 使用 `--version nightly` |
| `tdln update` | 默认 | 使用 `--version` | 无 |

如果没有任何稳定版，`tdln update` 会提供预发布版。

## 发布新版本

1. 在三个文件中设置新版本号：

   - `Cargo.toml` 的 `[workspace.package]`；
   - `benches/rust_baseline/Cargo.toml` 的 `[package]`；
   - `npm/tdl-next/package.json` 的 `version`，以及 `optionalDependencies` 中的每一项。

   然后更新锁文件：

   ```sh
   cargo update -w
   cargo update -w --manifest-path benches/rust_baseline/Cargo.toml
   ```

2. 在 [`CHANGELOG.md`](../../CHANGELOG.md) 中，把 `[Unreleased]` 的内容移到新的一节 `## [X.Y.Z] - YYYY-MM-DD`。
3. 运行[完整的本地检查](testing.md#完整的本地检查)。
4. 把改动合并到 `main`，等待 CI 通过。
5. 创建并推送标签。如果标签与根目录的 `Cargo.toml` 不一致，脚本会停止。它不检查另外两个文件：

   ```sh
   TAG="$(cargo metadata --format-version 1 --no-deps --locked | jq -er '.packages[] | select(.name == "tdl-cli") | "v" + .version')"
   python3 scripts/stage-npm.py --check-release-tag "$TAG" &&
     git tag -a "$TAG" -m "Release $TAG" &&
     git push origin "$TAG"
   ```

如果只想测试构建、不发布，可以手动启动 `release.yml`：

```sh
gh workflow run release.yml --ref main
```

可选的输入 `tag` 设置这次预览的标签，必须是 `Cargo.toml` 中的版本或 `nightly`。

## 检查发布结果

```sh
gh release view "$TAG"
gh release download "$TAG" --pattern tdln_Linux_64bit.tar.gz
gh attestation verify tdln_Linux_64bit.tar.gz --repo beautifulrem/tdl-next
docker run --rm "ghcr.io/beautifulrem/tdl-next:$TAG" version
npm view tdl-next dist-tags
```

## 提交到 winget

`release.yml` 会更新 [`packaging/winget`](../../packaging/winget) 中的清单，但不会把它们提交给微软。发布之后，在安装了 [`wingetcreate`](https://github.com/microsoft/winget-create) 的 Windows 上执行：

```powershell
git pull
winget validate packaging\winget
wingetcreate submit packaging\winget
```

这会在 [`microsoft/winget-pkgs`](https://github.com/microsoft/winget-pkgs) 创建一个拉取请求。合并之后，用户就能用 `winget` 安装。

## 出现问题时

**npm 发布失败。** 重新运行即可，已经发布的包会跳过：

```sh
gh workflow run npm-publish.yml --ref main -f tag=v0.2.4
```

加上 `-f dry_run=true`，可以只检查、不发布。

**Homebrew 或 Scoop 仍是旧版本。** 更新清单的任务会推送到 `main`，如果 `main` 恰好同时有改动，它就会失败。重新运行失败的任务即可。

**nightly 没有更新。** 如果测试过的提交比当前的 nightly 更旧，或者 `main` 上的工作流文件之后又有改动，这是正常现象。`main` 上下一个触发 CI 的提交会生成新的 nightly，只改动文档的提交不会触发。

**Debian 更新后容器检查失败。** [`Dockerfile`](../../Dockerfile) 和 [`scripts/Dockerfile.release`](../../scripts/Dockerfile.release) 固定了同一系列的 `ca-certificates`。如果 Debian 换了系列，请同时更新两个文件。

## release.yml 的步骤

1. **编译**五个程序，使用 `cargo build --release --locked`。Linux 版本用 `cargo-zigbuild` 针对 glibc 2.28 编译，并检查是否用到了更新的符号。
2. **打包**：每个程序与两份 README、`LICENSE` 和 `NOTICE` 放在一起，并生成校验和。
3. **证明来源**：为所有压缩包生成构建来源证明。
4. **发布** GitHub Release。
5. **构建容器**：用 `scripts/Dockerfile.release` 构建 x86-64 和 arm64 镜像，启动一次作为测试，然后推送。
6. **启动 `npm-publish.yml`，** 只针对稳定版。它必须是单独的工作流，因为 npm 的可信发布会检查最外层工作流的名称。
7. **更新清单**：用 `scripts/update-packages.py` 更新 `main` 上 Homebrew（`Formula`）、Scoop（`bucket`）和 winget（`packaging/winget`）的清单，它们始终指向最新的稳定版。

标签发布会依次等待，nightly 构建也一样。新的运行不会取消正在进行的发布。

| 文件 | Rust 目标 |
|---|---|
| `tdln_MacOS_arm64.tar.gz` | `aarch64-apple-darwin` |
| `tdln_MacOS_64bit.tar.gz` | `x86_64-apple-darwin` |
| `tdln_Linux_64bit.tar.gz` | `x86_64-unknown-linux-gnu` |
| `tdln_Linux_arm64.tar.gz` | `aarch64-unknown-linux-gnu` |
| `tdln_Windows_64bit.zip` | `x86_64-pc-windows-msvc` |
| `tdln_checksums.txt` | 五个压缩包的 SHA-256 校验和 |

## npm-publish.yml 的步骤

npm 上的 `tdl-next` 是一个小型启动器。程序本身在五个包中，每个系统一个，列在它的 `optionalDependencies` 里：

| 包 | 系统 |
|---|---|
| `tdl-next` | 所有系统：启动器 `bin/tdln.js` |
| `tdl-next-darwin-arm64` | Apple 芯片的 macOS |
| `tdl-next-darwin-x64` | Intel 的 macOS |
| `tdl-next-linux-x64-gnu` | x86-64 Linux，使用 glibc |
| `tdl-next-linux-arm64-gnu` | arm64 Linux，使用 glibc |
| `tdl-next-windows-x64` | x86-64 Windows |

工作流会：

1. 检查标签是不是已发布的稳定版；
2. 检出该标签，下载并核对压缩包；
3. 生成各个包，并在 Linux 上测试启动器；
4. 发布缺少的平台包，然后发布启动器；
5. 等待 npm 上能查到这些包。

它使用[可信发布](https://docs.npmjs.com/trusted-publishers)，不保存 npm 令牌。如果查不到已发布的版本，它会停止。旧版本以 `backfill` 发布，不会替换 `latest`。`v0.1.0` 使用旧的名称 `tdl_*` 和 `bin/tdl.js`，工作流能识别。

所有版本的运行会依次等待。试运行不会耽误正式发布。

## 新增 npm 平台包

平台以 `release.yml` 的构建矩阵为准，下面这些列表必须与它一致，否则 `stage-npm.py --self-test` 和单元测试会失败：

- `scripts/stage-npm.py`、`scripts/npm-bootstrap.sh` 和 `npm-publish.yml`
- `scripts/install.sh` 和 `scripts/install.ps1`
- `npm/tdl-next/bin/tdln.js` 和 `npm/tdl-next/package.json`
- `crates/tdl-engine/src/services/update/verify.rs` 和 `crates/tdl-testkit/src/mock_update.rs`

可信发布只适用于已经存在的包，所以第一个版本必须由所有者发布：

1. 在对应发布标签的代码中，准备好各个包：

   ```sh
   gh release download "$TAG" --dir dist --pattern 'tdln_*'
   python3 scripts/stage-npm.py --version "$TAG" --artifacts-dir dist --out-dir npm_stage
   ```

2. 用启用了两步验证的所有者账号执行 `npm login`。需要 npm 11.15 或更新版本和 `jq`。
3. 运行 `scripts/npm-bootstrap.sh`。
4. 两天内通过 CI 发布下一个版本，否则 npm 会删除新的发布者设置。

脚本会检查名称和版本，只发布缺少的包，并把本代码库登记为发布者。如果某个包已经有其他发布者，请先解决这个问题。
