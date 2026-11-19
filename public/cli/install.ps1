# mindcode Windows PowerShell 入口：原生 Windows 尚不支持，请使用 WSL2。
# 用法: irm https://ai.taihua.site/cli/install.ps1 | iex
$ErrorActionPreference = "Stop"
Write-Host "mindcode 当前依赖 Unix socket，原生 Windows 尚不可用，请在 WSL2 内安装："
Write-Host "  wsl --install"
Write-Host "  curl -fsSL https://ai.taihua.site/cli/install.sh | bash"
throw "不支持原生 Windows；未下载或安装任何文件。"
