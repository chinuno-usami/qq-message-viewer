#!/usr/bin/env bash
# 从 Linux 交叉编译 qq-core / qq-cli 到 Windows (MSVC)
set -euo pipefail
cd "$(dirname "$0")/.."

TARGET="x86_64-pc-windows-msvc"

if ! rustup target list --installed | grep -qx "$TARGET"; then
  echo "缺少 Rust 目标 $TARGET，请先运行：rustup target add $TARGET" >&2
  exit 1
fi
if ! command -v cargo-xwin >/dev/null 2>&1; then
  echo "缺少 cargo-xwin，请先运行：cargo install cargo-xwin --locked" >&2
  exit 1
fi
if ! command -v clang-cl >/dev/null 2>&1 || ! command -v lld-link >/dev/null 2>&1; then
  echo "缺少 LLVM 工具（clang-cl / lld-link），请安装 clang + lld" >&2
  exit 1
fi

cargo xwin build --release -p qq-core -p qq-cli --target "$TARGET" "$@"

cat <<'MSG'
完成。Windows 产物通常位于：
  target/x86_64-pc-windows-msvc/release/qq-cli.exe
若后续接入 GPUI 视图层，release shader 可能还需要 Windows SDK 的 fxc.exe。
MSG
