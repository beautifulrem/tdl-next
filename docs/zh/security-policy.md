# 安全策略

[English](../../SECURITY.md) · **简体中文**

> 本文译自英文版，如有出入以[英文版](../../SECURITY.md)为准。

## 受支持的版本

安全修复随 `main` 上最新的稳定版发布。报告前请先升级。

| 版本 | 是否受支持 |
|---|---|
| `0.1.x`（`tdln`） | 是 |
| 更早的预发布版本 | 否 |
| 已存档的 Go 版 `tdl`（[`Go`](https://github.com/beautifulrem/tdl-next/tree/Go) 分支） | 否 |

## 报告漏洞

**不要**为安全漏洞创建公开的 GitHub Issue、Discussion 或 Pull Request。

请通过 [GitHub Security Advisories](https://github.com/beautifulrem/tdl-next/security/advisories/new) 私下报告漏洞，并附上：

- `tdln version` 的输出和操作系统；
- 使用合成输入或 `tdl-testkit`（`tdl-mock-dc`）的最小复现步骤；
- 具体影响（例如凭据泄露、`SafePath` 目录逃逸或 `dl --serve` 认证绕过）。

切勿附上真实的 Telegram 凭据、`tdata` 文件夹、`.backup.tdln` 归档或手机号。我们力争在 72 小时内确认收到报告，并在修复发布后协调披露。

## 内置安全机制

- **SQLite 中不含机密**：认证密钥和 bearer 令牌存放在系统钥匙串或权限为 `0600` 的加密保险库（`~/.tdl-next/vault.enc`，使用 `Argon2id`/`HKDF` + `ChaCha20-Poly1305`）中，从不写入 `tdln.sqlite`。
- **受约束的磁盘写入**：`SafePath` 在下载和模板中阻止路径穿越、符号链接替换、Windows 保留设备名和 Unicode 双向字符欺骗。
- **带认证的回环串流**：`tdln dl --serve` 绑定 `127.0.0.1`，要求以常量时间校验 `Authorization: Bearer <token>`，并且只提供白名单内的 `(dialog_id, message_id)` 条目。
- **经过校验的传输与更新**：HTTPS 代理强制执行 `rustls` 证书校验，CDN 分块用源数据中心的 SHA-256 `FileHash` 摘要校验，安装脚本和 `tdln update` 对照 `tdln_checksums.txt` 校验 SHA-256 摘要。

完整的威胁模型和实现细节：[安全设计](security.md)。
