# 故障排查

先确认问题发生在哪一步：程序安装、配置读取、模型请求，还是执行中的工具和会话。下面按现象给出检查顺序。

## 找不到 mindcode 命令

先运行默认安装位置的程序：

```bash
~/.local/bin/mindcode --version
```

能运行说明安装目录没有进入 `PATH`。按[安装说明](../getting-started/installation.md#找不到-mindcode-命令)加入路径。使用自定义目录时检查对应位置。

如果版本与预期不同，查看当前选中的程序：

```bash
command -v mindcode
mindcode --version
```

多处安装时，Shell 可能选中了旧副本。`mindcode update` 只更新当前运行的程序。

## 安装失败

| 现象 | 处理方式 |
| --- | --- |
| 不支持原生 Windows | 在 WSL2 的 Linux 终端中安装和运行 |
| 下载出现 HTTP 错误 | 检查网络、版本号和报错中的安装包地址；指定版本时确认该平台有对应发布包 |
| 找不到 `curl`、`tar` 或校验程序 | 安装提示中缺失的工具后重试 |
| 校验和不匹配 | 重新下载；若持续失败，保留版本与下载地址反馈问题，不使用校验失败的包 |
| 安装目录不可写 | 用 `--dir` 指定有写权限的目录 |
| `Exec format error` 或程序无法启动 | 检查操作系统、CPU 架构；Linux 包使用 glibc |

更新提示“无法确认安装来源”时，旧脚本安装可以重新运行[安装脚本](../getting-started/installation.md#指定安装目录或版本)，通过 `--dir` 指向原目录以补齐安装记录。开发构建重新编译，包管理器安装按其原渠道管理。

## OAuth 登录未完成

通过 SSH 使用 MindCode 时，无论远端是 macOS 还是 Linux，都不会在远端启动浏览器。登录等待页会显示授权链接，按 `c` 复制后在本机浏览器打开；长链接可用方向键滚动查看。授权链接只显示在登录面板中，不会写入聊天历史。

回调必须到达服务器上的 MindCode。可在本机用端口转发连接服务器，然后在该 SSH 连接里运行 MindCode：

```bash
ssh -o ExitOnForwardFailure=yes -L 1455:127.0.0.1:1455 -L 1457:127.0.0.1:1457 <服务器>
```

本机的这两个端口需要可用。也可以保留现有 SSH 窗口，在本机另开终端，用同样的转发参数加 `-N` 建立隧道。隧道保持运行，直到浏览器授权完成；MindCode 使用 `1455`，该端口被占用时尝试 `1457`。

本地 macOS 使用 `open` 打开浏览器；本地 Linux 桌面会先尝试 `xdg-open`，失败后尝试 `gio open`。启动命令不可用或启动超时时，面板会提示手动打开链接。启动器返回成功也不保证浏览器已出现，始终可以使用面板中的链接。

浏览器显示 `Sign-in wasn't completed.` 时，返回 MindCode 查看登录面板的错误。按 `Tab` 展开完整错误，方向键滚动，`Esc` 返回。

| 错误或现象 | 处理方式 |
| --- | --- |
| 无法监听登录回调端口 | 关闭其他待完成的登录后重试。MindCode 使用 `127.0.0.1:1455`，端口被占用时尝试 `1457` |
| SSH 登录后浏览器无法完成回调 | 回调必须到达运行 MindCode 的机器；按回调地址中的端口建立 SSH 本地转发，再重新 `/login` |
| 登录超时 | 重新 `/login`，使用新生成的授权链接完成登录 |
| 模型列表加载失败 | 在登录面板重试加载；已保存的凭证会保留，无需重复登录 |

## 请求提示 Invalid input[n].name

这个错误表示 Responses 请求中的某条历史工具调用名称不符合格式要求，例如含有空格或引号。模型曾调用不存在的工具时，即使执行已被拒绝，失败调用仍可能留在历史中；切换到 ChatGPT OAuth 后也会携带这些记录。

包含此修复的构建会把非法名称的调用及对应结果作为历史文本发送，保留正常工具调用和原始会话记录。更新程序后，已运行的后台会话服务仍使用旧版本；恢复会话时需要使用新版本服务，详见[更新与卸载](../getting-started/update-uninstall.md)。重新登录不会修改这些历史记录。

## 默认模型不可用

```bash
mindcode config
```

根据“默认模型 不可用”后的原因检查：

| 错误或现象 | 检查内容 |
| --- | --- |
| `no usable model` | `models.json` 中是否有受支持协议和非空模型清单，`auth.json` 是否有同名凭据条目（API key 或 Codex 账号记录引用） |
| `unknown provider` | `default_provider` 是否与 `providers` 中的名称完全一致 |
| `has no model` | `default_model` 是否匹配模型 `id`，而不是显示名 `name` |
| `has no credentials in auth.json` | 凭据名应与 provider 一致，API key 需非空；OpenAI 也可通过 `/login` 保存 OAuth 凭据 |
| 配置文件解析错误 | 文件是否为合法 JSON 或 TOML；按报错中的路径定位文件 |

如果设置过 `MINDCODE_CONFIG_DIR`，以命令实际显示的配置目录为准。完整示例见[配置与模型](config.md)。

## 配置检查正常但对话失败

`mindcode config` 不连接模型服务，无法验证凭据是否有效或模型是否真实存在。

先核对 `base_url`、`protocol`、模型 ID 和该账户的访问权限。`openai-chat` 会追加 `/chat/completions`，`openai-responses` 会追加 `/responses`；基础地址重复包含接口路径可能造成请求地址错误。

再查看服务返回的实际错误。API Key 认证错误先检查密钥；ChatGPT OAuth 提示授权失效或撤销时，重新 `/login`，无需手动填写 key。模型不存在先检查 ID，连接或超时错误先检查网络和服务状态。不要在反馈中粘贴真实 API key、Token 或完整授权链接。

## 修改配置后没有变化

配置文件在会话服务启动时读取。重新连接仍在运行的会话，不会自动加载新配置。使用 `/new` 或不带 `--resume` 启动新会话验证。

`mindcode config` 反映磁盘配置，TUI 的 `/status` 反映当前会话。`/model`、`/permissions` 只改当前会话，不会保存为以后新会话的默认值。

交互模式的模型和权限请通过上述斜杠命令切换；当前 `--model`、`--approval` 只用于单次执行和 `task run`。若提示任务尚未结束，先处理或取消当前任务。

## 工具被拒绝或一直在等确认

| 原因 | 含义与处理 |
| --- | --- |
| `policy_denied` | 当前策略不允许该动作，例如只读会话试图写文件 |
| `user_denied` | 这次审批被拒绝；调整任务后再决定是否重试 |
| `approval_timeout` | 审批超过等待时限，默认 120 秒 |
| `approval_unavailable` | 当前没有可处理审批的连接 |
| `已拒绝（无人审批）` | 单次 CLI 的标准输入或标准错误未连接终端 |

`ask_user` 下命令和 MCP 工具都需要审批。`read_only` 会话不能通过切换模式提高权限；需要写入时，用合适的默认配置开始新会话。详见[权限与审批](permissions.md)。

## 退出界面后任务仍在运行

这是正常行为。`Ctrl+D` 只退出界面，停止任务使用：

```bash
mindcode task list
mindcode task cancel <会话ID>
```

如果需要先看进度，用 `mindcode --resume <会话ID>` 接管。取消不会回滚已经完成的修改，也不保证终止已经脱离当前调用的后台程序。

## 找不到历史会话或恢复失败

`task list` 只列出服务仍在运行的会话。查看全部会话使用 `mindcode session list`；恢复历史时，在原项目目录启动 TUI，输入 `/resume`。要关闭心跳并结束整个会话服务，使用 `mindcode session stop <会话ID>`，详见[停止和删除会话](session.md#停止和删除会话)。

确认工作区与原会话一致，`MINDCODE_DATA_DIR` 没有切换到别处。损坏或不兼容的会话文件可能无法出现在可恢复清单中。会话服务已经退出时，恢复只加载对话历史，不恢复原来运行中的任务，详见[会话与日常操作](session.md#恢复历史会话)。

## 上下文压缩失败或任务达到限额

先区分执行预算与上下文容量：前者限制步骤、工具次数或时间，后者限制模型请求携带的信息量。压缩上下文不会增加执行预算。

达到执行限额时，查看已完成内容，再按界面或 CLI 提示决定是否继续。压缩失败时，旧上下文保留，任务可能暂停或新输入未被受理；先处理报告中的连接、模型或容量问题，再显式重试。

核对 `models.json` 的 `context_window` 与实际模型容量。关闭自动压缩后，可在空闲或暂停时使用 `/compact`；开始新会话也能减少历史占用，但需要重新提供任务背景和未完成工作。相关设置见[配置与模型](config.md#上下文压缩)。

## Skill 或 MCP 工具没有出现

- Skill：检查扫描目录、`SKILL.md` 文件名和非空 `description`；工作区 `.agents/skills` 需要显式配置。详见[Skill 排查](skill.md#排查)。
- MCP：检查顶层键是 `servers`、命令存在且可执行、参数单独放在 `args`。修改后用新会话验证。详见[MCP 常见问题](mcp.md#常见问题)。

## 收集诊断信息

反馈问题时，提供版本、操作系统与架构、工作区、触发步骤、实际结果和必要的错误片段。默认诊断日志位于：

```text
~/.cache/mindcode/logs/<日期>/<会话ID>.log
```

实际数据目录可用 `mindcode config` 查看，会话 ID 可用 `/status` 查看。`traces/` 包含完整执行事件，可能含对话与文件内容；分享前检查并移除敏感信息，不要附带 `auth.json`。
