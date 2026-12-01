# ADR 0001：Rust MTProto 协议后端与文件传输层

[English](../../adr/0001-protocol-backend.md) · **简体中文**

> 本文译自英文版，如有出入以[英文版](../../adr/0001-protocol-backend.md)为准。

- **状态**：已接受
- **日期**：2026-11-26
- **范围**：`tdl-protocol`、`tdl-testkit`
- **取代**：Go `gotd/td v0.140.0` 传输层（`Go` 存档分支，提交 `77cb441be6`）

## 背景

`tdl-next`（`tdln`）需要一个纯 Rust、无界面的 `tdl-protocol` crate，并且要与 `AGPL-3.0-only` 和 `unsafe_code = "forbid"` 兼容。它必须满足 Telegram 的文件传输规范（`core.telegram.org/api/files`、`api/optimisation`、`api/datacenter`、`api/file-references`、`cdn`、`api/takeout`），同时解决旧版 Go 客户端的架构局限：

1. 控制 RPC、更新推送和媒体传输在每个 DC 上共用同一个连接池，并且忽略了 `media_only` 端点。
2. `Takeout()` 在网络调用期间持有锁，在回退路径上可能死锁。
3. HTTPS 代理传输关闭了 TLS 校验（`InsecureSkipVerify: true`）。
4. 私有频道评论链接（`/c/<id>/<msg>?comment=<cid>`）把 `"c"` 误解析为公开用户名。

此外，供应链策略（`deny.toml`）禁用 `openssl-sys`，不允许 `CDLA-Permissive-2.0` 许可证（`webpki-roots`），并且只允许依赖已发布到 crates.io 的版本。

## 考虑过的方案

### 方案 A：`grammers 0.12.0`（`MIT OR Apache-2.0`）——采用

- 纯 Rust、Edition 2024、`#![deny(unsafe_code)]`、TL 层 234。
- 成熟的 MTProto 2.0 传输层（`grammers-mtproto`、`grammers-mtsender`、`grammers-crypto`），具备服务器 salt 轮换、消息确认、2FA SRP-6a 辅助函数和请求流水线。
- `grammers-session` 在 `default-features = false` 时不包含 C 语言的 `libsql` 绑定。
- 需要在 `tdl-protocol` 内以净室方式实现以下扩展：多连接媒体连接池、`media_only` 端点固定、HTTP/HTTPS `CONNECT` 代理、CDN 校验、`OriginRef` 刷新、`InvokeWithTakeout`，以及 512 KiB 的下载分块上限。

### 方案 B：crates.io 上的其他 MTProto 库——否决

设计阶段评估过的其他纯 Rust MTProto crate 缺少必需的安全与传输不变量：

- 缺少对 CDN 响应强制要求的 SHA-256 `FileHash` 校验（`core.telegram.org/cdn`）。
- AES-256-CTR 偏移计数器的推导方式不符合规范（使用回绕的 128 位整数加法，而不是用大端序的 `((offset / 16) as u32)` 替换 `iv[12..16]`），只要 `encryption_iv[12..16]` 非零就会损坏分块。
- 不支持 HTTP 或 HTTPS `CONNECT` 代理。

### 方案 C：`mtproto-engine`、`tdlib` 或自研 MTProto 密码学实现——否决

- `TelegramMessenger/mtproto-engine` 未发布，且仅以 `GPL-2.0` 授权（与 `AGPL-3.0-only` 不兼容）。
- `tdlib`（`C++`、`BSL-1.0`）会引入繁重的 C++ FFI 和交叉编译复杂度。
- 从零自研 MTProto 2.0 密码学实现的方案被否决，改用经过审计的原语。

### 方案 D：Go 边车进程（`gotd/td`）——否决

会失去单二进制分发、统一的异步取消和较低的内存开销。

## 决定

将 `grammers 0.12.0` 封装在不透明的 `tdl-protocol` 边界之后，并加入下述扩展。

### 1. 严格的 crate 封装

