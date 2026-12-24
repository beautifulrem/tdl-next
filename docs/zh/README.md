# 文档

[English](../README.md) · **简体中文**

> 中文文档译自英文版，如有出入以英文版为准。

第一次使用 `tdln`？先[安装](installation.md)，再跟着[快速上手](quickstart.md)做一遍。

## 使用 `tdln`

| 页面 | 内容 |
|---|---|
| [安装](installation.md) | 安装、更新和卸载 `tdln`，以及 Shell 补全。 |
| [快速上手](quickstart.md) | 一步步登录并下载第一批文件。 |
| [用户指南](guide.md) | 下载、导出、上传、转发和串流，以及账号、代理和备份。 |
| [过滤与模板](filtering-and-templates.md) | 挑选文件、设置文件名、编写说明文字。 |
| [全屏界面](tui.md) | `tdln tui` 的视图和按键。 |
| [自动化](automation.md) | 脚本、定时任务和 AI 代理：JSON 输出、错误处理和计划核对。 |
| [故障排查](troubleshooting.md) | 常见故障的解决办法，以及常见问题。 |
| [CLI 参考](cli.md) | 所有命令、选项、环境变量和退出码。 |
| [从 Go 版 `tdl` 迁移](migration.md) | 有哪些变化，命令要怎么改。 |

## 工作原理

| 页面 | 内容 |
|---|---|
| [安全设计](security.md) | `tdln` 如何保护账号、文件和连接。 |
| [架构](architecture.md) | 各个 crate、它们的边界，以及一次传输的过程。 |
| [基准测试](benchmarks.md) | 测试结果和复现方法。 |
| [ADR 0001：协议后端](adr/0001-protocol-backend.md) | 为什么基于 `grammers` 构建。 |

## 参与开发

| 页面 | 内容 |
|---|---|
| [参与贡献](contributing.md) | 如何提出和准备改动。 |
| [测试](testing.md) | 各类测试，以及 CI 执行的检查。 |
| [发布流程](releasing.md) | 版本是怎样发布的。 |
| [安全策略](security-policy.md) | 如何报告安全漏洞。 |
| [更新日志（英文）](../../CHANGELOG.md) | 每个版本的变化。 |

AI 代理可以使用现成的[代理技能](../../skills/tdl-next/SKILL.md)（英文），用 `npx skills add beautifulrem/tdl-next` [安装](installation.md#ai-代理技能)。
