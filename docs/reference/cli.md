# 命令行

在终端使用 `mindcode --help` 查看命令与选项。不带提示词启动交互界面；带提示词执行一次任务。

## 命令

| 命令 | 作用 |
| --- | --- |
| `mindcode [选项]` | 启动交互式 TUI |
| `mindcode [选项] <提示>` | 执行一次任务，回答写到标准输出 |
| `mindcode chat -m <提示>` | 执行一次任务，与直接传入提示词相同 |
| `mindcode --tui <提示>` | 启动 TUI 并发送第一条消息 |
| `mindcode task run <提示>` | 启动后台任务，返回会话 ID |
| `mindcode task list` | 列出服务仍在运行的会话 |
| `mindcode task cancel <会话ID>` | 取消会话当前的任务 |
| `mindcode session list` | 列出全部会话、运行状态与心跳开关 |
| `mindcode session stop <会话ID>` | 关闭心跳，停止会话服务及其托管任务和进程，保留历史 |
| `mindcode session delete <会话ID>` | 删除已停止会话的数据 |
| `mindcode config` | 读取并显示本地配置，不发送模型请求 |
| `mindcode update` | 将当前脚本安装的程序更新到发布入口的最新版本 |
| `mindcode uninstall` | 确认后删除当前脚本安装的程序及安装记录，保留用户数据 |
| `mindcode acp` | 启动 ACP stdio 桥，供协议客户端连接 |

更新和卸载的适用安装来源及详细行为见[更新与卸载](../getting-started/update-uninstall.md)。`acp` 用于集成，见[通过 ACP 接入客户端](../guides/acp.md)；日常对话直接运行 `mindcode`。

## 选项

| 选项 | 含义 |
| --- | --- |
| `--workspace <目录>` | 工作区，默认当前目录，目录必须存在 |
| `--resume <会话ID>` | 恢复已有会话，工作区必须匹配 |
| `--model <提供方/模型>` | 单次执行或 `task run` 使用的模型 |
| `--approval <模式>` | 单次执行或 `task run` 的权限：`ask_user`、`full_accept`、`read_only` |
| `--tui` | 带提示词时仍进入交互界面 |
| `-m <提示>`、`--message <提示>` | `chat` 命令的提示词 |
| `--demo` | 查看固定样例的布局演示 |
| `--version`、`-V` | 显示版本号 |
| `--help`、`-h` | 显示帮助 |
| `--` | 结束选项解析，后续内容按命令或提示词处理 |

TUI 的初始模型和权限来自配置文件，当前不应用启动参数中的 `--model`、`--approval`。在界面中使用 `/model`、`/permissions` 切换；只读会话不能提高权限。详见[配置与模型](../guides/config.md)。

## 单次执行

```bash
mindcode "解释这个项目的目录结构"
mindcode chat -m "解释这个项目的目录结构"
mindcode --workspace /path/to/project "找出程序入口"
```

回答流写到标准输出，工具动态和错误写到标准错误。可以用 Shell 重定向保存回答：

```bash
mindcode "解释项目的启动流程" > startup-notes.md
```

Shell 的 `>` 会创建或覆盖文件。输出可能包含过程中的文字回复，不应将其当作固定格式的机器接口。

标准输入和标准错误都连接终端时，工具审批逐次显示为 `允许 …？[y/N]`，任务提问也可以在当前连接中回答。任一不连接终端时，需要人工审批的动作会被拒绝。

任务需要用户回答而当前连接不能收取时，本次执行返回退出码 1，标准错误给出继续的命令：

```bash
mindcode --resume <会话ID> "你的回答"
```

继续命令应在原工作区执行，或显式传入 `--workspace`。

## 后台任务

```bash
mindcode task run "分析项目的模块职责"
mindcode task list
mindcode --resume <会话ID>
mindcode task cancel <会话ID>
```

`task run` 在任务开始后返回，会话 ID 写到标准输出；返回成功表示已经启动，不表示任务已经完成。

`task list` 每行显示会话 ID、任务状态、模型和工作区，列之间以制表符分隔。它只包含服务仍在运行的会话，全部会话通过 `session list` 查看。

会话管理命令无需模型配置或登录。`session list` 显示运行状态、心跳开关、更新时间（UTC）和工作区；`session stop` 等待会话服务退出；`session delete` 只接受已停止的会话，删除历史、心跳文件、诊断日志和可确认归属的 trace，不影响工作区或配置。详见[停止和删除会话](../guides/session.md#停止和删除会话)。

后台任务继续遵守权限模式。需要查看进度、回答问题或处理审批时，用 `--resume` 接管。取消不会撤销已完成的修改。

## 退出码

| 退出码 | 含义 |
| --- | --- |
| 0 | 单次任务正常结束、后台任务已启动，或管理命令正常返回 |
| 1 | 等待后续回答、本轮未完成，或执行出错 |
| 2 | 命令行参数有误 |
| 130 | 单次任务被取消 |

卸载时选择取消也会正常返回 0，因此不能只根据退出码判断程序已经删除。管理命令以其输出为准。

交互操作和斜杠命令见[终端界面](tui.md)，配置项见[配置文件](configuration.md)。
