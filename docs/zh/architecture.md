# 架构

[English](../architecture.md) · **简体中文**

> 本文译自英文版，如有出入以[英文版](../architecture.md)为准。

`tdln` 的代码如何组织，以及一次传输中会发生什么。做较大的改动之前，请先阅读本文。

- [Crate 一览](#crate-一览)
- [Crate 之间的规则](#crate-之间的规则)
- [下载与续传](#下载与续传)
- [上传与送达](#上传与送达)
- [并发与限速](#并发与限速)
- [与 Telegram 的连接](#与-telegram-的连接)
- [存储](#存储)
- [事件与界面](#事件与界面)

## Crate 一览

```text
                  tdl-cli  (binary: tdln; optional features: tui, serve, mcp)
                /    |     \
          tdl-tui    |    tdl-serve
                \    |     /
                 tdl-engine
                     |
                 tdl-storage
                     |
                  tdl-core
                     |
                tdl-protocol ---> grammers
```

每个 crate 可以使用它下方的所有 crate，不限于紧邻的一个。

| Crate | 职责 |
|---|---|
| `tdl-cli` | `tdln` 命令：选项、文本和 JSON 输出、进度和退出码。 |
| `tdl-tui` | 全屏界面，基于 `ratatui` 和 `crossterm`。 |
| `tdl-serve` | `dl --serve` 的本地 HTTP 服务器，基于 `hyper`。 |
| `tdl-engine` | 调度器、磁盘读写、事件，以及每个命令对应的服务。 |
| `tdl-storage` | SQLite 数据库、会话密钥、崩溃后的恢复和备份。 |
| `tdl-core` | 共用类型、传输状态、安全路径、文件名模板、文字宽度、链接、导出的列表，以及 Telegram Desktop 数据的读取。 |
| `tdl-protocol` | 基于 `grammers` 的 MTProto：会话、媒体连接、CDN、代理、Takeout 和 SNTP。 |
| `tdl-testkit` | `tdl-mock-dc`，模拟 Telegram 服务器、代理、时间服务器和更新服务器。 |

`benches/rust_baseline` 是[基准测试](benchmarks.md)。它是单独的工作区，这样平时编译时不会编译它的依赖。

### 共用的依赖功能

同一个依赖，启用的功能每有一种不同的组合，Cargo 就要再编译一份。`cargo test -p tdl-core` 和 `cargo test -p tdl-engine` 需要的组合不同，原本会各自编译一份 `tokio`、基于它的库，以及我们自己的 crate。

`crates/workspace-hack` 避免了这种重复。它没有代码，只列出整个工作区用到的依赖功能。每个 crate 都把它列为开发依赖（dev-dependency），所以测试编译都使用同一种组合。

- **清单由 [`cargo hakari generate`](https://docs.rs/cargo-hakari) 生成。** 清单过期不会造成错误，只是有些依赖又会编译多份。
- **程序不会带上这些功能，** 因为 `cargo build` 和 `cargo install` 不使用开发依赖。例外是 `cargo build --workspace`，它会选中 `workspace-hack` 本身。如果程序需要某个功能，却没有任何 crate 声明它，测试发现不了，所以 CI 还会检查不含测试的 `tdl-cli`。
- **新的 crate** 要在 `[dev-dependencies]` 中加上 `workspace-hack.workspace = true`。

## Crate 之间的规则

- **核心部分不依赖界面。** `tdl-protocol`、`tdl-core`、`tdl-storage` 和 `tdl-engine` 不依赖 `clap`、`ratatui`、`crossterm` 或 HTTP 服务器。使用 `--no-default-features` 时，`tdl-cli` 不包含全屏界面和串流服务器。
- **`grammers` 只在 `tdl-protocol` 内部使用。** 只有模拟服务器也用到它的一部分。其他 crate 使用它自己的类型和 trait，例如 `MtprotoBackend`、`MediaPool` 和 `SessionSnapshot`。选择 `grammers` 的原因见 [ADR 0001](adr/0001-protocol-backend.md)。
- **代码只要求它需要的能力。** `MtprotoBackend` 由 `ConnectionBackend`、`ChatBackend`、`MessageSender`、`AuthBackend` 和 `TakeoutBackend` 组成。只需要其中一项的服务，就使用对应的 trait。
- **不用 `unsafe`，不用 OpenSSL。** TLS 使用 `rustls`。两者由 lint 和 `deny.toml` 检查。

## 下载与续传

*代码：`crates/tdl-engine/src/scheduler/`、`crates/tdl-engine/src/disk/`*

1. **计划。** 服务找到消息，应用过滤条件和模板，确定每个文件的路径。两个文件的路径相同就是冲突，后一个会在传输开始前失败。
2. **加锁。** 每个目标文件有自己的锁，两个进程不会同时写同一个文件。传输期间还持有共享锁：有传输在运行时，`recover` 会拒绝执行，同一账号的 `logout` 也会拒绝执行。
3. **下载。** 调度器并行请求分块，每块最大 512 KiB。每个分块直接写入隐藏文件 `.tdln.<task-id>.part` 中的对应位置。
4. **记录。** 数据库在同一个事务中保存已收到的分块和每块的 CRC32。
5. **完成。** 分块全部到齐后，引擎把文件同步到磁盘，检查路径、文件本身和长度，再改为最终名称。

续传时，引擎从磁盘读取已记录的分块并核对 CRC32，只请求缺失和损坏的部分。如果进程在改名之后、最后一次写入数据库之前停止，下次启动时会先检查改名后的文件，再把任务标记为完成。

引擎首次收齐文件头后会立即提交文件头校验和。续传时，如果已核对过保存的文件头校验和，新增的第一个分块就和后续分块一起批量提交。若进程在提交前停止，下次续传可能会重新请求这批分块，上一次已提交的进度仍然有效。

这个设计有两个限制：

- 只有完成的文件才会同步到磁盘，所以断电可能会丢失一部分进度。校验和能发现丢失的内容。
- 没有校验和的旧版本留下的下载也能继续，但只检查长度和文件头。

## 上传与送达

*代码：`crates/tdl-engine/src/services/up/`*

发送前，引擎会扫描输入目录，合并文件列表后统一排序。遍历目录和准备文件时，每处理一项都会检查是否已取消。

上传分为两步：发送文件的各个部分，然后发送消息。

**文件部分。** 数据库保存远程文件的 ID、每部分的大小，以及按顺序对所有部分的哈希计算出的 SHA-256 摘要。只有这些信息和源文件都没有变化，下次运行才会复用已上传的部分。

**消息。** 发送消息之前，服务先保存一份回执，收到 Telegram 的答复后再确认。回执涵盖账号、目标、话题、文件、说明文字和相册。重复执行命令时，就靠它判断哪些已经送达。如果没有收到答复，回执会保持未确认状态，`tdln` 不会自动重发，因为消息可能会重复。

`--rm` 只在回执确认后才删除文件，而且文件内容必须仍与已发送内容的摘要一致。

## 并发与限速

*代码：`crates/tdl-engine/src/` 中的 `adaptive.rs` 和 `rate_limit.rs`*

`--limit`、`--threads` 和 `--pool` 与 Telegram 在 `appConfig` 中公布的限制一起决定上限。在上限之内，每个数据中心有一个控制器调整并行请求数：响应时间稳定时逐渐增加，响应变慢或 Telegram 限速时立即减少。

Telegram 有三种暂停：

| 错误 | 含义 | 处理方式 |
|---|---|---|
| `FLOOD_WAIT` | 请求过多 | 等待。出现几次后，该分块失败。 |
| `FLOOD_PREMIUM_WAIT` | 非 Premium 账号的限速 | 始终等待并继续。 |
| `SLOWMODE_WAIT` | 目标聊天开启了慢速模式 | 等待。出现几次后，该消息失败。 |

暂停会影响使用同一个数据中心或聊天的所有传输，其他传输不受影响。

## 与 Telegram 的连接

*代码：`crates/tdl-protocol/src/`*

- **媒体使用单独的连接。** 普通请求使用主连接。文件分块使用连接池，每个数据中心最多 64 个连接，默认 8 个，这样大文件传输不会阻塞其他请求。
- **每个数据中心一个密钥。** 每个连接有自己的 MTProto 会话，但共用该数据中心的密钥。媒体专用服务器有自己的密钥。即使多个连接同时首次访问某个数据中心，锁也能保证密钥只创建一次。
- **分块大小。** 下载请求必须按 4 KiB 对齐，不能跨越 1 MiB 的边界，每次最多 512 KiB。超过 10 MiB 的上传使用 Telegram 的大文件接口。
- **CDN。** 来自 CDN 服务器的数据块在解密后，会与 Telegram 自有服务器提供的摘要核对。如果某个数据块不一致，对应的分块会改从 Telegram 自有服务器下载。
- **引用过期。** Telegram 的文件引用会过期。客户端从原消息获取新的引用，并确认仍是同一个文件。
- **代理。** 所有类型的代理都经过 `127.0.0.1` 上的一个小型 SOCKS5 桥接，由随机凭据保护。

## 存储

*代码：`crates/tdl-storage/src/`*

- **只有一个写入者。** 所有写入都经过一个后台任务，由它合并成事务。读取使用各自的连接并行进行。SQLite 使用 WAL 模式。
- **恢复。** 命令连接时，如果没有其他传输在运行，会把未完成的文件与数据库核对。
- **密钥单独存放。** 会话密钥不会进入数据库。见[安全设计](security.md#会话密钥)。

## 事件与界面

*代码：`crates/tdl-engine/src/events.rs`*

引擎发布事件，不关心谁在接收。CLI 的进度显示、`--progress-jsonl` 和全屏界面都使用同一个事件流。相隔很近的更新会合并。跟不上的接收者会收到通知，然后重新得到完整的状态。

全屏界面在后台任务中执行操作。每个应答都带有所属的账号和会话，所以切换账号后，上一个账号迟到的应答会被丢弃。

串流服务器按需读取数据块。如果多个播放器同时请求同一个数据块，只会读取一次。
