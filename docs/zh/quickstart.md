# 快速上手

[English](../quickstart.md) · **简体中文**

> 本文译自英文版，如有出入以[英文版](../quickstart.md)为准。

这篇教程大约需要五分钟。你会登录账号，下载一条消息，再下载某个聊天近期的所有视频。你需要一个 Telegram 账号、你的手机，以及[已安装的 `tdln`](installation.md)。

## 1. 检查安装

```sh
tdln version
```

如果提示找不到 `tdln`，请打开一个新的终端窗口，让它读取更新后的 `PATH`。

## 2. 登录

```sh
tdln login -T qr
```

`tdln` 会显示一个二维码。在手机上打开 Telegram，进入**设置 → 设备 → 关联桌面设备**，然后扫码。如果账号设置了两步验证密码，`tdln` 会接着要求输入。

手机不在身边？用 `tdln login -T code` 在 Telegram 中接收登录验证码，或者用 `tdln login -T desktop` [从 Telegram Desktop 导入账号](guide.md#登录)。

确认已经登录：

```sh
tdln account ls
```

```text
NAMESPACE        APP        USER_ID        USERNAME         HOME_DC
--------------------------------------------------------------------
default          builtin    1001           alex_demo        1
```

如果 `tdln` 一直显示正在连接 Telegram，你的网络可能需要代理。见[连不上 Telegram](troubleshooting.md#连不上-telegram)。

## 3. 下载一条消息

频道和群组里的消息都有链接。在 Telegram 应用中右键点击或长按消息，选择复制链接的选项。下面这条是 Telegram 官方频道里的一段短视频：

```sh
tdln dl -u https://t.me/telegram/459
```

进度条会显示速度和剩余时间。命令结束时输出一行汇总，文件在当前目录的 `downloads` 文件夹中。文件名以聊天 ID 和消息 ID 开头，所以同名文件不会冲突。

再执行一次同样的命令。它不会改动已经下载好的文件：

```text
error: … already exists; pass --skip-same to skip matching files or --overwrite to replace it
```

如果一条命令可能执行多次，就加上 `--skip-same`。

## 4. 找到一个聊天

```sh
tdln chat ls
```

```text
ID           Type     VisibleName          Username             Target               Topics
2001         channel  Wallpapers 4K        walls                -1000000002001       -
2002         channel  Lecture Recordings   lectures             -1000000002002       -
2004         group    Team Files           team_files           -1000000002004       -
```

命令需要指定聊天时，使用 `Target` 列的值即可。公开的 `@用户名` 也可以。

## 5. 从聊天记录下载

先导出近期带媒体的消息列表。这一步只保存列表，不下载文件：

```sh
tdln chat export -c @telegram -T last -i 200 -o telegram.json
```

然后预览会下载哪些文件：

```sh
tdln dl -f telegram.json --mime video/ --dry-run
```

确认无误后，开始下载：

```sh
tdln dl -f telegram.json --mime video/ --skip-same
```

下载到一半时按 `Ctrl+C`，再执行一次同样的命令。已完成的文件会跳过，未完成的从中断处继续。

## 接下来

- 在界面里浏览聊天、挑选文件：运行 `tdln tui`，或阅读[全屏界面](tui.md)。
- 上传、转发、串流或使用多个账号：[用户指南](guide.md)。
- 选择下载哪些文件、如何命名：[过滤与模板](filtering-and-templates.md)。
- 在脚本中使用 `tdln`：[自动化](automation.md)。
