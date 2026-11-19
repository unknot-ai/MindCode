#!/usr/bin/env bash
# 打预编译发布包：cargo build --release + tar.gz + SHA256SUMS
# 用法: scripts/release.sh [VERSION] [--out dist] [--target TRIPLE]...
# VERSION 必须与 根目录 Cargo.toml 的 workspace.package.version 一致；默认只打本机架构。
set -euo pipefail

VERSION=""
OUT="dist"
TARGETS=()
while [[ $# -gt 0 ]]; do
  case "$1" in
    --out|--target)
      if [[ $# -lt 2 || -z "$2" || "$2" == -* ]]; then
        echo "错误: $1 需要一个值" >&2
        exit 1
      fi
      if [[ "$1" == --out ]]; then OUT="$2"; else TARGETS+=("$2"); fi
      shift 2 ;;
    -h|--help) sed -n '2,4p' "$0"; exit 0 ;;
    -*) echo "未知参数: $1" >&2; exit 1 ;;
    *)
      if [[ -n "$VERSION" ]]; then echo "错误: 只能指定一个版本号" >&2; exit 1; fi
      VERSION="$1"; shift ;;
  esac
done

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
CARGO_VERSION="$(sed -n '/^\[workspace.package\]/,/^\[/s/^version = "\(.*\)"/\1/p' "$ROOT/Cargo.toml" | head -n1)"
VERSION="${VERSION:-$CARGO_VERSION}"
if [[ -z "$CARGO_VERSION" || "$VERSION" != "$CARGO_VERSION" ]]; then
  echo "错误: 发布版本 ${VERSION} 与 Cargo.toml 版本 ${CARGO_VERSION} 不一致，请先修改 Cargo.toml 和 Cargo.lock" >&2
  exit 1
fi
if [[ ${#TARGETS[@]} -eq 0 ]]; then
  TARGETS=("$(rustc -vV | sed -n 's/^host: //p')")
fi
for TARGET in "${TARGETS[@]}"; do
  case "$TARGET" in
    aarch64-apple-darwin|x86_64-apple-darwin|x86_64-unknown-linux-gnu|aarch64-unknown-linux-gnu) ;;
    *) echo "错误: 不支持的发布目标: $TARGET（Windows 请使用 WSL2）" >&2; exit 1 ;;
  esac
done

mkdir -p "$OUT/cli/releases"
OUT="$(cd "$OUT" && pwd)"
RELEASE_DIR="$OUT/cli/releases/v${VERSION}"
if [[ -e "$RELEASE_DIR" ]]; then
  echo "错误: 版本目录已存在，不覆盖已有产物: $RELEASE_DIR；重新构建请使用新的 --out 目录" >&2
  exit 1
fi
STAGING="$(mktemp -d "$OUT/cli/releases/.v${VERSION}.XXXXXX")"
trap 'rm -rf "$STAGING"' EXIT

echo "==> mindcode v${VERSION} (${TARGETS[*]})"
for TARGET in "${TARGETS[@]}"; do
  cargo build --release --locked -p mindcode-cli --target "$TARGET" \
    --target-dir "$ROOT/target" --manifest-path "$ROOT/Cargo.toml"
  BIN="$ROOT/target/$TARGET/release/mindcode"
  if [[ ! -x "$BIN" ]]; then
    echo "错误: 找不到可执行文件 $BIN" >&2
    exit 1
  fi
  tar czf "$STAGING/mindcode-v${VERSION}-${TARGET}.tar.gz" -C "$(dirname "$BIN")" mindcode
done
(cd "$STAGING" && shasum -a 256 mindcode-* > SHA256SUMS)
mv "$STAGING" "$RELEASE_DIR"
cp -f "$ROOT/public/cli/install.sh" "$OUT/cli/install.sh"
cp -f "$ROOT/public/cli/install.ps1" "$OUT/cli/install.ps1"
printf '%s\n' "$VERSION" > "$OUT/cli/VERSION"
printf '%s\n' "$VERSION" > "$ROOT/public/cli/VERSION"

ls -lh "$RELEASE_DIR"
echo "==> 发布顺序（这里只显示提示，不连接服务器）:"
echo "    1) 保存线上 VERSION 和安装脚本；在服务端 releases 下创建唯一临时目录。"
echo "    2) 上传 $RELEASE_DIR/ 内全部文件到临时目录，执行 sha256sum -c SHA256SUMS。"
echo "    3) 确认正式 v${VERSION} 目录不存在，再将临时目录原子重命名为 v${VERSION}。"
echo "    4) 通过公网指定 --version ${VERSION} 安装验收，并确认 mindcode --version。"
echo "    5) 按需更新兼容旧版本的安装脚本，最后在同一文件系统原子替换 VERSION 为 ${VERSION}。"
echo "    6) 验证不带版本参数的默认安装。回滚时原子恢复之前的 VERSION 和必要的安装脚本。"
