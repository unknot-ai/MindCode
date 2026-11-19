# 快速开始

本页带你连接一个模型，在项目中开始对话，并完成一次代码修改。开始前，确认已经[安装 MindCode](installation.md)，且 `mindcode --version` 可以运行。

## 在界面中连接 OpenAI

运行 `mindcode`，即使没有配置文件也可以进入界面。输入 `/login`，依次选择 **OpenAI** 和认证方式：

- **API Key**：在遮罩输入框中输入密钥并确认。
- **OAuth (ChatGPT / Codex)**：在自动打开的浏览器中登录 ChatGPT 账号，使用该账号的 Codex 订阅额度，完成后返回终端。

MindCode 保存凭证并加载模型列表；输入名称即可筛选模型，选择后开始对话，同时将它保存为以后新会话的默认模型。模型列表加载失败时可以在面板中重试，无需重复登录。按 `Esc` 返回上一步，在提供方列表按 `Esc` 关闭面板，原有草稿保留；保存凭证或切换模型时等待操作完成。

OAuth 等待页可按 `o` 重新打开浏览器，按 `c` 复制授权链接。登录使用运行 MindCode 的机器上的本地浏览器回调；通过 SSH 使用时需要让浏览器回调能到达该机器。完成连接后直接继续[开始第一次对话](#开始第一次对话)。其他兼容服务仍可按下文手动配置。

## 准备模型连接信息

向模型服务提供方取得以下信息：

| 信息 | 用途 |
| --- | --- |
| API 基础地址 | 例如 `https://api.example.com/v1` |
| 接口协议 | `openai-chat` 或 `openai-responses` |
| 模型 ID | 服务实际支持的模型名称 |
| API key | 该服务的访问凭据 |

下面使用 `my-provider` 作为连接名称，`my-model` 作为模型 ID。`my-provider` 可以自行命名，但各文件中必须一致；模型 ID、地址和密钥必须替换为实际值。

## 配置模型

创建默认配置目录：

```bash
mkdir -p ~/.mindcode
```

在 `~/.mindcode/models.json` 中注册连接和模型。如果文件已经存在，将新连接合并到 `providers` 中。

```json
{
  "providers": {
    "my-provider": {
      "protocol": "openai-chat",
      "base_url": "https://api.example.com/v1",
      "models": [{ "id": "my-model", "context_window": 200000 }]
    }
  }
}
```

`context_window` 是模型支持的上下文 token 数，示例的 `200000` 需要按服务说明调整。`base_url` 不要包含 `/chat/completions` 或 `/responses`，MindCode 会按协议追加接口路径。

在 `~/.mindcode/auth.json` 中保存对应的 API key：

```json
{
  "my-provider": { "key": "YOUR_API_KEY" }
}
```

将 `YOUR_API_KEY` 换成真实密钥。不要把该文件或密钥提交到代码库。

在 `~/.mindcode/config.toml` 中指定默认模型：

```toml
default_provider = "my-provider"
default_model = "my-model"
approval_mode = "ask_user"
```

只有一个可用连接和模型时，默认模型可以省略。明确写出默认值，便于后续添加其他模型。

## 检查配置

```bash
mindcode config
```

输出会包含配置目录、数据目录，以及类似下面的信息：

```text
默认模型  my-provider/my-model
审批模式  ask_user
模型      my-provider/my-model
```

这条命令检查本地配置，不发送模型请求。真实的网络连接和密钥有效性会在第一次对话时验证。如果默认模型显示“不可用”，先按括号里的原因修正，或查看[故障排查](../guides/troubleshooting.md)。

## 开始第一次对话

进入你要处理的项目，再启动交互界面。将示例路径换成实际目录：

```bash
cd /path/to/your-project
mindcode
```

在输入框输入下面的任务，按 `Enter` 发送：

```text
请阅读这个项目，说明主要目录、程序入口和测试命令。先不要修改文件。
```

MindCode 会根据需要读取文件、调用工具，再给出回答。默认的 `ask_user` 模式会在执行命令、写入文件等操作前显示审批请求；查看目标和参数后选择允许或拒绝。权限规则见[权限与审批](../guides/permissions.md)。

如果只想执行一次任务，也可以在终端运行：

```bash
mindcode "请阅读这个项目，说明主要目录和程序入口，先不要修改文件"
```

## 完成一个小改动

选择项目中一个明确的问题，说明修改范围和验证方式。例如：

```text
给刚才找到的参数解析函数补上空输入处理，沿用项目现有风格。
补一个能覆盖这个问题的测试，运行相关测试，最后说明改了哪些文件以及验证结果。
```

执行过程中，可以展开工具卡片查看操作和输出。结束后检查文件差异和测试结果；如果项目使用 Git，可以在另一个终端运行 `git diff`。

需要补充要求时，输入消息后按 `Enter` 排队；保持输入框为空，紧接着再按一次 `Enter`，可让这条消息在当前工具调用或模型回复结束后接入。按 `Ctrl+C` 并选择 Cancel task 取消当前工作，已经完成的改动会保留。

## 退出和继续工作

`Ctrl+D` 退出交互界面。尚未结束的任务会在后台继续，终端会提示接管方式；退出前未发出的排队消息不会被保存到后台。

下次在同一项目目录启动 `mindcode`，输入 `/resume` 选择历史会话。已知会话 ID 时，也可以运行：

```bash
mindcode --resume <会话ID>
```

## 下一步

- [常见使用场景](../guides/workflows.md)：把具体开发任务交给 MindCode。
- [会话与日常操作](../guides/session.md)：补充输入、管理历史、后台任务与上下文。
- [配置与模型](../guides/config.md)：添加模型、切换连接和调整设置。
- [终端界面参考](../reference/tui.md)：查斜杠命令和快捷键。
