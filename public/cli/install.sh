#!/usr/bin/env bash
# mindcode 一键安装（macOS / Linux / Git Bash）
#
# 用法:
#   curl -fsSL https://ai.taihua.site/cli/install.sh | bash   # 安装最新版
#   curl -fsSL https://ai.taihua.site/cli/install.sh | bash -s -- --version 0.3.0
#
# 环境变量:
#   MINDCODE_VERSION     指定版本，如 v0.3.0 或 0.3.0（默认读取服务端的 VERSION 文件）
#   MINDCODE_BASE_URL    默认 https://ai.taihua.site/cli
#   MINDCODE_INSTALL_DIR 默认 ~/.local/bin
#   MINDCODE_NO_VERIFY   设为 1 跳过 SHA256 校验（不推荐）

set -euo pipefail

BASE_URL="${MINDCODE_BASE_URL:-https://ai.taihua.site/cli}"
INSTALL_DIR="${MINDCODE_INSTALL_DIR:-$HOME/.local/bin}"
VERSION="${MINDCODE_VERSION:-}"

while [[ $# -gt 0 ]]; do
  case "$1" in
    --version|--base-url|--dir)
      if [[ $# -lt 2 || -z "$2" || "$2" == -* ]]; then
        echo "错误: $1 需要一个值" >&2; exit 1
      fi
      case "$1" in
        --version) VERSION="$2" ;;
        --base-url) BASE_URL="$2" ;;
        --dir) INSTALL_DIR="$2" ;;
      esac
      shift 2 ;;
    -h|--help) sed -n '2,13p' "$0"; exit 0 ;;
    *) echo "未知参数: $1" >&2; exit 1 ;;
  esac
done

case "$INSTALL_DIR" in
  /*) ;;
  *) INSTALL_DIR="$PWD/$INSTALL_DIR" ;;
esac

VERSION="${VERSION#v}"
if [[ -z "$VERSION" ]]; then
  echo "==> 查询最新版本..."
  VERSION="$(curl -fsSL "$BASE_URL/VERSION" | tr -d ' \t\r\n' | sed 's/^v//')"
fi
if [[ -z "$VERSION" ]]; then
  echo "错误: 无法确定版本号，可用 MINDCODE_VERSION=v0.3.0 指定" >&2
  exit 1
fi

if [[ ! "$VERSION" =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]]; then
  echo "错误: 版本号必须为 X.Y.Z" >&2
  exit 1
fi

OS="$(uname -s)"
ARCH="$(uname -m)"
case "$OS" in
  Darwin)
    case "$ARCH" in
      arm64|aarch64) TARGET="aarch64-apple-darwin" ;;
      x86_64) TARGET="x86_64-apple-darwin" ;;
      *) echo "错误: 不支持的 macOS 架构: $ARCH" >&2; exit 1 ;;
    esac
    ;;
  Linux)
    case "$ARCH" in
      x86_64) TARGET="x86_64-unknown-linux-gnu" ;;
      aarch64|arm64) TARGET="aarch64-unknown-linux-gnu" ;;
      *) echo "错误: 不支持的 Linux 架构: $ARCH" >&2; exit 1 ;;
    esac
    ;;
  MINGW*|MSYS*|CYGWIN*)
    echo "错误: 原生 Windows 暂不支持（mindcode 当前依赖 Unix socket）。" >&2
    echo "请使用 WSL2 内的 Linux 发行版再运行本脚本。" >&2
    exit 1
    ;;
  *) echo "错误: 不支持的操作系统: $OS" >&2; exit 1 ;;
esac

ARCHIVE="mindcode-v${VERSION}-${TARGET}.tar.gz"
URL="$BASE_URL/releases/v${VERSION}/${ARCHIVE}"
SUM_URL="$BASE_URL/releases/v${VERSION}/SHA256SUMS"

echo "==> mindcode v${VERSION} (${TARGET})"
echo "==> 下载 $URL"

TMPDIR="$(mktemp -d)"
STAGED=""
RECORD=""
trap 'rm -rf "$TMPDIR"; if [[ -n "$STAGED" ]]; then rm -f "$STAGED"; fi; if [[ -n "$RECORD" ]]; then rm -f "$RECORD"; fi' EXIT
cd "$TMPDIR"
curl -fsSL -o "$ARCHIVE" "$URL"
curl -fsSL -o "SHA256SUMS" "$SUM_URL"

if [[ "${MINDCODE_NO_VERIFY:-0}" != "1" ]]; then
  echo "==> 校验 SHA256..."
  EXPECTED="$(awk -v archive="$ARCHIVE" '$2 == archive {print $1}' SHA256SUMS)"
  if [[ -z "$EXPECTED" ]]; then
    echo "错误: SHA256SUMS 中找不到 $ARCHIVE" >&2
    exit 1
  fi
  if command -v shasum >/dev/null 2>&1; then
    ACTUAL="$(shasum -a 256 "$ARCHIVE" | awk '{print $1}')"
  elif command -v sha256sum >/dev/null 2>&1; then
    ACTUAL="$(sha256sum "$ARCHIVE" | awk '{print $1}')"
  else
    echo "错误: 找不到 shasum/sha256sum，无法校验" >&2
    exit 1
  fi
  if [[ "$EXPECTED" != "$ACTUAL" ]]; then
    echo "错误: 校验和不匹配（期望 ${EXPECTED}，实际 ${ACTUAL}）" >&2
    exit 1
  fi
fi

if [[ "$(tar tzf "$ARCHIVE")" != "mindcode" ]]; then
  echo "错误: 安装包必须只包含 mindcode" >&2
  exit 1
fi
mkdir -p "$INSTALL_DIR"
INSTALL_DIR="$(cd "$INSTALL_DIR" && pwd -P)"
if [[ -L "$INSTALL_DIR/.mindcode-install" || -d "$INSTALL_DIR/.mindcode-install" ]]; then
  echo "错误: 安装记录不是普通文件，拒绝覆盖" >&2
  exit 1
fi
if [[ -L "$INSTALL_DIR/mindcode" ]]; then
  echo "错误: 安装目标是符号链接，拒绝覆盖" >&2
  exit 1
fi
if [[ -e "$INSTALL_DIR/mindcode" && ! -f "$INSTALL_DIR/mindcode" ]]; then
  echo "错误: 安装目标不是普通文件，拒绝覆盖" >&2
  exit 1
fi
STAGED="$(mktemp "$INSTALL_DIR/.mindcode.XXXXXX")"
tar xOzf "$ARCHIVE" mindcode > "$STAGED"
chmod 755 "$STAGED"
if [[ "$("$STAGED" --version)" != "mindcode v${VERSION}" ]]; then
  echo "错误: 安装包中的程序版本不匹配" >&2
  exit 1
fi
RECORD="$(mktemp "$INSTALL_DIR/.mindcode-install.XXXXXX")"
printf 'mindcode-install-v1\ncurl\n%s\n' "$INSTALL_DIR/mindcode" > "$RECORD"
chmod 600 "$RECORD"
mv -f "$STAGED" "$INSTALL_DIR/mindcode"
STAGED=""
mv -f "$RECORD" "$INSTALL_DIR/.mindcode-install"
RECORD=""

echo "==> 已安装到 $INSTALL_DIR/mindcode"
if ! echo ":$PATH:" | grep -q ":$INSTALL_DIR:"; then
  echo "==> 提示: $INSTALL_DIR 不在 PATH 中，建议追加:"
  echo "    export PATH=\"$INSTALL_DIR:\$PATH\""
fi
"$INSTALL_DIR/mindcode" --version
