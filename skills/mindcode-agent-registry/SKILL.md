---
name: mindcode-agent-registry
description: 为当前 MindCode 主会话登记名称，或查询、换绑、注销本机 Agent 名册。用于“登记这个会话”“查找已登记的 Agent”等请求；也支持用户提供的完整主会话地址，不发送跨会话消息。
---

# 登记与查找 Agent

Skill 提供调用指引。名册操作由本目录的 [scripts/registry.py](scripts/registry.py) 执行，通过已有 Command 工具调用，需要 Python 3.10+ 和 macOS/Linux。

名册默认位于 `~/.agents/memory/mindcode-agents.json`。它是名称与地址的映射，不表示在线、能力或授权；只登记用户选择的名称，不自动收集所有会话。

## 登记当前主会话

从当前 Skill 的 `source` 找到脚本路径，用用户给定的名称执行：

```bash
python3 "/absolute/skill/scripts/registry.py" register "训练助手" --description "负责训练方案和实验分析"
```

脚本直接读取运行时提供的当前主会话地址并校验，登记不需要预先查询 ID 或创建身份文件。以脚本成功返回的名称和地址报告结果。说明可省略；名称及说明按用户要求填写并正确引用。

子 Agent、普通终端或身份字段缺失时，脚本在写入前失败。报告失败原因，不编造身份、设置身份变量或扫描最新会话来补齐。脚本读取环境用于定位，不认证身份或查询在线状态。

用户指定其他名册文件时，把全局参数 `--registry` 放在子命令之前：

```bash
python3 "/absolute/skill/scripts/registry.py" --registry "/absolute/agents.json" register "训练助手"
```

## 登记另一个已确认的主会话

用户提供其他目标的完整地址时，保存为 UTF-8 JSON，并显式使用 `--identity-file`：

```json
{
  "agentKind": "main",
  "sessionId": "ses-example",
  "workspace": "/absolute/workspace",
  "configDir": "/absolute/config",
  "dataDir": "/absolute/data"
}
```

```bash
python3 "/absolute/skill/scripts/registry.py" register "训练助手" --identity-file "/absolute/identity.json"
```

文件完整替代当前环境作为地址来源，缺字段或读取失败时不回退到当前会话。使用真实的已确认地址，不从发送方环境补齐目标字段；已有依据直接沿用，不重复要求确认。用完删除本次创建的临时身份文件。

## 查询、换绑与注销

```bash
python3 "/absolute/skill/scripts/registry.py" list
python3 "/absolute/skill/scripts/registry.py" resolve "训练助手"
python3 "/absolute/skill/scripts/registry.py" unregister "训练助手"
```

`resolve` 去除名称首尾空白后精确匹配，返回完整地址和可选说明。名称未知时不模糊选择其他条目。注销只删除映射，不取消任务或删除会话。

同名、同地址重复登记保持同一条记录；给定说明时更新说明。同名但地址不同会报冲突。用户明确要求将名称换绑到当前主会话时执行：

```bash
python3 "/absolute/skill/scripts/registry.py" replace "训练助手"
```

换绑到其他已确认地址时同样加 `--identity-file`。`replace` 要求名称已存在，在一次写入中换绑；不要先注销再登记。脚本负责并发锁、冲突检查和原子保存，不直接编辑名册 JSON。文件损坏或条目不完整时保留原文件并报告错误，不自动清空重建。

## 使用查到的地址

保留返回的 `sessionId`、`workspace`、`configDir` 和 `dataDir`。查询只解析地址，不联系或唤醒目标；随后发送消息时，应使用目标环境实际支持的接口，并重新核对目标状态。

恢复原会话沿用原地址；新会话不自动继承旧名称。一次请求已经选定的目标和回信地址不随名册换绑改变。

退出码：`0` 表示名册操作成功，`1` 表示操作失败，`2` 表示命令参数错误。已有授权直接执行，不增加重复确认。
