# 总体架构

MindCode 是一个以 Rust 编写的 coding agent，提供安全、可审计的运行时以及文件、Shell、MCP、任务和 CLI 能力。本页说明代码怎样分层、各部分的依赖方向，以及一次请求经过哪些进程。循环、任务、权限和协作的具体规则见[任务执行的实现](execution.md)和[权限与多 Agent 的实现](permissions-and-agents.md)，背后的通用原理在“原理”一组文章里讲。

## 范围与约束

当前范围是单机、Unix 优先、OpenAI-compatible Provider、单 Session 单 active Run、一层子 Agent，以及可审计的工具执行。

- 领域合同保持稳定，内部并发模型采用 Rust 所有权和 Tokio。
- TUI 的布局、输入编辑、Markdown 展示和主题由 `mindcode-tui` 自身维护，依赖 Ratatui、pulldown-cmark、Syntect、similar 等通用库。构建无需 Grok Build 源码。
- 权限是产品层的策略，不提供操作系统级沙箱，见[权限与审批原理](permissions.md#取舍与边界)。
- CLI 和 TUI 不直接执行工具，只通过 ACP 与会话通信并消费事件。

## 分层与目录

```text
mindcode/
├── Cargo.toml
├── crates/
│   ├── mindcode-core        领域模型、状态迁移表、Task 状态机、扩展契约
│   ├── mindcode-runtime     一个有边界的 Run：ReAct 循环、调度、权限、完成门
│   ├── mindcode-session     Session actor、Task 编排、对话存储、压缩
│   ├── mindcode-provider    OpenAI Chat / Responses 适配与 ProviderReasoner
│   ├── mindcode-tools       Tool 契约、注册表与内置工具
│   ├── mindcode-log         按会话的诊断日志
│   ├── mindcode-trace       按 Run 的事件记录
│   ├── mindcode-config      ~/.mindcode 配置
│   ├── mindcode-skill       Skill 发现与 skill_read
│   ├── mindcode-mcp         stdio MCP 客户端
│   ├── mindcode-server      会话 owner 进程：装配、ACP 服务、子代理
│   ├── mindcode-acp         ACP 扩展类型、owner 拉起、stdio 桥
│   ├── mindcode-tui         终端界面
│   └── mindcode-cli         mindcode 命令
└── docs                     用户文档
```

前七个 crate 是 loop agent 基础设施，后七个是在其上构建的 coding agent 产品。每个 crate 的职责见 [Crate 分层与职责](crates.md)。

## 依赖方向

```text
cli ──→ tui
 ├────→ acp ──→ config
 │       └────→ core
 └────→ server ──→ acp、config、skill、mcp
          └──────→ session ──→ runtime ──→ core
          └──────→ provider、tools、log、trace ──→ core
skill、mcp ──→ tools ──→ core
```

- `Reasoner`、`ActionExecutor`、`CompletionGate` 定义在 core，runtime 只依赖这些契约；provider 和 tools 实现它们，互不依赖，也不依赖 runtime。
- `Tool` 契约定义在 tools，所以 skill 和 mcp 依赖 tools。
- session 不认识具体的 provider 和工具，只接收装配好的 `Engine`（Runtime、system prompt、压缩器）。
- 装配只发生在 server：模型、工具、Skill、MCP、权限、system prompt 和子代理在这里接到一起。
- tui 不依赖其它 crate，它拉起 `mindcode acp` 并通过 ACP 与会话通信；cli 不直接执行工具。

## 请求链路

```text
CLI / TUI / 编辑器 → mindcode acp → Unix socket → owner 进程
  → Session → Task → Run → Provider 与工具
```

Session 管会话，Task 管一次用户需求，Run 执行其中一段有边界的工作。

每个 Session 由一个 owner 进程持有。客户端只是连接到 owner 的 Unix socket，可以随时断开和重连，也可以有多个客户端同时连着同一个会话；任务在 owner 里运行，不随客户端退出而停止。owner 的独占方式、存活条件和重启后的恢复范围见 [Storage 与恢复](storage-and-recovery.md#owner-进程)。

事件沿相反方向流动：Run 产生的事件经 Session 交给 owner，owner 写入日志和 trace，再转成 ACP 更新发给每个客户端。

## 相关原理

| 问题 | 文章 |
| --- | --- |
| 一个 Run 怎样循环、在哪里停下 | [ReAct 循环与 Run 边界](runtime.md) |
| 模型说“完成”之后怎样判定 | [完成判定](completion-gate.md) |
| Run 停下之后是续跑、暂停还是结束 | [Session、Task 与 Run](sessions-and-tasks.md) |
| 工具调用在执行前怎样判定 | [权限与审批原理](permissions.md) |
| 主、子 Agent 怎样通信和共用额度 | [多 Agent 协作](multi-agent.md) |
| 对话变长之后怎样继续 | [上下文压缩](context.md) |
