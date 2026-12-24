# 安全策略

[English](../../SECURITY.md) · **简体中文**

> 本文译自英文版，如有出入以[英文版](../../SECURITY.md)为准。

## 支持的版本

| 版本 | 安全修复 |
|---|---|
| [最新的稳定版](https://github.com/beautifulrem/tdl-next/releases/latest) | 有 |
| 旧版本和预发布版 | 没有，请更新 |
| Go 版 `tdl`（[`Go`](https://github.com/beautifulrem/tdl-next/tree/Go) 分支） | 没有 |

## 报告漏洞

请不要使用公开的 issue、讨论或 Pull Request。请提交[非公开的安全报告](https://github.com/beautifulrem/tdl-next/security/advisories/new)，并附上：

- `tdln version` 的输出和你的操作系统；
- 能重现问题的最少步骤，使用虚构的数据或测试服务器 `tdl-mock-dc`；
- 攻击者能得到什么，例如凭据、下载文件夹之外的文件，或 `dl --serve` 的访问权限。

不要附上真实的会话文件、`tdata` 文件夹、备份或手机号。

我们力争在 72 小时内答复。修复发布后，我们会与你一起公开细节。

## 更多信息

[安全设计](security.md)说明了 `tdln` 如何保护账号和文件，以及哪些情况无法保护。
