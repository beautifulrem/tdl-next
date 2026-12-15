# 架构

[English](../architecture.md) · **简体中文**

> 本文译自英文版，如有出入以[英文版](../architecture.md)为准。

本文说明 **tdl-next**（`tdln`）的 Cargo 工作区如何组织、各 crate 负责什么，以及让传输引擎保持无界面、可测试的不变量。

## 工作区概览

仓库在 `crates/` 下有一个由八个 crate 组成的 Cargo 工作区，另外在 `benches/rust_baseline` 下有一个被排除在外的独立基准测试工作区（`exclude = ["benches/rust_baseline"]`）。所有 crate 都以 Rust Edition 2024 为目标（`rust-version = "1.96"`），采用 `AGPL-3.0-only` 许可证，禁止 `unsafe` 代码（`unsafe_code = "forbid"`），并以 `lto = "thin"`、`strip = "symbols"` 和 `codegen-units = 1` 构建发布版二进制。

| Crate | 职责 |
|---|---|
| `tdl-cli` | `tdln` 二进制：`clap` CLI、`--json` / `--jsonl` 输出、退出码、有界的 `stderr` 进度，以及可选的 `tui` / `serve` 特性（`default = ["tui", "serve"]`）。 |
| `tdl-tui` | 六视图全屏终端 UI（`ratatui`、`crossterm`），共用 `tdl-core::text` 中的宽度工具函数。 |
| `tdl-serve` | 回环地址上的 HTTP/1.1 字节范围服务器（`hyper`），为 `tdln dl --serve` 提供支持。 |
| `tdl-engine` | 无界面核心：自适应分块调度器、`.part` 磁盘 I/O、事件总线，以及各命令服务（`dl`、`up`、`fwd`、`chat`、`auth`、`backup`、`update`、`doctor`）。 |
| `tdl-storage` | 单写入者 SQLite WAL 持久化（`tdln.sqlite`）、崩溃后核对、`SecretStore`（系统钥匙串或 `vault.enc`）以及 `.backup.tdln` 归档。 |
| `tdl-core` | 纯领域类型：状态机、`SafePath`、安全的 `TemplateRenderer`、CJK/ZWJ/双向文本的显示宽度、Telegram 链接与导出文件解析器，以及 `tdata` 读取器。 |
| `tdl-protocol` | 基于 `grammers` 0.12 的 MTProto 2.0 层：会话、按 DC 划分的媒体连接池、CDN 客户端、文件引用刷新、Takeout、代理和 SNTP。 |
| `tdl-testkit` | `tdl-mock-dc` 二进制，以及通过 HTTP/JSON（`/v1/*`）控制的进程内 MTProto、代理、SNTP 和更新模拟服务器。 |
| `tdl-bench`（`benches/rust_baseline`） | 独立的基准测试工具，涵盖吞吐量、内存占用、故障恢复和 TUI 帧预算（[基准测试](benchmarks.md)）。 |

## 依赖图与边界

```text
                  tdl-cli  (binary: tdln; optional features: tui, serve)
                /    |     \
          tdl-tui    |    tdl-serve
                \    |     /
                 tdl-engine
                     |
                 tdl-storage
                     |
                  tdl-core
                     |
                tdl-protocol ---> grammers-* (pub(crate))
```

这条链表示分层关系：每个 crate 都可以依赖它下方的任意 crate，而不只是紧邻的下一层。`tdl-core` 重新导出了 `tdl-protocol` 的线路层值类型，因此会链接协议栈，而 `grammers-*` 类型仍然是 `tdl-protocol` 私有的。

- **无界面核心**：`tdl-protocol`、`tdl-core`、`tdl-storage` 和 `tdl-engine` 从不依赖 `clap`、`ratatui`、`crossterm` 或任何 HTTP 服务器 crate。以 `--no-default-features` 构建 `tdl-cli` 会彻底去掉 `tdl-tui`、`tdl-serve` 和 `ratatui`。
- **不泄漏 `grammers-*`**：上游 `grammers-*` 类型在 `tdl-protocol` 内部保持 `pub(crate)`；下游 crate 面向 `MtprotoBackend`、`MediaPool`、`TdlSession`、`SessionSnapshot`、`ProxyConfig` 以及领域 DTO 编程。
- **纯 Rust 的 TLS 与 SQLite**：`deny.toml` 禁用了 `openssl` / `openssl-sys`（TLS 由 `rustls` + `ring` + `rustls-native-certs` 负责；`grammers-session` 关闭 `default-features` 以去掉 `libsql`）。

## 协议层（`tdl-protocol`）

`MtprotoBackend` 组合了连接、会话查询、消息发送、账号认证和数据导出五组接口。只需一组能力的调用方可直接使用 `ConnectionBackend`、`ChatBackend`、`MessageSender`、`AuthBackend` 或 `TakeoutBackend`。

设计依据与分帧测算见 [ADR 0001](adr/0001-protocol-backend.md)。

