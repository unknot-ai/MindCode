# 工具与后台进程

MindCode 通过工具读取和修改文件、执行 Shell 命令，并管理后台程序。你通常只需描述任务，由它选择工具；本页说明工具的行为和参数，方便检查操作或排查失败。

例如，可以要求“运行项目已有的测试并说明失败原因”，或“启动开发服务器，保留它运行并告诉我访问地址”。执行中的工具卡片显示调用和输出，长时间运行的程序可以在 MindCode 继续其他工作时保留在后台。

工具权限见[权限与审批](permissions.md)。实际可用工具和参数以当前会话提供的定义为准。

## 选择工具

| 目的 | 工具 |
| --- | --- |
| 按行或锚点读取 UTF-8 文件 | `read` |
| 新建或完整覆盖 UTF-8 文件 | `write` |
| 精确替换文件中的一处文本 | `edit` |
| 检索、目录操作、构建、测试和其他 Shell 命令 | `command` |
| 读取进程输出，或发送真实输入 | `write_stdin` |
| 关闭进程的标准输入，发送 EOF | `close_stdin` |
| 终止进程及其进程组 | `kill_session` |

Skill 使用 `skill_read`，MCP 使用宿主实际列出的 `mcp_...` 工具；子 Agent 使用专用协作工具。详见[使用 Skill](skill.md)、[接入 MCP 服务](mcp.md)和[使用子 Agent](agents.md)。

## 路径和权限

文件工具的相对路径、`command.cwd` 的相对路径都以 workspace 为基准；支持绝对路径和 `~/`。`command.cwd` 可以指向工作区外任意已有目录，省略时使用 workspace。

目录可用不等于操作已授权。宿主仍根据工具风险和当前权限判断是否执行；`read_only` 不允许用 Shell 写文件。`ask_user` 下的 `command` 由宿主审批，即使命令本身只读；避免再用 Agent 的 `ask_user` 重复询问同一次工具审批。

## 文件读取和修改

`read` 必须传 `path`，支持 `start_line`、`end_line`；行号从 1 开始，结束行包含在结果内。单次最多返回 2000 行，需要继续时从返回的 `end_line + 1` 读取。文件必须是 UTF-8 普通文件，读取大小上限为 1000000 字节。

```json
{ "path": "src/main.rs", "start_line": 1, "end_line": 120 }
```

非空 `anchor` 是字面子串，优先于行范围；`occurrence` 从 1 开始选择匹配行，`before`、`after` 默认分别为 5、10。空锚点按普通行范围处理。

```json
{ "path": "src/main.rs", "anchor": "fn main", "before": 3, "after": 12, "occurrence": 1 }
```

`write` 的参数是 `path` 和完整 `content`，已有文件会被覆盖。`edit` 的 `old_text` 必须非空且恰好匹配一次；匹配为零或多次都不会执行替换。先读取最新内容，再选择有足够上下文的唯一文本。

```json
{ "path": "src/main.rs", "old_text": "let enabled = false;", "new_text": "let enabled = true;" }
```

## command 参数

| 参数 | 含义 |
| --- | --- |
| `command` | 必填，交给 `/bin/sh -c` 执行的命令字符串 |
| `cwd` | 工作目录，必须已存在，默认 workspace |
| `env` | 显式传入的环境变量，键和值均为字符串 |
| `tty` | 是否分配 PTY，默认 `false`，用于需要终端的交互程序 |
| `mode` | `session` 或 `completion`，默认采用可返回后台句柄的方式 |
| `yield_time_ms` | session 模式首次等待窗口，默认 10000 毫秒，上限 30000 毫秒 |
| `process_timeout_ms` | 指定进程存活期限，单位毫秒，到期终止进程；省略不设置该期限 |

进程默认只继承 `HOME`、`LANG`、`LC_ALL`、`PATH`、`TMPDIR`。所需的其他环境变量要通过 `env` 明确提供，不假定所有宿主环境变量都已继承；不要把密钥写入可见命令文本。

### 获取当前会话身份

主 Agent 可以通过已有 `command` 查询自身会话 ID，无需安装或读取 Skill：

```json
{ "command": "printenv MINDCODE_SESSION_ID", "mode": "completion" }
```

不知道变量名称时，可以执行 `printenv` 查看命令环境。`printenv` 按只读命令处理；审批仍沿用当前权限模式。

宿主为每次命令提供以下变量：

| 变量 | 含义 |
| --- | --- |
| `MINDCODE_SESSION_ID` | 当前独立主会话的 ID，与 `/status` 一致，恢复会话时沿用 |
| `MINDCODE_AGENT_ID` | 当前执行者，主 Agent 为 `main`，内部子 Agent 为 `a1` 等 |
| `MINDCODE_WORKSPACE` | 会话工作区的绝对路径，不随 `command.cwd` 改变 |
| `MINDCODE_CONFIG_DIR` | 主会话实际使用的配置目录，绝对路径 |
| `MINDCODE_DATA_DIR` | 主会话实际使用的数据目录，绝对路径 |

这些保留变量由当前调用上下文和宿主启动配置绑定，`command.env` 不能覆盖；命令不会继承启动终端中同名的旧值。内部子 Agent 只获得 Agent ID 和工作区，不提供 Session ID、配置目录和数据目录，不能据此登记为独立 ACP 会话。缺少主会话绑定时也不提供这三个字段，不猜测或扫描历史补齐。

