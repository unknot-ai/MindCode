# 配置文件

MindCode 从配置目录读取模型、凭据和运行设置。首次配置见[快速开始](../getting-started/quickstart.md)，添加与切换模型见[配置与模型](../guides/config.md)。

## 目录与环境变量

| 环境变量 | 默认值 | 作用 |
| --- | --- | --- |
| `MINDCODE_CONFIG_DIR` | `~/.mindcode` | 配置文件目录 |
| `MINDCODE_DATA_DIR` | `~/.cache/mindcode` | 对话、日志、trace 和运行文件目录 |

这两个变量未设置或值为空时使用默认目录。`mindcode config` 显示实际读取的位置。配置目录中的文件如下：

| 文件或目录 | 内容 |
| --- | --- |
| `config.toml` | 默认 provider、模型与权限模式 |
| `models.json` | provider 与模型清单 |
| `auth.json` | 按 provider 名保存 API key 或 Codex 账号记录引用 |
| `auth-openai-codex.json` | Codex 账号和访问、刷新凭证，由 `/login` 管理 |
| `settings.toml` | 运行限额、上下文压缩与 Skill 扫描目录 |
| `mcp.json` | MCP 服务 |
| `skills/` | 默认全局 Skill 目录之一 |

默认 Skill 扫描路径是 `~/.agents/skills` 和 `~/.mindcode/skills`，不随 `MINDCODE_CONFIG_DIR` 改变。自定义配置目录后，如需迁移 Skill，另外设置 `[skills].directories`。

配置文件缺失时使用相应默认值；没有可用模型时可以进入 TUI 使用 `/login`，但无法执行模型请求。配置在会话服务启动时读取，选择模型时重载模型和凭证。`/model`、`/permissions` 不写回配置文件；`/login` 会保存登录信息、模型目录和选中的默认模型。

## config.toml

```toml
default_provider = "my-provider"
default_model = "my-model"
approval_mode = "ask_user"
```

| 字段 | 含义 |
| --- | --- |
| `default_provider` | 默认 provider 名，与 `models.json` 的键一致 |
| `default_model` | 默认模型 ID，与该 provider 清单中的 `id` 一致 |
| `approval_mode` | `ask_user`、`full_accept` 或 `read_only` |

未指定 provider 时，按名称排序选择第一个可用 provider；未指定模型时，选择该 provider 的第一个模型。显式切换到另一个 provider 时，不继承原 provider 的默认模型。

权限模式优先取 `config.toml` 的 `approval_mode`，再取 `settings.toml` 的 `[approval].mode`，最后回退为 `ask_user`。执行规则见[权限与审批](../guides/permissions.md)。

## models.json

地址、模型 ID 和容量均为示例，需要替换为实际服务的值：

```json
{
  "providers": {
    "my-provider": {
      "protocol": "openai-chat",
      "base_url": "https://api.example.com/v1",
      "models": [
        { "id": "my-model", "name": "My Model", "context_window": 200000 }
      ]
    }
  }
}
```

| provider 字段 | 含义 |
| --- | --- |
| `protocol` | `openai-chat` 或 `openai-responses` |
| `base_url` | API 基础地址，按协议追加 `/chat/completions` 或 `/responses` |
| `models` | 模型对象列表 |
| `session_headers` | 可选的请求头名列表，每个请求头的值为当前会话 ID |
| `session_field` | 可选的请求体字段名，值为当前会话 ID |

| 模型字段 | 含义 |
| --- | --- |
| `id` | 必填模型 ID，必须非空，同一 provider 内不能重复 |
| `name` | 可选显示名，未填写时界面使用 ID |
| `context_window` | 可选的上下文 token 容量，省略时使用 262144 |
| `reasoning` | 布尔元数据，默认 `false`；当前不会据此设置请求的推理参数 |

可用 provider 需要支持的协议、非空模型清单，以及 `auth.json` 中同名的凭据条目：非空 API key 或 Codex 账号记录引用。本地配置可用不等于服务端认证、模型 ID 或上下文容量已经通过请求验证。

### 传递会话 ID

如果服务要求会话路由信息，可以配置以下可选项：

```json
{
  "providers": {
    "my-provider": {
      "protocol": "openai-chat",
      "base_url": "https://api.example.com/v1",
      "session_headers": ["x-session-id", "x-session-affinity"],
      "session_field": "prompt_cache_key",
      "models": [{ "id": "my-model", "context_window": 200000 }]
    }
  }
}
```

配置后，该 provider 的每个模型请求，包括上下文压缩，都会带上当前会话 ID。子 Agent 使用自己的 ID，不与主会话共用。两项都不配置时不发送会话 ID。

名称只能由字母、数字、`-` 和 `_` 组成。按服务实际支持的名称填写，不认识的请求体字段可能导致服务拒绝请求。

## auth.json

```json
{
  "my-provider": { "key": "YOUR_API_KEY" }
}
```

将占位值换成实际密钥。条目名与 provider 名一致，请求使用 `Authorization: Bearer <key>`。不要把该文件或真实密钥提交到代码库。

使用 `/login` 的 ChatGPT / Codex OAuth 后，`openai` 条目改为引用本机账号记录：

```json
{
  "openai": { "codex": { "profile_id": "LOCAL_PROFILE_ID" } }
}
```

引用对应 `auth-openai-codex.json` 中的记录，无需手动填写或复制 Token。同一条目不能同时含 API Key 与 Codex 凭证。Codex OAuth 连接固定使用 `openai-responses` 和 `https://chatgpt.com/backend-api/codex`，API Key 则连接公共 API 或手动配置的兼容服务。凭证文件以仅当前用户可读写的权限原子保存，不应提交到代码库或分享。

## mcp.json

