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
if [[ -x target/release/qq-cli ]]; then
  cp target/release/qq-cli "$STAGE/qq-cli"
fi
cp "packaging/使用说明.txt" "$STAGE/使用说明.txt"
[[ -f README.md ]] && cp README.md "$STAGE/README.md"
[[ -f docs/usage.md ]] && cp docs/usage.md "$STAGE/USAGE.md"
chmod +x "$STAGE/qq-viewer"
[[ -f "$STAGE/qq-cli" ]] && chmod +x "$STAGE/qq-cli"

tar -C "$OUT" -czf "$OUT/qq-viewer-linux-x64.tar.gz" qq-viewer-linux-x64
echo "打包完成: $OUT/qq-viewer-linux-x64.tar.gz"
echo "包含: $(ls -1 "$STAGE" | tr '\n' ' ')"
