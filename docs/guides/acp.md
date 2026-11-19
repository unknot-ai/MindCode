# 通过 ACP 接入客户端

ACP（[Agent Client Protocol](https://agentclientprotocol.com/protocol/overview)）让编辑器或自己编写的程序把 MindCode 当作 Agent 使用：客户端负责界面，MindCode 负责执行任务。`mindcode acp` 在标准输入输出上提供 ACP v1，MindCode 自己的终端界面也通过它连接会话。

日常对话直接运行 `mindcode`，不需要了解本页内容。

## 接入步骤

1. 运行 `mindcode config`，确认模型配置可用。配置有问题时，`session/new` 会返回会话启动失败的原因。
2. 在客户端里把 Agent 的启动命令设为 `mindcode`，参数设为 `acp`。客户端通过子进程的标准输入输出与它通信。
3. 让客户端新建一个会话，工作目录选择项目目录，发送一条简单的消息，确认能收到回复和工具调用。

没有现成的客户端时，可以先在终端确认握手：

```bash
printf '%s\n' '{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":1}}' | mindcode acp
```

返回的结果里 `protocolVersion` 为 `1`，`agentCapabilities` 声明了 `loadSession` 和 `sessionCapabilities.list`。

## 连接方式

```text
客户端 ⇄ mindcode acp（标准输入输出）⇄ 每个会话各自的后台进程
```

- 消息是 JSON-RPC 2.0，每行一条。无法解析的行返回 `-32700`。
- 一个 `mindcode acp` 进程可以同时打开多个会话，消息按 `sessionId` 分发。它只认识自己用 `session/new` 或 `session/load` 打开过的会话，其他会话返回 `unknown session`。
- 多个客户端可以打开同一个会话，都会收到会话更新。
- 关闭标准输入即断开连接。断开不会停止任务，任务在后台继续，之后可以用 `session/load` 接管。
- ACP 连接本身不需要认证，不要调用标准 `authenticate`；提供方账号使用[登录与模型发现](#登录与模型发现)扩展。

## 支持的方法

| 方法 | 说明 |
| --- | --- |
| `initialize` | 协议版本 `1` |
| `session/new` | 按 ACP 的要求提供 `cwd` 和 `mcpServers`。`cwd` 是工作区目录，必须存在；返回 `sessionId` 和 `configOptions` |
| `session/load` | 打开已有会话。除 `sessionId` 外同样要提供 `cwd` 和 `mcpServers`；`cwd` 必须是创建该会话时的工作区；历史以 `session/update` 重放 |
| `session/list` | 列出已保存的会话，按最近更新排序。可用 `cwd`（绝对路径）过滤；标题取首条用户消息 |
| `session/prompt` | 发送消息，任务告一段落时返回 `stopReason` |
| `session/cancel` | 通知。取消当前任务；没有任务时不报错 |
| `session/set_config_option` | 设置心跳、模型或权限模式，见[模型与权限模式](#模型与权限模式) |
| `session/request_permission` | 由 MindCode 发给客户端，见[权限请求](#权限请求) |

`session/new` 和 `session/load` 里的 `mcpServers` 必须提供，可以是空数组，但其中的内容不会被使用。MCP 服务只从配置文件加载，见[接入 MCP 服务](mcp.md)。

## 发送消息

`session/prompt` 的内容只接受文本（`text`）和资源链接（`resource_link`，只取其中的 URI）。图片、音频和内嵌资源会被拒绝。

一条消息的作用取决于会话当前的状态：

| 会话状态 | 这条消息的作用 |
| --- | --- |
| 没有任务，或上一个任务已结束 | 开始新任务 |
| 模型提了问题，正在等待回答 | 作为回答 |
| 任务已暂停 | 继续任务 |
| 任务在运行，但没有客户端在等待它的结果 | 作为补充输入 |

同一个会话同一时刻只有一个 `session/prompt` 在等待结果，此时再发会被拒绝。任务运行中补充输入使用扩展请求 `_mindcode/steer`。

`session/prompt` 的返回：

| `stopReason` | 含义 |
| --- | --- |
| `end_turn` | 任务完成。客户端没有声明扩展时，模型向用户提问也以它结束 |
| `cancelled` | 任务被取消 |
| `max_turn_requests` | 任务暂停，等待用户决定。再发一条消息即继续，见[会话与日常操作](session.md) |
| 错误响应 | 任务失败，`message` 是失败原因 |

## 会话更新

任务进行中，MindCode 用 `session/update` 通知发送进展：

| `sessionUpdate` | 内容 |
| --- | --- |
| `agent_message_chunk` | 模型的回复文本，流式发送。任务暂停的提示也以它发出 |
| `user_message_chunk` | 用户消息。发起这次 `session/prompt` 的客户端不会收到自己的消息，其他客户端会收到 |
| `tool_call` | 一次工具调用：标题、类别（`read`、`edit`、`execute`）和原始参数。其他工具不带 `kind` 字段，按 ACP 的默认值即 `other` |
| `tool_call_update` | 工具调用的状态（`in_progress`、`completed`、`failed`）和原始输出 |
| `usage_update` | 上下文的已用量和窗口大小 |
| `config_option_update` | 其他客户端切换了模型或权限模式 |

子 Agent 的工具调用不会发给客户端，只有它们的权限请求会出现。

## 权限请求

需要确认的工具调用通过 `session/request_permission` 发给客户端，规则见[权限与审批](permissions.md)。

- 选项有两个：`allow`（允许这一次）和 `reject`（拒绝这一次）。
- 危险操作和工作区之外的路径会在请求内容里注明。子 Agent 的请求，标题前带它的 ID，例如 `[a1]`。
- 只有选择了某个选项才算回答。客户端返回“已取消”时，请求继续等待，直到其他客户端回答或超时。
- 多个客户端打开同一个会话时，每个都会收到请求，第一个作出的选择生效。其余客户端收到 `_mindcode/permission_closed` 通知，其中的 `requestId` 对应请求里的 `_meta.mindcode.requestId`。
- 请求发出之后才打开会话的客户端不会立即收到它，要等这个客户端用 `session/prompt` 或 `_mindcode/follow` 接管任务。
- 超过等待时间无人回答，按拒绝处理。

## 模型与权限模式

`session/new` 和 `session/load` 返回 `configOptions`，包含三个选择项：

| `id` | 取值 |
| --- | --- |
| `heartbeat` | `on`、`off`，默认 `off` |
| `model` | `提供方/模型`，选项来自本地配置 |
| `permissions` | `ask_user`、`full_accept`、`read_only` |

用 `session/set_config_option` 切换。模型和权限只能在任务之间切换；只读会话不能再改为其他权限模式。心跳可在任务运行时切换，关闭只停止后续定时唤醒，不取消当前任务。配置方法见[配置与模型](config.md)，心跳行为见[心跳机制](heartbeat.md)。

## MindCode 扩展

ACP 允许以下划线开头的自定义方法。MindCode 用它们提供标准协议里没有的交互。客户端在 `initialize` 请求里带上下面的字段，表示支持询问等交互扩展：

```json
{"protocolVersion": 1, "_meta": {"mindcode": {"interactions": 1}}}
```

客户端发给 MindCode 的以下会话级请求，参数里都要带 `sessionId`：

| 方法 | 作用 |
| --- | --- |
| `_mindcode/steer` | 向运行中的任务补充输入。参数还有 `taskId`、`runNumber`、`text`；返回 `{"queued": true}` |
| `_mindcode/status` | 查询会话的工作区、模型、权限模式、任务状态和已连接的客户端数 |
| `_mindcode/session_stop` | 维护请求，关闭心跳、清理任务与托管进程后停止会话服务；客户端使用一次性连接，读到响应后关闭连接 |
| `_mindcode/follow` | 不发送消息，只等待当前任务告一段落；返回与 `session/prompt` 相同 |
| `_mindcode/compact` | 压缩空闲会话的上下文 |
| `_mindcode/heartbeat` | 查询当前会话心跳；可选 `enabled: true/false` 开关心跳，不取消当前任务。返回 `enabled`、Unix 秒数 `nextWakeAt`（无预约为 null）、`reason`、`running`、`failures` 和最近 20 条 `recent` 记录 |

MindCode 发给客户端的消息：

| 方法 | 类型 | 作用 |
| --- | --- | --- |
| `_mindcode/run` | 通知 | 一个 Run 开始，带 `taskId` 和 `runNumber`，供 `_mindcode/steer` 使用。后台进程结束或心跳触发后自动开始的 Run 没有 `session/prompt` 在等待结果，此时一个声明了扩展的客户端会收到 `automatic: true`，可以用 `_mindcode/follow` 接收结果 |
| `_mindcode/ask_user` | 请求 | 模型向用户提问。回复 `{"answer": "…"}` 作答；回复 `{"cancelled": true}` 则问题保持未回答，`session/prompt` 继续等待，直到任务被取消或客户端断开，之后接管任务的客户端会再次收到这个问题 |
| `_mindcode/compaction` | 通知 | 上下文压缩的状态变化 |
| `_mindcode/permission_closed` | 通知 | 某个权限请求已经不需要回答 |

没有声明扩展的客户端也能完成提问：问题作为模型的回复发出，`session/prompt` 以 `end_turn` 返回，下一条消息就是回答。上表中的通知不受这项声明影响，会发给所有打开了会话的客户端，不使用它们的客户端忽略即可。

支持询问选项的客户端可额外声明 `questionOptions: 1`：

```json
{"protocolVersion": 1, "_meta": {"mindcode": {"interactions": 1, "questionOptions": 1}}}
```

此时 `_mindcode/ask_user` 的参数除会话、Run 和请求标识外，还可以包含选项：

```json
{
  "question": "需要验证哪些内容？",
  "options": [
    {"label": "当前组件", "description": "先确认本次修改"},
    {"label": "整个工作区"}
  ]
}
```

`options` 缺省为空，最多 8 项；`label` 必须非空且不超过 256 字节，`description` 可省略，不超过 2048 字节。问题和选项合成的普通文本总计不得超过 64 KiB。客户端仍以 `{"answer": "…"}` 返回纯文本，可将选项标签和用户补充合成回答。未声明 `questionOptions: 1` 的客户端收到包含选项说明的普通问题文本。

收起询问时应保留未完成的请求和输入，不发送取消回复；重新打开后继续回答同一个请求。任务结束、取消或连接关闭时，再清理对应的询问。

### 登录与模型发现

`initialize` 的结果包含 `_meta.mindcode.auth: 1` 时，客户端可调用 `_mindcode/auth` 管理提供方登录和模型列表。它不需要 `sessionId`，可以在创建会话前使用。当前提供方为 `openai`，支持 API Key 和 ChatGPT / Codex OAuth。

请求参数用 `action` 选择操作；可选 `provider` 当前只接受 `openai`：

| `action` | 参数和结果 |
| --- | --- |
| `status` | 返回 `ready`，表示当前配置能否解析默认模型 |
| `methods` | 返回提供方及其支持的登录方式 |
| `api_key` | 传入 `key`，保存 API Key |
| `oauth_start` | 返回 `url` 和 `attemptId`；客户端打开该 URL 完成授权 |
| `oauth_wait` | 传入 `attemptId`，等待授权结果；授权尝试从启动起最多等待 5 分钟 |
| `cancel` | 取消登录流程；可传 `attemptId` 指定当前授权尝试 |
| `models` | 获取并保存当前凭证可用的模型列表，返回 `provider` 和 `models` |
| `select` | 传入刚加载列表中的 `model` ID，保存为默认模型 |

登录成功后，依次调用 `models`、`select`，再创建或加载会话。要切换已连接会话，`select` 后还需调用 `session/set_config_option`，传入 `configId: "model"` 和 `value: "openai/<模型ID>"`，并遵守任务间切换限制。这些操作应在同一个 ACP 连接中完成。认证结果不会返回访问令牌；API Key 仅作为登录参数提交，不应写入对话或日志。

## 当前限制

- 只在 Unix 系统上可用，会话通过 Unix socket 提供服务。
- 不使用客户端提供的文件系统和终端能力。文件读写和命令都由 MindCode 在本机直接执行。
- 消息只支持文本，不支持图片和音频。
- `session/list` 不分页，传入 `cursor` 会报错。
- 没有关闭会话的方法。全部客户端断开后，没有未结束任务、后台进程或上下文压缩，且心跳已关闭时，会话进程会自行退出。
- 不发送模型的思考过程、计划和可用命令列表。
- 权限模式通过 `configOptions` 切换，不支持 `session/set_mode`。

## 常见问题

| 现象 | 处理 |
| --- | --- |
| `unknown session` | 先用 `session/new` 或 `session/load` 打开会话。会话级扩展请求漏带 `sessionId` 时返回 `method not found` |
| `Invalid params`，附带 `missing field …` | 请求缺少必填字段。`session/new` 和 `session/load` 都要带 `mcpServers` |
| `session … not found` | `session/load` 的会话不存在，用 `session/list` 核对 ID |
| `the session belongs to workspace …` | `cwd` 与会话的工作区不一致 |
| `session/new` 返回启动错误 | 运行 `mindcode config` 检查模型配置；消息里是会话进程启动失败的原因 |
| `path must be shorter than SUN_LEN` | 数据目录的路径过长，把 `MINDCODE_DATA_DIR` 设为较短的路径 |
| `another prompt is being answered` | 上一个 `session/prompt` 还没有返回。补充输入改用 `_mindcode/steer` |
| `only text prompts are supported` | 消息里包含文本和资源链接以外的内容 |
| `the session is compacting context` | 正在压缩上下文，等 `_mindcode/compaction` 通知结束后重试 |
| `the session owner went away` | 会话进程已退出，用 `session/load` 重新打开 |
