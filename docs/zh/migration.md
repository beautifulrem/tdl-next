# 从 Go 版 `tdl` 迁移

[English](../migration.md) · **简体中文**

> 本文译自英文版，如有出入以[英文版](../migration.md)为准。

**tdl-next**（`tdln`）在设计上与 [`iyear/tdl`](https://github.com/iyear/tdl) 零冲突共存（后者已存档于 [`Go`](https://github.com/beautifulrem/tdl-next/tree/Go) 分支的 `77cb441be6` 提交）。两个工具可以装在同一台机器上运行，二进制、会话、环境变量和 Shell 补全互不影响。

## 并存隔离与账号接入

| 资源 | 旧版 Go `tdl` | `tdl-next`（`tdln`） |
|---|---|---|
| 二进制 / npm 命令 / 补全 | `tdl`、`_tdl` | `tdln`（npm：`tdln` 和 `tdl-next`）、`_tdln` |
| 状态目录与密钥 | `~/.tdl`（明文 `bbolt` / JSON KV） | `~/.tdl-next`（`tdln.sqlite` WAL + 系统钥匙串或权限为 `0600` 的 `vault.enc`） |
| 环境变量前缀 | `TDL_*` | `TDLN_*`（`TDLN_NS`、`TDLN_DATA_DIR`、`TDLN_PROXY` 等） |
| 导出与备份 | `tdl-export.json`、`.backup.tdl` | `tdln-export.json`、`tdln-users.json`、`.backup.tdln` / `.backup.tdln.enc` |

`tdln` 不提供旧版 `bbolt`/`file_kv` 导入器，也没有 `tdl migrate`。请直接接入账号，并用原生的加密快照在机器间迁移：

```sh
tdln login -T desktop   # 或：tdln login -T qr / tdln login -T code
tdln backup --encrypt -d accounts.backup.tdln.enc
tdln recover -f accounts.backup.tdln.enc
```

备份和恢复时按提示输入同一口令。无人值守迁移时，请在这两个命令的运行环境中导出 `TDLN_BACKUP_PASSPHRASE`。

在没有 D-Bus 密钥环的无界面 Linux 服务器或容器中，设置 `TDLN_DISABLE_KEYRING=1` 和 `TDLN_VAULT_PASSPHRASE`，即可用 Argon2id 保护 `~/.tdl-next/vault.enc`。

## CLI 与脚本差异

| 方面 | 旧版 Go `tdl` | `tdln` |
|---|---|---|
| 存储参数 | `--storage` JSON / `bbolt` / `file` | `--storage sqlite`（`TDLN_STORAGE`）；数据库位于数据目录，用 `TDLN_DATA_DIR` 指定（规格中的 `path=` 会被忽略并给出警告） |
| 分块与连接池上限 | `-s` 最大 `1048576`；`--pool 0` 表示不限 | `-s` 最大 `524288`（512 KiB，[ADR 0001](adr/0001-protocol-backend.md)）；`--pool` 取值 `1..=64` |
| 下载过滤 | `dl -i/--include` 或 `-e/--exclude` 按文件扩展名筛选；`-f` 读取导出文件 | 保留这些参数，另支持 `--mime`、`--min-size`、`--max-size` |
| 聊天过滤 | `chat ls` 和 `chat export` 接受 `-f/--filter <EXPR>` | 不执行表达式。可限定导出范围、按媒体条件下载，或在外部筛选导出的 JSON。 |
| 上传与转发目标 | `up --to <EXPR>`，`fwd --to/--edit <EXPR>` | `up -c/--chat <PEER> [--topic <ID>] [--caption <HTML>]`；`fwd --to <PEER> [--topic <ID>] [--edit <HTML>]` |
| 文件名 `--template` | Go `text/template` + `tplfunc` 管道 | 安全占位符（`.DialogID`、`.MessageID`、`.MessageDate`、`.FileName`、`.FileCaption`、`.FileSize`、`.DownloadDate`）+ 单个辅助函数（`filenamify`/`lower`/`upper`） |
| `dl --serve` HTTP 服务 | 无认证，可访问任意 ID | 仅监听回环地址 `127.0.0.1`，要求 `Authorization: Bearer <token>`，只提供白名单内的 `/<dialog_id>/<message_id>` |
| 扩展 | 未签名的二进制，通过 `/tmp` 传递会话参数 | 禁止执行/`install`/`upgrade`；保留 `tdln ext ls` 和 `tdln ext remove` 用于清理（请改用 `--json`/`--jsonl` 或 `tdln tui`） |
| 收藏夹（Saved Messages）与 `--skip-same` | 把 `me` 当用户名查找；检查改写前的扩展名 | `-c me`/`self` 和 `--to me` 直接解析为收藏夹；`--skip-same` 检查 `--rewrite-ext` 改写后的文件名 |

### 按条件下载媒体

例如，从收藏夹导出最近的消息，再只下载不小于 1 MiB 的 MP4 文件：

```sh
tdln chat export -c me -T last -i 100 -o recent.json
tdln dl -f recent.json --include mp4 --min-size 1048576 -d ./media --continue --skip-same --jsonl
```

在 `chat export -T last` 中，`-i` 指定消息数量，不是扩展名。下载阶段的媒体过滤不能替代旧版针对聊天或消息的任意表达式。中断后保留原导出文件和目标目录，只需重跑第二条命令。`--continue` 续传未完成的文件。`--skip-same` 按文件名和大小跳过已有文件，不校验内容哈希；需要逐个检查同名冲突时，请去掉该选项。

### 更新 `dl --serve` 客户端

`tdln dl --serve` 只绑定 `127.0.0.1`，启动时打印一个 256 位的 `Authorization: Bearer <TOKEN>`（按命名空间持久化在 `SecretStore` 中），并且只提供通过 `-u` 或 `-f` 传入的消息：

```sh
# 启动服务（--json 会在 stdout 输出 {"url", "token", "allowlist_count"}）
tdln dl -u https://t.me/telegram/459 --serve --port 8080 --json

# 在 curl、mpv 或 ffmpeg 中带上 Bearer 请求头
curl -H "Authorization: Bearer <TOKEN>" http://127.0.0.1:8080/
mpv --http-header-fields="Authorization: Bearer <TOKEN>" "http://127.0.0.1:8080/<DIALOG_ID>/459"
```

## 已修复的 Go `tdl` 主要缺陷

- **去掉了小文件 200 ms 休眠和 `Takeout` 死锁**：每个数据中心（DC）有专用的 `media_only` 连接通道，RPC 期间不持有锁（50 × 64 KiB 批量下载快约 16 倍）。
- **严格的 TLS 与链接解析**：HTTPS 代理始终校验证书（移除了 `InsecureSkipVerify`）；Linux Snap 的 `tdata` 路径会展开 `<home>/snap/telegram-desktop/*/`；未指定话题时不再发送无效的 `thread=0` 标头；`t.me/c/<id>/<msg>?comment=<cid>` 链接能准确解析私有频道 ID。

详见 [CLI 参考](cli.md)、[过滤与模板](filtering-and-templates.md)和[安全设计](security.md)。
