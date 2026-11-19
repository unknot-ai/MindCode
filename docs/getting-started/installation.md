# 安装

MindCode 提供可直接运行的二进制程序，也支持从源码构建。安装二进制程序不需要 Rust 工具链。

## 系统要求

安装脚本支持 macOS 和 Linux 的 ARM64、x86_64 架构，Linux 安装包使用 glibc。Windows 用户请在 WSL2 的 Linux 终端中安装和运行；目前不支持原生 PowerShell 或 Git Bash 环境。

脚本需要 Bash、`curl`、`tar`，以及 `shasum` 或 `sha256sum`。使用 MindCode 时，可通过 ChatGPT / Codex 订阅登录，或配置支持工具调用的兼容模型服务及其 API key，具体方法见[快速开始](quickstart.md)。

## 使用安装脚本

在终端执行：

```bash
curl -fsSL https://ai.taihua.site/cli/install.sh | bash
```

脚本查询最新版本，下载当前平台的安装包，校验 SHA256 和程序版本，然后安装到 `~/.local/bin/mindcode`。程序旁的 `.mindcode-install` 文件记录安装来源，供更新和卸载时使用。

安装后检查：

```bash
mindcode --version
mindcode --help
```

`--version` 应显示 `mindcode v` 开头的版本号；`--help` 应列出可用命令。

### 找不到 mindcode 命令

如果终端提示 `command not found`，先检查程序是否已经安装：

```bash
~/.local/bin/mindcode --version
```

这条命令可以运行时，将安装目录加入当前终端的 `PATH`：

```bash
export PATH="$HOME/.local/bin:$PATH"
```

要让新终端也能找到程序，把这行加入所用 Shell 的启动配置，例如 zsh 的 `~/.zshrc` 或 Bash 的 `~/.bashrc`。自定义安装目录时使用对应路径。

### 指定安装目录或版本

使用 `--dir` 指定你有写权限的目录：

```bash
curl -fsSL https://ai.taihua.site/cli/install.sh | bash -s -- --dir "$HOME/bin"
```

使用 `--version` 安装某个已发布的版本，例如：

```bash
curl -fsSL https://ai.taihua.site/cli/install.sh | bash -s -- --version 0.3.0
```

相应环境变量为 `MINDCODE_INSTALL_DIR` 和 `MINDCODE_VERSION`。使用管道时，变量需要传给运行安装脚本的 `bash`，而不是下载脚本的 `curl`。通常直接使用上面的参数更方便。

## 从源码构建

安装 Rust 工具链后，在 MindCode 仓库根目录执行：

```bash
cargo build -p mindcode-cli
./target/debug/mindcode --version
./target/debug/mindcode --help
```

可执行文件位于 `target/debug/mindcode`。如果终端找不到 `cargo`，且 Rust 通过 rustup 安装，可以先执行 `source "$HOME/.cargo/env"`。

后续文档将程序写作 `mindcode`。使用开发构建时，可替换为该可执行文件的绝对路径。开发构建通过重新编译更新，不使用 `mindcode update`。

## 下一步

- [快速开始](quickstart.md)：配置模型并完成第一次对话。
- [更新与卸载](update-uninstall.md)：管理已有安装。
- [故障排查](../guides/troubleshooting.md)：处理安装失败和程序启动问题。
