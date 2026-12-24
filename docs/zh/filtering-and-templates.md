# 过滤与模板

[English](../filtering-and-templates.md) · **简体中文**

> 本文译自英文版，如有出入以[英文版](../filtering-and-templates.md)为准。

如何挑选需要的文件、设置文件名，以及编写带格式的说明文字。

- [过滤下载](#过滤下载)
- [过滤上传](#过滤上传)
- [用 jq 过滤导出的列表](#用-jq-过滤导出的列表)
- [文件名模板](#文件名模板)
- [说明文字与 Telegram HTML](#说明文字与-telegram-html)

## 过滤下载

| 选项 | 保留 |
|---|---|
| `-i`、`--include <EXT>` | 扩展名在列表中的文件。 |
| `-e`、`--exclude <EXT>` | 扩展名不在列表中的文件。不能与 `--include` 同时使用。 |
| `--mime <MIME>` | MIME 类型以指定内容开头的文件，例如 `video/` 或 `image/png`。 |
| `--min-size <BYTES>` | 不小于指定大小的文件。 |
| `--max-size <BYTES>` | 不大于指定大小的文件。 |

文件必须满足所有条件。多个值用逗号分隔。大小以字节为单位：1 MiB 是 `1048576`，1 GiB 是 `1073741824`。

```sh
# 10 MiB 到 2 GiB 之间的 MP4 和 MKV 视频
tdln dl -f tdln-export.json --include mp4,mkv --min-size 10485760 --max-size 2147483648

# 图片以外的所有文件
tdln dl -f tdln-export.json --exclude jpg,jpeg,png,webp
```

加上 `--dry-run`，可以只查看剩下哪些文件，不下载。

## 过滤上传

`tdln up` 可以按扩展名过滤，适合内容混杂的文件夹：

```sh
tdln up -p ./holiday --include jpg,jpeg,png --photo --group
```

## 用 jq 过滤导出的列表

需要其他条件时，可以先编辑列表再下载。`tdln chat export` 生成普通的 JSON，`dl -f` 可以读取编辑后的文件。

```sh
# 只保留正文提到 "invoice" 的消息
tdln chat export -c @example --with-content -o all.json
jq '.messages |= map(select((.text // "") | test("invoice"; "i")))' all.json > invoices.json
tdln dl -f invoices.json
```

## 文件名模板

`--template`（或 `TDLN_TEMPLATE`）设置每个下载文件的名称，相对于下载文件夹。`/` 表示子文件夹。默认值是：

```text
{{ .DialogID }}_{{ .MessageID }}_{{ filenamify .FileName }}
```

每个聊天一个文件夹：

```sh
tdln dl -f tdln-export.json \
  --template '{{ filenamify .DialogTitle }}/{{ .DialogID }}_{{ .MessageID }}_{{ filenamify .FileName }}'
```

每个月一个文件夹：

```sh
tdln dl -f tdln-export.json \
  --template '{{ formatDate .MessageDate "%Y-%m" }}/{{ .DialogID }}_{{ .MessageID }}_{{ filenamify .FileName }}'
```

### 字段

| 字段 | 值 |
|---|---|
| `.DialogID` | 聊天的 ID。 |
| `.DialogTitle` | 聊天的名称。聊天改名后，新文件使用新名称。 |
| `.MessageID` | 消息的 ID。 |
| `.MessageDate` | 消息的时间，Unix 秒。 |
| `.FileName` | 原始文件名。没有文件名时自动生成一个。 |
| `.FileCaption` | 消息的说明文字或正文。 |
| `.FileSize` | 便于阅读的大小，例如 `12.50 MB`。 |
| `.DownloadDate` | 加入下载队列的时间，Unix 秒。 |

### 函数

| 函数 | 结果 |
|---|---|
| `filenamify` | 安全的文件名：去掉保留字符、控制字符和 Windows 保留名称，最长 100 个字符。 |
| `lower` | 转为小写。 |
| `upper` | 转为大写。 |
| `formatDate` | 本地时区的日期。格式写在字段后面，加引号，使用 `%Y-%m-%d` 这样的 [`strftime` 代码](https://docs.rs/jiff/latest/jiff/fmt/strtime/index.html#conversion-specifications)。默认格式是 `%Y%m%d%H%M%S`。只能用于 `.MessageDate` 和 `.DownloadDate`。 |

`{{-` 和 `-}}` 会去掉相邻的空格。

`filenamify` 缩短过长的名称时会保留扩展名。

> [!IMPORTANT]
> `.DialogTitle`、`.FileName` 和 `.FileCaption` 的内容由他人决定，务必用 `filenamify` 处理。

每对花括号中只能有一个字段，前面最多加一个函数：`{{ .MessageID }}` 或 `{{ lower .FileName }}`。管道、嵌套函数和条件都不支持，会以退出码 `2` 退出。

### 会被拒绝的文件名

文件永远不会保存到下载文件夹之外。含有 `..` 的名称、绝对路径和经过符号链接的路径都会被拒绝，退出码是 `5`。

如果一次运行中有两个文件的名称相同，或者一个需要文件夹而另一个需要同名文件，先出现的保留名称，另一个失败。`--dry-run` 会显示这类冲突。在模板中保留 `.DialogID` 和 `.MessageID` 就能避免。

## 说明文字与 Telegram HTML

`tdln up --caption` 和 `tdln fwd --edit` 接受 Telegram HTML 格式的文字：

```sh
tdln up -p ./build.zip -c @example --caption '<b>Build 42</b> — <code>v1.2.0</code>'
```

| 格式 | 标签 |
|---|---|
| 粗体 | `<b>`、`<strong>` |
| 斜体 | `<i>`、`<em>` |
| 下划线 | `<u>`、`<ins>` |
| 删除线 | `<s>`、`<strike>`、`<del>` |
| 剧透遮挡 | `<tg-spoiler>`、`<span class="tg-spoiler">` |
| 代码 | `<code>`、`<pre>`、`<pre><code class="language-rust">` |
| 链接 | `<a href="https://example.com">`、`<a href="tg://user?id=123">` |
| 引用 | `<blockquote>`、`<blockquote expandable>` |
| 换行 | `<br>` |

字符 `&`、`<` 和 `>` 要写成 `&amp;`、`&lt;` 和 `&gt;`。HTML 无效时，退出码是 `2`。

以 `clone` 模式转发相册时，每一项保留自己的说明文字。`--edit` 会把它们全部替换为一段文字，放在第一项上。`--drop-captions` 会全部去掉。