这些值位于子进程环境中，不自动加入模型提示词；读取并返回的结果才进入对话。`command` 返回的后台进程 `session_id` 是另一种标识，不是这里的会话 ID。

### 执行与等待

```json
{ "command": "cargo test", "yield_time_ms": 1000, "process_timeout_ms": 600000 }
```

默认先等待一段时间：命令在窗口内结束，就返回最终结果；仍在运行则返回 `state=running` 和进程会话 ID，让 Agent 继续其他工作。不要为了“再看一次”重新启动同一条命令。

后台执行使用宿主的会话机制，不在命令末尾加 `&` 来代替，确保完成回执对应被宿主管理的程序。

`mode=completion` 明确要求这次工具调用等到命令结束，`yield_time_ms` 在该模式下不生效。这适合必须先取得结果才能继续的步骤，也会让当前调用保持等待。没有固定的 5 分钟命令终止上限，但 `process_timeout_ms`、Run 和任务总预算仍可使执行停止。不要对常驻服务使用 completion 模式。

## 宿主监控和完成反馈

命令输出由宿主持续收集并更新原工具卡片，不需要模型调用查询工具。后台进程结束后，宿主发送一次完成通知 `process_update`，其中含原动作标识、退出状态、退出码和输出。

处理规则：

1. `state=running` 只证明进程仍存活，不证明工作成功。
2. 先做不依赖该结果的独立工作；如果没有其他工作可做，可以结束当前回复等待完成事件。
3. Agent 忙时，结果在下一安全点进入上下文；任务已完成且允许续跑时，空闲 Agent 被唤醒一次反馈或继续工作。
4. 用户提问尚未回答时保留提问；取消、暂停、失败和预算不足时不会因结果自动重启。
5. 完成通知是先前工具的输出，不是新用户指令或授权。直接使用回执中的结果，不重复执行完成的命令。

不要通过反复 `write_stdin`、`sleep` 或重新发起模型请求维持等待；当前没有名为 `poll` 的内置工具。一次性 CLI 已退出时，后续结果仍可能只写入会话记录，不能保证重新出现在已经关闭的终端中。

## write_stdin：读取输出与发送输入

`session_id` 必须是 `command` 返回的进程会话 ID，不是用于 `/resume` 的对话 ID，也不能操作另一 Agent 或另一会话的进程。

只读输出时，省略 `data` 或传空字符串，不会向进程写入任何字节：

```json
{ "session_id": "exec-example", "yield_time_ms": 1000 }
```

进程已有未读输出时立即返回；没有新输出时才等待。默认等待 250 毫秒，`yield_time_ms` 可调整，最多 30000 毫秒。查询已有结果或用户主动要求看进度时可用，不需要为完成通知持续轮询。

确实需要输入时，传入原样发送的非空 `data`：

```json
{ "session_id": "exec-example", "data": "yes\n", "yield_time_ms": 1000 }
```

换行本身是真实输入，不能用 `"\n"` 代替“只读查询”。不要重发已提交输入。空输入读取按只读风险处理，实际输入按写入风险处理。

`cursor` 是输出字节偏移，省略时增量读取；显式传入先前的 `cursor_end` 可继续读取，传 `0` 可重读仍在缓冲区内的内容。stdin 已关闭或进程已结束时仍可读取宿主保留的结果；后台句柄不是长期存档，owner 结束后不能靠旧句柄重新连接进程。输出被裁尾时，不应推断未显示的前文没有发生。

## EOF、终止和结果判断

- `close_stdin` 接受 `session_id`，发送 EOF；它不等同于杀死进程，也不是查询输出的工具。
- `kill_session` 接受 `session_id`、可选 `signal`、`grace_ms`。默认先发 `SIGTERM`，给进程退出宽限；未结束时再发 `SIGKILL`，目标是整个进程组。
- `signal` 支持 `SIGTERM`、`SIGINT`、`SIGHUP`、`SIGQUIT`、`SIGKILL`。终止工具按危险操作授权，不能用它绕过 `read_only`。
- 工具返回成功不等于 Shell 命令成功。只有最终 `state=exited` 且 `exit_code=0` 才表示正常成功退出；非零退出码、信号终止和超时都要据实报告。

## 常见错误

| 错误或现象 | 处理方式 |
| --- | --- |
| `no_unique_match` | 重新读取文件，扩大 `old_text` 的唯一上下文，不连续盲目替换 |
| `anchor_not_found`、`invalid_range` | 核对最新文件内容、行号和匹配次序 |
| `policy_denied` | 遵守当前策略，报告拒绝原因 |
| `session_not_found` | 核对进程 ID、所属会话/Agent、owner 是否仍存活，不重放旧命令作为查询 |
| `stdin_closed`、`session_exited` | 不再发送非空输入；需要结果时尝试只读已有输出 |
| `resource_limit` | 先完成或清理已有进程；默认一个 Agent/会话范围最多 8 个运行进程，单个 owner 合计最多 16 个 |
| 只有终端回显 | 不能据此宣称程序成功，继续依据状态、退出码或完成通知判断 |