当前只支持 stdio 服务。程序和路径需替换为实际值：

```json
{
  "servers": {
    "docs": {
      "transport": "stdio",
      "command": "/absolute/path/to/mcp-server",
      "args": ["--stdio"],
      "env": { "DOCS_ROOT": "/path/to/documents" }
    }
  }
}
```

顶层键是 `servers`。`command` 为程序路径或 PATH 中的名称，参数独立放在 `args`；`transport` 可省略，或写 `stdio`。服务名匹配 `[a-z][a-z0-9_]{0,23}`，未知字段会被拒绝。

模型看到的工具名为 `mcp_<服务名>_<工具名>`。安装、配置和验证步骤见[接入 MCP 服务](../guides/mcp.md)。

## settings.toml

只需写要覆盖的字段；未配置字段使用默认值。下面列出运行限额、压缩与 Skill 目录的默认配置。

`config.toml`、`models.json`、`settings.toml` 中的未知字段可能被忽略，读取成功不代表拼错的字段生效。MCP 配置使用单独的严格校验。

### 运行限额

下面是当前默认值对应的 `settings.toml` 示例，可只保留需要覆盖的小节。

```toml
[interactive]
max_steps = 50
step_timeout_s = 0.0
total_timeout_s = 0.0

[one_shot]
max_steps = 50
step_timeout_s = 300.0
total_timeout_s = 1800.0

[task]
max_steps = 50
step_timeout_s = 300.0
total_timeout_s = 1800.0
max_total_steps = 500
max_total_tool_calls = 500
max_total_runtime_s = 7200.0

[provider]
minimum_timeout_s = 120.0

[approval]
permission_timeout_s = 120.0

[context]
auto_compact = true
trigger_percent = 80
summary_max_tokens = 4096

[skills]
directories = ["~/.agents/skills", "~/.mindcode/skills"]
```

- `interactive` 用于 TUI 和编辑器会话；`one_shot` 用于单次 CLI 执行；`task` 用于 `mindcode task run`。
- 每个档位的 `max_steps` 必须为正，限制一次 Run 的模型决策步数。
- `step_timeout_s` 限制单次推理或完成检查，`total_timeout_s` 限制一次 Run；写 `0` 关闭对应时间限制。
- 因上下文压缩拆分的后续 Run 继承原执行段的剩余步数、工具次数和截止时间；压缩不重新发放执行配额。单次 CLI 执行也可在这个范围内自动压缩并继续。
- `[task]` 的三个 `max_total_*` 限制交互式任务和后台任务跨 Run 的累计用量。主、子 Agent 共享总步数和工具调用配额，各任务分别受自身的运行时间限制；单次 CLI 执行没有这份跨 Run 预算。
- 总预算某一项写 `0` 可关闭该项，但三项不能同时关闭。预算耗尽后需要用户继续，不应自动反复重试。
- `minimum_timeout_s` 是模型响应流持续无数据的上限，不是命令执行上限，必须大于零。
- `permission_timeout_s` 是工具审批等待上限，必须大于零；超时按拒绝处理，不等于 Agent 的 `ask_user` 提问超时。

Skill 目录的覆盖、优先级和动态发现规则见[使用 Skill](../guides/skill.md)。

### 上下文压缩

`[context]` 控制当前模型的压缩政策：

- `auto_compact` 默认开启；关闭只停止自动压缩，仍可手动使用 `/compact`。达到触发阈值后，运行中的任务暂停，新任务输入则拒绝受理。
- `trigger_percent` 默认 `80`，必须是 1 到 99 的整数。阈值为模型窗口乘以该百分比，不再额外扣除预留空间。例如 10000 token 窗口默认在估算用量达到 8000 时触发。
- `summary_max_tokens` 默认 `4096`，必须为正。实际摘要预算取该值与模型窗口八分之一的较小值，用于提示词和返回后的用量检查。请求不发送输出 Token 上限参数；如果模型报告的输出用量超过预算，本次摘要会被拒绝，保留原上下文。

模型窗口使用 `models.json` 的 `context_window`；缺失时使用 262144 的回退值。应填写实际模型容量，回退值不保证上游模型支持同样大小的请求。用量为本地估算并参考模型返回值校准，包括工具定义；它用于自动触发和用量展示，不用于提前拒绝压缩请求或选择备用策略。

压缩先在当前完整上下文末尾追加短提示词，请求当前模型生成摘要。只有供应商明确返回 `context_length_exceeded`，才对同一份历史发起一次独立请求，去掉原系统提示词和 Skills、Environment 控制消息，保留对话、工具轨迹和旧摘要。其他错误直接结束；独立请求失败后不继续重试。

整个操作最多等待 120 秒，备用策略沿用同一摘要预算和截止时间；运行中的任务自动压缩还受该任务剩余时长和原截止时间约束。压缩失败保留原上下文：运行中的任务暂停，新任务输入拒绝受理，手动路径显示原因。新任务的预算在受理时才开始。压缩请求失败时，需要处理报告的错误后再显式重试。

### Skill 扫描目录

默认值为：

```toml
[skills]
directories = ["~/.agents/skills", "~/.mindcode/skills"]
```

自定义列表完整替换默认值；同名 Skill 由靠前的目录优先提供，`directories = []` 关闭扫描。支持 `~/`、绝对路径和相对工作区的路径。工作区的 `.agents/skills` 需要显式加入。

目录列表在会话服务启动时读取，目录中的 Skill 元数据在每次模型请求前扫描，正文按需读取。详见[使用 Skill](../guides/skill.md)。

MindCode 不会自动读取或拼接工作区的 `AGENTS.md` 到系统提示词。需要它参考的项目规则，应在任务中明确指出文件位置。
