# 概览

MindCode 是运行在终端中的 AI 编程助手。你可以用自然语言交代任务，让它阅读代码、修改文件、运行命令，并根据执行结果继续工作。

在项目目录中启动 `mindcode`，就能通过交互界面与它协作；也可以用 `mindcode "你的任务"` 执行一次请求。会话支持保存和恢复，尚未结束的任务可以在退出界面后继续运行。

## 开始使用

第一次使用，按下面的顺序完成安装和模型配置：

1. [安装 MindCode](getting-started/installation.md)：在 macOS、Linux 或 WSL2 中安装并检查版本。
2. [快速开始](getting-started/quickstart.md)：连接模型，在你的项目中完成第一次对话。
3. [常见使用场景](guides/workflows.md)：理解项目、修复问题、实现功能和检查改动。

已经安装并配置好模型，可以直接进入项目：

```bash
cd /path/to/your-project
mindcode
```

将示例路径换成你的项目目录，然后输入：

```text
请说明这个项目的目录结构，找出主要入口和测试命令。
```

## 日常使用

| 你想做什么 | 阅读 |
| --- | --- |
| 发送消息、补充要求、继续上次工作 | [会话与日常操作](guides/session.md) |
| 让会话按约定定时检查后续进展 | [心跳机制](guides/heartbeat.md) |
| 连接模型或更换默认模型 | [配置与模型](guides/config.md) |
| 决定哪些操作需要确认 | [权限与审批](guides/permissions.md) |
| 查看命令输出或让程序在后台运行 | [工具与后台进程](guides/tools.md) |
| 更新或卸载程序 | [更新与卸载](getting-started/update-uninstall.md) |
| 解决安装、连接和会话问题 | [故障排查](guides/troubleshooting.md) |

## 扩展 MindCode

- [Skill](guides/skill.md)：把反复使用的工作方法保存成可按需读取的说明。
- [MCP](guides/mcp.md)：接入本地 MCP 服务提供的外部工具。
- [子 Agent](guides/agents.md)：明确要求 MindCode 将独立子任务交给其他 Agent。
- [ACP](guides/acp.md)：让编辑器或自己的程序通过 `mindcode acp` 使用 MindCode。

## 查阅参考

[命令行参考](reference/cli.md)列出命令、选项和退出码；[终端界面参考](reference/tui.md)列出斜杠命令和快捷键；[配置文件参考](reference/configuration.md)说明配置格式和字段。

工作原理从 [ReAct 循环与 Run 边界](concepts/runtime.md)读起。
