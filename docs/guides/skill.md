# 使用 Skill

Skill 把一套工作方法保存成可复用的说明，例如代码审查清单、发布步骤或项目约定。MindCode 先看到名称和描述，需要时再读取具体内容。

## 安装并使用一个 Skill

默认可以把 Skill 放到 `~/.mindcode/skills/<名称>/SKILL.md`，也可以使用 `~/.agents/skills`。例如，创建 `~/.mindcode/skills/review/SKILL.md`，写入下一节的格式示例，再添加它引用的 `checklist.md`。

随后在会话中明确提出：

```text
使用 review Skill 检查当前改动，报告具体问题和验证依据，先不要修改文件。
```

默认目录中的新 Skill 会在后续模型请求前被发现。修改扫描目录列表则需要开启新会话。Skill 提供工作方法，不改变当前工具权限；其中的命令或写入仍按当前模式审批。

## 登记主会话

仓库提供 `skills/mindcode-agent-registry/`。将整个目录复制到 `~/.agents/skills/` 或其他已配置的扫描根目录，保留其中的 `scripts/registry.py`。脚本需要 Python 3.10+ 和 macOS/Linux。

需要为主会话登记名称时，可以说：

```text
将当前主会话登记为“训练助手”，说明是“负责训练方案和实验分析”。
列出已登记的 Agent。
查询“训练助手”的会话地址。
注销“训练助手”。
```

Skill 指导 Agent 使用已有 Command 工具调用脚本，将名称及完整地址保存到 `~/.agents/memory/mindcode-agents.json`。`register 名称` 默认由脚本读取当前主会话的 Session ID、工作区、配置目录和数据目录，不需要 Agent 先查询 ID 或生成身份文件。缺少字段或从子 Agent 调用时，在写入前报错。

登记其他已确认的主会话时，显式传入 `--identity-file`；文件缺失或不完整不会回退到当前环境。并发写入、同名冲突和原子换绑由脚本处理。名称已指向其他会话时不会覆盖；明确要求换绑后才使用 `replace`，其地址来源规则与 `register` 相同。

名册记录不会因为退出界面而删除，也不证明会话在线。查询和注销不启动、取消或删除目标会话。该 Skill 提供登记与发现指引，消息发送需要另行接入实际支持的协议接口。

