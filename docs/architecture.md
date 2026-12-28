# Architecture

**English** · [简体中文](zh/architecture.md)

How the code of `tdln` is organized, and what happens during a transfer. Read this before you make a larger change.

- [Crates](#crates)
- [Rules between crates](#rules-between-crates)
- [Download and resume](#download-and-resume)
- [Upload and delivery](#upload-and-delivery)
- [Concurrency and rate limits](#concurrency-and-rate-limits)
- [Connections to Telegram](#connections-to-telegram)
- [Storage](#storage)
- [Events and interfaces](#events-and-interfaces)

## Crates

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

A crate may use every crate below it, not only the next one.

| Crate | Responsibility |
|---|---|
| `tdl-cli` | The `tdln` command: options, text and JSON output, progress lines, and exit codes. |
| `tdl-tui` | The fullscreen interface, built on `ratatui` and `crossterm`. |
| `tdl-serve` | The local HTTP server for `dl --serve`, built on `hyper`. |
| `tdl-engine` | The scheduler, disk access, events, and one service for each command. |
| `tdl-storage` | The SQLite database, session keys, recovery after a crash, and backups. |
| `tdl-core` | Shared types, transfer states, safe paths, file name templates, text width, links, exported lists, and the Telegram Desktop reader. |
| `tdl-protocol` | MTProto on top of `grammers`: sessions, media connections, CDN, proxies, Takeout, and SNTP. |
| `tdl-testkit` | `tdl-mock-dc`, a mock of Telegram's servers, proxies, time server, and update server. |

`benches/rust_baseline` holds the [benchmarks](benchmarks.md). It is a separate workspace, so that normal builds do not compile its dependencies.

### Shared dependency features

Cargo compiles a dependency again for every different set of features. `cargo test -p tdl-core` and `cargo test -p tdl-engine` need different sets, so each would get its own copy of `tokio`, of the libraries built on it, and of our own crates.

`crates/workspace-hack` prevents this. It has no code, only a list of the dependency features that the workspace uses. Every crate has it as a dev-dependency, so all test builds use the same set.

- **[`cargo hakari generate`](https://docs.rs/cargo-hakari) writes the list.** An outdated list breaks nothing, but some dependencies are compiled more than once again.
- **Programs do not get these features,** because `cargo build` and `cargo install` ignore dev-dependencies. The exception is `cargo build --workspace`, which selects `workspace-hack` itself. The tests cannot show that a program needs a feature that no crate asks for, so CI also checks `tdl-cli` without its tests.
- **A new crate** needs `workspace-hack.workspace = true` in its `[dev-dependencies]`.

## Rules between crates

- **The core has no interface.** `tdl-protocol`, `tdl-core`, `tdl-storage`, and `tdl-engine` do not depend on `clap`, `ratatui`, `crossterm`, or an HTTP server. With `--no-default-features`, `tdl-cli` builds without the TUI and the streaming server.
- **`grammers` stays inside `tdl-protocol`.** Only the mock server also uses parts of it. Other crates use its own types and traits, such as `MtprotoBackend`, `MediaPool`, and `SessionSnapshot`. [ADR 0001](adr/0001-protocol-backend.md) explains the choice of `grammers`.
- **Code asks only for what it needs.** `MtprotoBackend` combines `ConnectionBackend`, `ChatBackend`, `MessageSender`, `AuthBackend`, and `TakeoutBackend`. A service that needs one of them uses that trait.
- **No `unsafe`, no OpenSSL.** TLS uses `rustls`. The lints and `deny.toml` enforce both.

## Download and resume

*Code: `crates/tdl-engine/src/scheduler/`, `crates/tdl-engine/src/disk/`*

1. **Plan.** The service finds the messages, applies filters and the template, and gives each file a path. Two files with the same path are a conflict, and the second one fails before anything is transferred.
2. **Lock.** Each destination file has its own lock, so that two processes never write the same file. A transfer also holds shared locks: while one is active, `recover` refuses to run, and so does `logout` for the same account.
3. **Fetch.** The scheduler requests chunks of up to 512 KiB in parallel. Each chunk is written at its place in the hidden file `.tdln.<task-id>.part`.
4. **Record.** The database stores which chunks have arrived, together with a CRC32 for each, in one transaction.
5. **Finish.** When all chunks are there, the engine syncs the file, checks its path, identity, and length, and renames it to its final name.

When a download continues, the engine reads the recorded chunks from disk and compares their CRC32. It requests only the missing and damaged ones. If a process stopped between the rename and the last database write, the next start checks the renamed file before it marks the task as finished.

The engine commits the first complete header checksum immediately. When it resumes a file with a verified header, it batches the first new chunk with the rest. If the process stops before the batch commits, the next attempt may fetch those new chunks again. The last committed checkpoint still applies.

Two limits follow from this design:

- Only the finished file is synced to disk, so a power failure can cost some progress. The checksums find what was lost.
- Downloads from versions without checksums continue too, but only their length and header are checked.

## Upload and delivery

*Code: `crates/tdl-engine/src/services/up/`*

Before sending anything, the engine scans the input folders and sorts the combined file list once. It checks for cancellation between directory entries and while preparing each file.

An upload has two parts: sending the file parts, and sending the message.

**Parts.** The database stores the ID of the remote file, the part size, and a SHA-256 digest over the hashes of all parts in order. A later run reuses the parts only if all of these and the source file still match.

**Message.** Before it sends a message, the service saves a receipt, and confirms it after Telegram answers. The receipt covers the account, destination, topic, files, caption, and album. This is how a repeated command knows what was delivered. If the answer is lost, the receipt stays open, and `tdln` refuses to send the message again on its own, because it might arrive twice.

`--rm` deletes a file only after a confirmed receipt, and only if its content still has the digest of what was sent.

## Concurrency and rate limits

*Code: `adaptive.rs` and `rate_limit.rs` in `crates/tdl-engine/src/`*

The options `--limit`, `--threads`, and `--pool` set upper bounds, together with the limits that Telegram publishes in `appConfig`. Within them, a controller for each data center adjusts the number of parallel requests: it raises the number slowly while response times are stable, and cuts it when they grow or Telegram pushes back.

Telegram has three kinds of pauses:

| Error | Meaning | Reaction |
|---|---|---|
| `FLOOD_WAIT` | Too many requests | Wait. The chunk fails after a few of them. |
| `FLOOD_PREMIUM_WAIT` | Speed limit for accounts without Premium | Always wait and continue. |
| `SLOWMODE_WAIT` | Slow mode in the destination chat | Wait. The message fails after a few of them. |

A pause applies to all transfers that use the same data center or chat. Others continue.

## Connections to Telegram

*Code: `crates/tdl-protocol/src/`*

- **Separate connections for media.** Normal requests use the main connection. File chunks use a pool of up to 64 connections per data center, 8 by default, so that a large transfer does not block other requests.
- **One key per data center.** Each connection has its own MTProto session but shares the key of the data center. Media-only servers have a key of their own. A lock makes sure that the key is created only once, even if several connections reach a new data center together.
- **Chunk size.** A download request must be aligned to 4 KiB, stay inside a 1 MiB block, and ask for at most 512 KiB. Uploads above 10 MiB use Telegram's method for big files.
- **CDN.** Blocks from CDN servers are decrypted and compared with digests from Telegram's own servers. If a block does not match, that chunk is downloaded from Telegram's own servers.
- **Expired references.** Telegram's references to files expire. The client gets a new one from the original message and checks that it is still the same file.
- **Proxies.** All proxy types go through a small SOCKS5 bridge on `127.0.0.1` that is protected with random credentials.

## Storage

*Code: `crates/tdl-storage/src/`*

- **One writer.** All writes go through one background task that groups them into transactions. Reads run in parallel on their own connections. SQLite runs in WAL mode.
- **Recovery.** When a command connects and no other transfer is running, unfinished files are compared with the database.
- **Secrets are separate.** Session keys never reach the database. See [Security design](security.md#session-keys).

## Events and interfaces

*Code: `crates/tdl-engine/src/events.rs`*

The engine publishes events and does not know who listens. The progress lines of the CLI, `--progress-jsonl`, and the TUI all use the same stream. Updates that arrive close together are merged. A listener that falls behind is told so, and gets the full state again.

The TUI does its work in a background worker. Each answer carries the account and session that it belongs to, so a late answer for the previous account is dropped after a switch.

The streaming server fetches blocks on demand. If several players ask for the same block at once, it is fetched only once.
