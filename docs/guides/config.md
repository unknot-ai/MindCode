# 配置与模型

MindCode 通过本地配置文件连接模型服务。首次配置可以跟随[快速开始](../getting-started/quickstart.md)；本页介绍添加和切换模型、调整设置，以及让配置生效的方法。

## 找到配置目录

```bash
mindcode config
```

这条命令显示配置目录、数据目录、默认模型、审批模式和可用模型，不发送网络请求，也不会显示 API key。

| 用途 | 默认目录 | 覆盖变量 |
| --- | --- | --- |
| 配置 | `~/.mindcode` | `MINDCODE_CONFIG_DIR` |
| 会话和运行数据 | `~/.cache/mindcode` | `MINDCODE_DATA_DIR` |

配置文件各有分工：

| 文件 | 内容 |
| --- | --- |
| `models.json` | 模型服务的协议、API 基础地址和模型清单 |
| `auth.json` | 按服务名称保存的 API key 或 Codex 账号记录引用 |
| `auth-openai-codex.json` | `/login` 管理的 Codex 账号与访问、刷新凭证 |
| `config.toml` | 默认服务、默认模型和权限模式 |
| `settings.toml` | 运行限额、上下文压缩、审批超时和 Skill 目录 |
| `mcp.json` | MCP 服务 |

后两个文件可按需创建。JSON 文件使用标准 JSON，不支持注释或末尾多余的逗号。完整字段见[配置文件参考](../reference/configuration.md)。

## 使用 /login 连接 OpenAI

在 TUI 中输入 `/login`，选择 OpenAI，再选择 API Key 或 OAuth。API Key 在独立遮罩输入框中输入，不进入对话历史；OAuth 在浏览器中完成 ChatGPT 登录授权，返回终端后加载可用模型。选择模型会更新默认配置；已有会话同时切换模型并保留历史。

没有可用模型时，界面仍允许登录，选好模型后才创建会话。已有任务或待发送消息时，先处理完当前工作再登录。模型目录查询失败不会删除已保存的凭证，在面板中重试加载即可。

OAuth 使用 Codex 的 ChatGPT 账号登录链路，请求发送到 Codex 后端，使用账号的 Codex 订阅额度。请求前按需刷新访问凭证，多个本机会话协调刷新，避免重复使用已轮换的刷新凭证。明确失效时重新 `/login`。不会因订阅额度不足自动改用 API Key 计费。

`/login` 管理 `openai` 连接，其他兼容服务可继续手动配置。ChatGPT 的可用模型和额度由当前账号及工作区决定；模型列表使用 Codex 上游返回结果。重新登录后可以为当前会话选择新账号的模型，其他已经运行的会话继续绑定原账号。

API Key 模型目录会过滤已知的图像、音频等非文本模型；目录本身不提供完整的 Responses 和工具调用能力信息，其余模型是否支持当前请求仍由上游判断。

## 添加模型服务

一个 provider 代表一组连接信息。它的名称由你指定，用于关联模型、密钥和默认设置。下面使用 `example`；地址、模型 ID、上下文容量和密钥需要按实际服务替换。

`~/.mindcode/models.json`：

```json
{
  "providers": {
    "example": {
      "protocol": "openai-chat",
      "base_url": "https://api.example.com/v1",
      "models": [
        { "id": "example-model", "name": "Example Model", "context_window": 200000 },
        { "id": "example-fast", "name": "Example Fast", "context_window": 128000 }
      ]
    }
  }
}
```

`id` 必须是服务支持的模型 ID，不能用自定义显示名替代。`name` 是可选显示名。`context_window` 以 token 为单位，应填写模型的实际容量；省略时使用 262144 的回退值，这不代表服务一定支持该容量。

`~/.mindcode/auth.json`：

```json
{
  "example": { "key": "YOUR_API_KEY" }
}
```

两个文件中的 `example` 必须一致。添加第二个服务时，在 `providers` 下增加一个条目，并在 `auth.json` 中增加同名密钥条目，保留已有配置。

### 选择接口协议

| `protocol` | 请求地址 |
| --- | --- |
| `openai-chat` | `<base_url>/chat/completions` |
| `openai-responses` | `<base_url>/responses` |

根据服务支持的接口选择协议。`base_url` 填基础地址，不要重复写完整接口路径；兼容服务有自己的地址时，使用它提供的地址。

