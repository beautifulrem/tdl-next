# 快速上手

[English](../quickstart.md) · **简体中文**

> 本文译自英文版，如有出入以[英文版](../quickstart.md)为准。

**`tdln`** 的常用流程。还没安装 `tdln` 的话，请先看[安装](installation.md)。

![tdln version、tdln chat ls 和带行内进度的 tdln dl](../assets/demo/cli.gif)

- [登录账号](#登录账号)
- [下载媒体](#下载媒体)
- [导出聊天记录并批量下载](#导出聊天记录并批量下载)
- [上传文件与相册](#上传文件与相册)
- [转发或克隆消息](#转发或克隆消息)
- [通过 HTTP 串流媒体](#通过-http-串流媒体)
- [用 JSON 实现自动化](#用-json-实现自动化)

## 登录账号

`tdln login` 通过 `-T` / `--type` 支持三种登录方式：

```sh
# 导入本地 Telegram Desktop 会话（默认方式）
# 要保留所选会话的本地文件，请在退出提示时回答 N。--logout-desktop 会跳过确认并删除这些文件。
tdln login -T desktop
tdln login -T desktop --account-index 0

# 用 Telegram 手机端扫描二维码（设置 -> 设备 -> 关联桌面设备）
tdln login -T qr

# 用手机号、登录验证码和可选的两步验证密码登录
tdln login -T code
```

用 `-n` / `--ns`（或 `TDLN_NS`）隔离多个账号。

`tdln` 默认依次检查 `ALL_PROXY`、`HTTPS_PROXY`、`HTTP_PROXY` 和 Windows、macOS 或 GNOME 的系统代理设置，只使用端口正在监听的代理。只要 `NO_PROXY` 或 `no_proxy` 含有非空条目，即使只写了 `localhost`，所有目标地址的自动代理检测都会关闭。此时仍可用 `--proxy` 或 `TDLN_PROXY` 显式指定代理，也可以用 `--proxy direct` 直连。

```sh
tdln -n work login -T qr
tdln account ls
TDLN_PROXY="socks5://127.0.0.1:1080" tdln doctor
```

## 下载媒体

`tdln dl` 接受消息 URL（`-u`）或导出的 JSON 文件（`-f`，可用逗号分隔或重复传入），默认写入 `./downloads`（`-d`）：

```sh
# 单条消息或整个媒体相册（--group）
tdln dl -u https://t.me/telegram/458 -d ./downloads --group

# 私有频道帖子或讨论区评论链接
tdln dl -u "https://t.me/c/1234567890/42"
tdln dl -u "https://t.me/channel/100?comment=255"

# 续传中断的 .part 文件，并跳过文件名和大小都一致的已完成文件
tdln dl -f tdln-export.json -d ./downloads --continue --skip-same

# 从第 0 字节重新下载，并覆盖已有文件
tdln dl -u https://t.me/telegram/459 -d ./downloads --restart --overwrite

# 调整并发（每个文件 8 个 worker、同时 4 个文件、每个 DC 8 条媒体通道），或使用 Takeout
tdln -t 8 -l 4 --pool 8 dl -f tdln-export.json -d ./archive --takeout
```

## 导出聊天记录并批量下载

```sh
# 1. 查看可访问的会话、数字 ID 和论坛话题
tdln chat ls -o table

# 2. 导出最近 500 条媒体消息（或按 Unix 时间 / 消息 ID 范围导出）
tdln chat export -c @telegram -T last -i 500 --with-content -o tdln-export.json
tdln chat export -c @telegram -T time -i 1700000000,1735689600 -o 2024.json
tdln chat export -c @telegram -T id -i 100,460 -o range.json

# 3. 按格式筛选视频，并用自定义文件名模板下载
tdln dl -f tdln-export.json -d ./media \
  --include mp4,mkv \
  --template '{{ .DialogID }}_{{ .MessageDate }}_{{ filenamify .FileName }}'
```

给 `tdln chat export` 加上 `--all`，可以把不带媒体的纯文本消息也导出。全部过滤参数和占位符见[过滤与模板](filtering-and-templates.md)。

## 上传文件与相册

`tdln up` 默认把文件或目录上传到收藏夹（Saved Messages）（`-c me` / `-c self`，或省略 `-c`）：

```sh
# 把一个目录以文件形式上传到收藏夹
tdln up -p ./videos -c me

# 以压缩照片形式上传并组成相册（每个相册最多 10 项）
tdln up -p ./trip-photos -c @my_album_channel --photo --group

# 上传到论坛话题，附带 HTML 说明文字，确认后删除本地文件
tdln up -p ./backups -c -1001234567890 --topic 12 --rm \
  --caption '<b>Nightly Backup</b>'
```

## 转发或克隆消息

`tdln fwd` 从链接或导出的 JSON 文件（`--from`）转发或克隆消息：

```sh
# 服务端转发到收藏夹（源会话限制转发时回退为克隆）
tdln fwd --from https://t.me/telegram/458 --to me

# 克隆到论坛话题，不带“转发自”标头，并使用自定义 HTML 文本
tdln fwd --from tdln-export.json --to @archive_channel --topic 12 --mode clone \
  --edit '<b>Archived</b>'

# 以 JSON 预览计划执行的操作，不实际发送
tdln fwd --from tdln-export.json --to me --dry-run --json
```

## 通过 HTTP 串流媒体

`tdln dl --serve` 在本地回环地址（`127.0.0.1`）上启动一个支持字节范围请求的 HTTP/1.1 服务，用 Bearer 令牌保护：

```sh
tdln dl -u https://t.me/telegram/459 --serve --port 8080
```

把启动时打印的 `Authorization: Bearer <TOKEN>` 请求头交给媒体播放器，访问 `/<dialog_id>/<message_id>`：

```sh
mpv --http-header-fields="Authorization: Bearer <TOKEN>" \
  "http://127.0.0.1:8080/<dialog_id>/459"
```

要续传文件，请保存 `HEAD` 或 `GET` 响应的 `ETag`。将它放入 `If-Match` 并携带 `Range`，媒体变化时会收到 `412`。如果希望变化后直接接收完整新文件，改用 `If-Range`。`HEAD` 始终忽略范围请求。替换附件后消息日期可能不变，因此 `tdln dl --serve` 不发送 `Last-Modified`，也会忽略只根据日期判断的条件。

## 用 JSON 实现自动化

`--json` 和 `--jsonl` 把结构化数据输出到 `stdout`，进度和诊断信息留在 `stderr`：

```sh
# 把每个文件的完成记录以流的形式交给 jq
tdln dl -f tdln-export.json -d ./out --jsonl | jq -c 'select(.destination != null)'

# 在 cron 任务的环境中导出 TDLN_BACKUP_PASSPHRASE。
: "${TDLN_BACKUP_PASSPHRASE:?缺少备份口令}"
tdln backup --encrypt -d ./backups/nightly.backup.tdln.enc --json
```

JSON 结构和固定的退出码见 [CLI 参考](cli.md)，交互式使用见[全屏 TUI](tui.md)。
