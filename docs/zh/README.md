# 文档

[English](../README.md) · **简体中文**

**tdl-next** 是用 Rust 编写的 Telegram 传输工具集，命令行程序名为 **`tdln`**。下面的文档均已译为中文。

> 中文文档译自英文版，如有出入以英文版为准。

## 入门

- [安装](installation.md)：通过安装脚本、npm、Cargo、Docker 或预编译压缩包安装 `tdln`，校验来源证明并配置 Shell 补全。
- [快速上手](quickstart.md)：登录账号，完成下载、聊天导出、上传、转发和本地 HTTP 串流。
- [从 Go 版 `tdl` 迁移](migration.md)：与 `iyear/tdl` 并存、导入账号、参数对照，以及有意为之的安全差异。

## 参考

- [CLI 参考](cli.md)：全部子命令、参数、`TDLN_*` 环境变量、JSON/JSONL 输出与退出码。
- [全屏 TUI](tui.md)：六个视图的交互界面（`tdln tui`）、快捷键、账号管理与配色模式，附真实录屏。
- [过滤与模板](filtering-and-templates.md)：媒体过滤参数、论坛 `--topic` 投递、Telegram HTML 说明文字与安全的 `--template` 占位符。
- [安全设计](security.md)：凭据隔离（`vault.enc` / 系统钥匙串）、`SafePath` 路径约束、CDN 校验与 `--serve` 访问控制。

## 内部实现与工程

- [架构](architecture.md)：Cargo 工作区各 crate、依赖边界、多通道 MTProto 连接池、SQLite WAL 与调度器设计。
- [ADR 0001：协议后端](adr/0001-protocol-backend.md)：为什么 `tdl-protocol` 封装 `grammers` 0.12，并统一使用 512 KiB 的下载分块上限。
- [基准测试](benchmarks.md)：可复现的基准测试工具（`tdl-bench`）与吞吐、内存数据。
- [测试](testing.md)：单元测试、集成测试、离线 `tdl-mock-dc` 端到端测试与可选的真实 Telegram 测试。
- [发布流程](releasing.md)：打标签、Linux glibc 2.28 构建、GHCR 多架构镜像、SLSA 证明与基于 OIDC 的 npm 发布。

## 供 AI 代理使用

- [代理技能](../../skills/tdl-next/SKILL.md)：符合 [Agent Skills](https://agentskills.io) 开放规范的 `SKILL.md`（仅英文），面向 Claude Code、Codex、Cursor、Pi 等编码代理，提供以 JSON 优先的 `tdln` 工作流、安全护栏与排障表。可通过 `npx skills add beautifulrem/tdl-next` 直接安装（在项目本地 `npm install tdl-next` 后也可用 `npx skills sync` 同步）。

## 项目规范

- [参与贡献](contributing.md) · [安全策略](security-policy.md) · [更新日志（英文）](../../CHANGELOG.md) · [English README](../../README.md) · [简体中文 README](../../README_zh.md)
