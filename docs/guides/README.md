# MindCode 使用指南

这些指南介绍如何使用和配置 MindCode。第一次使用，请先完成[安装](../getting-started/installation.md)和[快速开始](../getting-started/quickstart.md)。

## 日常操作

| 指南 | 你可以了解 |
| --- | --- |
| [常见使用场景](workflows.md) | 理解代码、修复问题、实现功能、检查改动和编写文档 |
| [会话与日常操作](session.md) | 发送和追加消息、取消、退出、恢复会话、后台任务与上下文压缩 |
| [心跳机制](heartbeat.md) | 开关、预约、定时唤醒与程序事件、停止和恢复 |
| [配置与模型](config.md) | 配置目录、API Key 与订阅登录、模型选择、运行限额和配置生效时间 |
| [权限与审批](permissions.md) | 三种权限模式、工具确认、无人值守执行和只读限制 |
| [工具与后台进程](tools.md) | 文件操作、命令执行、输入输出和后台程序 |
| [故障排查](troubleshooting.md) | 安装、模型连接、权限、历史恢复和扩展问题 |

## 扩展工作方式

| 指南 | 你可以了解 |
| --- | --- |
| [使用 Skill](skill.md) | 创建和安装 Skill、设置扫描目录、按需读取和动态发现 |
| [接入 MCP 服务](mcp.md) | 配置 stdio 服务、提供外部工具、检查启动和调用错误 |
| [使用子 Agent](agents.md) | 明确要求委派任务、安排独立工作、收取结果和管理子任务 |
| [通过 ACP 接入客户端](acp.md) | 用 `mindcode acp` 连接编辑器或自己的程序、支持的方法、权限请求和扩展 |

## 深入查阅

- 查完整命令与字段：[命令行](../reference/cli.md)、[终端界面](../reference/tui.md)、[配置文件](../reference/configuration.md)。
- 了解会话保存位置：[会话与日常操作](session.md#会话保存在哪里)。
- 了解压缩的通用原理：[上下文压缩](../concepts/context.md)。MindCode 的实际操作见[会话与日常操作](session.md#管理上下文)。

本目录也是 MindCode 回答自身使用问题时按需查阅的文档源。各篇可独立阅读；配置示例中的服务地址、模型和路径需要替换为实际值。
