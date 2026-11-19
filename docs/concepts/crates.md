# Crate 分层与职责

MindCode 是一个 Cargo workspace，crate 平铺在 `crates/` 下，分为两层：一套围绕 ReAct 循环的 agent 基础设施，以及在其上构建的 coding agent 产品。本页说明每个 crate 负责什么；依赖方向和一次请求经过的路径见[总体架构](overview.md)。

## 基础设施层

| Crate | 职责 |
| --- | --- |
| `mindcode-core` | 领域模型与纯函数。消息、动作、观测、决策、事件、Run 状态迁移表、Task 状态机、循环检测，以及 `Reasoner`、`ActionExecutor`、`CompletionGate` 三个扩展契约 |
| `mindcode-runtime` | 执行一个有边界的 Run。ReAct 循环、动作调度、权限、期限与取消、完成门、共享预算、agent 间的收件箱 |
| `mindcode-session` | Session actor 与 Task 编排。多 Run 续跑、steering、对话存储、上下文压缩 |
| `mindcode-provider` | OpenAI Chat 与 Responses 两种协议、SSE、重试，以及把模型响应转成决策的 `ProviderReasoner` |
| `mindcode-tools` | `Tool` 契约、注册表、参数校验和 7 个内置工具（`read`、`write`、`edit`、`command`、`write_stdin`、`close_stdin`、`kill_session`）；普通命令等待完成并实时更新输出，后台进程由宿主监控并通知结束结果 |
| `mindcode-log` | 按日、按会话的 JSONL 诊断日志，只记元数据并脱敏 |
| `mindcode-trace` | 按 Run 记录完整事件 |

## 产品层

| Crate | 职责 |
| --- | --- |
| `mindcode-config` | `~/.mindcode` 下的配置读取与模型解析 |
| `mindcode-skill` | Skill 发现与 `skill_read` 工具 |
| `mindcode-mcp` | stdio MCP 客户端，把服务器的工具接成 `mcp_<服务器>_<工具>` |
| `mindcode-server` | 每个会话一个 owner 进程，装配 agent，经 Unix socket 以 ACP 协议服务所有连接，并管理子代理 |
| `mindcode-acp` | `_mindcode/*` 扩展类型、socket 路径、owner 的拉起，以及 stdio 到 socket 的桥 |
| `mindcode-tui` | 交互式终端界面，通过 `mindcode acp` 连接会话 |
| `mindcode-cli` | `mindcode` 命令 |

## Session、Task 与 Run

Session 管会话，Task 管一次用户需求，Run 执行其中一段有边界的工作。三者的分工和续跑的原理见 [Session、Task 与 Run](sessions-and-tasks.md)，owner 的生命周期和重启后的恢复范围见 [Storage 与恢复](storage-and-recovery.md)。