所有 `grammers-*` 类型在 `tdl-protocol` 内部保持 `pub(crate)`。下游 crate（`tdl-core`、`tdl-storage`、`tdl-engine`、`tdl-serve`、`tdl-tui`、`tdl-cli`）只与 `MtprotoBackend`、`MediaPool`、`TdlSession`、`SessionSnapshot`、`ProxyConfig` 以及协议无关的结构体（`FileLocation`、`OriginRef`、`CdnRedirectInfo`、`ParsedLink`）交互。

### 2. 多连接 `MediaLanePool` 与 `media_only` 隔离

由于 `grammers-mtsender` 的 `SenderPool` 每个 DC 只维护一个 TCP socket，并且在配置更新时会去掉 `media_only` / `cdn` 标志，`tdl-protocol` 把一个用于控制的 `SenderPool` 与专用的 `MediaLanePool`（每个 DC `1..=64` 条通道，通过 `--pool` 设置，默认 `8`）搭配使用：

- 每条通道打开一个独立的 TCP 连接，在 `transport::Full` 上使用随机的 MTProto `session_id`（以避开上游 `transport::Intermediate` 0.12.0 中的帧长度检查问题），同时共享该 DC 的 `auth_key`。
- `MediaLaneSession` 固定使用 `media_only` 端点（在快照之间保留 IPv4/IPv6 双栈端点表），并通过按 DC 串行执行的 `PQInnerDataDc`（`dc = -|dc_id|`）+ `exportAuthorization` / `importAuthorization` 完成外部 DC 的授权。
- `LaneLease` 使用 RAII drop 守卫，因此被取消的传输绝不会泄漏活跃通道计数。

### 3. 512 KiB 下载分块上限

`grammers-mtproto 0.12.0` 在反序列化时强制执行 `Message::MAX_BODY_SIZE = 1_044_368` 字节的上限：

| 项目 | 字节 |
|---|---:|
| `grammers_mtproto::MAX_REQUEST_SIZE`（`Message::MAX_BODY_SIZE`） | 1,044,368 |
| 1 MiB（`1,048,576` 字节）分块序列化后的 `upload.file` TL 正文 | 1,048,592 |
| 序列化后的 `rpc_result` 外层封装（`12 + 1,048,592`） | 1,048,604 |
| 超出 `Message::MAX_BODY_SIZE` 的部分 | +4,236 |

因此，`tdl-protocol::chunk` 统一采用 `MAX_DOWNLOAD_CHUNK_SIZE = 524_288`（512 KiB），与 Telegram 512 KiB 的上传分片上限一致，同时无需修改 `grammers-mtproto` 就能执行 `4096` 字节对齐和请求范围限定在单个 `1 MiB` 区间内的规则。

### 4. 经过校验的代理桥接、CDN 客户端、Takeout 与 `OriginRef`

- **代理**：`LoopbackSocksBridge` 为每个实例提供一个需要认证的 `127.0.0.1:0` SOCKS5 端点，并通过 `socks5://`、`socks5h://`、`http://` 或 `https://`（`tokio-rustls` + `rustls-native-certs`，根证书库为空或 `tls_verify = false` 时直接失败）建立上游隧道。
- **CDN（`cdn/`）**：对照 `help.getCdnConfig` 校验 RSA 公钥指纹，执行专用的 3 步 DH 交换且不发送任何用户 RPC，解密 AES-256-CTR（`iv[12..16]`），用经由已授权主 DC 通道获取的 SHA-256 `FileHash` 摘要逐块校验，不匹配时回退到 `upload.getFile`。
- **Takeout 与 `OriginRef`**：`Takeout` 包装器在 I/O 期间不持有任何锁，`OriginRef` 通过 `messages.getMessages` / `channels.getMessages` 刷新过期的文件引用。

## 影响与验证

- `-s` / `--size`（`TDLN_SIZE`）的上限为 `524288` 字节（512 KiB）。
- 升级 `grammers` 只涉及 `crates/tdl-protocol` 和 `crates/tdl-testkit`。
- 由 `tdl-testkit` 的回环 MTProto/CDN/代理测试套件（`cargo test -p tdl-testkit --locked`）、离线 `tdl-mock-dc` 端到端测试层级，以及需手动开启的真实 Telegram 测试套件（`TDLN_LIVE_TEST=1` 和 `TDLN_LIVE_TESTS=1`）持续验证。
