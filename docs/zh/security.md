# 安全设计

[English](../security.md) · **简体中文**

> 本文译自英文版，如有出入以[英文版](../security.md)为准。

本文说明 **tdl-next**（`tdln`）如何保护凭据、磁盘路径、本地 HTTP 流媒体、网络传输、备份和二进制更新。如需报告漏洞，请按照[安全策略](security-policy.md)操作。

## 凭据隔离与机密存储

代码：`crates/tdl-storage/src/secrets/`（`mod.rs`、`store.rs`、`vault.rs`、`snapshot.rs`）、`fs_sec.rs`、`schema.sql`。

`split_session_snapshot` 在把会话元数据写入 `$TDLN_DATA_DIR/tdln.sqlite`（默认为 `~/.tdl-next/tdln.sqlite`）之前，会剥离 MTProto `auth_key` 材料和各类令牌。SQLite 表结构中没有任何存放密钥或 bearer 令牌的列。

机密信息存放在 `SecretStore` 中，使用以下两种后端之一：

| 后端 | 选用规则 |
|---|---|
| **系统钥匙串**（`keyring`，服务名 `tdl-next`：macOS 钥匙串、Windows 凭据管理器、Linux Secret Service） | 首次登录前，`tdln` 会读取账号索引，再创建并删除一个随机命名的测试条目，条目中不含账号数据。 |
| **加密保险库**（`~/.tdl-next/vault.enc`） | 钥匙串不可用或写入检查失败时自动启用，包括 Linux Secret Service 缺少默认密钥集合的情况。新账号也可以设置 `TDLN_DISABLE_KEYRING=1` 主动选用保险库。 |

如果数据目录中的账号全部使用保险库，即使钥匙串恢复可用，新登录的账号也会沿用保险库。

同一目录的账号可以使用不同的存储后端。账号列表显示可读取的会话，TUI 切换账号时按目标账号的绑定选择后端。备份在同一把锁下读取两种后端。若绑定的凭据缺失、无法读取或所属目录、用户不匹配，备份会停止。迁移会话时，请使用原来的凭据存储，或通过 `tdln recover` 恢复备份。只恢复了资料的账号会保持未登录状态，即使其他存储中仍有同名旧会话。

### 加密保险库（`vault.enc`）

- **加密算法**：带认证的 `ChaCha20-Poly1305`，原子写入由 `vault.lock` 协调。
- **密钥派生**：设置了 `TDLN_VAULT_PASSPHRASE` 时用 `Argon2id`（`m = 19456 KiB`、`t = 2`、`p = 1`）派生，否则用 `HKDF-SHA256` 从权限为 `0600` 的本地 `vault.key` 文件派生。
- **文件系统与内存卫生**：目录以 `0700` 创建，机密文件以 `0600` 创建；符号链接以及组或其他用户可访问的文件（`mode & 0o077 != 0`）会在 I/O 之前被拒绝。解密后的密钥、口令和 TUI 认证输入都保存在 `zeroize` 缓冲区中，其 `Debug` 格式化经过自定义，只输出 `[REDACTED]`。

## 受约束的文件系统写入（`SafePath`）

代码：`crates/tdl-core/src/path.rs`、`crates/tdl-core/src/text.rs`、`crates/tdl-engine/src/disk/mod.rs`、`crates/tdl-engine/src/scheduler/`。

所有输出路径（包括渲染后的 `--template` 路径和暂存用的 `.part` 文件）都要经过 `SafePath::resolve_contained(base_dir, relative_path)`：

1. 规范化 `base_dir`，并确认解析后的每一段路径都严格位于 `base_dir` 之内。
2. 拒绝 `..`、绝对路径、Windows 盘符/UNC 前缀、NUL/控制字节、Unicode 双向覆盖/隔离字符（`U+061C`、`U+200E`、`U+200F`、`U+202A`–`U+202E`、`U+2066`–`U+2069`）、Windows 保留设备名（`CON`、`PRN`、`AUX`、`NUL`、`COM1`–`COM9`、`LPT1`–`LPT9`），以及末尾的点或空格。
3. 拒绝 `base_dir` 下任何位置的符号链接（包括悬空符号链接），并检查每个新建的父目录是否被替换成符号链接。

新下载在目标目录下使用 `.tdln.<32 位十六进制任务 ID>.part`，旧任务仍可从 `<filename>.part` 续传。新暂存文件以独占方式创建。下载时检查批次内的重复路径，刷新过期的文件引用时核对媒体 ID。原子重命名前，写入器会同步文件，重新检查路径、文件身份和长度。

