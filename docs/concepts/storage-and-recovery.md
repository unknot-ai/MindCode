# Storage 与恢复

配置从 `~/.mindcode/` 读取，数据写在 `~/.cache/mindcode/`；两者分别可用 `MINDCODE_CONFIG_DIR` 和 `MINDCODE_DATA_DIR` 改写。

```text
conversations/<session-id>.json     对话历史
heartbeat/<session-id>.json         心跳开关、预约和最近触发记录
logs/<yyyy-mm-dd>/<session-id>.log  诊断日志，JSONL
traces/<run-id>.jsonl               Run 的完整事件
run/<session-id>.sock               owner 进程监听的 Unix socket
run/<session-id>.lock               owner 的独占锁
run/<session-id>.err                owner 启动失败的原因
```

## 对话

一个会话一个 JSON 文件，带版本号。内容分两轨：

- `rollout`：全部消息，只追加，客户端重连时按它重放。
- `replacement`：压缩产生的摘要，在模型上下文里顶替 rollout 的前一段。rollout 本身不被改写。

文件先写临时文件，`fsync` 后原子替换。写入失败不终止会话，下一次变更时重试。读取时校验版本和会话 ID，并丢弃没有配对结果的工具调用。

子代理的对话只在内存里，不落盘。

会话文件记录所属工作区的绝对路径。恢复时校验工作区一致，避免将另一工作区的会话用于当前目录。

TUI 的 `/resume` 不接受参数，通过 ACP `session/list` 读取历史并打开选择框，按最近活动排序，显示首条用户消息作为标题、更新时间和会话 ID。列表按当前工作区过滤。读取列表不会启动会话 owner，也不会调用模型；损坏的会话文件不会作为可恢复项显示。

## 日志与 trace

诊断日志只记元数据（事件种类、ID、状态、耗时、错误码），不记消息正文，字符串经过脱敏和截断。trace 按 Run 记录未经删减的事件，用于回放；子代理的 Run 记在同一目录，它的任务状态变化以 `agent_task` 记在所属会话的日志里。

## owner 进程

每个会话同一时刻只有一个 owner 进程，用 `run/<session-id>.lock` 上的文件锁保证。owner 正常退出时删除 socket、锁和 `.err`；启动失败时把原因留在 `.err`，由拉起它的一方读取后删除。

有客户端连接、任务尚未结束、上下文压缩待执行或正在进行、主 Agent 启动的后台进程仍在运行，或会话心跳已开启时，owner 一直保留，包括任务等待用户输入或决定的情况。这些条件都不满足时，owner 保留 10 秒后退出。

## 恢复范围

重启后恢复对话历史和单独保存的心跳状态。Task、Run、checkpoint、子代理和未回答的提问都不恢复；新的用户输入或到期的心跳会开始新的 Task。恢复后使用配置里的默认模型，不记忆上次会话中切换过的模型。

心跳不会自行启动已退出的 owner。再次启动该会话服务时才恢复调度，过期预约在会话可执行时触发一次，不补跑所有错过的周期；上一轮执行中的记录标为 `interrupted`，不恢复原任务。操作方式见[心跳机制](../guides/heartbeat.md#退出与恢复)。

同一个 Task 内的续跑不经过磁盘：Run 让出后，Session 用内存里的上下文开始新的 Run，已经完成的工具动作不会重放。

存储层只负责序列化、追加、读取和原子替换，不包含 Provider、Tool 或调度逻辑。
