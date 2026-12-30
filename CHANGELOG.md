# Changelog

All notable changes to **tdl-next** (`tdln`) are documented in this file.

The format follows [Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [0.2.6] - 2026-12-30

### Highlights

- **Connect an assistant without giving it a shell.** The new [MCP server](docs/installation.md#mcp-server) can list chats, read messages and download files. Only `tdln mcp --allow-send` enables the upload and forward tools. You can [limit which chats and folders it can use](docs/security.md#limits-for-scripts-and-ai-agents).
- **Read recent messages in a script.** Find a chat with `tdln chat ls --name telegram --max 5`, then pipe the JSON from `tdln chat export -c @telegram -T last -i 10 --all --with-content -o -` directly to another program.
- **Open a stream in `mpv`.** [`dl --serve`](docs/guide.md#stream-to-a-media-player) prints up to 20 stream URLs and an `mpv` command you can copy. The command contains your access token. Keep it private.
- **Restore a backup when local storage is damaged.** [`recover --replace-corrupt`](docs/guide.md#back-up-accounts-or-move-to-another-machine) verifies the backup first, then moves files with confirmed structural damage into a private folder. It reports the paths even if the import stops. A wrong passphrase or a newer file format does not trigger a move.

### Upgrade notes

- **Check upload paths.** `up` refuses files in the [data directory](docs/guide.md#where-tdln-keeps-its-data), even when you upload a parent folder. This protects the session vault, its key and the database. Copies elsewhere are outside this protection.
- **Check exit codes in scripts.** Missing sign-in credentials now return `3`. Blocked extension installs and upgrades return `1` even with `--dry-run`. A valid removal preview still returns `0`.
- **Use chat options with `dl --chat`.** Combining `--topic`, `--incremental` or `--watch` with `--url` or `--file` now returns usage error `2` before sign-in.

### Added

- `tdln skill` prints the agent guide for the installed version. Claude Code can also install the [skill as a plugin](docs/installation.md#ai-agent-skill). The guide tells agents to treat messages, captions and names as data and to look up individual commands with `tdln schema`.
- `chat ls --name` matches chat names and usernames regardless of case. `--max` limits the number of matches. The command only fetches topics for forums in the result.
- Both `chat export` and `chat users` accept `-o -`. They finish the export before printing it, so a failed request leaves no partial JSON on standard output.
- With `--json` or `--jsonl`, the startup record for `dl --serve` lists every stream in `items`. The token stays out of the URLs.
- In the [TUI](docs/tui.md#manage-accounts), press `c`, `Q` or `i` to add an account. If the current profile has no credentials, the TUI asks before clearing that profile and its tasks so you can sign in again. Empty search results now explain how to clear the filter.

### Changed

- CLI and TUI errors suggest what to try next for sign-in, proxy, rate limit and permission problems. With `--json-errors`, a `hint` can suggest a similar option or explain which values are valid without echoing your input. Verbose mode can add `detail`.
- Resuming a download verifies the partial file once, reuses the verified header and saves new chunks together at the next checkpoint. Interrupting verification leaves the partial file available for another attempt.
- `doctor` reports unsupported database and vault versions before startup. Checking a newer database leaves its journal files intact.

### Fixed

- Chat and thread exports continue past pages that contain only filtered messages. `chat export -T id` stops at the lower ID even when a service message falls on that boundary.
- Late progress updates no longer make paused, failed, canceled or completed transfers look active. The TUI shows progress again after a resume or `--restart`, even if it missed the transition.
- Canceling `up` during a directory scan stops further file inspection. If an earlier upload has no delivery confirmation, the error now names the file to check in the chat before retrying.
- `dl --dry-run` rejects a destination that is a dangling symbolic link, just as the download does.
- `Ctrl+C`, `SIGTERM` and `SIGHUP` can stop commands blocked on a full output pipe. Canceling an MCP call or closing the server also stops its child commands, including on Windows.
- Help, shell completions and `capabilities` for `tdln mcp` list only supported options. Use `TDLN_*` environment variables to configure the server.

### Security

- `TDLN_READ_ONLY=1` blocks sending to Telegram. Downloads, exports and `--dry-run` previews still work.
- `TDLN_ALLOWED_CHATS` restricts sources and destinations to a list of `Target` values from `chat ls`. The CLI and TUI show only those chats.
- `TDLN_ALLOWED_DIRS` restricts upload sources and the destinations of downloads, exports and backups. See [how to set these limits](docs/security.md#limits-for-scripts-and-ai-agents).
- Linux builds use `zbus` 5.19.2 and `zvariant` 5.15.2 in the system keyring backend. These updates address [RUSTSEC-2026-0724](https://rustsec.org/advisories/RUSTSEC-2026-0724.html), [RUSTSEC-2026-0740](https://rustsec.org/advisories/RUSTSEC-2026-0740.html) and [RUSTSEC-2026-0741](https://rustsec.org/advisories/RUSTSEC-2026-0741.html).

## [0.2.5] - 2026-12-24

### Highlights

- **Download a whole chat with one command.** `dl --chat CHAT` needs no exported message list any more. Add `--topic ID` for one forum topic, or for the comments on a channel post.
- **Keep a copy up to date.** `--incremental` takes only what is new since the last run and retries what failed. `--watch SECONDS` keeps running and downloads new messages as they arrive. See the [guide](docs/guide.md#keep-a-local-copy-up-to-date).
- **Save space on videos.** `--video-quality 720p` downloads a smaller version of the videos that Telegram converted to several qualities.
- **Check a transfer before it runs.** Save a dry run of `dl`, `up` or `fwd`, review it, and pass it back with `--expect-plan`. If a fresh preview differs, the command stops before it transfers or removes a file ([#8](https://github.com/beautifulrem/tdl-next/issues/8)).

### Added

#### Downloads

- `dl --incremental` keeps a separate position for each account, chat, topic and set of filters. Finished files can be moved, renamed or deleted without being downloaded again. `--restart` starts again from the first message.
- With `--watch`, a network error or a failed file is tried again at the next interval. Runs that found nothing print nothing.
- `--video-quality` takes the best version that is not above the quality you ask for, or the lowest one if all are above it. The file name starts with the quality, such as `720p_clip.mp4`.
- File name templates have `.DialogTitle`, the name of the chat, and can format dates. For example, `{{ formatDate .MessageDate "%Y-%m" }}/` at the start of a template puts each month in its own folder. See [File name templates](docs/filtering-and-templates.md#file-name-templates).

#### Saved plans and JSON output

- `--expect-plan FILE` accepts a `dl` or `fwd` preview made with `--dry-run --json`, or an `up` preview made with `--dry-run --plan`. If the plan no longer fits, the error lists what changed. See [Run only a reviewed plan](docs/automation.md#run-only-a-reviewed-plan).
- `dl`, `up` and `fwd` also print their JSON result when a run stops early after it finished something, with `incomplete: true`. A script can see what is done and what is left.
- `dl` results name the chat and message of each finished file. Each failed one has an error `code`, `retryable` and, if known, `retry_after`.
- `up` results list the files that an earlier run already delivered in `skipped`, with their message IDs.
- `fwd` results list each source message or album with the message IDs it was sent as.
- `tdln schema` includes the JSON Schema of the `dl`, `up` and `fwd` results.

#### Installation

- `tdln` can be installed with [Homebrew](docs/installation.md#homebrew) and [Scoop](docs/installation.md#scoop).
- `tdln update` recognizes Scoop and winget installs and shows the command that updates them.

### Changed

- The JSON output of `dl --dry-run` and `fwd --dry-run` now includes your account ID and namespace, and `dl` previews list each skipped message. Check it before you share a preview.
- When output is not a terminal, the progress line for a finished upload starts with `uploaded:` instead of `done:`, because its message has not been sent yet. Scripts that read these lines need the new word.

### Fixed

#### Downloads

- On macOS, `dl` can save new files to FAT and exFAT disks. Every download there failed with "Operation not supported" after the last byte, unless `--overwrite` was set.
- `filenamify` in a custom `--template` keeps the extension when it shortens a name longer than 100 characters. It used to cut the extension off.

#### Uploads with `--rm`

- Ctrl+C stops the check of a large file before it is deleted. The file stays, and the next `up` finishes the removal.
- Repeating a run that was interrupted while it deleted files now succeeds, sends what is left and lists the deleted files in `removed_files`. It used to finish the removal and then fail because those files were missing.
- If an interrupted run cannot delete or restore a file, the next `up` says where it is. The file has a hidden name (`.tdln-rm-*.tmp`), and nothing mentioned it before.

## [0.2.4] - 2026-12-16

### Highlights

- **Sign in on headless Linux.** If Secret Service has no writable default collection, a new login can use the encrypted `vault.enc` file. Existing accounts keep their original credential store ([#6](https://github.com/beautifulrem/tdl-next/issues/6)).
- **Keep partial downloads after a failed refresh.** When a file changes during a download, `tdln` saves the new metadata and clears the old progress and checksums in one transaction. If the transaction fails, the original `.part` file and progress remain available for retry.
- **Download a search result right away.** In the TUI’s Chats view, press `d` on a visible match while the search continues through older messages. A failed refresh preserves the list, selection and position in the chat history.

### Changed

- The npm launcher now requires **Node.js 22 or later**. Standalone binaries and Docker images have no Node.js dependency.
- Audio uploads include the measured duration, rounded to the nearest second with a one-second minimum. If the duration is unknown, `tdln` sends the file as a document. MP4 uploads advertise streaming only when the movie metadata (`moov`) precedes the first media payload (`mdat`).

### Fixed

#### Transfers and exports

- Downloads start a replacement file with a fresh first chunk before fetching the rest in parallel, even if the new file has the same size. Late CDN responses no longer undo a data center migration.
- Startup recovery skips tasks another process has changed. Canceling a paused download uses the staging path recorded at cancellation and leaves the old path alone if the task moved.
- Downloads, `chat export` and `chat users` check for cancellation after the final flush and before replacing the destination.
- If Telegram fails to close a Takeout session, `tdln` shows a warning and keeps the original download or export result.
- Uploads and forwards check that Telegram returned a distinct positive message ID for every item. An unresolved upload receipt keeps the source files in place, even with `--rm`, and blocks automatic resending. Check the destination chat before using `--restart` to resend the entire batch.
- A late upload failure can no longer overwrite a newer receipt. If restoring the previous receipt also fails, the error includes both failures.
- Concurrent `dl --serve` requests for the same block share the read. A failure or cancellation releases waiting clients so they can retry.

#### Accounts and backups

- `tdln account ls`, account switching in the TUI and backups use each account’s saved keychain or vault binding. The CLI lists readable accounts and warns on `stderr` about inaccessible ones. Backups still require access to every account.
- `tdln recover` reports an unreadable backup header before asking for a passphrase. If recovery fails after changing credentials, it attempts to restore them in reverse order and reports any rollback failure alongside the original error.

#### Configuration, terminal and updates

- Invalid environment settings and unreadable proxy CA files leave the active configuration intact.
- On Unix, a key pressed during a resize takes effect without an extra keystroke. Prompts redraw in place, expired QR codes show zero seconds remaining, and disabling true color restores the selected palette.
- The TUI confirms `s` to skip a release only after the choice is saved. If the worker queue is full or the write fails, press `u` to reopen the offer and try again.
- Linux memory statistics use the system page size when reading `/proc/self/statm`.
- The installers and `tdln update` require a single checksum for the selected archive. Canceling an update during extraction leaves the installed executable in place.

## [0.2.1] - 2026-12-13

### Highlights

- **Browse beyond the latest 50 messages.** Scroll to the bottom of the Chats media pane to load older files. Use `PageUp` and `PageDown` to move one screen at a time in either pane.
- **Search older media.** Press `/`, type a filename fragment or message ID and press `Enter`. Scroll for more matches or press `Esc` to clear the search.
- **Track progress.** The media pane shows how many messages have been checked and when the search reaches the end of history. If loading fails, press `↓` at the bottom to retry without losing the current list.

### Fixed

- Chats continues past pages containing only text, so older attachments remain reachable. If two pages overlap, each message appears once.

### Performance

- With a search active, Chats checks only newly loaded messages for matches and renders just the visible rows.

## [0.2.0] - 2026-12-13

### Highlights

- **Preview transfers before committing.** Run `tdln dl --dry-run --json` or `tdln up --dry-run --json` with your usual arguments to check file paths, destinations and skips. Upload previews also show which files `--rm` would remove.
- **Resume large transfers with confidence.** For known-size downloads, recorded checksums identify damaged chunks so the downloader can fetch them again and keep the verified bytes. Uploads check content even when a replacement file has the same size and modification time.
- **Separate progress from results.** Use `--progress-jsonl` to follow transfers on stderr while reading receipts from stdout. Scripts can inspect flags with `tdln capabilities dl` and check readiness with `tdln doctor --strict --json`.
- **Find media faster.** In the terminal interface, filter a chat's media by filename or message ID without losing the selected chat or its search filter.

### Upgrade notes

- Older unfinished uploads without content digests start from the first part. A legacy download fragment without a verifiable header is left in place while a new download starts separately.
- If a previous upload has an incomplete or unreadable receipt, check the destination before using `--restart`. Restarting can send a second copy.
- A nonempty entry in `NO_PROXY` or `no_proxy` disables automatic proxy selection for all destinations. Use `--proxy` or `TDLN_PROXY` to select one explicitly.
- `dl --serve` now rejects download-only filters, grouping and overwrite options. Remove those flags when starting the HTTP server.

### Added

- `skills/tdl-next/SKILL.md`, an [Agent Skills](https://agentskills.io)-compliant skill for coding agents (Claude Code, Codex, Cursor, Pi, and others) covering JSON-first `tdln` workflows, non-interactive guardrails, and troubleshooting. Installable via `npx skills add beautifulrem/tdl-next` and bundled in the `tdl-next` npm package, indexed from the English and Chinese docs.
- `tdln --version` and `-V` print `tdln <version>` while keeping `tdln version` and `tdln update -v/--version <TAG>`.
- `tdln doctor --strict` exits with code `1` when checks are unhealthy while still writing the full text or JSON report.
- `TDLN_BACKUP_PASSPHRASE` passes a backup or recovery passphrase without putting it in command-line arguments (its value stays hidden in `--help`, and an empty value exits with code `2`).
- Agent CLI: query `tdln capabilities [COMMAND...]` (`schema`) for flags, dependencies and side effects. `--json-errors` reports `retryable` and rate-limit `retry_after` seconds. Download and upload support `--dry-run`, and `--progress-jsonl` streams transfer events separately from receipts. The offline suite executes Skill examples against the mock DC.

### Fixed

- Detect file and directory conflicts in batch download paths before starting transfers, with the same ordering and errors in dry runs.
- Interrupt SQLite lock retries during CLI shutdown, including peer-cache writes and WAL checkpoints blocked by other processes.
- Honor shutdown signals received while closing a command, including backup and recovery, and keep the original command error when one already occurred.
- Expand albums by neighboring messages so gaps in message IDs do not drop downloads or split a forward into separate posts.
- Pin release builds to the event commit and reject manual preview labels that disagree with the selected workspace version.
- Preserve the signal exit code and JSON error category when interrupting `dl --serve` while it waits for the credential store.
- Allow normal upload retries after Telegram explicitly rejects delivery to a closed or deleted topic or requires payment.
- Share upload locks and receipts between General and the default destination, including receipts saved with an explicit topic ID of 1.
- Clamp arbitrarily large byte-range endpoints and suffixes to the file and retain valid ranges alongside out-of-bounds positions.
- Filter the focused media pane by filename or message ID without changing the selected chat, and download the visible row.
- Send uploads and cloned posts to the forum topic root without duplicating the reply ID. Route General posts as ordinary group messages.
- Report explicit authentication rejections during upload as authentication failures and let a later retry proceed after sign-in.
- Accept a bounded number of empty HTTP byte-range list elements without counting them as ranges.
- Preserve each album item's original caption and formatting during cloning, including after staging or reversing the order.
- Recheck legacy download partials after waiting for a task slot and stop if another file has replaced them.
- Omit Last-Modified for Telegram media so replacing an attachment on the same message cannot trigger a stale 304.
- Isolate a rejected download checksum and its bitmap in the same SQLite savepoint so other tasks can still commit.
- Stop automatic resends and source removal when a stored upload receipt is unreadable or has an incomplete set of content checks.
- Leave legacy partials untouched when their header is unverified, including after startup reconciliation resets progress.
- Retire verified legacy .part files on download restart, preserving shared files, other downloads' outputs and replacements that fail header checks.
- Reject empty, oversized or out-of-bounds download checksums before recording any progress.
- Evaluate HTTP validators before serving ranges so stale If-Match requests fail with 412 and unchanged media can return 304 without a read.
- Abort HTTP startup on engine shutdown, including while waiting for the token store, before publishing a listener address.
- Ignore Range on HEAD requests and report the full media length even for malformed or unsatisfiable ranges.
- Reject non-final upload parts that do not divide 512 KiB before sending them to Telegram.
- Keep album forwards intact when single-message links overlap an expanded album in either sort order.
- Keep stopped engine handles from changing account state, reopening takeout or reading further HTTP ranges.
- Cancel service requests on engine shutdown even when callers supply independent tokens, including pending forward retries and source removals.
- Allow the terminal to retry chat and media loads after a temporary session storage error.
- Apply shared flood waits to chat, topic and media browsing in the terminal and recheck the active account before retrying.
- Respect the destination data center's flood wait during media lane setup, CDN hash requests, reuploads and fallback reads.
- Prevent new logins from replacing a restored session with a home data center key and no saved user ID.
- Report a missing home data center endpoint as unhealthy so `doctor --strict` fails instead of silently skipping the probe.
- Keep restored app settings separate from signed-in sessions when the home data center key is missing.
- Warn when a forum topic list is unavailable and mark the affected chat with `topics_error` in JSON and JSONL.
- Keep newer fullscreen network diagnostics and account lists when older refreshes finish late.
- Label the Network clock measurement as an SNTP offset and distinguish the last reading after a failed probe.
- Respect data center cooldowns when refreshing optional queue limits and retry after the wait expires.
- Bound waits for the update notice cache so a busy writer cannot prevent the CLI or fullscreen interface from exiting.
- Measure transfer history from each start or resume without changing the task's original queue order.
- Include group-wide forwarding restrictions in message summaries so forwarding previews and caption checks agree with execution.
- Ignore late chat list responses and errors once a newer fullscreen refresh has started.
- Keep paused and failed download chunk counts aligned with the recorded bytes when the first header flush is interrupted.
- Publish completed upload parts before a pause or failure even when a concurrent rate-limit transition delays progress reporting.
- Continue listing dialogs when a page contains only unavailable groups or channels, keeping them out of the visible list and peer cache.
- Report a failed shared Takeout session if any operation failed or dropped its lease, regardless of completion order.
- Prevent Enter from replacing a queued QR sign-in result while the fullscreen UI is waiting for its next frame.
- Preserve every queued download checksum when rebuilding a damaged SQLite bitmap from in-memory progress.
- Stop waiting for credential locks on interruption without cutting short a write, commit or rollback already in progress.
- Return version check fields at the top level of JSON and JSONL for an unchanged `update --yes`, preserving the existing receipt.
- Recheck the active backend after a Desktop import so a late query against the old session cannot close the new account.
- Keep background session checks consistent while a code or QR login saves and binds its new session.
- Recover fullscreen transfer progress in event order after missed updates without losing work reported by other processes.
- Remove stale inline progress rows after missed completion events while keeping previously observed outcomes in the summary.
- Download, upload and forward previews discard their results if another process replaces the account during planning.
- Album uploads can be retried after preparation fails or is interrupted. Duplicate-send protection begins only when the prepared album is ready for delivery.
- `dl --desc` and `fwd --desc` order messages across chats in both previews and execution. Forwarded albums stay together at their highest message ID.
- The Node launcher respects an explicit npm, pnpm, Bun or Yarn choice when suggesting update commands, including in hoisted package layouts.
- The installers and updater identify the three legacy `tdl` releases before downloading and explain how to run them separately.
- The last flood or slowmode wait still protects other requests when one task runs out of retries. Sends also recheck DC limits after waiting for a chat.
- SNTP offset measurements now use both server timestamps so time spent processing the request does not inflate the reported clock skew.
- HTTP serve sessions now reject an engine or stored-token namespace that differs from the account that prepared the session.
- Shutting down one engine now leaves SQLite available to other engines and callers that still hold the shared storage handle.
- Desktop import verifies the inspected directory and account before saving a session. If the selected Desktop session changes before cleanup, its local files are preserved.
- TUI logout confirmation now targets the exact session shown in the account list. If it was replaced, refresh the list and confirm the new session separately.
- Kernel uploads bind resumed parts to a SHA-256 digest of the inspected part hashes. Replacing a source with a file of the same size and modification time now starts a fresh remote upload.
- `--ntp` help now describes the offset measurement and its startup requirements. Debug logs include the measured offset in milliseconds.
- `chat users` reports when Telegram withholds a basic group's participants, distinguishing hidden lists from a visible group with no bots.
- The TUI clears private account data when another process replaces or removes the open session. Press Enter to reload the namespace before continuing.
- An engine bound to an outdated session can no longer inspect, pause, resume or cancel a replacement account's tasks or delete its staged bytes.
- Chat lists and exports now reject a session that another process has replaced. Recovery and logout cannot change the source account during an export.
- Numeric peer lookup validates the ID range for each peer type before querying or caching it. Large user IDs can no longer select an unrelated cached channel.
- A slowmode wait for a channel no longer delays uploads or forwards to a user or basic group with the same numeric ID.
- TUI shortcuts and mouse actions now operate on the displayed rows and release version, even when worker updates arrive before the next frame.
- Canceling an upload now interrupts waits for the source cleanup lock, including recovery before a new upload.
- Resumed transfers report verified bytes to fresh progress listeners even if the first write or worker setup fails.
- The CLI and TUI now share a single daily reminder for each new release, even when another terminal is waiting for an answer.
- Album downloads and forwards now include adjacent messages when history arrives in short descending pages, including the highest valid message ID.
- `dl --skip-same --rewrite-ext` now checks the rewritten name using the destination filesystem’s case and Unicode rules, preserving matching files even with `--overwrite`.
- An unreadable upload source keeps its cleanup journal until its contents can be checked. A temporary read failure no longer forgets a confirmed delivery.
- `chat ls` adds a copyable `Target` column and JSON `target` field. Same-numbered basic groups, supergroups and users can be selected unambiguously.
- Slowmode notices identify the chat and suppress repeats only for that chat. DC-wide waits retain their own notices.
- Cooldown telemetry and progress events round remaining wait time up to the next whole second.
- Automatic backup names gain a sequence number on collision. Concurrent backups preserve prior archives and report their actual destinations.
- Progress snapshots start a new attempt when the engine claims a task again. A first-chunk failure no longer shows a previous upload's byte count.
- Desktop import skips missing account files left in the shared index after another account was removed. Unreadable and corrupt accounts still report errors.
- An unresolved album cleanup blocks automatic resending of a remaining source with the same identity and digest. A replacement at the same path can still be uploaded.
- Manual npm backfills now use the release tag's own launcher, packaging script, archive naming and checksums, including the original `tdl` binary name.
- Mixed download batches can start smaller files while the large-file queue is full, without exceeding the concurrency limit or changing explicit descending order.
- Transfer requests and previews on a bound engine must use the open account's namespace, including retries and local source cleanup.
- Album cleanup records all authorized source and thumbnail removals in one transaction before deleting the first file. A retry can finish cleanup without resending the remaining files.
- Manual and automatic task refreshes publish in order, preventing stale cross-process samples from rewinding progress or inflating the displayed rate.
- Upload plans and receipts now identify the recipient type. Forward previews identify the source and destination types alongside numeric IDs.
- Numeric recipients that match multiple peer types are rejected before sending. Select a user explicitly with `user:ID`. Typed exports keep their original peer type.
- Uploads record an unconfirmed receipt before sending. An interrupted send or failed receipt write cannot silently duplicate delivery or authorize source removal.
- Canceling or resuming an older download preserves a later file published to its former `.part` name. A conflicting retry starts with a task-specific staging file.
- Session loading and backup export reject credentials from another store or account. Restoring profile metadata alone cannot reactivate an older session.
- On Windows, item locks retry briefly when a recently released file is still pending deletion. Persistent permission failures still reach the caller.
- Interrupting a transfer while the database commits its claim no longer leaves an orphaned running task. Cleanup waits for confirmation of ownership.
- A queued download now resolves its retry when it starts. Progress saved by another process while it was waiting stays resumable.
- Per-file download locks and upload batch locks are removed on release. A waiter checks that its handle still names the current lock file before transferring data.
- GitHub and GHCR keep the newest stable release as `latest` when an older tag is published again.
- The TUI render benchmark now draws populated transfer, queue and history views with Unicode file names throughout the run.
- Direct forwarding checks caption removal and author attribution before sending any item in a batch. Use `--drop-author` with `--drop-captions` or choose `--mode clone`.
- The TUI network view refreshes persisted transfer progress so its rate graph follows downloads started and completed in other processes.
- Recovery can restore a valid backup over an unreadable session. It opens only the local database and secret store before importing under the transfer lock.
- Downloads and HTTP streams keep their Takeout session when a CDN read falls back to the master data center.
- A disconnected HTTP client no longer cancels another request waiting on the same content block. The remaining reader retries the block within its original deadline.
- Nightly releases finish publishing before the next run starts. An older set of workflow files now stops a stale build from moving the tag ahead of its release assets.
- Backfilling an older npm release uses a separate `backfill` dist-tag for each affected package and preserves `latest`.
- The TUI benchmark reports frame timing across all measured runs and excludes warmup frames. Stale benchmark binaries without frame samples now prompt a rebuild.
- Managed updates keep the requested version in Docker and forced-update commands. For an exact release on Homebrew, the updater points to the matching release archive.
- Upload capabilities include deletion because a later upload can finish a pending `--rm` cleanup. A dry run leaves all sources untouched.
- After an interrupted clone, startup cancels orphaned staging transfers and removes the recorded temporary media only if its file identity still matches.
- Streaming a download keeps the account in use until the HTTP server stops. Logout and recovery can no longer replace a live streaming session.
- Logout refuses to purge the selected namespace while a transfer is active. Transfers in another namespace do not prevent logout.
- A terminal holding an older session refuses transfers and logout after another process replaces that session, even for the same account.
- CLI discovery reports possible Desktop session file deletion during login, transfer cleanup during recovery, and login support in the TUI.
- Chat downloads require a visible media selection. Refreshing a chat no longer lets `d` or Enter download a stale message.
- Queue refreshes, startup reconciliation and staging cleanup exclude completed and canceled tasks in SQLite before decoding media and progress.
- The TUI distinguishes saved profiles without credentials from signed-out namespaces. Login explains how to recover or clear the profile.
- Pressing `L` in an empty filtered Accounts list no longer offers to log out the hidden active account.
- Prerelease update hints use the matching container tag and direct npm users to the release archive.
- Basic group exports now include administrators and bots in the corresponding `chat users` lists.
- A delayed logout leaves newer session data and transfers intact when a namespace is restored or signed in again while the remote request is pending.
- An incoming message in the target chat no longer counts as confirmation of an upload or forward.
- Concurrent logins cannot overwrite the account that finished first. A delayed profile lookup also leaves a restored or logged-out namespace alone.
- A later upload of the same path no longer replaces an unresolved removal journal. Recovery also discards an empty reservation when the source has moved elsewhere.
- Incomplete upload and forward acknowledgments no longer count as success. An upload with an incomplete receipt preserves local files and requires an explicit restart before resending the same batch.
- Transfers report errors while recording paused, canceled or failed states. If both the transfer and the state update fail, the error includes both causes.
- Windows upload cleanup uses the same reserved quarantine names as other platforms so recursive uploads skip pending removals.
- The updater rejects drafts and mismatched release tags before fetching assets, including when an installation was confirmed for a specific version.
- Canceling a download leaves the staging file alone if its parent directory was redirected.
- Downloads now fail before publication if the staging file was replaced or truncated while the writer was open.
- Switching accounts in a namespace clears the prior owner's transfer history, tasks and resume metadata without removing local files. `recover` refuses to replace account state during an active transfer.
- Closing a session after `recover` no longer merges the previous account's cached peers into the restored namespace.
- Known-size downloads verify each recorded chunk before reuse. A damaged middle chunk is fetched again even when the staging file's length and first 4 KiB still match. Recovery also verifies a renamed file before marking the download complete.
- `tdln dl --rewrite-ext` sniffs the completed staging file and publishes directly at the rewritten name: a conflicting target is left intact, no intermediate unrevised file is published or deleted, and the staged bytes are kept so a known-size retry completes without re-downloading.
- `tdln dl --rewrite-ext` inside one batch no longer lets a later item overwrite an earlier item's rewritten (or same-named) destination; the colliding item fails with a duplicate-destination error and keeps its staged bytes.
- TUI `Resume` on a paused or failed download no longer strands the task in `Queued` when validation fails before the claim (e.g. an occupied destination); the task keeps its prior state and `.part`.
- `tdln dl --serve` `If-Range` now only accepts the exact strong `ETag`; a stale `Last-Modified` date (which survives Telegram media edits) no longer satisfies range requests on replaced media, and ETags now cover the media payload identity.
- `tdln up --rm` no longer treats metadata-only matches as proof a source was sent: real uploads hash each source (SHA-256) during preflight and verify every wire part before sending, a same-length in-place edit with a restored mtime is re-sent instead of skipped or deleted, and only prior receipts lacking digests still suppress duplicate sends — receipts and recovery journals lacking digests never remove files.
- `tdln chat export` writes a root `"type"` (`user`/`chat`/`channel`, the linked discussion group's kind for `--topic`); `tdln dl -f` and `fwd --from` resolve typed exports by chat kind (Telegram Desktop types map onto the same kinds), so a typed export can no longer resolve a same-numbered peer of another kind — untyped exports keep the previous lookup.
- `tdln up --rm` removes a `.thumb` sidecar shared across batches only when this run confirmed sending the identical bytes — a thumb replaced in place (same size, restored mtime) before a skipped batch releases its reference is kept instead of deleted unsent.
- TUI `Resume` now re-applies the original `--rewrite-ext` decision (persisted with the task claim and cleared on completion) instead of publishing at the original extension, and never enables overwrite.
- Pause/resume/cancel on a task row persisted as active now always fails with `InvalidState`: an in-process transfer is signaled through the control lock, and an active row with no local runner may belong to another tdln process and is never mutated.
- `tdln up` directory traversal skips internal staging artifacts (`.tdln.<id>.part`, `.tdln-rm-<id>.tmp`); explicitly naming one still uploads it.
- Failed `fwd --mode clone` staging downloads and uploads are canceled instead of lingering as resumable tasks, and resuming a `data_dir/staging/clone_*` download is rejected — retry with `tdln fwd`.
- `tdln dl -f` treats the flag's value strictly as a file path (a `@name.json` file is no longer parsed as a peer), and file-path sources keep whitespace verbatim — `fwd --from './a.json '` opens `./a.json ` instead of trimming to `a.json`.
- `tdln chat export` (and reply pagination generally) no longer ends early on a page containing only service or otherwise filtered messages, and docs now describe `--raw` as selected metadata rather than the full Telegram object.
- `dl` progress now labels a completed item by its published (post-`--rewrite-ext`) file name instead of the planned path, and download chunk counters reflect this attempt's actual work — a fully reused file completes as 0/0 chunks rather than 0/1.
- The default download template no longer aborts the batch when its numeric-ID prefix pushes a max-length file name past 255 bytes — the file-name portion is clamped to 100 characters within the 255-byte total while keeping the ID prefix (and the extension when it fits, through either limit) — and a download that finishes staging but fails to publish now reports its full byte/chunk counts with zeroed workers on the `failed` progress event.
- A tracked `dl` retry whose previous attempt persisted the `--rewrite-ext` destination but never published now reuses its task (and complete `.part`) instead of being superseded and redownloaded. Resumed downloads and uploads report their validated `bytes_done` before the first successful new chunk or part, a mid-transfer size or payload reset republishes a zeroed progress snapshot carrying the replacement totals, a task failure flushes both the last committed counts and any coalesced update ahead of the state change, and a replaced unknown-size payload restarts progress from zero. An unreadable `.part` staging file now fails the resume instead of being discarded and re-downloaded, and chunk commits publish progress snapshots that can no longer arrive out of order within one download attempt.
- `--skip-same --rewrite-ext` ignores impossible rewrite targets: an existing `file.log` no longer skips a download of `file.bin`. The check now mirrors the real text detection (a `.json` dotfile can still match a `.json.json` rewrite) and no longer matches untrimmed (`report .pdf`) or unclamped siblings a rewrite could never produce. A path counted as skipped is reserved for the rest of the batch: another item that plans it, or sniffs a rewrite onto it (including on a staged retry), fails with `duplicate destination` instead of letting `--overwrite` replace the kept file.
- `tdln up --rm --dry-run` reports `would_remove_count`/`would_remove_files`, including sources of prior confirmed uploads skipped as idempotent; `tdln chat ls` and `fwd --dry-run` no longer reconcile killed in-flight tasks, and `dl --dry-run` previews resolve `-d` the same way real runs do.
- `--json-errors` now covers unknown subcommands and keeps the final error record on its own stderr line after piped prompts; `--progress-jsonl` `resync` events replace stale task views instead of reviving evicted tasks, and HTTP update-check failures surface `retryable`/`retry_after` hints.
- `tdln dl --serve` rejects download-only filter, album grouping, and overwrite flags (`--group`, `--mime`, `-i`, `-e`, `--min-size`, `--max-size`, `--desc`, `--rewrite-ext`, `--skip-same`, `--continue`, `--restart`, `--overwrite`), requires `--serve` when `--port` is given, and exits with code `2` when no downloadable media matches.
- `tdln login` rejects `--account-index` with `--user-id` and desktop-only flags under `-T qr` or `-T code`. Non-interactive `tdln login -T desktop` exits with code `2` on EOF when more than one Desktop account is present instead of importing the first one.
- `tdln chat export` rejects passing `--topic` and `--reply` together.
- Empty interactive passphrases on `tdln backup --encrypt` and missing passphrases for non-TTY `tdln recover` on encrypted archives now exit with code `2` instead of storage error `5`.
- `tdln update` without `--yes` exits with code `2` on confirmation EOF instead of silently exiting `0` with empty stdout, and writes a clear result when declined.
- `tdln login -T qr` skips reprinting unchanged QR token URLs on every 500 ms poll.
- `FLOOD_PREMIUM_WAIT`, Telegram's speed limit for accounts without Premium, no longer counts toward the flood-wait retry limit. Downloads, uploads, and `dl --serve` reads wait it out and carry on, as Telegram's API docs require, instead of failing with a rate-limit error after a few waits on one chunk. Plain `FLOOD_WAIT` keeps its limit.
- `tdln dl` no longer rounds interior resume gaps — including gaps left by a short chunk response — up into completed blocks when the download chunk size changes.
- Downloads now report SQLite errors while saving a refreshed file reference, a DC migration, or a rate-limit state change instead of publishing the file and reporting success.
- Downloads now reject incomplete or oversized streams when a file reference refresh reveals the expected length.
- `tdln dl` no longer treats unknown sizes as a match for size filters or `--skip-same`.
- `tdln dl` task IDs now hash the raw destination path bytes, so distinct non-UTF-8 directories no longer collide on one transfer ID.
- `--skip-same --rewrite-ext` no longer counts unrelated same-stem backups (e.g. `file.bak`) as previously rewritten files.
- The TUI queue no longer lets a lagging task-list poll rewind a settled row's progress, error, or cross-process rate baseline.

## [0.1.6] - 2026-12-01

### Added

- On a terminal, a newer stable release is mentioned after a command, at most once a day. A release-archive install is asked whether to update now; npm, pnpm, Bun, Yarn, Cargo, Homebrew, and source builds get the exact command for how they were installed; containers stay quiet. The check runs in a background process and never changes a command's output or exit code. JSON output, pipes, CI, and `TDLN_NO_UPDATE_CHECK` turn it off, and `tdln update --notify off|on` saves the switch.
- TUI: a banner offers a newer stable release. `u` opens a dialog that installs it while transfers keep running (and says a restart is needed) or shows the update command for the install channel; `U` hides the banner.
- `TDLN_INSTALL_CHANNEL` names how tdln was installed. The npm launcher and the container images set it.
- Network commands (`login`, `dl`, `up`, `chat`, …) show a live "Connecting to Telegram…" line with the route and elapsed time when the first reply is slow, switch to "Retrying…" with the last error after a failed attempt, and suggest checking the proxy after 12 seconds.
- The proxy the machine already uses is picked up automatically when `--proxy` / `TDLN_PROXY` are unset: `ALL_PROXY` / `HTTPS_PROXY` / `HTTP_PROXY`, then the Windows, macOS or GNOME system proxy, used only if its port is listening. `--proxy direct` (or `TDLN_NO_SYSTEM_PROXY=1`) connects directly; connection errors name the detected proxy.
- `scripts/demo/` records the README demos against the mock Telegram cluster.

### Changed

- `tdln update` points npm, pnpm, Bun, Yarn, Cargo, and Homebrew installs at their own update command instead of replacing a binary that tool manages; `--force` still replaces it.
- `--storage type=sqlite,path=<PATH>` prints a warning that `path` is ignored: the database has always lived in the data directory (`TDLN_DATA_DIR`), and the docs no longer claim otherwise.
- The desktop (`tdata`) login receipt shows `@username` like the other login methods.
- The "Connecting to Telegram…" line names the endpoint of an explicit `--proxy` instead of just "via proxy".
- New sign-ins use TDL Next's own Telegram API app, so Telegram's active-sessions list names TDL Next instead of the Go `tdl` app. Existing sessions keep the app they were created with.
- TUI: `c`, `Q` and `i` start sign-in from any view, and signed-out accounts see `c sign in` in every footer.
- TUI: the empty-view plasma keeps drifting instead of freezing after six seconds.

### Fixed

- The "Connecting to Telegram…" line and proxy error hints never show the user name or password of a proxy URL; a detected proxy with credentials used to print them.
- An unparsable `--proxy` exits with code 2 like an invalid `TDLN_PROXY`, without the misleading direct-connection hint.
- A flag overrides its `TDLN_*` variable even when the variable holds an invalid value (`TDLN_THREADS=100 tdln -t 8 …` no longer fails).
- `TDLN_NO_SYSTEM_PROXY` is read like every other boolean variable: `0`, `false`, `no` and `off` keep system-proxy detection on, and an unknown value is rejected with exit code 2.
- `TDLN_DISABLE_KEYRING` accepts `on` like the other boolean variables, and an unknown value is rejected with exit code 2 instead of being ignored, which left secrets in the OS keychain.
- `TDLN_UPDATE_BASE_URL` turns off system-proxy detection only for `tdln update`, not for every command.
- `dl --serve` shuts the stream server and the engine down on every exit path, including a closed stdout.
- `--debug` logs written to a file or pipe carry no color escape codes.
- The connection status line is erased before a command prints, so a result can no longer land on a "Retrying…" line.
- TUI: progress percentages round down like the CLI, so an unfinished transfer never reads 100%.
- TUI: after a failed logout or account switch, later downloads and resumes no longer pause the moment they start.
- A chunk that ends early or arrives empty is reported as a data integrity error (exit code 6) instead of a disk I/O error (exit code 5).
- A data center that keeps answering `FILE_MIGRATE` fails the download after a few redirects instead of retrying until it is canceled.
- An upload whose source file shrinks while it is being read fails instead of sending a short file.
- Canceling a `dl` batch pauses every item that was running, so each one resumes later, instead of leaving some marked as running until the next start.
- Moving a download to another data center or refreshing its file reference no longer rewrites the task's state, so it cannot undo a rate-limit wait recorded at the same moment.
- Canceling a `fwd` that re-uploads media no longer leaves a paused upload behind that can never resume, and finished uploads no longer leave their resume metadata in the database.
- Long sessions no longer keep a progress snapshot for every task ever paused; the engine keeps the 256 most recent paused or finished ones.
- Resumed uploads report their real transfer rate and ETA instead of counting already-uploaded bytes.
- `fwd` caps the deleted-message notice at five ids like `dl` instead of listing every id.
- Recovering a backup keeps the imported credentials when the final flush fails after the database import has committed, instead of restoring the old secrets.
- TUI: aborting a pending QR-login poll (for example by switching accounts) no longer blocks later QR polls.
- `chat ls` and the TUI chat list page from the right position when a private chat and a channel (or two channels) have last messages with the same id.
- A task whose recorded size is out of range no longer makes every later database write fail until `tdln` restarts.
- Startup recovery writes each task's state change in one transaction, so an error or crash during recovery can no longer leave a task queued that nothing asked to run.
- TUI: two quick account switches no longer leave the screen on one account and background commands on another.
- TUI: an account switch the busy background worker could not take returns the screen to the current account instead of showing the new one while commands still ran on the old one.
- TUI: list filters match the state words shown on screen (`/done` finds completed transfers).
- TUI: a sign-in dialog closed with Esc stays closed when Telegram answers late.
- TUI: a sign-in step sent again after closing its dialog waits for the closed step's answer, so that answer can no longer take the place of the new one.
- TUI: quitting while a Telegram request hangs lets the background worker save its state and close connections instead of cutting it off.
- TUI: the background worker shuts down when the first frame fails to draw.
- TUI: a task with no file name shows the same `task-xxxxxxxx` label in every view.
- CLI: the `RSS:` diagnostics line sits under the progress rows instead of below a gap of blank lines, and no longer lingers after the transfer.
- The self-update asset table, `install.sh` and `install.ps1` list only the five platforms the release workflow publishes; tests keep them in sync with `release.yml`.
- Inline progress clamps each file at its own size when totaling, so an over-reported file can no longer hide an unfinished one.
- CLI: paused transfers show in the warning color like the TUI instead of dimmed.

## [0.1.5] - 2026-12-01

### Added

- TUI: an animated TDL-NEXT startup banner (skipped by any key or `--no-animation`), view-switch scanlines, typed-in toasts, fireworks when the queue drains, and a drifting texture behind empty views; all motion stops when idle.
- TUI: the Network throughput chart is a photon trace, a braille curve at one dot per 100 ms sample over a faint particle afterglow, colored with the same screen-wide gradient as the borders.
- CLI: `tdln version` draws the banner with a short reveal (`--no-animation` skips it), and `--help` opens with the wordmark and styled headings.
- `TDLN_DOWNLOAD_DIR` sets the default download directory for `tdln dl` and `tdln tui`, and `tdln tui -d` / `--dir` picks one per session.
- README and user guides in Simplified Chinese (`README_zh.md`, `docs/zh/`), with recorded TUI and CLI demos.

### Changed

- TUI: views share one panel and list layout; neighboring panels join into a single rounded frame, and every border carries the accent (the brand gradient on truecolor terminals), and panel content keeps a column clear of the borders. Stacked panels share one evenly lit frame; in Chats the unfocused pane fades out from the focused one, or is dimmed without truecolor.
- TUI: progress bars glow a lighter tone of the gradient, so they stand apart from the borders that share their hues.
- TUI: colors follow the terminal's own light or dark theme with named ANSI colors instead of a fixed dark RGB palette; confirmation toasts fade after five seconds.
- CLI: inline progress matches the TUI (spinner, gradient bar with a light sweep, per-file rows, finished files scrolling above the block), and commands end with a one-line receipt; `doctor`, `update`, and `version` print aligned field blocks.
- TUI downloads land in `downloads/` like `tdln dl`; switching views clears the list filter.

### Fixed

- TUI: paused or canceled downloads are no longer reported as failed, canceled tasks leave the Queue, banners name the task, help exit keys stay visible on short terminals, file names get room at 80 columns, and effects no longer draw through the selection bar.
- CLI: inline progress no longer loses the last character of rows that fill the terminal width.
- Canceling a download deletes its `.part` file unless another task still stages into it.
- `doctor` probes the home DC, so an unreachable network is no longer reported healthy; direct connection failures suggest a proxy.
- `dl` suggests `--skip-same` or `--overwrite` when a destination already exists; confirmation prompts take the default answer at end of input; `chat ls` aligns columns by display width.
- Desktop-imported accounts record their username and name.

## [0.1.2] - 2026-11-30

### Security

- Refused every login method (`qr`, `code`, `desktop`/`tdata` import; CLI and TUI) on a namespace that is already signed in, before any prompt or RPC, so `auth.exportLoginToken` / `auth.sendCode` are never sent over an authorized session and imports no longer orphan an existing authorization.
- Revoked the Telegram session (`auth.logOut`) when logging out a namespace other than the bound one (`tdln logout <ns>`, TUI `L`); the local-only fallback now warns.
- Stopped `--help` from printing proxy credentials taken from `TDLN_PROXY`.

### Changed

- Grouped global flags under a `Global Options` heading in help output.
- `backup -d` accepts a directory and writes the default-named archive into it.
- `update --json` reports `latest_version` without the tag's `v` prefix, matching `current_version`; `-v` accepts either form.
- Unclassified RPC `400` errors (e.g. `MEDIA_CAPTION_TOO_LONG`) exit with `2` instead of `4`; `up --photo` rejects files over Telegram's 10 MiB photo limit before uploading.
- `SIGHUP` is handled like `SIGTERM` and exits with `129`.
- Upgraded `reqwest` to 0.13 (ring-backed rustls, no `aws-lc`) and `base64` to 0.23.

### Fixed

- TUI: confirmed logout with `y`, made `Enter` on the active namespace a no-op, refused upload/forward resume instead of re-sending to Saved Messages, rendered a scannable QR code with countdown and auto-polling, showed full message IDs, and derived speed/ETA for transfers owned by other processes.
- TUI: namespace switches no longer exit the TUI; interrupted downloads are persisted as `paused` when switching, logging out, or quitting; bracketed paste is enabled so pasted text no longer triggers hotkeys; a rejected code or password is cleared for retyping; auth modal errors wrap instead of being truncated; a vanished terminal no longer leaves the process spinning at 100% CPU.
- Uploaded album items via `messages.uploadMedia` before `messages.sendMultiMedia` (fixes `MEDIA_INVALID` for `up --group`).
- Rejected unclosed or mismatched HTML in `--caption` / `--edit` with exit `2`.
- Persisted peers resolved during a run so `fwd --from` / `dl -f` exports resolve in later processes.
- `dl --serve` exits `130` / `143` when interrupted after startup.
- `chat users` marks hidden participant lists as skipped instead of reporting empty buckets.
- Clearer errors: network failures name the configured proxy, negative numbers reach flag validators, `chat export -T last` names the bad count, and tdata lookup accepts directories under any name.
- Fixed rustdoc warnings (now denied in CI) and a flaky wall-clock TUI test.

## [0.1.1] - 2026-11-29

### Changed

- **Side-by-side coexistence with Go `tdl`**: Renamed the CLI binary and npm command to `tdln` (`bin`: `tdln` and `tdl-next`), moved default state to `~/.tdl-next` (`tdln.sqlite`, `vault.enc`, `tdln.transfer.lock`), prefixed all environment variables with `TDLN_*`, and updated release/export/backup filenames (`tdln_<OS>_<ARCH>`, `tdln_checksums.txt`, `tdln-export.json`, `tdln-users.json`, `.backup.tdln`, `.backup.tdln.enc`).
- **Focused native CLI and template engine**: Standardized `dl` on explicit filter flags (`--include`, `--exclude`, `--mime`, `--min-size`, `--max-size`), added `--topic` routing on `up` and `fwd` with literal Telegram HTML `--caption`/`--edit`, and scoped `--template` to safe single-helper placeholders (`.DialogID`, `.MessageID`, `.MessageDate`, `.FileName`, `.FileCaption`, `.FileSize`, `.DownloadDate` with `filenamify`, `lower`, `upper`, and `{{- ... -}}`).
- **Workspace & build hardening**: Enabled thin LTO, symbol stripping, and single codegen unit in `[profile.release]`; built Linux release binaries against glibc 2.28 via `cargo-zigbuild` with GHCR `:smoke` verification; gated `tui` and `serve` behind optional `tdl-cli` Cargo features (`default = ["tui", "serve"]`); and isolated `benches/rust_baseline` as a standalone workspace.
- **Documentation & testkit consolidation**: Rewrote `README.md`, `README_zh.md`, CLI reference, user guides, and architecture/ops docs for `tdln`; unified mock MTProto, SOCKS5/HTTP(S) proxy, SNTP, and update servers in `tdl-testkit` (`tdl-mock-dc` HTTP control API) with `/v1/reset` fixture pooling and locked `uv` execution.

### Fixed

- Authorized foreign master DCs through the media connection pool before CDN `GetCdnFileHashes`, `ReuploadCdnFile`, and fallback `GetFile` calls, added LRU CDN hash caching and overlap merge, and fixed `MediaLanePool` acquire races.
- Enforced exact media ID matching on `FILE_REFERENCE_EXPIRED` refreshes, active/case-folded `.part` destination collision guards, download history deduplication, chunk bound clamping, and bounded streaming/write probes during self-update.
- Hardened SQLite WAL shutdown sequencing (close WAL readers before writer, serialize `StorageHandle::shutdown`, exit writer on flush errors, unlock `flock` before close), writer error backoff, `WalReadPool` autocommit checks, namespace-scoped peer caches, and HTTP Range singleflight caching.
- Hardened TUI namespace isolation, worker shutdown/rebind cancellation, coalesced `RefreshTasks` polling, `--no-color`/TTY/signal handling, secret redaction, and offloaded blocking I/O (2FA SRP, native certs, `SecretStore`, `tdata` inspection, export fsync) off async workers.
- Hardened CI/packaging scripts (`shellcheck`, pinned `actionlint`, WoW64 arch detection in `install.ps1`, and bounded archive extraction in `stage-npm.py`).

### Removed

- Removed legacy Go `bbolt`/`file_kv` migration (`migrate`), the embedded expression interpreter (`--filter`), and multi-function template VM helpers in favor of native SQLite WAL, `.backup.tdln` snapshots, and explicit CLI flags.

## [0.1.0] - 2026-11-28

Initial stable Rust release of **tdl-next**, replacing the archived Go codebase (`Go` branch) with an eight-crate Rust Edition 2024 workspace (`#![forbid(unsafe_code)]`).

### Added

- **MTProto & media transport (`tdl-protocol`)**: Multi-connection per-DC media pool preferring `media_only` endpoints, foreign-DC `PQInnerDataDc` authorization, CDN AES-256-CTR + SHA-256 `FileHash` verification, `OriginRef` auto-refresh, Takeout sessions, SNTP clock probing, and SOCKS5/HTTP/HTTPS proxies verified with `rustls`.
- **SQLite WAL & secret store (`tdl-storage`)**: Single-writer SQLite WAL persistence with 512 KiB chunk bitmaps, startup `.part` crash reconciliation, OS keychain + encrypted `vault.enc` (`Argon2id`/`HKDF` + `ChaCha20-Poly1305`), and zstd JSON backups.
- **Transfer engine & HTTP Range server (`tdl-engine`, `tdl-serve`)**: AIMD adaptive concurrency, per-DC `FLOOD_WAIT` cooldowns, `login` (`desktop`, `code`, `qr`), `dl`, `up`, `fwd`, `chat` (`ls`, `export`, `users`), `backup`, `recover`, `update`, `doctor`, and loopback `127.0.0.1` Bearer-authenticated Range streaming (`dl --serve`).
- **CLI & fullscreen TUI (`tdl-cli`, `tdl-tui`)**: `--json` / `--jsonl` output, deterministic exit codes (`0`–`6`, `130`, `143`), bounded stderr progress, shell completions (`bash`, `zsh`, `fish`, `powershell`, `elvish`), and a 6-view `ratatui` interface.
- **Trusted multi-channel distribution**: GitHub Releases with SHA-256 checksums and SLSA build provenance attestations, non-root POSIX `sh` and PowerShell installers, multi-arch GHCR images, and OIDC-published npm packages (`tdl-next`).