有些服务需要把会话 ID 放进特定请求头或字段才能路由请求。只有服务要求时才配置 `session_headers`、`session_field`，格式见[配置文件参考](../reference/configuration.md#传递会话-id)。

## 设置默认模型

在 `~/.mindcode/config.toml` 中指定：

```toml
default_provider = "example"
default_model = "example-model"
approval_mode = "ask_user"
```

显式选择的模型优先于默认值。未指定 provider 时，MindCode 按名称排序选择第一个可用 provider；未指定模型时，使用选中 provider 清单中的第一个模型。可用 provider 需要支持的协议、至少一个模型和同名凭证。

修改后用 `mindcode config` 检查解析结果，再开启新会话验证连接。配置检查成功只代表本地配置可用，密钥有效性和网络连通性仍需实际请求验证。

## 切换当前会话的模型

在 TUI 中输入 `/model`，从列表中选择。直接输入或粘贴名称、服务名或模型 ID 可筛选结果，`✓` 标记当前模型。方向键选择，`Enter` 确认；`Esc` 先清除搜索，再次按下关闭面板。也可以明确指定服务名和模型 ID：

```text
/model example example-fast
```

切换会保留当前会话历史，不修改配置文件。需要更改以后新会话的默认值时，修改 `config.toml`。

如果其他窗口更换了同一服务的登录账号，`/model` 会保留本会话的账号并提示使用 `/login` 显式切换。

单次执行和后台任务使用 `--model`，服务和模型之间用 `/` 分隔：

```bash
mindcode --model example/example-fast "解释当前项目的入口"
mindcode --model example/example-model task run "分析项目的模块依赖"
```

当前 `--model`、`--approval` 仅应用于单次执行和 `task run`。交互界面使用 `/model`、`/permissions`，启动默认值来自配置文件。

模型和权限只能在当前任务结束后切换。等待回答或因预算耗尽而暂停的任务仍未结束，需要先处理或取消任务；压缩过程中也不能切换。

## 权限模式

默认的 `ask_user` 会请求工具审批。`full_accept` 自动允许通过策略检查的操作，`read_only` 只允许被判定为只读的操作。

设置默认模式使用 `config.toml` 的 `approval_mode`；修改当前交互会话使用 `/permissions`。详细规则和操作示例见[权限与审批](permissions.md)。

## 运行限额

多数情况下可以使用默认设置。需要限制较长任务时，在 `~/.mindcode/settings.toml` 中调整相应档位，例如：

```toml
[one_shot]
max_steps = 50
step_timeout_s = 300.0
total_timeout_s = 1800.0
```

`interactive` 对应交互会话，`one_shot` 对应一次性命令，`task` 对应后台任务。`max_steps` 限制一段执行中的模型决策步数；两个时间字段以秒为单位，分别限制单次推理或完成检查，以及这一段执行的总时长。

交互式任务和后台任务另有跨执行段的累计预算。达到限额后，按提示决定是否继续；压缩上下文不会重新发放执行额度。完整默认值和约束见[运行限额参考](../reference/configuration.md#运行限额)。

## 上下文压缩

MindCode 默认在上下文估算用量达到模型窗口的 80% 时自动压缩。可以在 `settings.toml` 中调整：

```toml
[context]
auto_compact = true
trigger_percent = 80
summary_max_tokens = 4096
```

`trigger_percent` 必须是 1 到 99 的整数；`summary_max_tokens` 必须为正，实际摘要预算还受模型窗口限制。该预算用于提示词和返回后的检查，不作为输出 Token 上限参数发送给模型。使用准确的 `context_window`，才能让阈值与实际模型容量相符。

关闭 `auto_compact` 后，仍可手动使用 `/compact`；达到阈值时任务会暂停，新的任务输入可能被拒绝。操作方法见[管理上下文](session.md#管理上下文)，详细字段和失败行为见[配置文件参考](../reference/configuration.md#上下文压缩)。

## 配置何时生效

配置文件在会话服务启动时读取。重新连接一个仍在运行的会话不会自动重读配置；选择模型时会重新读取模型与凭证配置，其他设置使用新会话验证。

| 修改内容 | 生效方式 |
| --- | --- |
| 模型、API key | 新会话启动或选择模型时读取 |
| 默认权限、运行限额 | 新会话启动时读取 |
| ChatGPT OAuth 访问凭证 | 请求前解析，必要时自动刷新 |
| MCP 配置 | 新会话启动时连接服务并发现工具 |
| Skill 扫描目录列表 | 新会话启动时读取 |
| 已配置目录中的 Skill 文件 | 后续模型请求前检查元数据变化，正文按需读取 |
| TUI 的 `/model`、`/permissions` | 修改当前会话，不写回配置文件 |
| TUI 的 `/login` | 保存凭证、模型目录和默认模型，选好后切换当前会话 |

`mindcode config` 显示磁盘配置；当前交互会话的模型和权限以 `/status` 为准。配置改后没有效果时，见[故障排查](troubleshooting.md)。
