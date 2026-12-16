#!/usr/bin/env bash
# 打包 Linux 便携版（需要先构建 release 产物）
set -euo pipefail
cd "$(dirname "$0")/.."

BIN="${1:-target/release/qq-viewer}"
OUT="${2:-dist}"
if [[ ! -x "$BIN" ]]; then
  echo "缺少构建产物 $BIN，请先运行: cargo build --release -p qq-ui --features gpui" >&2
  exit 1
fi

STAGE="$OUT/qq-viewer-linux-x64"
rm -rf "$STAGE"
mkdir -p "$STAGE"
cp "$BIN" "$STAGE/qq-viewer"
# qq-cli 默认取与 qq-viewer 同目录的产物（与自定义 BIN 保持一致），可用第 3 个参数覆盖
CLI_BIN="${3:-$(dirname "$BIN")/qq-cli}"
if [[ -x "$CLI_BIN" ]]; then
  cp "$CLI_BIN" "$STAGE/qq-cli"
fi
cp "packaging/使用说明.txt" "$STAGE/使用说明.txt"
[[ -f README.md ]] && cp README.md "$STAGE/README.md"
[[ -f docs/usage.md ]] && cp docs/usage.md "$STAGE/USAGE.md"
chmod +x "$STAGE/qq-viewer"
[[ -f "$STAGE/qq-cli" ]] && chmod +x "$STAGE/qq-cli"

tar -C "$OUT" -czf "$OUT/qq-viewer-linux-x64.tar.gz" qq-viewer-linux-x64
echo "打包完成: $OUT/qq-viewer-linux-x64.tar.gz"
echo "包含: $(ls -1 "$STAGE" | tr '\n' ' ')"
