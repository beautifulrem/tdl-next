# 过滤与模板

[English](../filtering-and-templates.md) · **简体中文**

> 本文译自英文版，如有出入以[英文版](../filtering-and-templates.md)为准。

`tdln` 用显式的 CLI 参数做媒体过滤和论坛话题投递，说明文字直接使用 Telegram HTML 原文，输出文件名则由一个非图灵完备的占位符格式化器（`TemplateRenderer`）生成。

- [下载与上传过滤](#下载与上传过滤)
- [论坛话题与 HTML 说明文字](#论坛话题与-html-说明文字)
- [文件名模板](#文件名模板)

## 下载与上传过滤

### 下载过滤（`tdln dl`）

| 选项 | 说明 |
|---|---|
| `-i`、`--include <EXT>` | 只下载这些扩展名（逗号分隔，与 `--exclude` 互斥）。 |
| `-e`、`--exclude <EXT>` | 跳过这些扩展名（逗号分隔，与 `--include` 互斥）。 |
| `--mime <MIME>` | 只下载匹配这些 MIME 前缀的媒体（逗号分隔，例如 `image/`、`video/mp4`）。 |
| `--min-size <BYTES>` | 媒体大小下限，单位为字节（含边界）。 |
| `--max-size <BYTES>` | 媒体大小上限，单位为字节（含边界）。 |

```sh
# 保留 10 MiB 到 2 GiB 之间的 MP4/MKV 视频
tdln dl -f tdln-export.json -d ./downloads \
  --include mp4,mkv \
  --mime video/ \
  --min-size 10485760 \
  --max-size 2147483648

# 排除临时文件后缀和过小的附件
tdln dl -f tdln-export.json -d ./downloads --exclude tmp,part --min-size 1024
```

### 上传过滤（`tdln up`）

遍历目录时，`tdln up` 支持互斥的 `-i` / `--include` 和 `-e` / `--exclude` 扩展名过滤：

```sh
tdln up -p ./mixed_dir -c me --include jpg,jpeg,png --photo --group
```

> [!TIP]
> 如需按自定义元数据筛选导出的消息，可以先用 `jq` 过滤 `tdln-export.json`，再把过滤后的文件交给 `tdln dl -f`。

## 论坛话题与 HTML 说明文字

上传和转发时，`--topic 1` 表示 General 话题，按普通群消息发送。上传到 General 与省略 `--topic` 时共用同一份发送回执。大于 1 的 ID 指向对应论坛话题。详见 [Telegram 论坛规则](https://core.telegram.org/api/forum)。

`tdln up` 和 `tdln fwd` 接受原样的 peer 标识（`me`/`self`、`@username`、数字 ID 或链接）、可选的论坛 `--topic <ID>`，以及 Telegram HTML 字符串：

- **`tdln up`**：`-c` / `--chat <PEER>`（默认为 Saved Messages）、`--topic <ID>`（需配合 `--chat`）、`--caption <HTML>`
- **`tdln fwd`** 支持 `--to <PEER>`（默认为 Saved Messages）、`--topic <ID>` 和 `--edit <HTML>`。编辑内容解析后有非空白文字时会切换到 `clone` 模式。如果解析后为空或只有空白，例如 `<b></b>`，则保留原文和所选模式。

克隆相册时，各项保留自己的说明文字和格式，使用 `--desc` 倒序时也一样。用 `--drop-captions` 可移除全部原说明。用非空白的 `--edit` 则会替换原说明，每批只在第一项显示新说明。

```sh
tdln up -p ./releases -c -1001234567890 --topic 42 \
  --caption '<b>Release Artifact</b> — <code>v0.1.0</code>'

tdln fwd --from tdln-export.json --to @archive_channel --topic 7 --mode clone \
  --edit '<b>Archived</b> — <i>mirrored by tdln</i>'
```

支持的 Telegram HTML 标签：`<b>`/`<strong>`、`<i>`/`<em>`、`<u>`/`<ins>`、`<s>`/`<strike>`/`<del>`、`<code>`、`<pre>`（`<code class="language-...">`）、`<a href="...">`（包括 `tg://user?id=<id>`）、`<blockquote>` / `<blockquote expandable>`、`<tg-spoiler>` / `<span class="tg-spoiler">`、`<br>`，以及标准 HTML 实体（`&amp;`、`&lt;`、`&gt;`、`&quot;`）。

## 文件名模板

`tdln dl` 用 `--template`（或 `TDLN_TEMPLATE`）格式化每个文件的相对目标路径。默认值：

```text
{{ .DialogID }}_{{ .MessageID }}_{{ filenamify .FileName }}
```

同一批次中，若模板生成 `report` 和 `report/clip.bin`，`report` 无法同时作为文件和目录。下载计划保留排在前面的项目。即使启用 `--overwrite`，预览和实际下载也都会报告后一项冲突。

### 占位符

| 占位符 | 值 |
|---|---|
| `.DialogID` | 会话或频道的数字 ID。 |
| `.MessageID` | 消息在该会话中的 ID。 |
| `.MessageDate` | 消息时间戳，单位为 Unix 秒。 |
| `.FileName` | 媒体的原始文件名（没有文件名时使用确定性的回退名称）。 |
| `.FileCaption` | 消息的说明文字或正文。 |
| `.FileSize` | 按二进制单位格式化的大小（`B`、`KB`、`MB`、`GB`、`TB`）。 |
| `.DownloadDate` | 传输加入队列时的 Unix 时间戳。 |

### 单层辅助函数与空白裁剪

| 语法 | 示例 | 行为 |
|---|---|---|
| `filenamify` | `{{ filenamify .FileName }}` | 剔除 Unicode 双向控制字符，替换操作系统保留字符、路径字符和控制字符，规避 Windows 设备名（`CON`、`NUL` 等），并限制每段长度（`<= 255` 个 UTF-8 字节）。 |
| `lower` | `{{ lower .FileName }}` | 将解析出的字段值转为小写。 |
| `upper` | `{{ upper .FileName }}` | 将解析出的字段值转为大写。 |
| `{{- ... -}}` | `{{- .DialogID -}}` | 裁剪标记一侧（或两侧）相邻的空白。 |

> [!IMPORTANT]
> 每个动作只能是一个裸字段（`{{ .Field }}`），或者**一个**辅助函数加一个字段（`{{ helper .Field }}`）。带括号的子表达式、链式辅助函数和管道（`|`）都会被拒绝，退出码为 `2`。对不可信的 `.FileName` 和 `.FileCaption` 值务必使用 `filenamify`。

```sh
# 按会话分子目录存放下载，并清理文件名
tdln dl -f tdln-export.json -d ./downloads \
  --template '{{ .DialogID }}/{{ .MessageID }}_{{ filenamify .FileName }}'

# 在文件名中加入消息的 Unix 时间戳和二进制格式的文件大小
tdln dl -f tdln-export.json -d ./downloads \
  --template '{{ .DialogID }}_{{ .MessageDate }}_{{ .FileSize }}_{{ filenamify .FileName }}'
```

### 路径约束

每个渲染出的模板路径都会经过 `SafePath::resolve_contained` 校验，不可信的 Telegram 文件名无法借助 `..`、绝对路径、Windows 盘符/UNC 前缀、符号链接或 Unicode 双向字符伪装逃出 `-d <DIR>`（被拒绝的路径以退出码 [`5`](cli.md#退出码) 退出）。
