# 故障排查与常见问题

[English](../troubleshooting.md) · **简体中文**

> 本文译自英文版，如有出入以[英文版](../troubleshooting.md)为准。

先运行内置的检查。它会测试存储、凭据和网络，不会显示任何密钥：

```sh
tdln doctor
```

使用代理时，它只检查代理是否响应，不检查能否通过代理连上 Telegram。它也不检查是否已登录，请用 `tdln account ls` 查看。

**故障**

- [找不到 tdln 命令](#找不到-tdln-命令)
- [连不上 Telegram](#连不上-telegram)
- [登录问题](#登录问题)
- [下载慢或经常暂停](#下载慢或经常暂停)
- [下载失败或没有找到文件](#下载失败或没有找到文件)
- [上传命令拒绝再次执行](#上传命令拒绝再次执行)
- [留下了隐藏文件](#留下了隐藏文件)
- [本地数据库或加密保险库损坏](#本地数据库或加密保险库损坏)
- [Linux 服务器和容器中的问题](#linux-服务器和容器中的问题)
- [界面显示不正常](#界面显示不正常)

**常见问题**

- [使用它会被 Telegram 封号吗？](#使用它会被-telegram-封号吗)
- [比官方应用快吗？](#比官方应用快吗)
- [能下载我没有加入的聊天吗？](#能下载我没有加入的聊天吗)
- [能用机器人登录吗？](#能用机器人登录吗)
- [它会把哪些数据发到哪里？](#它会把哪些数据发到哪里)

[报告问题](#报告问题)

## 找不到 tdln 命令

打开一个新的终端窗口，让它读取更新后的 `PATH`。如果仍然找不到，说明安装目录不在 `PATH` 中。各系统的默认目录见[安装指南](installation.md#安装脚本)。

## 连不上 Telegram

`tdln` 长时间显示 `Connecting to Telegram…` 或 `Retrying Telegram…`，或以退出码 `4` 失败。错误信息会说明使用了哪条线路：

| 错误信息中有 | 解决办法 |
|---|---|
| `direct connection` 或 `directly` | 如果你的网络无法访问 Telegram，请[设置代理](guide.md#通过代理连接)。 |
| `via proxy …, detected from …` 或 `via … (…)` | 这个代理是 `tdln` 自动找到的。如果不对，用 `--proxy` 指定正确的代理，或用 `--proxy direct` 直连。 |
| `via proxy …` | 你设置的代理没有响应。检查地址，并确认代理正在运行。 |

如果代理没有生效，检查 `NO_PROXY`。只要其中有内容，自动查找就会关闭。

如果 `https://` 代理使用私有证书，让 `TDLN_PROXY_CA` 指向对应的 CA 文件。

## 登录问题

**`not logged in for namespace '…'`**
你用另一个名称登录过，或者还没有登录。`tdln account ls` 会列出你的账号。用 `-n <名称>` 选择一个，或执行 `tdln login`。

**`namespace '…' is already signed in`**
每个命名空间只能有一个账号。用 `tdln -n <新名称> login` 添加另一个账号，或先执行 `tdln logout`。

**`no Telegram Desktop tdata directory found`**
没有安装 Telegram Desktop，或者它的数据在其他位置。用 `tdln login -T desktop -d <PATH>` 指定目录，或改用 `-T qr` 登录。另一款原生应用“Telegram for macOS”无法导入。

**`auth key duplicated`**
Telegram 发现同一个会话在两处同时使用，于是结束了它。两台电脑使用同一个会话的副本时就会这样，例如恢复备份之后。执行 `tdln logout`，再重新登录。在每台电脑上分别执行 `tdln login -T qr`。

**`secret store unavailable`**
系统钥匙串已锁定或无法访问。解锁后重试。设置 `TDLN_DISABLE_KEYRING=1` 解决不了这个问题：它不会移动已有的账号，而且设置期间无法使用钥匙串中的账号。

## 下载慢或经常暂停

查看 `rate-limit` 提示：

- **`FloodPremiumWait`** 是 Telegram 对非 Premium 账号的限速。无论出现多少次，`tdln` 都会自动等待并继续。提高 `--threads` 或 `--limit` 不会变快。
- **`FloodWait`** 表示短时间内请求过多。`tdln` 会等待并重试几次，之后传输会失败。请降低 `--limit` 和 `--pool`，加上 `--delay 1s`，过一段时间再执行。

如果没有这些提示，见[调整速度](guide.md#调整速度)。

## 下载失败或没有找到文件

**`already exists; pass --skip-same … or --overwrite`**
文件以前已经下载过。`--skip-same` 会跳过它，`--overwrite` 会替换它。

**`Downloaded 0 files · N filtered out`**
所有文件都被过滤掉了。使用 `--min-size` 或 `--max-size` 时，大小未知的文件也会被排除。

**`deleted in Telegram`**
消息已经不存在。如果链接是手动输入的，请检查消息 ID。

**`bare peer … cannot be downloaded directly`**
你指定的是聊天，不是消息。要下载整个聊天，请用 [`--chat`](guide.md#从聊天记录下载) 代替 `--url`。

**相册只下载了一个文件**
加上 `--group`。

**PowerShell 在 `@name` 处报错**
加上引号：`-c '@name'`。

**`path safety violation`**
[文件名模板](filtering-and-templates.md#文件名模板)生成的路径超出了目标文件夹，或者包含系统不允许的名称。请用 `filenamify` 处理名称。

## 上传命令拒绝再次执行

发送消息前，`tdln` 会先做记录，收到 Telegram 的答复后再确认。如果连接恰好在中间断开，就无法知道消息是否已经送达。这时 `tdln` 会拒绝再次发送，并保留本地文件。

提示中会写明是哪个文件，相册则写第一个文件。请到目标聊天中查看哪些文件已经送达，再用 `-p` 只指定缺少的文件。如果提示中的文件也在其中，请加上 `--restart`，这样指定的文件都会重新发送。

如果提示 `source cleanup is pending`，说明文件已经送达，但 `--rm` 没能删除本地文件。请先解决原因（例如权限不足），再重新执行命令。这时使用 `--restart` 会重复发送。

## 留下了隐藏文件

| 文件 | 说明 | 处理方法 |
|---|---|---|
| `.tdln.<id>.part`，旧版本是 `<filename>.part` | 未完成的下载 | 重新执行同一条 `tdln dl` 命令来完成，或在[全屏界面](tui.md)中取消。 |
| `.tdln-rm-<id>.tmp` | `up --rm` 删除到一半时中断的文件，可能是唯一的副本 | 不要删除。执行任意一次 `tdln up` 来完成清理。如果失败，错误信息会给出文件名。 |

## 本地数据库或加密保险库损坏

如果 `tdln` 以退出码 `5` 失败，并提示 `database integrity check failed`、`file is not a database`、`invalid vault file` 或 `secret vault corrupted or authentication failed`，请按以下步骤检查。

1. **先检查 `TDLN_VAULT_PASSPHRASE`。** 正常的 `vault.enc` 在口令输入错误时也会报 `vault AEAD authentication failed`。请同时核对原密钥。密文损坏也可能导致相同的错误。如果认证仍然失败，请保留原数据目录，将 `TDLN_DATA_DIR` 指向空目录，再从已验证的备份恢复。
2. **确认文件结构损坏后，用 `--replace-corrupt` 从备份恢复。** 例如，以下命令可以隔离文件头不完整的保险库。

```sh
tdln recover --replace-corrupt -f accounts.backup.tdln.enc
```

备份校验失败时，本地存储保持原样。校验通过后，`tdln` 会持有独占传输锁，移动损坏文件并导入备份。单凭保险库认证失败不会触发隔离。隔离数据库时，`-wal`、`-shm` 和 `-journal` 辅助文件也会一起移动。

如果移动文件后恢复失败，请查看错误中列出的路径，并保留整个 `corrupt-<timestamp>` 目录。重试前先用 `tdln account ls` 核对账号。恢复可能更新正常的存储，同一命名空间换成其他账号时还会清空原有传输记录。

## Linux 服务器和容器中的问题

**提示缺少某个 `GLIBC` 版本，或在 Alpine Linux 上提示 `not found`**
预编译程序需要 glibc 2.28 或更新版本。在其他系统上，请使用 [Docker 镜像](installation.md#docker)或[用 Cargo 编译](installation.md#cargo)。

**服务器上没有钥匙串**
`tdln` 会使用加密文件 `vault.enc`。如果想主动选择它，在登录前设置 `TDLN_DISABLE_KEYRING=1`，并用 `TDLN_VAULT_PASSPHRASE` 设置口令。请在首次登录前设置口令。以后每次运行都需要同一个口令，而且[之后不能添加或取消](guide.md#保护加密文件)。

**在 Docker 中提示 `permission denied`，或文件不属于你**
先自己创建文件夹，再以自己的用户 ID 运行容器，参见 [Docker 示例](installation.md#docker)。

**`not an interactive terminal`**
`tdln tui` 和登录时的提问需要终端。Docker 请加 `-it`，SSH 请用 `ssh -t`。

## 界面显示不正常

- 去掉颜色：使用 `--no-color` 或设置 `NO_COLOR=1`。在全屏界面中按 `t`。
- 关闭全屏界面的动画：`tdln tui --no-animation`。
- 想在全屏界面中用鼠标选择文字：启动时加 `--no-mouse`。
- 日志文件里全是进度信息：使用 `--json`，并重定向 `stderr`。

## 使用它会被 Telegram 封号吗？

Telegram 允许第三方应用，同时[说明](https://core.telegram.org/api/obtaining_api_id#using-the-api-id)：所有使用非官方客户端的账号都会受到观察，以防止滥用。发垃圾消息、刷屏和刷量会导致封号。除了 Telegram，没有人能保证某个账号是安全的。

要降低风险，请保持默认设置，不要发送打扰他人的消息，也不要用刚注册的账号执行大批量任务。

## 比官方应用快吗？

它会同时打开多个连接，能更充分地利用带宽，但不能突破账号的限制。本项目没有和官方应用做过对比测试，[基准测试](benchmarks.md)只与 Go 版 `tdl` 比较。

## 能下载我没有加入的聊天吗？

只有你的账号能打开那条消息时才可以，例如公开频道。`tdln` 的权限和你在官方应用中的权限相同。

## 能用机器人登录吗？

不能，不支持机器人令牌。

## 它会把哪些数据发到哪里？

`tdln` 与 Telegram 通信。它还会向 GitHub 查询是否有新版本，每天最多一次，[可以关闭](cli.md#新版本提醒)。它没有遥测。如果设置了 `--ntp`，它还会连接你指定的时间服务器。

## 报告问题

先[搜索已有的 issue](https://github.com/beautifulrem/tdl-next/issues?q=is%3Aissue)。如果没有相同的问题，再[新建一个](https://github.com/beautifulrem/tdl-next/issues/new/choose)，并附上：

- `tdln version` 和 `tdln doctor` 的输出；
- 完整的命令和错误信息；
- 同一条命令加上 `--debug` 后的输出。

发布前，请删除手机号、聊天名称、私有链接和本地路径。不要分享会话文件、备份或数据目录。[安全问题](security-policy.md)请私下报告。