获取当前会话身份不依赖 Skill，已有 Command 可以读取宿主提供的[会话环境变量](tools.md#获取当前会话身份)。此 Skill 只指导名册操作，不新增模型工具；登记其他会话时仍需使用该目标已确认的完整地址，不能套用当前会话的环境。

## Skill 目录

一个 Skill 是扫描根目录下的一个子目录，入口文件名必须是 `SKILL.md`：

```text
/path/to/skills/
└── review/
    ├── SKILL.md
    └── checklist.md
```

`SKILL.md` 开头提供 front matter，`description` 必须非空；`name` 可省略，省略时使用目录名。正文写具体执行步骤和需要按需读取的文件。

```yaml
---
name: review
description: 检查代码改动的行为、边界和验证证据。
---
先阅读相关代码和差异，再核对 checklist.md 中适用的项目。
```

front matter 必须在文件前 64 KiB 内结束。描述会作为发现元数据进入上下文，应说明何时使用；它不应冒充更高优先级指令，也不能授予工具权限。

## 配置扫描根目录

默认在 `settings.toml` 中使用：

```toml
[skills]
directories = ["~/.agents/skills", "~/.mindcode/skills"]
```

同名 Skill 以列表靠前的根目录优先；靠后的同名项被隐藏。同一目录下扫描直接子目录，不把任意深度的 Markdown 文件都当作 Skill。

自定义列表完整替换默认值。希望优先使用工作区 Skill 时，可以写：

```toml
[skills]
directories = [".agents/skills", "~/.agents/skills", "~/.mindcode/skills"]
```

- 工作区 `.agents/skills` 不会隐式加入；需要时明确配置。
- 支持 `~/`、绝对路径和相对 workspace 的路径；空白或含控制字符的路径不合法。
- `directories = []` 关闭扫描；目录不存在时当作没有可发现的 Skill。
- `MINDCODE_CONFIG_DIR` 只改变配置文件目录，不改变上述两个默认 Skill 路径。
- 目录列表在 owner 启动时读取，修改列表后用新会话验证；目录中的文件则在后续模型请求前动态扫描，不要求每次改文件都重启。

## 处理 skills_update

宿主在模型请求前检查 Skill 元数据，首次提供当前目录清单，之后只提供变更；文件变化本身不会在空闲会话中持续触发模型请求。

通知示例：

```json
{
  "type": "skills_update",
  "reset": true,
  "added": [
    {
      "name": "review",
      "description": "检查代码改动的行为、边界和验证证据。",
      "source": "/path/to/skills/review/SKILL.md"
    }
  ],
  "updated": [],
  "removed": [],
  "notices": []
}
```

- `reset=true` 时，用该通知重建可用清单，覆盖之前的可用性信息，包括对话摘要中提到的旧清单。空 reset 表示当前没有可用 Skill。
- `added`、`updated` 是最新的名称、描述和来源；`removed` 中的名称不再可用。
- 元数据不包含 Skill 正文。不要为了让清单“齐全”而提前读取全部入口和附件。
- 正文按实际读取时的内容返回；只改正文而名称、描述、来源不变，不会因正文修改产生索引变更消息。
- `notices` 用来报告无效入口、重名覆盖或扫描故障。格式无效的单项被跳过；发生 I/O 扫描故障时，已有完整快照可暂时保留并提示可能过期。新引擎尚无成功扫描时，不能把历史清单视为已核实。

## 按需加载

用户点名某个 Skill，或其描述匹配当前任务时，先用 `skill_read` 读取入口：

```json
{ "skill": "review", "path": "SKILL.md" }
```

再根据正文需要读取附属文件：

```json
{ "skill": "review", "path": "checklist.md" }
```

`skill` 使用当前清单里的名称；`path` 是该 Skill 根目录内的相对路径，不是通知中 `source` 的绝对路径。宿主提供 `source` 是为了说明来源，不要把整条来源路径填入 `path`。

读取只接受 UTF-8 普通文件，单个文件最多 1000000 字节。路径必须相对 Skill 根目录，不能包含 `..`，也不能通过符号链接逃出根目录。内部符号链接只有解析后仍在根目录内才允许。

`skill_read` 是只读工具，不需要额外授权提示。Skill 中要求的后续命令、编辑或外部操作仍遵守当前工具权限和用户授权。技能被移除后，不再把它当作可用工具知识来源。

当前上下文中已经读取的 Skill 正文继续沿用，不主动检测正文变化或重新读取。上下文压缩后或新会话中，下一次使用该 Skill 时重新读取最新正文；摘要中的旧说明不视为已加载正文。

## 排查

| 现象 | 核对方式 |
| --- | --- |
| Skill 没有出现在清单 | 查看实际 `directories`、子目录层级、`SKILL.md` 拼写和非空 `description` |
| 同名 Skill 内容不对 | 查看 `source` 和根目录优先级，检查隐藏通知 |
| `unknown_skill` | 核对最新清单、入口里的 `name` 和 `removed`，不要只依赖历史名称 |
| `catalog_unavailable` | 查看扫描故障通知，先修复根目录的读取问题 |
| `outside_skill` | 改用入口实际引用的 Skill 内相对路径，不绕过边界 |
| `not_found`、`not_a_file`、`invalid_encoding`、`too_large` | 检查文件是否存在、类型、UTF-8 编码和大小 |
| 配置扫描目录后无变化 | 确认连接的是新 owner，而不是重连旧服务；下一次请求前才会产生扫描结果 |
