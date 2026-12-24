#!/usr/bin/env bash
# 构建 Linux (x64) 发布版并生成 dist/ 下的可执行文件与 tar.gz。
# 依赖：Rust 工具链（1.80+）、C 编译器与 pkg-config、ALSA 开发库（Debian/Ubuntu：sudo apt install build-essential pkg-config libasound2-dev）
#      运行时中文字体：Noto Sans CJK / 文泉驿等（界面会从系统字体目录自动加载）。
set -euo pipefail
cd "$(dirname "$0")/.."

VERSION="$(sed -n 's/^version = "\([0-9][0-9]*\.[0-9][0-9]*\.[0-9][0-9]*\)"$/\1/p' Cargo.toml | head -n1)"
if [ -z "$VERSION" ]; then
  echo "无法从 Cargo.toml 读取版本号" >&2
  exit 1
fi
echo "版本：$VERSION"

cargo build --release --locked --bin audio-sync

mkdir -p dist
NAME="audio-sync-v$VERSION-linux-x64"
cp target/release/audio-sync "dist/$NAME"
chmod +x "dist/$NAME"

STAGE="$(mktemp -d)"
cp "dist/$NAME" "$STAGE/audio-sync"
for doc in README.md CHANGELOG.md LICENSE LICENSE.zh-CN; do
  [ -f "$doc" ] && cp "$doc" "$STAGE/$doc"
done
tar -C "$STAGE" -czf "dist/$NAME.tar.gz" .
rm -rf "$STAGE"

echo "完成：dist/$NAME"
echo "      dist/$NAME.tar.gz"
