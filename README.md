# Mindcode

MindCode 是运行在终端中的 AI 编程助手，能够理解代码库、修改文件、执行命令，并通过 Skill、MCP 和子 Agent 扩展工作方式。支持后台任务、上下文压缩和 ChatGPT 订阅登录。

![MindCode TUI](assets/mindcode_ui.png)

# 以二进制文件安装

支持 macOS 和 Linux。Windows 请在 WSL2 的 Linux 终端中安装和运行。

```bash
curl -fsSL https://ai.taihua.site/cli/install.sh | bash
mindcode --version
```



# 从源码中构建

安装 Rust 工具链后，在仓库根目录执行：

```bash
cargo build -p mindcode-cli
./target/debug/mindcode --version
```

可执行文件位于 `target/debug/mindcode`。使用源码构建时，将下文的 `mindcode` 替换为该程序的绝对路径。

# 快速开始

在你的项目目录启动：

```bash
cd /path/to/your-project
mindcode
```

输入 `/login`，选择 **OpenAI**，再选择 **API Key** 或 **OAuth (ChatGPT / Codex)**。完成认证后选择模型，即可输入任务，例如“说明这个项目的目录结构”。

其他兼容模型服务可通过配置文件接入，步骤见[快速开始](docs/getting-started/quickstart.md)。

# 文档

For more info on how to configure MindCode, head over to our [docs](docs/README.md).

# 许可证

MIT - see [LICENSE](LICENSE)
