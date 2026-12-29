# CLI 参考

[English](../cli.md) · **简体中文**

> 本文译自英文版，如有出入以[英文版](../cli.md)为准。

`tdln` 的所有命令、选项、环境变量和退出码。想了解如何完成某件事，请看[用户指南](guide.md)；JSON 输出见[自动化](automation.md)。`tdln <command> --help` 会显示你安装的版本支持的选项。

- [命令](#命令)
- [全局选项](#全局选项)
- [环境变量](#环境变量)
- [退出码](#退出码)
- [终端输出](#终端输出)
- 各命令的说明：[login](#tdln-login) · [account](#tdln-account) · [logout](#tdln-logout) · [download](#tdln-download) · [upload](#tdln-upload) · [forward](#tdln-forward) · [chat](#tdln-chat) · [backup、recover](#tdln-backup-和-tdln-recover) · [update](#tdln-update) · [doctor](#tdln-doctor) · [completion](#tdln-completion) · [capabilities](#tdln-capabilities) · [tui](#tdln-tui) · [extension](#tdln-extension) · [version](#tdln-version)

## 命令

| 命令 | 别名 | 作用 |
|---|---|---|
| [`login`](#tdln-login) | | 登录 Telegram 账号。 |
| [`account`](#tdln-account) | | 列出账号，或退出某个账号。 |
| [`logout`](#tdln-logout) | | 退出登录并删除本地凭据。 |
| [`download`](#tdln-download) | `dl` | 从链接或导出的列表下载媒体，或直接串流。 |
| [`upload`](#tdln-upload) | `up` | 上传文件和文件夹。 |
| [`forward`](#tdln-forward) | `fwd` | 在聊天之间转发或复制消息。 |
| [`chat`](#tdln-chat) | | 列出聊天，导出消息或成员。 |
| [`backup`](#tdln-backup-和-tdln-recover) | | 把所有账号保存到一个文件。 |
| [`recover`](#tdln-backup-和-tdln-recover) | | 从备份恢复账号。 |
| [`update`](#tdln-update) | `upgrade` | 安装新版本的 `tdln`。 |
| [`doctor`](#tdln-doctor) | | 检查配置、存储和连接。 |
| [`completion`](#tdln-completion) | | 输出 Shell 补全脚本。 |
| [`capabilities`](#tdln-capabilities) | `schema` | 以 JSON 描述所有命令。 |
| [`skill`](#tdln-skill) | | 输出给 AI 代理的使用指南。 |
| [`mcp`](#tdln-mcp) | | 作为 MCP 服务器供 AI 代理使用。 |
| [`tui`](#tdln-tui) | | 打开全屏界面。 |
| [`extension`](#tdln-extension) | `extensions`、`ext` | 列出或删除旧的 Go 版 `tdl` 扩展。 |
| [`version`](#tdln-version) | | 显示版本和构建信息。 |
| `help` | | 显示 `tdln` 或某个命令的帮助。 |

## 全局选项

全局选项可以写在命令名之前或之后。选项优先于环境变量，环境变量优先于默认值。[`tdln mcp`](#tdln-mcp) 只接受 `--allow-send` 和帮助选项，其余设置请使用 `TDLN_*` 环境变量。

**账号与连接**

| 选项 | 变量 | 默认值 | 说明 |
|---|---|---|---|
| `-n`、`--ns <NS>` | `TDLN_NS` | `default` | 账号的命名空间：1–64 个字母、数字、`.`、`_` 或 `-`，以字母或数字开头，不能包含 `..`。 |
| `--proxy <URL>` | `TDLN_PROXY` | 自动 | `socks5://`、`socks5h://`、`http://` 或 `https://` 地址，或 `direct`。见[通过代理连接](guide.md#通过代理连接)。 |
| `--reconnect-timeout <DURATION>` | `TDLN_RECONNECT_TIMEOUT` | `5m` | 尝试重新连接的最长时间，例如 `30s` 或 `1h30m`。`0` 表示不限。 |
| `--ntp <HOST>` | `TDLN_NTP` | 关闭 | 用这个 SNTP 服务器（`host[:port]`）测量时钟偏差，不会做任何调整。如果服务器没有响应，传输、预览和聊天命令会停止。加上 `--debug` 才会显示偏差。 |
| `--storage <SPEC>` | `TDLN_STORAGE` | `sqlite` | 存储类型，只有 `sqlite`。其中的 `path=` 会被忽略并显示警告，请使用 `TDLN_DATA_DIR`。 |

**传输**

| 选项 | 变量 | 默认值 | 说明 |
|---|---|---|---|
| `-l`、`--limit <N>` | `TDLN_LIMIT` | `2` | 同时下载的文件数，1–64。上传逐个文件进行。 |
| `-t`、`--threads <N>` | `TDLN_THREADS` | `4` | 每个文件同时请求的分块数，1–64。 |
| `--pool <N>` | `TDLN_POOL` | `8` | 每个数据中心的媒体连接数，1–64。 |
| `--delay <DURATION>` | `TDLN_DELAY` | `0` | 每次开始下载之间的停顿，例如 `500ms`。 |
| `-s`、`--size <BYTES>` | `TDLN_SIZE` | `524288` | 分块大小：4096 的倍数，能整除 1048576，最大 524288。 |
| `--template <TEMPLATE>` | `TDLN_TEMPLATE` | [见此处](filtering-and-templates.md#文件名模板) | 下载文件的名称模板。 |

**输出**

| 选项 | 变量 | 默认值 | 说明 |
|---|---|---|---|
| `--json` | | 关闭 | 以排版好的 JSON 输出结果。与 `--jsonl` 冲突。 |
| `--jsonl` | | 关闭 | 以 JSON Lines 输出结果。与 `--json` 冲突。 |
| `--json-errors` | | 关闭 | 失败时，在 `stderr` 末尾输出 [JSON 错误](automation.md#处理错误)。 |
| `--no-color` | `NO_COLOR` | 关闭 | 不使用颜色。`TERM=dumb` 的效果相同。 |
| `--disable-progress-ps` | `TDLN_DISABLE_PROGRESS_PS` | 关闭 | 隐藏进度条下方的内存和 CPU 信息。 |
| `--debug`、`--verbose` | `TDLN_DEBUG` | 关闭 | 在 `stderr` 输出诊断日志。 |

`-h`、`--help` 显示帮助，`-V`、`--version` 显示版本号。

**打开 SQLite 数据库。** 打开数据库的命令会先检查版本。普通 WAL 日志未涉及数据库版本变更时，无需临时副本。如果有待处理的回滚日志，或 WAL 可能更改版本，预检需要可写的临时空间来存放日志和数据库文件头的私有副本。临时文件的逻辑长度与原数据库相同，不支持稀疏文件的文件系统可能需要与原数据库等大的可用空间。在 Unix 上可将 `TMPDIR` 指向有足够空间的可写目录，在 Windows 上使用 `TEMP` 或 `TMP`。

## 环境变量

下面的变量没有对应的全局选项。开关类变量接受 `1`、`true`、`yes`、`on` 和 `0`、`false`、`no`、`off`。

| 变量 | 说明 |
|---|---|
| `TDLN_DATA_DIR` | [数据目录](guide.md#tdln-的数据存放位置)。默认是 `~/.tdl-next`，Windows 上是 `%USERPROFILE%\.tdl-next`。 |
| `TDLN_DOWNLOAD_DIR` | `dl` 和 `tui` 的下载文件夹。默认是当前目录下的 `downloads`。`-d` 优先。 |
| `TDLN_API_ID`、`TDLN_API_HASH` | 你自己的 Telegram API 凭据，必须同时设置。 |
| `TDLN_NO_SYSTEM_PROXY` | 开启后不自动查找代理。`--proxy` 和 `TDLN_PROXY` 仍然有效。 |
| `TDLN_PROXY_CA`、`TDLN_PROXY_CA_PEM` | `https://` 代理额外信任的证书颁发机构，分别是 PEM 文件和 PEM 文本。 |
| `TDLN_DISABLE_KEYRING` | 开启后，新账号保存在 `vault.enc`，不使用系统钥匙串。开启期间无法使用钥匙串中的已有账号。 |
| `TDLN_VAULT_PASSPHRASE` | 保护 `vault.enc` 的口令。[请在首次登录前设置](guide.md#保护加密文件)。 |
| `TDLN_BACKUP_PASSPHRASE` | `backup` 和 `recover` 的口令。`--passphrase` 优先。 |
| `TDLN_READ_ONLY` | 开启后不向 Telegram 发送任何内容：`up` 和 `fwd` 只能带 `--dry-run` 运行。见[对脚本和 AI 代理的限制](security.md#对脚本和-ai-代理的限制)。 |
| `TDLN_ALLOWED_CHATS` | 命令只能读取或发送到这些聊天，用 `chat ls` 的 Target 值表示，以逗号分隔。见[对脚本和 AI 代理的限制](security.md#对脚本和-ai-代理的限制)。 |
| `TDLN_ALLOWED_DIRS` | `up` 只能从这些文件夹发送文件，命令也只能把文件写到这些文件夹里：写绝对路径，分隔方式与 `PATH` 相同。见[对脚本和 AI 代理的限制](security.md#对脚本和-ai-代理的限制)。 |
| `TDLN_NO_UPDATE_CHECK` | 开启后不检查新版本。见[新版本提醒](#新版本提醒)。 |
| `TDLN_UPDATE_BASE_URL` | `update` 使用的 GitHub API 地址。设置后，`update` 不会自动查找代理。 |
| `TDLN_INSTALL_CHANNEL` | `tdln` 的安装方式：`standalone`、`npm`、`pnpm`、`bun`、`yarn`、`cargo`、`homebrew`、`scoop`、`winget`、`docker` 或 `source`。它决定显示哪条更新命令，通常会自动识别。 |
| `TDLN_BINARY_PATH` | npm 启动器运行的程序。 |
| `GITHUB_TOKEN` | `update` 使用的 GitHub 令牌，只通过 HTTPS 发送给 `api.github.com`。 |

## 退出码

| 代码 | 类别 | 常见原因 |
|---:|---|---|
| `0` | 成功 | 命令已完成，或读取输出的程序关闭了管道。 |
| `1` | 一般错误 | 批次中有项目失败，`doctor --strict` 发现问题，保存的计划已不匹配，或使用了被禁用的 `extension` 命令。 |
| `2` | 用法 | 选项、变量、模板或 HTML 无效；提问时没有输入；`tui` 没有终端；要下载的文件已存在；Telegram 认为请求无效。 |
| `3` | 登录 | 未登录，验证码或密码错误，缺少凭据，或会话已被 Telegram 结束。 |
| `4` | 网络 | 超时、代理或 TLS 错误、限速、SNTP 失败，或 `--serve` 的端口被占用。 |
| `5` | 存储 | 磁盘已满、文件或数据库错误、路径不安全，或缺少权限（包括在聊天中的权限）。 |
| `6` | 完整性 | 校验和不一致，找不到聊天，或传输状态不正确。 |
| `129`、`130`、`143` | 信号 | 被 `SIGHUP`、`Ctrl+C`（`SIGINT`）或 `SIGTERM` 停止。停止前会保存进度。 |

已删除的消息和被过滤的文件不算失败。如果没有一个文件下载成功，退出码会反映第一个错误，而不是 `1`。

## 终端输出

结果输出到 `stdout`，提示、进度和其他信息输出到 `stderr`。

`dl`、`up` 和 `fwd` 最多用八行显示实时进度：一行汇总，每个正在传输的文件一行，包含进度条、速度和剩余时间。已完成的文件会上移到终端的历史记录中。

| 符号 | 没有终端时 | 含义 |
|---|---|---|
| `✓` | `done:` | 已完成。 |
| `✓` | `uploaded:` | 文件已在服务器上，但消息可能还没有发送。 |
| `✗` | `failed:` | 失败。 |
| `⊘` | `canceled:` | 已取消。 |
| `◷ rate-limit` | | Telegram 要求暂停。见[下载慢或经常暂停](troubleshooting.md#下载慢或经常暂停)。 |

颜色跟随终端主题。如果 `COLORTERM` 是 `truecolor` 或 `24bit`，进度条会使用渐变色。没有终端时输出纯文本。

## tdln login

```text
tdln login [-T desktop|code|qr] [OPTIONS]
```

| 选项 | 说明 |
|---|---|
| `-T`、`--type <TYPE>` | `desktop`（默认）、`code` 或 `qr`。 |
| `-d`、`--desktop <PATH>` | Telegram Desktop 的文件夹、其中的 `tdata` 文件夹，或它的可执行文件。 |
| `-p`、`--passcode <PASSCODE>` | Telegram Desktop 的本地密码。 |
| `--account-index <INDEX>` | 要导入的 Desktop 账号，从 0 开始计数。 |
| `--user-id <USER_ID>` | 按用户 ID 指定要导入的 Desktop 账号。 |
| `--logout-desktop` | 不询问，直接删除所导入 Desktop 会话的本地文件。 |

除 `-T` 外，其他选项都需要 `-T desktop`。旧的 `--code` 选项已弃用，请使用 `-T code`。

如果命名空间已经登录，命令会停止。`--logout-desktop` 删除文件前会再次检查 Desktop 会话，如果该位置已换成其他账号就会停止。

如果 Telegram 拒绝了已保存的会话，可以换一个命名空间登录。要继续使用原来的名称，请先备份需要的数据。`tdln logout <NAMESPACE>` 会删除本地账号资料和任务。请查看退出结果，确认 Telegram 是否也结束了远端会话。

## tdln account

```text
tdln account ls [-o table|json|jsonl]
tdln account logout [NAMESPACE]
```

`account ls`（或 `list`）显示已登录的命名空间。`-o`、`--output` 默认是 `table`，`--json` 和 `--jsonl` 优先。如果某个凭据存储无法读取，命令会列出能读取的账号，并显示警告。

备份中的命名空间可能不包含登录信息。这样的命名空间不会在这里列出，全屏界面会标记为 `profile`。要保留原资料，请换一个名称登录。要复用原名称，请先备份所需数据，再执行 `tdln logout <NAMESPACE>` 清除资料和任务。

## tdln logout

```text
tdln logout [NAMESPACE]
```

在 Telegram 上结束会话，并删除本地数据。不指定 `NAMESPACE` 时，使用 `-n` 或 `TDLN_NS`。如果连不上 Telegram，只删除本地数据，并显示警告。

请先完成或暂停该命名空间中的传输，并停止 `dl --serve`。

## tdln download

```text
tdln dl (-u <URL> | -f <FILE>)... [OPTIONS]
tdln dl -c <CHAT> [--topic <ID>] [--incremental] [OPTIONS]
```

接受列表的选项可以用逗号分隔，也可以重复使用。 `--topic`、`--incremental` 和 `--watch` 只适用于聊天来源。将其中任何一项与 `--url` 或 `--file` 同用时，命令会在登录前以退出码 `2` 结束。

| 选项 | 说明 |
|---|---|
| `-u`、`--url <URL>` | 消息链接。 |
| `-f`、`--file <FILE>` | `tdln chat export` 生成的消息列表，或 Telegram Desktop 导出的 JSON 聊天记录。 |
| `-c`、`--chat <CHAT>` | 一个[聊天](guide.md#指定聊天)的全部媒体。与 `--url`、`--file` 和 `--serve` 冲突。 |
| `--topic <ID>` | 与 `--chat` 一起使用，只下载一个论坛话题，或该 ID 的频道帖子下的评论。 |
| `--incremental` | 与 `--chat` 一起使用，[只下载新消息](guide.md#持续更新本地副本)，以及上次没有完成的文件。会自动启用 `--skip-same`。 |
| `--watch <SECONDS>` | 与 `--incremental` 一起使用，持续运行，每隔这么多秒检查一次新消息。与 `--dry-run`、`--expect-plan` 和 `--restart` 冲突。 |
| `-d`、`--dir <DIR>` | 目标文件夹。默认是当前目录下的 `downloads`，或 `TDLN_DOWNLOAD_DIR`。 |

**选择文件**

| 选项 | 说明 |
|---|---|
| `-i`、`--include <EXT>` | 只要这些扩展名。与 `--exclude` 冲突。 |
| `-e`、`--exclude <EXT>` | 不要这些扩展名。与 `--include` 冲突。 |
| `--mime <MIME>` | 只要这些 MIME 类型或前缀，例如 `video/`。 |
| `--min-size <BYTES>` | 只要不小于该大小的文件。 |
| `--max-size <BYTES>` | 只要不大于该大小的文件。 |
| `--video-quality <QUALITY>` | 优先下载[这个画质的视频](guide.md#选择视频画质)，例如 `720p`。 |
| `--group` | 包含每条消息所在的整个相册。 |
| `--desc` | 从最大的消息 ID 开始。 |

设置了大小限制时，大小未知的文件会被排除。

**已有的文件**

| 选项 | 说明 |
|---|---|
| `--skip-same` | 跳过名称和大小相同的文件。大小未知的文件不会跳过。 |
| `--overwrite` | 替换已有的文件。 |
| `--continue` | 继续未完成的下载。这是默认行为。与 `--restart` 冲突。 |
| `--restart` | 丢弃已保存的进度，从头开始。它不会替换已完成的文件，需要时再加 `--overwrite`。与 `--incremental` 一起使用时，从第一条消息重新开始。 |
| `--rewrite-ext` | 根据检测到的文件类型决定扩展名。重试时要再次使用这个选项。 |

使用 `--rewrite-ext` 时，`--skip-same` 也会查找它可能生成的名称。例如，`file.bin` 可以匹配 `file.txt`。本次运行中跳过的文件，也不会被同一次运行中其他项目的 `--overwrite` 替换。

**预览、进度与串流**

| 选项 | 说明 |
|---|---|
| `--dry-run` | 显示会下载什么。与 `--takeout` 和 `--serve` 冲突。 |
| `--expect-plan <FILE>` | 只有新的预览与这份[保存的计划](automation.md#只执行审阅过的计划)一致时才执行。与 `--dry-run`、`--takeout` 和 `--serve` 冲突。 |
| `--progress-jsonl` | 在 `stderr` 输出[进度事件](automation.md#跟踪实时进度)。与 `--dry-run` 和 `--serve` 冲突。 |
| `--takeout` | 使用 Telegram Takeout 会话。 |
| `--serve` | 在 `127.0.0.1` [串流文件](guide.md#串流到播放器)，不保存。只能与 `-u`、`-f`、`--port` 和 `--takeout` 一起使用。 |
| `--port <PORT>` | `--serve` 的端口，默认 `8080`。 |

已完成的分块在复用前会核对校验和，损坏的会重新下载。如果文件在 Telegram 上有变化，会从头下载新文件。如果 `tdln` 无法读取未完成的文件，会停止并保留进度。具体过程见[架构](architecture.md#下载与续传)。

## tdln upload

```text
tdln up -p <PATH>... [OPTIONS]
```

| 选项 | 说明 |
|---|---|
| `-p`、`--path <PATH>` | 文件或文件夹。文件夹会包含所有子文件夹，但不包括 `tdln` 的隐藏工作文件。 |
| `-c`、`--chat <CHAT>` | [目标聊天](guide.md#指定聊天)。默认是收藏夹。 |
| `--topic <ID>` | 论坛话题，需要 `--chat`。`1` 是 General 话题。 |
| `-i`、`--include <EXT>` | 只要这些扩展名。与 `--exclude` 冲突。 |
| `-e`、`--exclude <EXT>` | 不要这些扩展名。与 `--include` 冲突。 |
| `--photo` | 以压缩照片发送图片，而不是文件。不适用于 WebP，每张图片最大 10 MiB。 |
| `--group` | 以相册发送，每个最多 10 项。 |
| `--caption <TEXT>` | [Telegram HTML](filtering-and-templates.md#说明文字与-telegram-html) 格式的说明文字。 |
| `--rm` | 确认送达后[删除本地文件](guide.md#上传后删除本地文件)。 |
| `--restart` | 忽略以前的上传和进度，全部重新发送。 |
| `--dry-run` | 显示会发送和删除什么。 |
| `--plan` | 与 `--dry-run` 一起使用：输出供 `--expect-plan` 使用的计划，其中包含每个文件的摘要。 |
| `--expect-plan <FILE>` | 只有新的预览与这份[保存的计划](automation.md#只执行审阅过的计划)一致时才执行。与 `--dry-run` 冲突。 |
| `--progress-jsonl` | 在 `stderr` 输出[进度事件](automation.md#跟踪实时进度)。与 `--dry-run` 冲突。 |

- `tdln` [数据目录](guide.md#tdln-的数据存放位置)中的文件永远不会被上传。如果路径和过滤条件选中了这类文件，命令会失败，不发送任何文件。退出码是 `5`；如果有文件先没有通过其他检查，则是那项检查的退出码。
- 文件和 `--size` 都没有变化时，未完成的上传会继续。
- 音频会附带时长。如果无法确定时长，则以文件形式发送。
- MP4 视频只有在索引（`moov`）位于媒体数据之前时，才能边下边播。
- 如果多个相册共用一个 `.thumb` 文件，只有本次运行确认发送过相同内容时，`--rm` 才会删除它。

## tdln forward

```text
tdln fwd --from <SOURCE>... [OPTIONS]
```

| 选项 | 说明 |
|---|---|
| `--from <SOURCE>` | 消息链接或消息列表。如果文件名看起来像链接，在前面加上 `./`。 |
| `--to <PEER>` | [目标聊天](guide.md#指定聊天)。默认是收藏夹。 |
| `--topic <ID>` | 论坛话题，或要回复的消息串。 |
| `--mode <MODE>` | `direct`（默认）或 `clone`。见[转发消息](guide.md#转发消息)。 |
| `--edit <TEXT>` | 用 [Telegram HTML](filtering-and-templates.md#说明文字与-telegram-html) 替换文字，并使用 `clone`。空白内容不做任何改变。 |
| `--single` | 只逐条发送指定的消息，不包括相册中的其他项目。 |
| `--desc` | 从最大的消息 ID 开始。除非使用 `--single`，否则相册保持完整。 |
| `--silent` | 发送时没有提示音。 |
| `--drop-author` | 不显示原作者。 |
| `--drop-captions` | 去掉说明文字。`direct` 模式下还需要 `--drop-author`。 |
| `--dry-run` | 显示会转发什么。 |
| `--expect-plan <FILE>` | 只有新的预览与这份[保存的计划](automation.md#只执行审阅过的计划)一致时才执行。与 `--dry-run` 冲突。 |
| `--progress-jsonl` | 在 `stderr` 输出[进度事件](automation.md#跟踪实时进度)。与 `--dry-run` 冲突。 |

如果多个来源选中了同一条消息，只发送一次。

## tdln chat

```text
tdln chat ls [--name <TEXT>] [--max <N>] [-o table|json|jsonl]
tdln chat export [-c <CHAT>] [OPTIONS]
tdln chat users -c <CHAT> [-o <FILE>] [--raw]
```

`chat ls` 列出聊天和论坛话题。`--name <TEXT>` 只列出名称或用户名包含这段文字的聊天，不区分大小写。`--max <N>` 只列出其中的前 N 个。命令只请求结果中各论坛的话题。如果 Telegram 拒绝访问某个论坛的话题，仍会列出该聊天，并显示警告。

`chat export` 的选项：

| 选项 | 说明 |
|---|---|
| `-c`、`--chat <CHAT>` | 要导出的[聊天](guide.md#指定聊天)。默认是收藏夹。 |
| `-T`、`--type <TYPE>` | 范围类型：`time`（默认）、`id` 或 `last`。 |
| `-i`、`--input <INT>` | `time`（Unix 秒）和 `id` 使用 `开始,结束`，包含两端，顺序不限。按 ID 导出时，读到较小的 ID 即停止，即使该条记录是服务消息。`last` 使用数量。不指定时，`time` 和 `id` 导出全部内容。 |
| `--topic <ID>` | 只导出这个论坛话题或消息串。别名：`--reply`。 |
| `-o`、`--output <FILE>` | 默认是 `tdln-export.json`。`-` 表示把导出内容输出到 `stdout`，并且不输出其他内容。 |
| `--all` | 包含没有媒体的消息。 |
| `--with-content` | 加入每条消息的日期和文字。 |
| `--raw` | 加入更多消息信息，例如计数和标记。它不是完整的 Telegram 对象。 |
| `--takeout` | 使用 Telegram Takeout 会话。 |

文件包含聊天的 `id` 和 `type`（`user`、`chat` 或 `channel`），以及每条消息的 `id`、`type` 和 `file`。

`chat users` 把[成员列表](guide.md#导出成员列表)导出到 `tdln-users.json`，也可以用 `-o` 指定其他文件。`-o -` 把列表输出到 `stdout`。如果 Telegram 不提供某个列表，结果中的 `skipped_buckets` 会列出它的名称。使用 `-o -` 时，`stderr` 上的警告会列出它的名称。`--raw` 加入更多信息。

两种导出都只在新文件完整写好后才替换已有的文件。

## tdln backup 和 tdln recover

```text
tdln backup [-d <FILE|DIR>] [--encrypt | --passphrase <PASSPHRASE>]
tdln recover -f <FILE> [--passphrase <PASSPHRASE>] [--replace-corrupt]
```

| 选项 | 说明 |
|---|---|
| `backup -d`、`--dst <FILE\|DIR>` | 目标文件或文件夹。默认以日期和时间命名，例如 `2026-01-31-08_30_00.backup.tdln`，不会替换已有的文件。自己指定的名称则可能替换已有的文件。 |
| `backup --encrypt` | 询问口令并加密备份。 |
| `recover -f`、`--file <FILE>` | 要恢复的备份。如果已加密，`recover` 会询问口令。 |
| `--passphrase <PASSPHRASE>` | 以参数传入口令。其他程序能看到它，建议改用 `--encrypt` 或 `TDLN_BACKUP_PASSPHRASE`。 |
| `recover --replace-corrupt` | 校验备份并取得传输锁后，将确认有结构损坏的文件移到 `<data_dir>/corrupt-<timestamp>/`，再导入备份。可能移动的文件包括 `tdln.sqlite` 及其辅助文件、`vault.enc` 和无效的 `vault.key`。 |

备份包含所有命名空间，并经过压缩。默认情况下，加密的文件以 `.backup.tdln.enc` 结尾。如果有账号的凭据无法读取，备份会停止。

如果备份口令错误，恢复会在打开本地存储前停止。如果本地保险库认证失败，请核对 `TDLN_VAULT_PASSPHRASE` 和原密钥。即使指定了 `--replace-corrupt`，单凭认证失败也不会移动保险库。

正常的存储文件会留在原位，但导入可能替换凭据。如果将另一个账号恢复到已有的命名空间，原来的传输记录会清空。恢复失败或中断时，已隔离的文件会留在隔离目录中。请保留备份并记下输出的路径，重试前先用 `tdln account ls` 核对账号。见[备份账号](guide.md#备份账号或换到另一台电脑)。

## tdln update

```text
tdln update [--dry-run] [-y] [-v <TAG>] [-f]
tdln update --notify on|off
```

| 选项 | 说明 |
|---|---|
| `--dry-run` | 查找新版本，但不安装。 |
| `-y`、`--yes` | 不询问，直接安装。 |
| `-v`、`--version <TAG>` | 安装指定版本，例如 `v0.2.4`，可以省略 `v`。最早支持 `v0.1.1`。 |
| `-f`、`--force` | 即使版本相同，或 `tdln` 由包管理器安装，也执行安装。 |
| `--notify <on\|off>` | 开启或关闭[新版本提醒](#新版本提醒)。 |

更新会先核对发布校验和，再替换正在运行的程序。如果替换失败，`tdln` 会尝试恢复旧版本。如果 `tdln` 由包管理器安装，命令只显示对应的更新命令，不做任何改动。见[更新](installation.md#更新)。

### 新版本提醒

执行某些命令后，`tdln` 会提醒有新的稳定版。它每天最多向 GitHub 查询一次，并在单独的进程中进行，命令不会因此等待。如果用发布压缩包或脚本安装，它会询问是否立即更新：`y` 安装，`n` 不再提醒这个版本，其他回答则第二天再问。其他情况下，它显示包管理器的更新命令。容器镜像不会显示提醒。

以下情况没有提醒：

- 没有终端，或使用 JSON 输出；
- 执行 `update`、`version`、`completion`、`capabilities`、`extension`、`dl --serve` 和任何 `--dry-run` 之后；`tui` 有[自己的提示](tui.md#新版本)；
- 设置了 `CI`，且值不是 `0`、`false`、`no` 或 `off`。

要关闭检查，执行 `tdln update --notify off`，或设置 `TDLN_NO_UPDATE_CHECK=1`。提醒不会影响命令的结果和退出码，检查时也不会发送账号数据。

## tdln doctor

```text
tdln doctor [--strict] [--ntp-probe <HOST>]
```

检查配置、数据库、凭据存储和网络，不会显示密钥。使用代理时，只检查代理是否响应。它不检查是否已登录。

如果数据库或当前账号使用的保险库需要更新版本，`doctor` 会报告版本并跳过网络检查。请升级 `tdln`，或将升级前的备份恢复到空的数据目录。预检会保留原文件。预检也受[打开 SQLite 数据库](#全局选项)的临时空间要求影响。保险库使用未知格式时，确认哪个账号使用它还可能需要完整的数据库私有副本。

| 选项 | 说明 |
|---|---|
| `--strict` | 有问题时以 `1` 退出。不加时退出码是 `0`。 |
| `--ntp-probe <HOST>` | 同时用这个服务器测量时钟偏差。 |

## tdln completion

```text
tdln completion bash|zsh|fish|powershell|elvish
```

输出补全脚本。见 [Shell 补全](installation.md#shell-补全)。

## tdln capabilities

```text
tdln capabilities [COMMAND]... --json
```

以 JSON 描述已安装的命令，不会连接网络。见[查询命令信息](automation.md#查询命令信息)。

## tdln skill

```text
tdln skill
```

输出[代理技能](installation.md#ai-代理技能)让 AI 代理阅读的使用指南。指南包含在程序中，所以描述的就是已安装的版本。

## tdln mcp

```text
tdln mcp [--allow-send]
```

在标准输入和标准输出上运行 [Model Context Protocol](https://modelcontextprotocol.io) 服务器，供不能在 shell 里运行命令的 AI 代理使用。每个工具运行一条 `tdln` 命令，并返回它的 JSON 结果。

| 工具 | 命令 | 作用 |
|---|---|---|
| `list_chats` | `chat ls` | 列出聊天和它们的 target，默认 100 个。 |
| `export_messages` | `chat export` | 返回一个聊天最新的消息，默认 20 条，也可以只返回带文件的消息。 |
| `download` | `download` | 把文件下载到本地文件夹，或只预览。 |
| `upload` | `upload` | 发送本地文件，或只预览。与其他 `upload` 一样，它也会完成之前被中断的 `upload --rm`。只在加了 `--allow-send` 时提供。 |
| `forward` | `forward` | 转发消息，或只预览。只在加了 `--allow-send` 时提供。 |

不加 `--allow-send` 时，服务器没有任何向 Telegram 发送内容的工具。[对脚本和 AI 代理的限制](security.md#对脚本和-ai-代理的限制)对每个工具都有效。

`download` 接受一个聊天或若干消息链接，`forward` 接受消息链接，两者都不接受导出文件。列表中的值都不能包含逗号，例如 `upload` 的路径；要读取的聊天不能为空白。遇到这样的值，服务器会返回参数无效的错误，不运行命令。命令运行失败时，工具在 `error` 中返回它的 [JSON 错误](automation.md#处理错误)，在 `output` 中返回它已经输出的 JSON，没有时为 `null`。如果命令崩溃，`error` 是一段包含退出状态的文字。

助手取消一次调用时，对应的命令会停止，与按下 `Ctrl-C` 相同。被取消的 `upload` 或 `forward` 可能已经发送了一部分文件或消息，所以重复调用之前，助手要先用 `export_messages` 查看聊天。如果之后的 `upload` 提示送达确认不完整（incomplete delivery confirmation），助手可以用 `restart` 重新发送缺少的文件，`chat`、`topic` 和 `caption` 与之前相同。

服务器不接受其他选项。请在启动它的地方设置 `TDLN_NS`、`TDLN_PROXY` 等[环境变量](#环境变量)，并先在终端里用 `tdln login` 登录。[MCP 服务器](installation.md#mcp-服务器)说明了怎样把它加到助手里。

## tdln tui

```text
tdln tui [OPTIONS]
```

| 选项 | 说明 |
|---|---|
| `--view <VIEW>` | 首先显示的视图：`transfers`（默认）、`queue`、`history`、`chats`、`network` 或 `accounts`。 |
| `-d`、`--dir <DIR>` | 下载文件夹。默认是当前目录下的 `downloads`，或 `TDLN_DOWNLOAD_DIR`。 |
| `--no-mouse` | 把鼠标留给终端，以便选择文字。 |
| `--no-animation` | 没有启动横幅和动画。 |
| `--color <MODE>` | `auto`（默认）、`color` 或 `mono`。设置了 `NO_COLOR` 时，`auto` 使用 `mono`。 |

见[全屏界面](tui.md)。

## tdln extension

```text
tdln extension list
tdln extension remove <NAME>... [--dry-run]
```

Go 版 `tdl` 的扩展不能在 `tdln` 中运行，因为它们是未签名的程序，而且会得到你的会话。这两个命令用来列出和删除 `~/.tdl-next/extensions` 中的残留内容。即使加上 `--dry-run`，`install` 和 `upgrade` 也会返回退出码 `1`。`remove` 预览成功时返回 `0`，文件保持不变。见[从 Go 版 `tdl` 迁移](migration.md)。

## tdln version

```text
tdln version [--no-animation]
```

显示版本、系统和代码库地址。在彩色终端中会先显示横幅，`--no-animation` 去掉动画效果。