- **隔离的媒体连接池（`lanes.rs`、`grammers_backend/media_pool.rs`）**：控制类 RPC 运行在主 `SenderPool` 上，文件分块则从 `MediaLanePool`（每个 DC `1..=64` 条通道，通过 `--pool` 设置，默认 `8`）租用专用的 TCP 连接（`LaneLease`）。每条通道使用自己的 MTProto `session_id`，采用带 CRC32 校验的 `transport::Full` 分帧，有 `media_only` 端点时固定使用这些端点；在外部 DC 上会执行 `PQInnerDataDc`（`dc = -|dc_id|`）握手以及 `exportAuthorization` / `importAuthorization`。控制后端与媒体连接池共用同一张按 DC 划分的锁表（`DcLocks`），因此即使某条通道和某个控制 RPC 同时首次访问一个新的 DC，该 DC 的授权密钥也只会创建一次。
- **512 KiB 分块规则（`chunk.rs`）**：`upload.getFile` 强制要求 `4096` 字节对齐、请求范围限定在单个 `1 MiB` 区间内，以及 `MAX_DOWNLOAD_CHUNK_SIZE = 524_288`（512 KiB）。文件超过 10 MiB 时，上传从 `upload.saveFilePart` 改用 `upload.saveBigFilePart`。
- **CDN、代理与容错（`cdn/`、`proxy/`、`fileref.rs`、`takeout.rs`、`ntp.rs`）**：`cdn/` 校验来自 `help.getCdnConfig` 的 RSA 指纹，原地解密 AES-256-CTR，经由已授权的主 DC 通道缓存并校验 SHA-256 `FileHash` 块，不匹配时回退到 `upload.getFile`。`proxy/` 通过一个需要认证的 `127.0.0.1:0` SOCKS5 监听器桥接 `socks5://`、`socks5h://`、`http://` 和 `https://`（由 `rustls` 校验）。

## 领域与存储（`tdl-core`、`tdl-storage`）

- **`tdl-core`**：定义传输生命周期状态、`TemplateRenderer`（`template.rs`）、基于 UAX #29 的显示宽度截断（`text.rs`）、Telegram 链接解析（`links.rs`）、从 Desktop 导出文件中收集消息 ID（`export.rs`）、有界的 `tdata/` 读取器，以及对符号链接安全的路径约束（`path.rs`）。
- **`tdl-storage`**：所有写入都经由单个后台 WAL 写入 actor（`writer/`、`journal_mode = WAL`、`synchronous = NORMAL`、`busy_timeout = 5000`），配合缓存的预编译语句（`queries.rs`）和并发读取器（`WalReadPool`）。`reconcile.rs` 在启动时对照已存储的 `ChunkBitmap` 校验未完成的 `.part` 文件及其 4 KiB 文件头的 CRC32。`secrets/` 把授权密钥隔离存放在系统钥匙串或 `vault.enc` 中，`backup/mod.rs` 负责管理 `.backup.tdln` / `.backup.tdln.enc` 快照。

## 传输引擎与前端（`tdl-engine`、`tdl-serve`、`tdl-tui`、`tdl-cli`）

- **自适应调度（`scheduler/`、`adaptive.rs`、`rate_limit.rs`）**：同时执行 `--limit`、`--threads`、`--pool` 和 Telegram `appConfig` 的上限。AIMD 控制器借助 EWMA RTT 跟踪调整每个 DC 的并发数，`CooldownRegistry` 分别按 DC 和 peer 记录 `FLOOD_WAIT` 窗口（单个分块遇到几次 `FLOOD_WAIT` 后放弃，而针对非会员的限速 `FLOOD_PREMIUM_WAIT` 总是等待后继续），`plan_gap_chunks` 在续传时只拉取缺失的字节范围。
- **有界磁盘 I/O（`disk/`、`transfer_lock.rs`）**：协调单实例传输锁（`tdln.transfer.lock`），按偏移位置（Unix 上用 `pwrite`，Windows 上先 `seek` 再 `write_all`）把分块写入 每个任务专用的 `.tdln.<32 位十六进制任务 ID>.part`（恢复旧任务时也支持 `<filename>.part`），防止多次批量运行之间出现重复的目标路径冲突，执行 `fsync`，再次校验 `SafePath`、文件身份和长度，最后原子地重命名到目标位置。已知大小的下载会在同一个 SQLite 事务中保存分块 CRC32 和进度位图。续传前会重新读取有校验值的区间，损坏的分块重新下载。如果文件已改名但任务尚未标记完成，启动恢复时也会核对这些分块。旧版没有分块校验值的区间仍按文件长度和文件头校验。只有写完文件才会同步到磁盘，断电仍可能丢失进度。
- **上传续传** — 内核按分片顺序汇总哈希值，计算 SHA-256，并将摘要与远端文件 ID、分片大小一并保存。只有摘要、文件大小、分片布局和源文件元数据都匹配，才会复用已完成的分片。旧记录没有摘要时从头上传。`tdln up` 直接复用检查源文件时算出的分片哈希。
- **事件总线与界面（`events.rs`）**：把合并后的 `EngineEvent` 更新广播给 `tdl-cli` 的行内进度和 `tdl-tui`（`state/`、`worker/`）；`tdl-serve`（`server.rs`、`stream.rs`、`cache.rs`）则以按块的 singleflight 合并方式串流白名单内的媒体。
- **界面状态** — `TuiApp` 在分发后台消息前先检查会话和命名空间。`state/views.rs` 分别保存登录、账号、聊天、传输列表和网络状态。切换账号会清空旧账号的视图数据，同时保留登录请求序号，以便识别迟到的回复。

## 另请参阅

- [ADR 0001：协议后端](adr/0001-protocol-backend.md) · [安全设计](security.md) · [基准测试](benchmarks.md) · [测试](testing.md)