## 本地 HTTP Range 服务（`tdln dl --serve`）

代码：`crates/tdl-serve/`（`server.rs`、`stream.rs`、`idle_io.rs`、`auth.rs`、`range.rs`、`headers.rs`、`cache.rs`）。

- **仅限回环地址**：CLI 只绑定 `127.0.0.1:<port>`。
- **常量时间 Bearer 认证**：每个请求都必须携带 `Authorization: Bearer <token>`（256 位随机令牌，保存在 `SecretStore` 中）。路由之前，先以常量时间（`subtle`）比较所提供令牌与预期令牌的 SHA-256 摘要。
- **白名单与方法限制**：只接受 `GET` 和 `HEAD`，并且只提供启动时从 `-u` / `-f` 解析出的 `(dialog_id, message_id)` 组合。
- **请求头与 Range 加固**：校验 RFC 9110 MIME token（不合法时回退为 `application/octet-stream`）；`Content-Disposition` 文件名限制在 255 字节以内，按 RFC 5987 编码并剔除双向字符和 CRLF；输出 `X-Content-Type-Options: nosniff`；通过 singleflight watch 合并冷缓存下的块请求；多 Range 请求的总字节数上限为 `max(2 × 文件大小, 16 MiB)`。默认每次最多请求 16 个 Range，`16 MiB` 总缓存、最多 `128` 个连接，请求头 `10 s` / 分块 `30 s` / 空闲 `60 s` 超时。

## 网络、代理与 CDN 校验

代码：`crates/tdl-protocol/src/proxy/`、`crates/tdl-protocol/src/cdn/`、`crates/tdl-protocol/src/ntp.rs`。

- **代理**：`https://` `CONNECT` 代理通过 `tokio-rustls`（`ring` + `rustls-native-certs`，可另用 `TDLN_PROXY_CA` / `TDLN_PROXY_CA_PEM` 追加）校验证书和 SAN；根证书库为空或 `tls_verify = false` 时直接失败（fail closed）。`LoopbackSocksBridge` 每个实例都要求随机生成的 128 位凭据，并在 drop 时中止仍在运行的隧道任务。
- **Telegram CDN**：CDN 边缘节点被视为不可信。客户端对照 `help.getCdnConfig` 校验 RSA 密钥指纹，不向 CDN 数据中心发送任何用户 RPC，解密 AES-256-CTR，并在返回明文之前用源数据中心的 SHA-256 `FileHash` 摘要逐块校验（不匹配时回退到 `upload.getFile`）。
- **SNTP**：使用随机的 64 位发送 nonce，拒绝未同步（`LI == 3`）、Kiss-o'-Death（`stratum == 0`）或 nonce 不匹配的响应。

## 备份、扩展、更新与供应链

- **备份（`crates/tdl-storage/src/backup/mod.rs`）**：`.backup.tdln` 归档和 `Argon2id` + `ChaCha20-Poly1305` 加密的 `.backup.tdln.enc` 归档都以 `0600` 权限写入；`tdln recover` 将解压后的大小限制在 64 MiB 以内，SQLite 导入失败时会回滚 `SecretStore` 的写入。
- **禁用旧版扩展**：`tdln ext install`、`upgrade` 和外部二进制执行均被禁用，未签名的二进制因此无法经由 `/tmp` 拿到会话机密。
- **经过校验的更新（`crates/tdl-engine/src/services/update/`）**：`tdln update` 和 `scripts/install.{sh,ps1}` 在解压前对照 `tdln_checksums.txt` 校验归档的 SHA-256 摘要。Rust 自更新器还拒绝归档中的符号链接、硬链接和路径穿越，设置 30 s 读取超时，重定向最多 10 跳，阻止 HTTPS 降级，并在使用默认更新端点时阻止重定向到环回地址或私有主机。仅通过 HTTPS 向 `api.github.com` 发送 `GITHUB_TOKEN`。
- **供应链**：工作区 lint 禁止 `unsafe`；`cargo-deny`（`deny.toml`，`all-features = true`）要求许可证与 `AGPL-3.0` 兼容、执行 RustSec 安全公告检查、禁用 `openssl-sys`，并只允许来自 crates.io 的源；GitHub Releases 附带 SLSA 来源证明（`actions/attest-build-provenance`）和基于 OIDC 的 npm 来源证明。
