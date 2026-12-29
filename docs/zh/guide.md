# 用户指南

[English](../guide.md) · **简体中文**

> 本文译自英文版，如有出入以[英文版](../guide.md)为准。

用 `tdln` 完成常见任务的方法。各节互相独立，可以直接跳到需要的部分。如果是第一次使用，请先看[快速上手](quickstart.md)。所有选项见 [CLI 参考](cli.md)。

- [登录](#登录)
- [使用多个账号](#使用多个账号)
- [通过代理连接](#通过代理连接)
- [指定聊天](#指定聊天)
- [通过链接下载](#通过链接下载)
- [从聊天记录下载](#从聊天记录下载)
- [持续更新本地副本](#持续更新本地副本)
- [续传、跳过或覆盖](#续传跳过或覆盖)
- [调整速度](#调整速度)
- [上传文件](#上传文件)
- [转发消息](#转发消息)
- [串流到播放器](#串流到播放器)
- [导出成员列表](#导出成员列表)
- [备份账号或换到另一台电脑](#备份账号或换到另一台电脑)
- [tdln 的数据存放位置](#tdln-的数据存放位置)

## 登录

有三种方式：

| 方式 | 命令 | 适用情况 |
|---|---|---|
| 二维码 | `tdln login -T qr` | 手机上已登录 Telegram。 |
| 验证码 | `tdln login -T code` | 能在另一个 Telegram 应用中收到验证码。 |
| Telegram Desktop | `tdln login -T desktop` | 这台电脑上的 Telegram Desktop 已登录。 |

默认是 `-T desktop`。它读取 Telegram Desktop 的本地文件，不需要在手机上确认。如果找不到这些文件，用 `-d <PATH>` 指定位置。如果 Desktop 里有多个账号，`tdln` 会询问导入哪一个，也可以用 `--account-index` 或 `--user-id` 提前指定。

> [!IMPORTANT]
> 从 Telegram Desktop 导入的账号与 Desktop 共用同一个 Telegram 会话。以后执行 `tdln logout`，两边都会退出登录。如果希望互不影响，请用 `-T qr` 或 `-T code` 登录。

导入前，`tdln` 会询问是否退出 Desktop。回答 `N` 会保留 Desktop 的本地文件。回答 `y` 或加上 `--logout-desktop` 会删除它们。

`tdln logout` 会在 Telegram 服务器上结束会话，并删除本地凭据。

## 使用多个账号

用 `-n` 给每个账号指定一个命名空间：

```sh
tdln -n work login -T qr
tdln -n work dl -u https://t.me/telegram/459
tdln account ls
```

不加 `-n` 时使用命名空间 `default`。设置 `TDLN_NS` 可以改变当前终端的默认值。

## 通过代理连接

直接传入代理地址，或在环境变量中设置一次：

```sh
tdln --proxy socks5://127.0.0.1:1080 doctor
export TDLN_PROXY="socks5://127.0.0.1:1080"
```

支持 `socks5://`、`socks5h://`、`http://` 和 `https://`。

没有设置时，`tdln` 会自动查找代理。它依次检查 `ALL_PROXY`、`HTTPS_PROXY`、`HTTP_PROXY`，以及 Windows、macOS 或 GNOME 的系统设置，使用第一个正在监听的代理。要关闭自动查找，用 `--proxy direct` 直连，或设置 `TDLN_NO_SYSTEM_PROXY=1`。

> [!NOTE]
> 只要 `NO_PROXY` 中有内容，哪怕只写了 `localhost`，自动查找就会对所有地址关闭。用 `--proxy` 或 `TDLN_PROXY` 指定的代理不受影响。

## 指定聊天

`tdln chat ls` 列出你的账号能看到的聊天。`--chat`、`--to` 等选项接受以下任意一种写法：

| 写法 | 示例 |
|---|---|
| 收藏夹（Saved Messages） | `me` 或 `self` |
| 公开用户名 | `@telegram` |
| `tdln chat ls` 的 `Target` 列 | `-1001234567890` |
| 链接 | `https://t.me/telegram` |

用户、普通群组和频道的数字 ID 可能相同。如果某个数字有歧义，请复制 `Target` 列的值。例如，`user:7201` 是用户，`-7201` 是普通群组，`-1000000007201` 是频道或超级群组。

> [!TIP]
> 在 PowerShell 中要给用户名加引号：`-c '@telegram'`。不加引号的 `@名称` 在那里有特殊含义。

## 通过链接下载

```sh
# 一条消息
tdln dl -u https://t.me/telegram/459

# 一条消息所在的整个相册
tdln dl -u https://t.me/telegram/458 --group

# 多个链接，保存到其他文件夹
tdln dl -u https://t.me/telegram/458 -u https://t.me/telegram/459 -d ~/Videos
```

只要你的账号能打开，私有频道和评论的链接也可以使用。含有 `?` 的链接要加引号：

```sh
tdln dl -u "https://t.me/c/1234567890/42"
tdln dl -u "https://t.me/channel/100?comment=255"
```

文件默认保存到 `./downloads`，可以用 `-d` 或 `TDLN_DOWNLOAD_DIR` 更改。修改文件名的方法见[文件名模板](filtering-and-templates.md#文件名模板)。

## 从聊天记录下载

`--chat` 下载一个聊天的全部媒体。用[过滤选项](filtering-and-templates.md#过滤下载)选择文件：

```sh
tdln dl -c @telegram -d ./media --include mp4,mkv --skip-same
```

想先查看列表，请加上 `--dry-run`。

加上 `--topic`，只下载论坛的一个话题，或一条频道帖子下的评论：

```sh
tdln dl -c @channel --topic 100      # https://t.me/channel/100 下的评论
```

只下载一部分历史记录时，先导出消息列表，再按列表下载：

```sh
tdln chat export -c @telegram -T last -i 500 -o telegram.json
tdln dl -f telegram.json -d ./media --include mp4,mkv --skip-same
```

`-T` 决定 `-i` 的含义：

| 范围 | 示例 |
|---|---|
| 最近的消息 | `-T last -i 500` |
| 两个消息 ID 之间 | `-T id -i 100,460` |
| 两个 Unix 时间之间 | `-T time -i 1700000000,1735689600` |

不加 `-T` 和 `-i` 时，导出全部历史记录。默认只包含带媒体的消息，加上 `--all` 才包含全部消息。`--with-content` 会加入日期和正文，`--topic <ID>` 只导出论坛的一个话题。

`tdln dl -f` 也能读取 Telegram Desktop 以 JSON 格式导出聊天记录时生成的 `result.json`。

导出大量消息时，可以加上 `--takeout`，通过 [Takeout 会话](https://core.telegram.org/api/takeout)发送请求。这是 Telegram 专门为导出个人数据提供的方式。

## 持续更新本地副本

加上 `--incremental`，`tdln` 会记住在一个聊天中看到的最后一条消息。再次运行同一条命令，只下载新内容：

```sh
tdln dl -c @telegram -d ./media --include mp4,mkv --incremental
```

- 第一次运行会处理全部历史记录，并跳过文件夹中已有的文件。
- 失败或中断的文件会在下次运行时重试。
- 如果上一次运行还没结束就开始了下一次，后者会等待前者完成。
- 下载完成的文件可以移动、改名或删除，不会重新下载。
- 每个聊天、话题和每组过滤选项都有各自的位置，但文件夹不影响位置。要下载到新的文件夹，请加一次 `--restart`，从第一条消息重新开始。

加上 `--watch`，命令会一直运行并检查新消息。下面的例子每五分钟检查一次：

```sh
tdln dl -c @telegram -d ./media --include mp4,mkv --incremental --watch 300
```

只有下载了文件或有文件失败时才会输出结果，使用 `--json` 时每次输出一个 JSON 文档。遇到网络错误时，会在下一次检查时重试。按 `Ctrl+C` 停止。如果要在固定时间运行，请不加 `--watch`，改用 `cron`、`systemd` 或 Windows 任务计划程序。

## 选择视频画质

Telegram 会把频道中的许多视频转换成较低的画质。想节省空间时，可以指定其中一种：

```sh
tdln dl -c @telegram --mime video/ --video-quality 720p
```

`tdln` 会选择不高于该画质的最好版本。如果所有版本都高于它，就选择最低的版本。同一画质有两个文件时，选择较小的。没有转换版本的视频会按原样下载。

转换版本的文件名以画质开头，例如 `720p_clip.mp4`。过滤选项检查的是实际下载的版本，所以 `--max-size` 比较的是转换后的大小。

## 续传、跳过或覆盖

下载中断后，重新执行同一条命令即可。`tdln` 按分块保存进度，会先检查磁盘上已有的数据，再下载其余部分。如果 Telegram 没有提供文件大小，该文件会从头下载。

除非你明确要求，已下载完的文件不会被替换：

| 需求 | 选项 |
|---|---|
| 跳过已有的文件 | `--skip-same` |
| 替换已有的文件 | `--overwrite` |
| 丢弃未完成的进度，从头下载 | `--restart` |
| 只看会做什么，不下载 | `--dry-run` |

`--skip-same` 比较文件名和大小，不比较内容。下载过程中，数据保存在目标文件夹的隐藏文件 `.tdln.<id>.part` 中。下载完成后，文件的修改时间是消息的发送时间。

## 调整速度

默认设置适合大多数网络。下面的选项控制同时进行的任务数量：

| 选项 | 默认值 | 含义 |
|---|---:|---|
| `-l`、`--limit` | 2 | 同时下载的文件数 |
| `-t`、`--threads` | 4 | 每个文件同时请求的分块数 |
| `--pool` | 8 | 到每个数据中心的连接数 |
| `--delay` | 0 | 每次开始新的下载前的停顿，例如 `500ms` |

```sh
tdln dl -f telegram.json -l 4 -t 8
```

小文件很多时提高 `--limit`，文件少而大时提高 `--threads`。上传始终逐个文件进行。如果出现 `rate-limit` 提示，继续调高没有用。见[下载慢或经常暂停](troubleshooting.md#下载慢或经常暂停)。

## 上传文件

```sh
# 把一个文件夹以文件形式上传到收藏夹
tdln up -p ./videos

# 上传压缩后的照片，每个相册最多 10 张
tdln up -p ./trip -c @my_channel --photo --group

# 上传到论坛话题，附带说明文字
tdln up -p ./backups -c -1001234567890 --topic 12 --caption '<b>Nightly backup</b>'
```

`-p` 接受文件和文件夹。文件夹会包含所有子文件夹，可以用 `--include` 或 `--exclude` 按扩展名过滤。说明文字使用 [Telegram HTML](filtering-and-templates.md#说明文字与-telegram-html)。

`tdln` 会记住已经发送的内容。重复执行同一条命令时，发送过的文件会跳过。如果文件、相册、说明文字或目标有变化，就算作新的上传。要全部重新发送，加上 `--restart`。

使用 `--photo` 时，WebP 图片仍以文件形式发送。如果有超过 10 MiB 的图片、空文件或符号链接，命令会在发送任何内容之前停止。

### 上传后删除本地文件

加上 `--rm`，Telegram 确认收到消息后就会删除对应的本地文件：

```sh
tdln up -p ./recordings -c me --rm --dry-run   # 先检查列表
tdln up -p ./recordings -c me --rm
```

删除前，`tdln` 会将文件与已发送内容的 SHA-256 摘要比较，有变化的文件会保留。如果删除过程中断，下一次普通的 `tdln up` 会继续完成。

## 转发消息

```sh
# 转发到收藏夹
tdln fwd --from https://t.me/telegram/458

# 把导出列表中的全部消息发到频道，不显示“转发自”
tdln fwd --from telegram.json --to @my_archive --mode clone

# 替换文字，并发到论坛话题
tdln fwd --from telegram.json --to @my_group --topic 7 --edit '<b>Archived</b>'
```

有两种模式：

- **`direct`**（默认）由 Telegram 直接转发，文件不经过你的电脑。如果来源聊天禁止转发，`tdln` 会改为克隆消息。
- **`clone`** 发送一条新的副本，可能需要先下载文件再重新上传。

链接指向相册中的一项时，会转发整个相册。如果只要这一项，加上 `--single`，或在链接末尾加 `?single`。用 `--edit` 替换相册的文字时，新文字放在第一项上。

> [!WARNING]
> `tdln fwd` 不会记住已经发送的内容。如果大批量转发中途停止，重复执行会把已完成的消息再发一遍。请先用 `--dry-run` 预览。安全的继续方法见[转发中断后重试](automation.md#转发中断后重试)。

## 串流到播放器

`--serve` 不保存文件，而是在本机启动一个小型 Web 服务器，播放器可以随意拖动进度。

1. 启动服务器，保持运行：

   ```sh
   tdln dl -u https://t.me/telegram/459 --serve
   ```

   ```text
   Serving on http://127.0.0.1:8080
   Authorization: Bearer <TOKEN>
     http://127.0.0.1:8080/<dialog_id>/459  video.mp4 (42.50 MB)
   Example: mpv --http-header-fields="Authorization: Bearer <TOKEN>" "http://127.0.0.1:8080/<dialog_id>/459"
   ```

   终端会直接打印最多 20 条串流地址；如果文件更多，可以带上 `Authorization: Bearer <TOKEN>` 请求头访问 `http://127.0.0.1:8080/` 查看完整列表。

2. 直接运行打印出的 `mpv` 命令，或用其他支持自定义 `Authorization` 请求头的播放器打开任意一条串流地址（VLC 不支持）：

   ```sh
   mpv --http-header-fields="Authorization: Bearer <TOKEN>" \
     "http://127.0.0.1:8080/<dialog_id>/459"
   ```

按 `Ctrl+C` 停止。只有本机能连接，而且只能访问你指定的消息。同一账号的令牌保持不变。用 `--port` 更改端口。

如果要自己写客户端，可以用 `ETag` 响应头判断文件是否变化。把它放进 `If-Match`，文件变化后会得到 `412`；放进 `If-Range`，则会得到完整的新文件。服务器不发送 `Last-Modified`，并忽略只基于日期的条件。

## 导出成员列表

```sh
tdln chat users -c @my_group -o members.json
```

文件包含普通成员、管理员、机器人，以及被移除和受限的成员。你只能看到 Telegram 向你的账号展示的内容：普通群组没有被移除成员的列表，有些群组会隐藏成员列表。

## 备份账号或换到另一台电脑

备份包含所有命名空间及其登录信息。请加密：

```sh
tdln backup --encrypt -d accounts.backup.tdln.enc
```

把文件复制到另一台电脑，然后恢复：

```sh
tdln recover -f accounts.backup.tdln.enc
```

> [!WARNING]
> 任何人拿到未加密的备份，都能使用你的 Telegram 账号。如果没有 `--encrypt` 或口令，`tdln backup` 生成的就是未加密的备份。

备份复制的是现有的 Telegram 会话，不会创建新会话。换到新电脑后，请停用旧的那份：如果 Telegram 发现同一个会话在两处使用，会结束这个会话。要在两台电脑上使用同一个账号，请分别登录。

执行 `tdln recover` 前，先等传输结束。如果把另一个账号恢复到已有的命名空间，原来的传输记录会清空，你的文件不受影响。

当 `tdln` 报告数据库完整性检查失败，或因保险库文件头不完整等原因提示 `invalid vault file` 时，可用 `--replace-corrupt` 从备份恢复。

```sh
tdln recover --replace-corrupt -f accounts.backup.tdln.enc
```

密文损坏、口令错误和密钥不匹配都可能导致同一种认证错误。请先核对 `TDLN_VAULT_PASSPHRASE` 和原密钥。如果认证仍然失败，即使带上这个选项，`tdln` 也会保留原来的 `vault.enc`。请保留原数据目录，将 `TDLN_DATA_DIR` 指向新的空目录，再从已验证的备份恢复。

校验备份后，`tdln` 会将确认有结构损坏的文件移到 `<data_dir>/corrupt-<timestamp>/` 并输出路径。Unix 上的目录权限为 `0700`。导入也可能更新正常存储中的凭据。如果移动文件后恢复中断，请保留隔离目录和备份，直到核对完恢复的账号。

## tdln 的数据存放位置

所有数据都在 `~/.tdl-next`，Windows 上是 `%USERPROFILE%\.tdl-next`。设置 `TDLN_DATA_DIR` 可以更改位置。

| 路径 | 内容 |
|---|---|
| `tdln.sqlite` | 账号、传输进度和历史，不含密钥 |
| `vault.enc`、`vault.key` | 会话密钥（未使用系统钥匙串时） |
| `staging/` | 克隆消息时的临时文件 |
| `update-check.json` | 上次检查新版本的结果 |

会话密钥保存在系统钥匙串中：macOS 钥匙串、Windows 凭据管理器或 Linux 的 Secret Service。如果钥匙串不可用，`tdln` 会使用加密文件 `vault.enc`。详见[安全设计](security.md)。

### 保护加密文件

要用口令保护 `vault.enc`，请在首次登录前设置 `TDLN_VAULT_PASSPHRASE`，并在以后执行每条命令时都保持设置。已有的文件不能再添加或取消口令。如果需要更改，请先[备份](#备份账号或换到另一台电脑)，再恢复到新的数据目录。
