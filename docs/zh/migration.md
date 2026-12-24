# 从 Go 版 `tdl` 迁移

[English](../migration.md) · **简体中文**

> 本文译自英文版，如有出入以[英文版](../migration.md)为准。

`tdln` 是用 Rust 重写的 [`iyear/tdl`](https://github.com/iyear/tdl)。本文说明有哪些变化。Go 代码存档在 [`Go`](https://github.com/beautifulrem/tdl-next/tree/Go) 分支。

两个程序可以同时安装，它们的文件、设置和命令完全分开：

| | Go 版 `tdl` | `tdln` |
|---|---|---|
| 命令 | `tdl` | `tdln` |
| 数据目录 | `~/.tdl` | `~/.tdl-next` |
| 环境变量 | `TDL_*` | `TDLN_*` |
| 导出文件 | `tdl-export.json` | `tdln-export.json` |
| 备份文件 | `.backup.tdl` | `.backup.tdln`、`.backup.tdln.enc` |

## 迁移账号

`tdln` 不能读取 Go 版 `tdl` 的账号和备份，也没有 `migrate` 命令。请重新登录：

```sh
tdln login              # 从 Telegram Desktop 导入
tdln login -T qr        # 或扫描二维码
tdln login -T code      # 或使用手机号
```

如果以前使用多个命名空间，请加上 `-n <NAMESPACE>` 分别登录。

Go 版 `tdl` 未完成的下载无法继续。已完成的文件不受影响：文件夹和模板相同时，`--skip-same` 会跳过它们。

## 修改命令

大多数命令和选项的名称相同，不同之处如下：

| Go 版 `tdl` | `tdln` |
|---|---|
| `dl` 会替换已有的文件 | `dl` 保留已有的文件并报错。请加上 `--skip-same` 或 `--overwrite`。 |
| `up --to <EXPR>` | `up --chat <CHAT>`，论坛话题用 `--topic <ID>`。 |
| `up --caption <EXPR>` | `up --caption <TEXT>`，使用 [Telegram HTML](filtering-and-templates.md#说明文字与-telegram-html)。没有默认的说明文字，而 Go 版 `tdl` 会加上文件名和 MIME 类型。 |
| `forward --to <EXPR>`、`--edit <EXPR>` | `fwd --to <CHAT>`、`--edit <TEXT>`：普通的值，不是表达式。 |
| `chat ls -f <EXPR>`、`chat export -f <EXPR>` | 没有表达式。`chat ls --name <TEXT>` 按名称查找聊天。其他情况使用[下载过滤](filtering-and-templates.md#过滤下载)，或[用 `jq` 编辑列表](filtering-and-templates.md#用-jq-过滤导出的列表)。 |
| `--template` 使用 Go 函数和管道 | [字段](filtering-and-templates.md#字段)相同，每个字段最多用一个函数：`filenamify`、`lower`、`upper` 或 `formatDate`。日期格式写作 `%Y-%m-%d`，不是 `2006-01-02`。 |
| `--storage type=…,path=…` | 只支持 SQLite。用 `TDLN_DATA_DIR` 选择文件夹。 |
| `-s` 最大 `1048576` | 最大 `524288`。 |
| `--pool 0` 表示不限 | `1` 到 `64`。 |
| `migrate` | 没有对应的命令。 |

### 示例：替换过滤表达式

从收藏夹最近 100 条消息中，下载不小于 1 MiB 的 MP4 文件：

```sh
tdln chat export -c me -T last -i 100 -o recent.json
tdln dl -f recent.json --include mp4 --min-size 1048576 --skip-same
```

如果下载中断，只需重新执行第二条命令。

## 更新使用 `dl --serve` 的播放器和脚本

现在服务器只监听 `127.0.0.1`，只提供你指定的消息，而且需要令牌。每次请求都要带上 `tdln` 启动时显示的请求头：

```sh
curl -H "Authorization: Bearer <TOKEN>" http://127.0.0.1:8080/
```

见[串流到播放器](guide.md#串流到播放器)。

## 扩展

`tdln` 不运行扩展。在 Go 版 `tdl` 中，扩展是未签名的程序，会得到你的会话。如果要编写自己的工具，请使用 `tdln` 的 [JSON 输出](automation.md)。

## 有哪些改进

- 下载小文件快得多，因为每个文件之后不再有固定的停顿。见[基准测试](benchmarks.md)。
- 可以用 `me` 和 `self` 表示收藏夹。
- `--skip-same` 也能识别被 `--rewrite-ext` 改过扩展名的文件。
- HTTPS 代理必须有有效的证书。
- 在 Linux 上能找到用 Snap 安装的 Telegram Desktop。
