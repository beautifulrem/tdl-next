# CLI 参考

[English](../cli.md) · **简体中文**

> 本文译自英文版，如有出入以[英文版](../cli.md)为准。

**`tdln`** 的完整规格：选项、`TDLN_*` 环境变量、子命令、JSON 输出结构和退出码。终端内置帮助可运行 `tdln <command> --help` 查看。

- [约定](#约定)
- [全局选项](#全局选项)
- [其他环境变量](#其他环境变量)
- [命令](#命令)
- [JSON 输出](#json-输出)
- [退出码](#退出码)
- [行内进度](#行内进度)

## 约定

`tdln` 遵循 [clig.dev](https://clig.dev/)：

- **`stdout`** 只输出命令的结果内容：表格、`--json` / `--jsonl` 文档、shell 补全脚本、`version` 和 `--help`。
- **`stderr`** 输出交互提示、二维码、有界进度条、`--debug` 跟踪信息和 `error: ...` 诊断。
- **优先级：** 命令行参数优先于 `TDLN_*` 环境变量，环境变量优先于内置默认值。
- **版本查看：** `tdln --version` / `-V` 输出简洁的 `tdln <version>`；`tdln version` 输出完整构建信息（并支持 `--json` / `--jsonl`）。`update -v` / `--version <TAG>` 仍保留其子命令参数。
- **外观：** 在彩色终端中，CLI 与 TUI 共用同一套配色：具名 ANSI 颜色、次要文字变暗、不使用背景色；当 `COLORTERM` 为 `truecolor` 或 `24bit` 时，以 24 位色显示蓝到橙的品牌渐变。结果以一行回执输出，由状态符号、加粗标题和变暗的详情组成，例如 `✓ Downloaded 4 files · 6.50 MB · 1 already downloaded`。在管道、`NO_COLOR`、`--no-color` 和 `TERM=dumb` 下措辞相同，但不带符号和转义序列；`--json` / `--jsonl` 输出始终不变。

## 全局选项

全局参数可以写在子命令名之前或之后。

| 参数 | 环境变量 | 默认值 | 说明 |
|---|---|---|---|
| `-n`, `--ns <NS>` | `TDLN_NS` | `default` | 账号命名空间（`1..=64` 个 ASCII 字符 `[A-Za-z0-9._-]`，以字母或数字开头，不含 `..`）。 |
| `--storage <SPEC>` | `TDLN_STORAGE` | `sqlite` | 存储后端：`sqlite`（唯一选项）。仍接受 `type=sqlite,path=<PATH>`，但会忽略 `path` 并给出警告：数据库始终是数据目录（`TDLN_DATA_DIR`）下的 `tdln.sqlite`。 |
| `--proxy <URL>` | `TDLN_PROXY` | 自动检测 | 指定代理（`socks5://`、`socks5h://`、`http://`、`https://`）或用 `direct` 直连。默认依次检查 `ALL_PROXY`、`HTTPS_PROXY`、`HTTP_PROXY` 和系统代理，只使用端口正在监听的代理。`TDLN_NO_SYSTEM_PROXY=1` 或 `NO_PROXY` / `no_proxy` 中的任一非空条目都会完全关闭自动检测。显式指定的代理仍生效。 |
| `--ntp <HOST>` | `TDLN_NTP` | 无 | 通过 SNTP 服务器（`host[:port]`）测量并缓存时钟偏差。配置后，传输、预览和聊天命令需要探测成功才能继续。用 `--debug` 查看毫秒偏差。测量不会调整系统时钟或 Telegram 协议时钟。 |
| `--reconnect-timeout <DURATION>` | `TDLN_RECONNECT_TIMEOUT` | `5m` | 重连超时（`30s`、`5m`、`1h30m`；`0` 表示禁用）。 |
| `-t`, `--threads <N>` | `TDLN_THREADS` | `4` | 每个传输任务的并发分块 worker 数（`1..=64`）。 |
| `-l`, `--limit <N>` | `TDLN_LIMIT` | `2` | 并发传输任务数（`1..=64`）。 |
| `--pool <N>` | `TDLN_POOL` | `8` | 每个数据中心的媒体 TCP 连接数（`1..=64`）。 |
| `--delay <DURATION>` | `TDLN_DELAY` | `0` | 同一批次中相邻下载任务的启动间隔（`500ms`、`2s` 等）。 |
| `-s`, `--size <BYTES>` | `TDLN_SIZE` | `524288` | 传输分块大小（须为 `4096` 的倍数且能整除 `1048576`，最大 `524288`）。 |
| `--template <TEMPLATE>` | `TDLN_TEMPLATE` | 见下文 | 下载文件名模板（[过滤与模板](filtering-and-templates.md#文件名模板)）。 |
| `--debug` / `--verbose` | `TDLN_DEBUG` | 关闭 | 在 `stderr` 输出诊断日志和详细进度统计。 |
| `--disable-progress-ps` | `TDLN_DISABLE_PROGRESS_PS` | 关闭 | 隐藏行内进度中的进程 RSS/CPU 行。 |
| `--json` | | 关闭 | 在 `stdout` 输出格式化的 JSON（与 `--jsonl` 互斥）。 |
| `--jsonl` | | 关闭 | 在 `stdout` 输出紧凑的 JSON Lines（与 `--json` 互斥）。 |
| `--json-errors` | | 关闭 | 失败时在 `stderr` 末尾追加一条结构化 JSON 错误记录，`stdout` 和退出码保持不变。 |
| `--no-color` | `NO_COLOR` | 关闭 | 禁用 ANSI 颜色（`NO_COLOR` 非空或 `TERM=dumb` 时也会禁用）。 |

`--template` 为空时回退到默认值。`--template` 的默认值：

```text
{{ .DialogID }}_{{ .MessageID }}_{{ filenamify .FileName }}
```

默认模板会把文件名部分截断到 100 个字符，同时保证拼上数字 ID 后整条路径不超过 255 字节（扩展名尽力保留——扩展名本身过长时可能无法保留）；自定义模板仍按各路径段单独校验。

布尔型 `TDLN_*` 变量接受 `1`/`true`/`yes`/`on` 和 `0`/`false`/`no`/`off`。

## 其他环境变量

| 变量 | 说明 |
|---|---|
| `TDLN_DATA_DIR` | 状态目录（默认 `~/.tdl-next`，Windows 上为 `%USERPROFILE%\.tdl-next`）。 |
| `TDLN_API_ID`, `TDLN_API_HASH` | 自定义 Telegram API 凭据（必须同时设置）。 |
| `TDLN_PROXY_CA` / `TDLN_PROXY_CA_PEM` | `https://` `CONNECT` 代理所信任的自定义 PEM CA 证书包。 |
| `TDLN_NO_SYSTEM_PROXY` | 布尔值；为真时不识别系统代理，除非 `--proxy` / `TDLN_PROXY` 指定了代理，否则直连。 |
| `TDLN_DOWNLOAD_DIR` | `tdln dl` 和 `tdln tui` 的默认下载目录（未设置时为当前目录下的 `downloads`）；`-d` / `--dir` 优先于它。 |
| `TDLN_DISABLE_KEYRING` | 设为 `1` 后，新登录或恢复的账号使用加密保险库 `vault.enc`。已有的钥匙串账号仍需访问钥匙串，该设置不会迁移凭据。 |
| `TDLN_VAULT_PASSPHRASE` | 通过 Argon2id 从该口令派生 `vault.enc` 的加密密钥。 |
| `TDLN_BACKUP_PASSPHRASE` | 为 `tdln backup` 和 `tdln recover` 提供加密/解密口令，避免口令暴露在命令行参数中（`--passphrase` 优先）。 |
| `TDLN_UPDATE_BASE_URL` | 覆盖 `tdln update` 使用的 GitHub API 基础 URL；此时该命令不识别系统代理。 |
| `TDLN_NO_UPDATE_CHECK` | 布尔值；为真时不检查、也不提示新版本（见[新版本提示](#新版本提示)）。设置了 `CI` 时效果相同。 |
| `TDLN_INSTALL_CHANNEL` | 这份 tdln 的安装方式：`standalone`、`npm`、`pnpm`、`bun`、`yarn`、`cargo`、`homebrew`、`docker` 或 `source`。新版本提示和 `tdln update` 据此给出对应的更新命令。运行包内二进制时，Node 启动器会保留显式指定的 `npm`、`pnpm`、`bun` 或 `yarn`，否则根据路径判断包管理器。容器镜像会设置 `docker`。 |
| `TDLN_BINARY_PATH` | 覆盖 `tdl-next` npm 启动器解析到的原生二进制路径。 |
| `GITHUB_TOKEN` | `tdln update` 访问 GitHub API 时使用的认证令牌（只通过 HTTPS 发送到 `api.github.com`）。 |

## 命令

| 命令 | 别名 | 概要 |
|---|---|---|
| [`login`](#tdln-login) | | 登录 Telegram 账号（`desktop`、`code`、`qr`）。 |
| [`account ls`](#tdln-account) | `account list` | 列出已登录的账号命名空间。 |
| [`logout`, `account logout`](#tdln-logout) | | 退出某个命名空间并清除本地会话密钥。 |
| [`download`](#tdln-download) | `dl` | 从链接或导出的 JSON 下载媒体，或通过 `--serve` 流式播放。 |
| [`upload`](#tdln-upload) | `up` | 将本地文件或目录上传到 Telegram。 |
| [`forward`](#tdln-forward) | `fwd` | 在聊天之间转发或克隆消息。 |
| [`chat ls`, `chat export`, `chat users`](#tdln-chat) | | 查看聊天、导出消息记录或导出成员。 |
| [`backup`, `recover`](#tdln-backup-and-tdln-recover) | | 导出或恢复 `.backup.tdln` / `.backup.tdln.enc` 归档。 |
| [`update`](#tdln-update) | `upgrade` | 校验并应用来自 GitHub Releases 的二进制更新。 |
| [`doctor`](#tdln-doctor) | | 对配置、存储和数据中心（DC）做不涉及密钥的诊断。 |
| [`capabilities`](#tdln-capabilities) | `schema` | 不连接网络，以带版本的 JSON 描述当前构建的命令树。 |
| [`completion`](#tdln-completion) | | 生成 shell 补全脚本。 |
| [`tui`](#tdln-tui) | | 启动全屏终端界面（`tui` feature，默认启用）。 |
| [`extension`](#tdln-extension) | `extensions`, `ext` | 查看或删除旧版扩展目录（禁止执行）。 |
| `version` | | 输出版本和目标平台信息；在彩色终端中会先显示 TDL-NEXT 横幅和一段简短的激光揭示动画（`--no-animation` 跳过动画）。 |
| `help` | | 输出全局或子命令帮助。 |

### tdln login

```text
tdln login [-T desktop|code|qr] [OPTIONS]
```

| 选项 | 说明 |
|---|---|
| `-T`, `--type <TYPE>` | 可选 `desktop`（默认）、`code` 或 `qr`。旧别名 `--code` 已弃用，现有脚本请改用 `-T code`。 |
| `-d`, `--desktop <PATH>` | Telegram Desktop 根目录、`tdata` 目录或可执行文件路径。 |
| `-p`, `--passcode <PASSCODE>` | Telegram Desktop 本地密码。 |
| `--account-index <INDEX>` | 非交互模式下的 `tdata` 账号索引（从 0 开始）。 |
| `--user-id <USER_ID>` | 非交互模式下按用户 ID 选择 `tdata` 账号。 |
| `--logout-desktop` | 导入后直接删除所选 Telegram Desktop 账号的本地会话文件。省略此参数时，在退出 Desktop 的提示中确认也会删除这些文件。 如果所选位置已换成另一个用户，导入会停止。删除文件前还会再次核对所选 Desktop 会话。 |

当前命名空间已登录时，所有登录方式（`desktop`/`tdata` 导入、`code`、`qr`）都会拒绝执行。恢复的会话只要有主数据中心授权密钥，即使没有保存用户 ID，也受此保护。请改用 `-n <other-namespace>`，或先运行 `tdln logout`。等待登录确认期间，若另一个进程保存或恢复了账号，稍后完成的登录不会覆盖它。

### tdln account

```text
tdln account ls [-o table|json|jsonl]
```

列出已保存主数据中心授权密钥的命名空间。`-o` / `--output` 默认为 `table`，全局 `--json` / `--jsonl` 会覆盖它。

部分凭据存储不可用时，`account ls` 仍会列出可读取的账号，并在标准错误中提示哪些账号暂时无法读取。备份仍需读取所有已绑定账号的凭据。

恢复的应用配置缺少主数据中心授权密钥时，仍可再次备份，但不计入 `sessions_imported`。如果没有保存用户 ID，可以正常登录。已保存用户资料但缺少该密钥的命名空间不会出现在 `account ls` 中，TUI 会标为 `profile`。原命名空间仍受保护。可以恢复完整会话、使用其他命名空间，或先用 `tdln logout <namespace>` 清理原资料后再登录。

### tdln logout

```text
tdln logout [NAMESPACE]
tdln account logout [NAMESPACE]
```

退出 `NAMESPACE`（默认取 `-n` / `TDLN_NS`），并删除其会话快照和密钥存储中的凭据。退出时会在 Telegram 端吊销会话（`auth.logOut`）；若远端吊销失败，则给出警告并仅清除本地数据。请先完成或暂停该命名空间中的传输，并停止对应的 `dl --serve` 服务。如果另一个进程替换了会话，请重新打开账号后再传输或退出。

### tdln download

```text
tdln dl (-u URL | -f FILE)... [OPTIONS]
```

| 选项 | 默认值 | 说明 |
|---|---|---|
| `-u`, `--url <URL>` | | Telegram 消息 URL，可用逗号分隔或重复指定。 |
| `-f`, `--file <FILE>` | | 导出的聊天 JSON 文件，可用逗号分隔或重复指定。带根级 `"type"` 的导出按聊天类型解析——支持的 Telegram Desktop 聊天类型映射为 `user`/`chat`/`channel`——因此同号的其他类型对等方永远不会被误匹配；较旧的无类型导出沿用之前的查找方式。 |
| `-d`, `--dir <DIR>` | `downloads` | 目标目录，非绝对路径时相对于当前目录（环境变量 `TDLN_DOWNLOAD_DIR`）。 |
| `-i`, `--include <EXT>` | | 只包含这些扩展名（与 `--exclude` 互斥）。 |
| `-e`, `--exclude <EXT>` | | 排除这些扩展名（与 `--include` 互斥）。 |
| `--mime <MIME>` | | 匹配 MIME 类型前缀（例如 `image/`、`video/mp4`）。 |
| `--min-size <BYTES>` | | 媒体最小字节数（含）。 |
| `--max-size <BYTES>` | | 媒体最大字节数（含）。 |
| `--rewrite-ext` | | 按检测到的 MIME 类型改写扩展名。重名时保留已有文件和暂存数据，已知大小的下载可在重试时复用。CLI 重试时请再次指定 `--rewrite-ext`；TUI 恢复时会记住此选项，但不会覆盖已有文件。 |
| `--skip-same` | | 跳过文件名和字节数都匹配的已有文件。与 `--rewrite-ext` 同用时也检查可能的改写名称，例如 `file.bin` 可能改写为 `file.txt`，但不会改写为 `file.log`。此检查不比较文件内容。本批次已跳过的路径会被保留：`--overwrite` 不能通过其他条目的计划路径或改写目标覆盖它。 |
| `--desc` | | 将所有聊天的下载任务按消息 ID 降序调度。并发下载的完成顺序可能不同。 |
| `--takeout` | | 在 Telegram Takeout 会话中执行下载调用。 |
| `--group` | | 自动展开分组的媒体相册。 |
| `--continue` | | 续传未完成的 `.part` 下载——默认自动进行（与 `--restart` 互斥）。 |
| `--restart` | | 丢弃已保存的进度，从第 0 字节重新开始（与 `--continue` 互斥）。已完成的目标文件仍受覆盖保护，如需替换请使用 `--overwrite`。 |
| `--overwrite` | | 覆盖已存在的目标文件。 |
| `--dry-run` | | 预览解析后的目标路径与冲突，不下载任何内容（与 `--takeout` 和 `--serve` 互斥）。 |
| `--expect-plan FILE` | | 传输前校验保存的 JSON 下载计划，与 `--dry-run`、`--takeout` 和 `--serve` 互斥。 |
| `--progress-jsonl` | | 在 `stderr` 输出 JSON Lines 进度和错误（与 `--dry-run` 和 `--serve` 互斥；`stdout` 默认为 `--jsonl`）。 |
| `--serve` | | 不保存文件，改为在 `127.0.0.1` 上通过 HTTP 提供白名单内的媒体（`serve` feature；与仅用于落盘下载的过滤、相册分组和覆盖参数互斥）。 |
| `--port <PORT>` | `8080` | `--serve` 使用的本地回环 TCP 端口（`serve` feature）。 |

如果远端大小未知，指定 `--min-size` 或 `--max-size` 会过滤掉该文件，单独使用 `--skip-same` 不会仅凭同名跳过它。

对于已知大小的文件，`resumed_bytes` 表示本次确认可复用的已完成字节数，不是本次接收的字节数。`--restart` 时该值为零。标准下载会拆分文件内部的缺口，避免重复请求已完成的整块 4 KiB 数据；未对齐的边缘仍可能重叠。当文件引用刷新为流式下载提供了大小时，发布前最终长度必须与之相符。如果 SQLite 无法保存刷新后的文件引用、迁移后的数据中心信息或限流状态变更，下载会在发布文件前失败（单个文件的退出码为 `5`）。当 `.part` 暂存文件无法读取（权限或 I/O 错误）时，续传会失败并保留已记录的进度，而不会丢弃进度——修复该文件后重试即可。使用 `--jsonl` 时，从 stdout 读取已完成条目和最终汇总，从 stderr 读取诊断信息；即使没有输出汇总，也要检查退出码。

续传已知大小的文件前，`tdln` 会重新读取有 CRC32 记录的分块。损坏的分块会重新下载，不计入 `resumed_bytes`。大文件续传因此会增加本地读取量。普通下载仍按长度和文件头校验旧版临时文件。带计划的下载要求所有已保存范围都有分块校验记录。如有缺失，可以按普通方式续传，或在预览和执行新计划时都加上 `--restart`。

下载已知大小的文件时，如果刷新发现大小或内容改变，`tdln` 会在同一事务中保存新文件信息，并清除旧进度、文件头和分块校验值。事务提交后才会调整暂存文件的长度。如果事务失败，重试时仍可复用原有进度和暂存文件。新文件的首块下载完成后，其余分块才会并行下载。

取消已暂停的下载时，`tdln` 会按取消事务中记录的暂存路径检查和清理文件。如果其他进程已经移动了任务，旧路径上的文件会保留。

旧版 `<文件名>.part` 可能与其他下载的成品重名。复用或清理这类文件前，`tdln` 会核对完整文件头的校验记录，并检查是否有其他任务占用。无法确认归属时，旧文件保留在原处，新的下载会使用任务专属文件名并从零开始。

### tdln upload

```text
tdln up -p PATH... [OPTIONS]
```

`--chat` 和 `--to` 只接受能唯一确定目标类型的正数 ID。用户、普通群和频道的 ID 重合时，请使用用户名或明确指定类型。例如原始 ID 为 `7201` 时，`user:7201` 指用户，`-7201` 指普通群，`-1000000007201` 指频道或超级群。

| 选项 | 说明 |
|---|---|
| `-p`, `--path <PATH>` | 本地文件或目录路径，可用逗号分隔或重复指定。递归遍历会跳过内部暂存产物（`.tdln.<id>.part`、`.tdln-rm-<id>.tmp` 和 `.tdln-rm-<id>.stage` 目录）。显式指定文件名仍会上传。 |
| `-c`, `--chat <CHAT>` | 目标对象（`me`/`self`、`@username`、数字 ID 或 URL；默认为 Saved Messages）。 |
| `--topic <ID>` | 目标论坛话题或帖子 ID（`>= 0`），需要同时指定 `--chat`。从 v0.2.0 起，`--topic 1`（General）与省略 `--topic` 共用上传回执。更早的客户端可能单独记录回执，跨版本重试前请核对聊天记录。 |
| `-i`, `--include <EXT>` | 只上传匹配的扩展名（与 `--exclude` 互斥）。 |
| `-e`, `--exclude <EXT>` | 跳过匹配的扩展名（与 `--include` 互斥）。 |
| `--photo` | 将图片作为压缩照片而非文档上传。 |
| `--group` | 将上传内容打包成相册，每个最多 10 项。 |
| `--rm` | Telegram 确认送达后才删除本地源文件。上传前计算 SHA-256，发送前逐分片校验，删除前再次核对文件内容。被多个批次共享的 `.thumb` 缩略图仅当本次运行确认发送过相同字节时才删除。旧回执仍可避免重复发送，但没有摘要的回执和恢复日志均不能作为删除依据。普通清理会在私有数据目录中暂存文件。当挂载点不同或无法确认时，会在源文件旁创建私有子目录。即使没用 `--expect-plan`，也要在降级前用当前版本完成中断的清理。旧版会保留这类待清理记录，无法继续处理。如果有其他程序能改写这些目录中的内容，请去掉 `--rm`。升级或改变分片大小后，之前中断的上传可能需要从头开始。 |
| `--restart` | 忽略缓存的上传续传状态，从头重新上传。 |
| `--caption <TEXT>` | 按 Telegram HTML 解析的说明文字字面量。 |
| `--dry-run` | 预览计划的上传批次，不上传、不发送消息、不删除文件。 |
| `--plan` | 与 `--dry-run` 一起使用，读取文件和缩略图内容，生成可复用的 JSON 计划。默认清单无需计算新文件的完整指纹，不能用于 `--expect-plan`。 |
| `--expect-plan FILE` | 上传前校验全部批次及待删除文件，与 `--dry-run` 互斥。 |
| `--progress-jsonl` | 在 `stderr` 输出 JSON Lines 进度和错误（与 `--dry-run` 互斥；`stdout` 默认为 `--jsonl`）。 |

上传音频时，`tdln` 将时长四舍五入为整秒，最短为 1 秒。无法确定时长时，文件按普通文档发送。上传 MP4 时，只有影片元数据（`moov`）位于首个媒体数据块（`mdat`）之前，才会标记为支持流式播放。

上传和转发需要为批次中的每一项收到互不重复的正数消息 ID。上传前会写入待确认记录。如果服务端明确拒绝请求，程序会恢复此前的回执。若已有更新的回执，则保留新记录。

确认不完整，或回执写入、读取、恢复失败时，请先检查目标聊天再重试。待确认记录未解决时，程序会阻止自动重发该批次并保留本地文件。仅在确定需要重发整批文件时使用 `--restart`。

### tdln forward

```text
tdln fwd --from SOURCE... [OPTIONS]
```

| 选项 | 默认值 | 说明 |
|---|---|---|
| `--from <SOURCE>` | | 源消息 URL 或导出的 JSON 文件，可用逗号分隔或重复指定。非链接的值按字面量文件路径处理——文件名中的空白会被保留；若路径形似链接请加 `./` 前缀以便按文件读取。 |
| `--to <PEER>` | Saved Messages | 目标对象（`me`/`self`、`@username`、数字 ID 或 URL）。 |
| `--topic <ID>` | | 目标论坛话题 / 回复帖子 ID（`>= 0`）。 |
| `--edit <TEXT>` | | 用 Telegram HTML 替换说明文字或消息正文并切换为 `clone`。如果解析后的文本为空或只有空白（包括空标签），保留原文和所选模式。 |
| `--mode <MODE>` | `direct` | `direct`（服务端转发；受限时自动改为克隆）或 `clone`（不带转发来源的副本）。`data_dir/staging/clone_*` 中的暂存文件不能续传。中断后，启动恢复会取消已记录的暂存任务，清理身份匹配的临时文件。如需重试，请重新运行 `tdln fwd`。 |
| `--silent` | | 静默发送，不发出通知提示音。 |
| `--dry-run` | | 预览计划执行的转发操作，不实际发送。 |
| `--expect-plan FILE` | | 校验保存的 JSON 计划，并按预览的方式转发，与 `--dry-run` 互斥。 |
| `--single` | | 只逐条发送来源中指定的消息。提供一条相册链接时只发送对应的一项。要逐项发送整本相册，请分别提供每一项的链接。 |
| `--desc` | | 按消息 ID 跨聊天降序转发。未指定 `--single` 时，相册保持成组，按其中最大的消息 ID 排序。 |
| `--drop-author` | | 去掉原作者标头。 |
| `--drop-captions` | | 去掉原媒体说明文字。直接转发时需同时指定 `--drop-author`，也可以使用 `--mode clone` 发送副本。参数组合无效时，整批消息均不会发出。 |
| `--progress-jsonl` | | 在 `stderr` 输出 JSON Lines 进度和错误（与 `--dry-run` 互斥；`stdout` 默认为 `--jsonl`）。 |

以 `?single` 结尾的链接只选中那一条消息。若同时提供同一相册的普通链接，仍会转发整组，除非指定了 `--single`。重叠的消息只发送一次，`--desc` 不改变分组。

### tdln chat

```text
tdln chat ls [-o table|json|jsonl]
tdln chat export [-c CHAT] [OPTIONS]
tdln chat users -c CHAT [OPTIONS]
```

- **`chat ls`**：列出可访问的对话和论坛话题（`-o table|json|jsonl`）。 将 `Target` 列的值用于 `--chat` 或 `--to`，即可区分原始 ID 相同的对话。JSON 和 JSONL 中对应的字段为 `target`。
- **`chat export`**：以原子方式导出消息记录，供 `tdln dl -f` 和 `tdln fwd --from` 使用：
  - `-c, --chat <CHAT>`（默认 Saved Messages）、`-T, --type <time|id|last>`（默认 `time`）、`-i, --input <INT>`（`time`/`id` 为 `start,end`，顺序不限；`last` 为 `count`）、`--topic <ID>`（别名 `--reply <ID>`）、`-o, --output <FILE>`（默认 `tdln-export.json`）、`--with-content`、`--raw`、`--all`、`--takeout`。
  - 每条导出的消息记录总是包含 `id`、`type` 和 `file`；`--with-content` 会加上 `date`（Unix 时间戳）和 `text`；`--raw` 会加上部分消息元数据（ID、时间戳、文本、计数器和标志），而非完整的 Telegram 对象、媒体描述符或格式实体。根对象带有 `"id"` 以及 `"type"`（`user`、`chat` 或 `channel`；`--topic` 时为链接讨论组的类型），`tdln dl -f`/`fwd --from` 重新导入时会按类型解析。
- **`chat users`**：将成员分组（`users`、`admins`、`kicked`、`banned`、`bots`）导出到 `-o, --output <FILE>`（默认 `tdln-users.json`），可选 `--raw`。普通群会导出成员、管理员（含群主）和机器人。普通群没有可导出的被踢及被封禁成员列表。 如果 Telegram 拒绝提供普通群成员列表，命令会在 `skipped_buckets` 中列出 `users`、`admins` 和 `bots`。成员列表可见但群内没有机器人时，`bots_count` 为零，`bots` 不会列为跳过。

`chat export` 和 `chat users` 先在目标文件旁写入临时文件。数据刷盘后，程序会在替换前再次检查取消请求，若已取消则保留原文件。

### tdln backup and tdln recover

```text
tdln backup [-d FILE|DIR] [--passphrase PASSPHRASE | --encrypt]
tdln recover -f FILE [--passphrase PASSPHRASE]
```

`backup` 将所有命名空间写入一个 zstd 压缩的 JSON 快照：默认或 `-d` 指向已存在的目录时，文件名为 `YYYY-MM-DD-HH_MM_SS.backup.tdln`；使用 `--passphrase`、`TDLN_BACKUP_PASSPHRASE` 或交互式 `--encrypt` 时，则生成以 `Argon2id` + `ChaCha20-Poly1305` 加密的 `.backup.tdln.enc`。`recover` 以原子方式恢复 `.backup.tdln` 或 `.backup.tdln.enc` 归档（归档已加密且未设置 `--passphrase` / `TDLN_BACKUP_PASSPHRASE` 时，在 TTY 下会交互提示输入口令）。建议优先使用交互式 `--encrypt` 或 `TDLN_BACKUP_PASSPHRASE`，避免在命令行直接传入 `--passphrase`。

自动生成的文件名重名时，`backup` 会在归档后缀前追加序号，例如 `-1.backup.tdln.enc`。显式指定文件名时可能覆盖原文件。JSON 输出的 `output_path` 给出实际写入的路径。

运行 `recover` 前请先完成或暂停传输。把另一个账号恢复到同一命名空间时，会清除该空间原有的传输任务、历史和续传记录，磁盘文件保留。恢复同一账号会保留任务和历史。

如果恢复过程中已经改写了凭据，随后发生错误，`tdln` 会按相反顺序尝试还原。若回滚也失败，请保留备份，用 `tdln account ls` 核对受影响的账号后再重试。

### tdln update

```text
tdln update [--dry-run] [-y] [-v TAG] [-f]
tdln update --notify on|off
```

检查或安装来自 `beautifulrem/tdl-next` 的已验证版本（`--dry-run`、`-y`/`--yes`、`-v`/`--version <TAG>`、`-f`/`--force`）。通过 npm、pnpm、Bun、Yarn、Cargo、Homebrew 或 Docker 安装时，`tdln update` 默认给出相应的更新方法。加 `--force` 会直接替换二进制。指定 `-v` 时，Docker 提示会使用对应的镜像标签。Homebrew 用户需要指定版本或 npm 用户需要预发布版时，请使用对应的发布归档。`--notify off` 为当前数据目录关闭[新版本提示](#新版本提示)，`--notify on` 重新打开（配合 `--json` 输出 `{"notify": true|false}`）。 支持的最早 `tdln` 版本为 `v0.1.1`。旧版 `tdl` 的使用方式见[安装指南](installation.md#安装脚本)。

更新程序会拒绝草稿版本，并在下载任何文件前核对返回的标签是否与选定版本一致。版本号开头的 `v` 可以省略。预发布版不发布到 npm。容器安装可拉取带 `v` 前缀的对应预发布标签。

所选归档在校验文件中必须恰好有一条匹配记录。解压期间取消会保留已安装的程序。开始替换后，更新程序会完成替换，失败时则尝试还原旧程序。

#### 新版本提示

在会留下结果供阅读的命令（`login`、`account`、`logout`、`dl`、`up`、`fwd`、`chat`、`backup`、`recover`、`doctor`）结束后，如果有更新的稳定版，tdln 会提示一次。它最多每天向 GitHub 查询一次（查询失败后隔一小时再试），查询在独立的后台进程中进行，任何命令都不会因此等待网络，结果在下一次命令时显示。只看最新的稳定版，从不考虑草稿和预发布版本。提示内容取决于安装方式：

| 安装方式 | 提示 |
|---|---|
| 发布归档或安装脚本 | 询问 `Update now? [y/N]`。`y` 按 `tdln update` 的同样校验安装该版本，`n` 不再提示该版本，其他回答则第二天再问。 |
| npm、pnpm、Bun、Yarn | 打印该工具的命令，例如 `npm install -g tdl-next@X.Y.Z`。 |
| Cargo | 打印 `cargo install --locked --git https://github.com/beautifulrem/tdl-next.git --tag vX.Y.Z tdl-cli`。 |
| Homebrew | 打印 `brew upgrade <formula>`。 |
| 源码构建（`target/release`） | 打印 `git pull && cargo build --release --locked --bin tdln`。 |
| 容器镜像 | 不提示；请拉取新镜像。 |

同一版本每天最多提示一次。以下情况既不提示也不查询：

- stdin、stdout 或 stderr 不是终端，或输出为 JSON（`--json`、`--jsonl`、`ls -o json|jsonl`）；
- 命令是 `update`、`version`、`completion`、`extension`、`tui`（它有[自己的横幅](tui.md#新版本)）或 `dl --serve`；
- `TDLN_NO_UPDATE_CHECK` 为真，`CI` 设为 `0`/`false`/`no`/`off` 以外的值，或执行过 `tdln update --notify off`。

提示从不改变命令的输出和退出码。查询使用命令本身的代理与 CA 设置以及 `TDLN_UPDATE_BASE_URL`，不发送任何账号数据，状态保存在数据目录中的 `update-check.json`。

### tdln doctor

```text
tdln doctor [--ntp-probe HOST] [--strict]
```

运行不涉及密钥的健康检查，覆盖配置、SQLite WAL、密钥存储、媒体连接池、代理、数据中心连通性，以及可选的 `--ntp-probe <HOST>`。默认即使处于降级状态也返回退出码 `0`；传入 `--strict` 时会在 `healthy` 为 `false` 时返回退出码 `1`（同时仍向 `stdout` 输出完整的文本或 JSON 报告）。

### tdln completion

```text
tdln completion bash|zsh|fish|powershell|elvish
```

将 `tdln` 的补全脚本写到 `stdout`。参见 [Shell 补全](installation.md#shell-补全)。

### tdln tui

```text
tdln tui [--view VIEW] [-d DIR] [--no-mouse] [--no-animation] [--color MODE]
```

打开全屏终端界面（`--view transfers|queue|history|chats|network|accounts`、指定下载位置的 `-d`/`--dir`、`--no-mouse`、`--no-animation`、`--color auto|color|mono`）。需要交互式 TTY 和 `tui` Cargo feature。参见[全屏 TUI](tui.md)。

### tdln extension

```text
tdln extension list
tdln extension remove NAME... [--dry-run]
```

出于安全考虑，未签名的二进制扩展一律禁止执行。`list`（`ls`）只检查 `~/.tdl-next/extensions`，不会执行其中的二进制；`remove` 删除条目（`--dry-run` 可预览）。`install` 和 `upgrade` 以退出码 `1` 退出；未知的外部子命令以退出码 `2` 退出。参见[从 Go 版 `tdl` 迁移](migration.md)。

### tdln capabilities

`tdln capabilities --json`（别名 `schema`）在本地读取当前构建的命令树。`schema_version: 1` 提供 `features`、`output_modes`、`exit_codes` 和 `cli`。使用 `tdln schema up` 或 `tdln capabilities chat export --json` 可只在 `cli` 中返回所选子树，子树根节点包含继承的参数。别名会解析为正式名称。未知路径退出 `2`。完整树的全局参数只在声明它的节点列出一次。默认值来自参数声明，不包含当前环境或配置值。运行时仍会校验参数。`side_effects` 列出可能发生的用户操作（包括转发回退到克隆时的操作），空数组表示还需选择子命令。`up` 包含 `delete`，因为实际上传可能继续完成先前已授权的 `--rm` 清理。只有显式指定 `--rm` 才会请求新的删除操作。`effects_by_flag` 按长选项名给出替代列表。`--dry-run` 优先，标记为 `read_only`。描述不含附带的缓存或会话维护，也不代表授权。

`requires` 和 `conflicts` 使用参数 ID 而非选项拼写。例如 `up --topic` 依赖 `chat`，启用 HTTP 服务的构建中 `dl --port` 依赖 `serve`。`requires` 只描述 Clap 的无条件依赖，不包含依赖具体取值的运行时校验。

```sh
tdln dl -f out.json -d ./media --continue --skip-same --dry-run --json --json-errors > plan.json
tdln up -p ./videos -c me --group --dry-run --plan --json > upload-plan.json
# 确认预览成功并核对计划后，再单独执行下载
tdln dl -f out.json -d ./media --continue --skip-same --expect-plan plan.json --progress-jsonl > receipts.jsonl 2> events.jsonl
```

- `dl`/`up --dry-run` 需要登录，可能查询 Telegram 元数据并打开本地存储。它不传输媒体、不创建下载目标、不改变传输任务、不发送消息，即使指定 `--rm` 也不删除源文件。两种 JSON 模式都只返回一个计划，包含 `dry_run_count`、`dry_run_items` 和跳过计数。下载条目包含会话和消息 ID、大小（未知时为 `null`）及按内容执行 `--rewrite-ext` 前的路径；检查 `failed` 中的冲突。下载预览不支持 `--takeout` 或 `--serve`。上传条目包含来源、目标、类型和从 1 开始的批次号；`skipped_idempotent` 统计之前已发送的项目。即使 `dry_run_count` 为零也要检查 `would_remove_count` 和 `would_remove_files`：指定 `--rm` 时，先前已确认的上传仍可删除匹配的源文件。列表覆盖本批次并假设成功送达，删除时会重新校验文件身份（含已记录的 SHA-256 摘要）。预览不锁定或预留资源，实际执行时仍需检查权限、续传状态和目标。
- 上传计划和回执用 `target_peer_id` 与 `target_peer_kind`（`user`、`chat` 或 `channel`）共同标识目标。转发计划在数字 ID 之外还提供 `from_peer_kind` 和 `to_peer_kind`。
- 全局 `--json-errors` 保持 `stdout` 和退出码不变。失败时只解析 `stderr` 最后一行：`{"schema_version":1,"type":"error","category":"usage","code":"usage","exit_code":2,"retryable":false,"message":"Invalid arguments; see --help for usage"}`。按 `code`（如 `batch_failed` 或 `unhealthy`）处理，不要依赖 `message` 文本。前面可能有其他诊断信息。`retryable` 是协议错误、限流与瞬时 HTTP 响应的重试提示，批量部分失败不提供。`retry_after` 是可选的等待秒数（Telegram 等待或可重试响应中合法的 HTTP `Retry-After`）。该提示不保证重复执行安全，重新发送或删除前先核对回执。
- `dl`/`up`/`fwd --progress-jsonl` 向 `stderr` 输出紧凑 JSON 行，自动启用 `--json-errors`，关闭调试日志。除非显式使用 `--json`，否则 `stdout` 默认为 `--jsonl`。该选项与 `--dry-run` 和 `--serve` 互斥。并发读取两个管道。对 `type:progress` 按 `task_id` 跟踪（`kind`、`state`、`bytes_done`、`total_bytes`、`chunks_done`、`total_chunks`、`bytes_per_sec`、`eta_seconds`、`active_workers`、`target_workers`、`updated_at_ms`）。总量 `0` 可能表示未知，排队时时间戳可能为 `0`。下载的分块计数只统计本次尝试实际传输的分块；完全复用既有数据的下载可能以 0/0 分块完成。已完成暂存但发布失败的任务可能出现 `bytes_done` 等于 `total_bytes` 且 `state:"failed"` 的进度。续传下载或上传的 `bytes_done` 在首个新分块或分片成功前就包含已校验的续传字节。当传输中刷新导致文件缩小、替换或重置时，任务会先发布 `bytes_done` 归零、携带新 `total_bytes`/`total_chunks` 的快照，再接收任何新字节；合并未发出的进度也会先于状态变更刷新，因此 `failed`/`paused` 不会携带过期的字节数。快照可能重复或合并。还需处理 `rate_limit`、`resync`（落后时重放快照）、`warning` 和 `error`。跳过的项目和服务器直接转发可能没有进度。单个任务完成不代表消息送达，以最终回执和退出码为准；下载回执的 `resumed_bytes` 表示复用的字节数。`resync` 后应整体替换先前的任务视图，已完成的旧任务可能已被清除；完整回执以 `stdout` 为准。

### 校验保存的计划

下载和转发使用 `--dry-run --json` 或 `--dry-run --jsonl`，上传还需加上 `--plan`。预览成功后，保留完整的标准输出，避免重新编码导致 64 位 ID 丢失精度。计划文件须为不超过 64 MiB 的普通文件，建议放在输入和输出目录之外，妥善保管其中的账号 ID、路径和指纹。执行时保留原输入，去掉 `--dry-run` 和预览时使用的 `--plan`，换成 `--expect-plan FILE`。执行参数只来自当前命令。

- 引擎先用 `plan_id` 检查计划文件是否被修改，再核对账号和命名空间，之后才解析来源。请只使用可信的计划文件，有写入权限的人也能重新计算 ID。
- 下载计划包含会话类型、媒体身份、目标文件元数据和逐项跳过原因。模板中的 `.DownloadDate` 可能导致每次预览路径都不同。使用 `--expect-plan` 时，如果刷新文件引用导致媒体版本或大小变化，下载会停止。克隆转发的中转下载也遵守此规则。
- 带计划的下载中断后，只有实际任务未变时才能复用原来的 `tdln dl --expect-plan FILE` 命令。如果部分文件已完成或计划有变化，用 `--dry-run --json` 重新预览剩余任务，核对后把新计划传给 `--expect-plan`。TUI 和不支持计划的旧版客户端都无法续传此类任务。如需丢弃进度从头下载，请在支持计划的版本中使用 `--restart`。
- 降级前，请先用支持计划的客户端完成尚未结束的带计划下载和上传清理。旧版客户端无法将受保护的下载标为完成、续传或取消。全程使用原数据目录和命名空间（`-n`）。
  1. 停止其他传输并修复存储故障。从 JSON 或 JSONL 的最终汇总中收集所有待核对的 `task_id`，包括 `completed[]` 中标记 `sync_pending: true` 的条目和 `outcomes[]` 中含 `warning` 的条目。记录完成状态失败时，可能只有警告，没有 `sync_pending`。
     - **还要列出所有命名空间内受保护的任务**。中断时的回执可能为空或缺少某些 `task_id`。请指定数据目录里的数据库路径，运行 `sqlite3 -readonly "/path/to/tdln.sqlite" "SELECT t.id, t.namespace, t.state, t.destination FROM tasks t JOIN app_metadata m ON m.key='download_rewrite:'||t.id WHERE t.kind='download' AND json_extract(m.value_json,'$.requires_plan')=1;"`，记下返回的 ID 和路径。
     - 启动恢复可以校验已写入目标路径的文件。对于未下载完的任务，请在查询列出的命名空间中使用当前版本，保留原目标和选项，加上 `--dry-run --json` 仅预览未完成的输入。保存预览并核对路径后，将 `--dry-run` 换成指向该预览的 `--expect-plan FILE`。省略 `--restart` 以保留进度。
  2. 任选一种方式重试同步和校验。预览（`--dry-run`）会跳过这一步。
     - 有终端且客户端支持 TUI 时，运行 `tdln tui --view history`，保持界面开启，在另一个终端执行第 3 步。启动恢复还没结束时 History 就可能刷新，而且只显示最近最多 200 条记录，不显示任务 ID。
     - 无终端时，如果能安全保管所有命名空间的登录凭据，可以在降级前创建加密备份。通过密钥管理工具提供非空的 `TDLN_BACKUP_PASSPHRASE`，然后执行 `tdln backup --encrypt -d "/existing/private/directory/" --json`。请指定传输目录以外已存在的私有目录，确认 `encrypted` 为 `true`，并妥善保管备份。备份成功不能证明下载已经完成。
  3. **必须按任务 ID 逐一核对**。在 `sqlite3 -readonly "/path/to/tdln.sqlite" "SELECT state, destination FROM tasks WHERE kind='download' AND id='TASK_ID';"` 中指定数据目录里的数据库路径，并将 `TASK_ID` 逐一替换为实际 ID。
     - 普通路径要核对 `destination` 是否与回执或已审阅计划中的预期路径一致。非 UTF-8 路径的显示文本会丢失信息。将查询中的 `destination` 改为 `hex(destination)`，把十六进制结果解码为字节。若开头是 NUL 字节，后接 `tdln-path-v1:`，再把剩余的 ASCII 十六进制文本解码一次。用结果与原始文件系统路径比对，Unix 按原始字节比对，Windows 按大端 UTF-16 码元比对。
     - 启动恢复期间重复查询。使用 TUI 时，等所有任务都返回 `completed` 且路径正确，再按 `q` 退出。再执行第 1 步的受保护任务查询。只有结果为空且所有 ID 和路径都核对无误，才能降级。若恢复停滞，请保留当前版本并排查原因。
- 带计划的下载只会把文件保存到空闲的目标路径。使用 `--overwrite` 时，程序先把已有文件移入目标旁新建的 `.tdln-rm-<id>.stage` 目录，再核对实际移走的文件身份和元数据。若与计划不符，程序会停止发布并尝试将文件移回原位，不会覆盖新出现的文件。
- 若恢复失败，请检查 `changes[].recovery_path` 指向的文件。进程被强制结束后，请在暂存目录中查找原文件名。若目标路径已有文件，请保留两份文件。若路径空闲，请核对暂存的文件并将其移回原位，再重试。请保留下载的 `.part` 分片文件。
- 带计划的下载若已保存文件，却未能记录完成状态，请用相同输入重新预览，不要加 `--restart`。这也适用于 `--rewrite-ext` 已经改名的文件。带 `verify_task_id` 的条目列出实际目标路径和待核验的任务 ID。按新计划执行会重试目录同步并校验文件内容，优先于 `--skip-same`。即使加了 `--overwrite`，该条目也不会重新下载或替换文件。如果无法核验文件或缺少分块校验和，请保留文件并排查原因。
- 只有 `up --dry-run --plan` 生成可复用的上传计划。普通预览在核对已有回执或待清理文件时仍可能读取全部内容。执行前校验全部批次，逐批加锁后复核发送回执，不处理无关的历史清理记录。如果 General 话题的新旧回执对送达状态的记录不一致，不论时间先后，都会停止重试和清理。请先核对目标聊天。`--restart` 会再发一份，确认送达后仅取代发送时看到的那条旧记录。即使全部跳过，也应检查 `would_remove_files`。
- 带计划的 `up --rm` 会把确认送达的源文件移入私有数据目录，再做最后一次内容校验和删除。如果校验失败或中途取消，文件会留在私有目录，等待下次带计划的预览核对。请确保只有 `tdln` 会写入该目录。两端必须位于同一挂载点，Linux 上的绑定挂载也算独立挂载点。跨挂载点或无法核实挂载信息时，请去掉 `--rm` 后重新预览并执行。
- 转发预检会核对文本与格式、图片和文档的元数据、位置（包括实时位置更新）、相册分组、目标、编辑内容和发送方式。计划只记录内容指纹，不保存坐标。直转请求只向 Telegram 指定源消息 ID，无法锁定消息版本。预检后发生的编辑可能出现在目标聊天中。若服务器要求把直转改为克隆，或将服务端复制改为本地中转，带计划的执行会停止。

#### 恢复上传清理

如果带计划的 `up --rm` 在确认送达后清理中断，保留原参数，把 `--expect-plan FILE` 换成 `--dry-run --plan --json` 重新预览。含 `cleanup_id` 的计划只处理同一账号、同一组参数对应的待清理记录。核对 `would_remove_files` 后，用 `--expect-plan` 执行这份新计划。它不会发送消息，也不会处理其他清理记录。如果清理路径与原上传路径不同，可用 `would_remove_files` 或 `removed_files` 中的路径在 `cleanup_sources` 查到原路径。如有尚未上传的文件，清理结束后再预览。不加 `--plan` 的 `up --dry-run` 只预览普通上传，不列出带计划的清理操作。普通上传只会自动恢复普通上传留下的清理记录。

上传去重依据规范化路径区分文件。指向同一文件的多个硬链接属于不同输入。送达情况不明时，请沿用原路径重试。

只有聊天、话题、`--caption` 原文和媒体类型都一致时，才会根据待清理记录跳过已送达的文件。修改说明文字或切换照片与文档发送方式会发送新消息，除非已有匹配的回执。如果旧清理记录缺少说明文字的指纹，请先完成原有清理。只要本次上传中还有待清理文件，重试时就会核对原相册的回执，以及其余文件在启用和省略 `--group` 时的回执。如果新增文件改变了分组，重试时会用已记录的文件标识还原原相册并核实完整回执。如果硬链接或多份回执相互重叠导致分组无法确定，请核对目标聊天后用原文件列表重试。如果相册发生变化，未更改的成员可能失去与整组回执的对应关系。此时若客户端停止发送，请核对目标聊天，只预览仍需发送的文件。核对旧版回执需要保留原始路径和顺序。v0.1.x 的相册回执不含文件标识。若清理未完成且后续批次尚未确认送达，重试可能会在第一个有可能属于该相册的文件之前停止。待清理文件仍在使用的共享缩略图会保留。如果删除两个已确认相册的共有文件会导致其余文件失去送达凭据，命令会在传输或删除前停止。请去掉 `--rm` 重试，核对目标聊天后再手动清理。这些跳过的文件计入 `skipped_idempotent`，仍可发往其他目标。在同一账号、命名空间、聊天和话题下，分组上传会等待其他上传结束后单独执行。不分组的上传仍可并行。旧版客户端不使用这把锁。新增或更换缩略图后可以重新上传。共享的缩略图可能已由其他确认送达的 `--rm` 批次删除，因此仅缺少缩略图不会触发重发。切回旧版前，请先用支持计划的版本完成清理。旧版可能会阻止将这些文件发往任何目标。

恢复预览和回执会区分先前的删除和本次的 `removed_files`。如果上次已在私有目录核实并删除文件，但清理日志尚未清除，原路径会列在 `previously_removed_files` 中。如果源文件消失或被替换，且没有经过核实的暂存副本，回执会在 `unconfirmed_removals` 中列出原路径。即使清理命令成功退出，回执也会标记 `partial: true`。

如果 v0.2.4 的 `up --rm` 在清理时中断，可以用原文件、目录或多个 `-p` 参数重试，相册需保留 `--group`。普通重试会跳过回执匹配的已送达文档，只移除核验通过的暂存链接，保留其他硬链接。新文件仍会执行上传和 `--rm`。本次重试会跳过刚还原的目录及其内容。如果新文件会用到刚还原的 `.thumb`，命令会在发送该文件前停止。如果缩略图不在指定的输入范围内，部分回执会列出它的规范化路径。重试前请核对缩略图，并处理可能出现的暂存文件清理错误。识别缺失的文档需要目标聊天、话题和说明文字与原来一致。这项识别不适用于照片、有缩略图的文件、带筛选条件或带 `--restart` 的命令。

旧版日志没有记录父目录身份，原目录移走后，同一路径下可能是副本。源文件缺失时，普通重试会保留无法确认的日志，在回执中标记 `partial: true`，列出 `blocked_restorations` 或 `unconfirmed_removals`。批准恢复前，请核实送达结果并将原目录放回原处。无法确认时，请停止其他上传，保留两份文件。

用相同的输入参数加上 `--rm --dry-run --plan --json`，把预览保存在输入目录外。恢复计划不会发送文件。如果同一命令还留有待删除的文件，预览会在 `would_remove_files` 中列出这些文件，并同时列出互不冲突的旧版恢复任务。请核对两组路径。判定为不安全的旧版暂存项（例如重命名时预留的空文件）会保留日志，其他已确认的操作可以继续。如果所选旧版暂存项均不安全，并且没有其他计划清理任务，预览会返回原错误。读取暂存数据发生 I/O 错误时，预览会停止。请先排除读取错误再重试。指定 `clip.bin` 也会选中 `clip.thumb` 和 `clip.bin.thumb` 待处理的清理记录。即使原文件已消失，目录筛选仍可按 `bin` 扩展名匹配 `clip.bin.thumb`。对于 `clip.thumb` 这样的短名，可以从同目录的原文档或其清理记录识别扩展名。如果两者都已消失，请直接指定原文档路径。同时指定缩略图不会取消目录匹配。即使普通重试因缺少原文档而报错，部分回执仍可列出无法还原的缩略图。缩略图不单独计入送达次数。逐项核对 `restorations` 和 `unconfirmed_removals` 后，将预览参数换成 `--expect-plan FILE --json`。执行时会重新核验目录和暂存文件，只还原到空闲的原路径，并清除已确认的记录。新文件请另外预览上传。

如果替换文件刚移入私有目录就发生中断，请核对新计划的 `restorations`。其中每个暂存路径都对应一个原路径。只有原目录下的原文件名空闲时才会放回。如果还原前发现原目录缺失、被替换或被重定向，命令会保留日志，跳过该次移动。如果原目录在重命名过程中被移走，文件可能已经写入移走的原目录。v0.2.4 放在源文件旁的暂存文件会随原目录一起移动，新目录里的同名文件不会被用于还原。事后核验失败时，请先检查原目录和暂存路径。

还有其他可处理项时，预览会在 `blocked_restorations` 中列出受阻路径。对于直接指定的文件，这包括父目录消失、被重定向或变成普通文件的情况。报告会保留输入的路径写法，包括 `..`。预览不会创建缺失的目录，其他独立清理可以继续。请将原目录放回原位，再重新预览受阻文件。

执行时会重新校验普通文件的内容。在 Linux 和 macOS 上，恢复时优先使用禁止覆盖的原子重命名。目录必须使用此操作。对于其他条目，Unix 也可以通过硬链接恢复，不会跟随符号链接。如果文件系统无法安全放回条目，请核对两个路径再手动恢复。如果源文件在清理期间被替换并已放回，即使返回 `plan_changed`，当次部分回执也会在 `restorations` 中列出这次恢复。如果文件已恢复但记录还没清除，下次预览和回执会在 `previously_restored_files` 中列出已恢复的路径。如果两个路径都存在，只有确认它们指向同一个已恢复文件后，才会移除私有目录里的硬链接。

如果原名被占用，预览和失败的重试回执会在 `blocked_restorations` 中列出两条路径，如果 v0.2.4 日志对应的暂存项仍在，首次批准前的预览也会列出冲突。执行含冲突项的计划时，会保留两处文件和日志，完成其他独立清理后标记 `partial: true`，以退出码 5 结束。请核对路径，妥善移走占用原名的条目，再重新预览。冲突状态改变后，旧计划会失效。如果执行期间原名被占用，命令会保留两处文件。重试前请核对回执中的已完成操作。

如果还原成功后未能移除暂存链接，`restorations` 会列出已还原的文件。恢复 v0.2.4 的记录时，可以普通重试或重新生成恢复计划。两种方式都会核对两个名称，只清理暂存链接，不会发送替换文件。新计划会把文件列入 `previously_restored_files`。

#### 处理错误和部分完成的结果

使用 `--json-errors` 时，无效、版本不支持或包含失败项的计划返回 `invalid_plan`（退出码 2）。计划变化返回 `plan_changed`（退出码 1，`retryable: false`），`changes` 列出字段及从 0 开始的下标。每个数组最多展示 32 处差异，其余数量记为 `omitted`。重试前请检查 `phase`。

- `preflight` 表示预检未通过，尚未启动传输、发送消息或删除文件。请重新预览并核对。
- `execution` 表示运行时复查发现变化。已完成的操作不会自动回滚，重试前应先核对实际发送和传输结果。

带计划的下载部分完成时，回执会标记 `partial: true`。可从 `completed` 和 `outcomes` 核对已写入的文件和逐项错误。普通下载和带计划下载的 JSON 或 JSONL 文件项中，`sync_pending: true` 表示文件已可见、同步尚未完成。同步成功时没有此字段。重命名成功后的同步被信号打断时，两种模式都会列出已保存的路径和任务 ID，带计划的回执还会给出警告。完成前会保留重试 ID。带计划的下载在同步或保存完成状态失败时，会在对应结果中保留 `task_id` 并给出 `warning`。

计划通过校验后，客户端会创建缺失的输出目录，包括 `-d` 路径中的缺失目录。在 Unix 上，客户端会从下到上同步每个新目录在父目录中的记录，直到第一个原本就存在的目录。同步中断后，下次使用该目录的带计划下载会先重试。预览不会创建目录。

在 Windows 上，客户端会在重命名前同步文件数据，跳过目录同步。即使回执显示成功，也无法保证新目录项在断电后仍然存在。

在 Unix 上，只有带计划的下载会在请求文件数据前检查目录同步能力。检查失败时，请修复目标目录。输入和目标仍匹配时可复用原计划。普通下载在重命名前同步文件，重命名后再尝试同步目录。克隆转发的临时文件在上传前同步，无需同步临时目录。

重命名后同步目录时，如果出现磁盘读写错误或空间不足，两种下载都会将任务标为失败，返回退出码 5，并在部分回执中保留已保存文件的路径。如果保存任务状态也失败，错误信息会同时列出两次故障。如果通过硬链接发布文件，清理失败可能保留指向成品的暂存名。通过任一名称修改都会改变同一份文件。恢复时，客户端在核验通过后会尝试移除暂存链接。如果暂存文件已被替换、该名称还被其他任务使用，或者移除失败，暂存名会保留。

请先释放空间或修复文件系统。启动恢复会重试同步并核对文件。目录仍报存储错误时，任务会保持未完成。Unix 上带计划的下载始终要求目录同步成功。

对于仍未完成的普通下载，在 TUI 队列中按 `r`，或对相同媒体和目标路径加 `--overwrite` 重试，保持原来的 `--rewrite-ext` 设置。若同步目录时仍报读写错误或空间不足，主动重试时必须用已记录的分块校验和核对全部内容，并成功同步文件本身，才能完成任务。此时 CLI 会发出警告，并在完成条目中标记 `file_only_sync: true`。断电后文件名可能丢失。若需要保证目录项持久化，请修复存储后再次核验文件。只有要放弃进度时才用 `--restart`。任务完成后，再用 `--overwrite` 会发起新的传输。

在 Unix 上，重命名后如果系统不支持目录同步或权限不足，普通下载会立即重试同步，通过原有文件句柄核验成品，记录完成状态后才返回成功。只有后续重试才需要重新打开文件读取。如果只能同步文件本身，CLI 会在 stderr 发出警告，并标记 `file_only_sync: true`。断电后目录项仍可能丢失。核验或记录失败时，命令会返回部分回执和非零退出码。带计划的下载仍需成功同步目录。在 Linux 上，如有必要，请先恢复父目录的读取权限。恢复时只同步相关文件和目录。

如果取消操作在关闭超时前完成，已有文件写入的批次会输出回执。输出管道阻塞时，回执可能不完整。传输、关闭或写入错误（如磁盘已满）的退出码优先于信号退出码。带计划的传输完成后如果关闭失败，回执会保留已知结果并标记部分完成。尚未启动的项目没有对应的结果。普通上传和带计划的上传在确认送达或删除文件后失败时，JSON 或 JSONL 汇总会标记 `partial: true`，列出已记录的发送结果和已删除的文件，命令仍以原错误退出。送达确认丢失或进程中断时可能没有回执。重试前请到目标聊天核对消息 ID，尤其不要在未核对时用 `--restart` 重发。

带计划转发时，若部分消息已确认送达后再发生错误，JSON 或 JSONL 回执会标记 `partial: true`，并列出已确认的 `sent_message_ids`。退出码仍由原错误决定。克隆单元仅送达一部分时，同一条结果里的 `source_message_ids` 和 `sent_message_ids` 按位置一一对应。`staged` 只列已确认送达的中转任务。转发重试不会自动去重。请到目标聊天核对未确认的消息，只预览剩余来源。用 `--single` 可以避免单条消息再次展开为整个相册。

通过 `tdln schema dl --json`（也支持 `up` 和 `fwd`）读取 `cli.plan_version`、`cli.receipt_version` 和 `cli.transfer_schema`（[JSON Schema](../transfer.schema.json)）。校验执行的汇总回执带有与预览一致的 `plan_id`。用 `outcomes[].plan_index` 关联 `dry_run_items`，再用任务 ID 对照进度事件。转发下标指向一个发送单元，可能包含整个相册。本地中转的克隆还会给出下载和上传两段任务 ID。未使用 `--expect-plan` 的执行保留原有回执格式。

## JSON 输出

`--json` 输出单个格式化的 JSON 结果；`--jsonl` 每行输出一个紧凑的 JSON 对象（`completion` 和 `tui` 只有交互界面或脚本文本输出）。

| 命令 | 输出字段 |
|---|---|
| `login` | `namespace`, `user_id`, `username`, `home_dc`, `method` |
| `account ls` | 数组（`--json`）或逐行对象（`--jsonl`）：`namespace`, `app_kind`, `api_id`, `home_dc`, `user_id`, `username`, `first_name`, `last_name`, `is_bot`, `updated_at_ms` |
| `logout` | `namespace`, `remote_logged_out`, `local_purged` |
| `dl` | `completed`（`task_id`, `destination`, `total_bytes`, `resumed_bytes`）, `skipped_existing`, `skipped_filtered`, `skipped_deleted`, `deleted_ids`, `failed`（`source`, `error`）；`--jsonl` 先逐项输出每个已完成条目，最后输出汇总对象 |
| `dl --serve` | 启动时输出一行：`url`, `token`, `allowlist_count` |
| `up` | `uploaded`（`source_path`, `thumb_path`, `target_peer_id`, `target_peer_kind`, `sent_message_ids`）, `skipped_idempotent`, `removed_files` |
| `fwd` | `forwarded_count`, `cloned_count`, `dry_run_count`, `skipped_deleted`, `deleted_ids`, `sent_message_ids`，可选 `dry_run_items` |
| `chat ls` | 数组，元素含 `id`、`target`、`type`、`visible_name`，可选 `username` 和 `topics`。论坛话题不可访问时，仍保留该会话，在 `topics_error` 中说明原因，并向标准错误输出警告。 |
| `chat export` | `chat_id`, `output_path`, `exported_count` |
| `chat users` | `chat_id`, `output_path`, `users_count`, `admins_count`, `kicked_count`, `banned_count`, `bots_count`, `skipped_buckets` |
| `backup` / `recover` | `output_path`, `encrypted`, `namespaces_exported`, `bytes_written` / `namespaces_imported`, `sessions_imported`, `peers_imported` |
| `update` | 仅检查、已是最新、由包管理器托管或取消更新时输出 `current_version`、`latest_version`、`asset_name`、`asset_url`、`checksum_url`、`signature_url`、`update_available` 和 `forced`。安装回执包含 `check`、`updated`、`binary_path`、`sha256_hex` 和 `signature_verified`。独立安装的程序已是最新版本时，`--yes` 同时输出两组字段，`updated` 为 `false`。`--notify` 输出 `notify`。 |
| `doctor` | `version`, `healthy`, `config`, `storage`, `secrets`, `pool`, `ntp`, `connectivity`, `network_probe` |
| `extension list` | `deprecated`, `execution_blocked`, `extensions_dir`, `legacy_entries`, `guidance` |
| `version` | `name`（`"tdln"`）, `version`, `os`, `arch`, `repository` |

## 退出码

| 退出码 | 类别 | 常见原因 |
|---:|---|---|
| `0` | 成功 | 正常完成、`--help`、`version`，或下游 stdout 管道已关闭（`EPIPE`）。 |
| `1` | 一般失败 | 批量 `dl` 部分失败；`doctor --strict` 检测到不健康状态；`extension install` / `extension upgrade` 被禁止。 |
| `2` | 用法 / 配置 | 参数或 `TDLN_*` 值无效、模板或 HTML 语法错误、提示输入遇到 EOF、在非 TTY 上运行 `tdln tui`、未知子命令、服务器拒绝输入（未归类的 HTTP 400 RPC 错误）。 |
| `3` | 认证 | 命名空间未登录、密钥存储条目缺失、登录验证码或两步验证密码错误、`AUTH_KEY_DUPLICATED`。 |
| `4` | 网络 | 连接或 RPC 超时、代理或 TLS 错误、SNTP 失败、`--serve` 绑定端口失败。 |
| `5` | 存储 / 权限 | SQLite 或文件系统 I/O 错误、磁盘已满、`SafePath` 拒绝、`PermissionDenied`、聊天限制转发。 |
| `6` | 完整性 | SHA-256/CRC 不匹配、消息或对象不存在（`NotFound`）、传输状态无效。 |
| `129` | `SIGHUP` | 被 `SIGHUP` 终止。 |
| `130` | `SIGINT` | 被 `Ctrl+C` 中断（在限定的关闭时间内刷写状态）。 |
| `143` | `SIGTERM` | 被 `SIGTERM` 终止。 |

## 行内进度

![tdln version、tdln chat ls 以及带行内进度的 tdln dl](../assets/demo/cli.gif)

传输命令（`dl`、`up`、`fwd`）会在 `stderr` 上绘制一个最多 8 行的 ANSI 进度块（约 100 ms 刷新一次，按 UAX #29 计算 CJK 和 emoji 显示宽度并截断，在非 TTY 或 `TERM=dumb` 下自动退化为普通文本行，退出时保证恢复光标）。

- 第一行是汇总：一个旋转指示符、已完成/总文件数、一条整体的 `━╸─` 进度条（真彩色终端下为渐变填充，否则为强调色，传输进行时有一道光带沿进度条扫过）、百分比、合计速度和剩余时间。其后每个进行中的传输各占一行，依次是 TUI 的状态符号、名称、一条起始宽度为 64 列的进度条、百分比、速度和预计剩余时间；终端变窄时会省略部分列。
- 已完成、失败、已取消的文件以及限流提示会以 `✓` / `✗` / `⊘` / `◷` 行的形式滚动到进度块上方，保留在终端历史中。在管道中则改为输出普通的 `done:`、`failed:` 和 `canceled:` 行。
- `◷ rate-limit FloodPremiumWait` 表示 Telegram 在限制非会员账号的传输速度。tdln 会暂停该数据中心、把它的并发减半，等待结束后继续，不论重复多少次；调高 `--threads` 或 `--limit` 不会更快。`FloodWait` 是普通的 flood wait，每个分块重试几次后传输才会失败。
- 所有传输结束后，进度块收起为只剩汇总行，并显示总大小。
