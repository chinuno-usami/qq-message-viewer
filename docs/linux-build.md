# Linux 构建说明

`qq-core` / `qq-cli` 是纯 Rust 实现；桌面界面使用 GPUI（`gpui` 0.3 + `gpui-component` 1.x），
在 Linux 上通过 X11 后端运行，Windows 共用同一份 `crates/qq-ui/src/app.rs`。

## 依赖

Debian / Ubuntu：

```bash
sudo apt-get update
sudo apt-get install -y \
  build-essential pkg-config clang lld libclang-dev \
  libsqlite3-dev \
  libxkbcommon-dev libxkbcommon-x11-dev \
  libx11-dev libxcb1-dev libxcb-render0-dev libxcb-shm0-dev \
  libfontconfig1-dev libfreetype6-dev libwayland-dev libvulkan-dev
```

其中 `libxkbcommon-x11-dev` 是链接 GPUI 二进制时必需的系统库（仅安装运行时
`libxkbcommon-x11.so.0` 不够，链接器需要 `.so` 开发符号链接）。

桌面查看器启用 `gpui` 特性时会编译 `silk-codec` 以解码 QQ SILK 语音；其 `bindgen`
构建依赖 `libclang`，因此需要上面的 `clang` + `libclang-dev`（以及 C 编译器）。
如果 `libclang` 安装在非默认位置，可设置 `LIBCLANG_PATH=/path/to/libclang`。

## 构建与运行

```bash
# 核心/CLI 测试（不启用 GPUI，速度快）
cargo test --workspace

# 构建桌面查看器（release）
cargo build --release -p qq-ui --features gpui

# 运行
./target/release/qq-viewer
# 也可直接指定库/密钥/媒体目录
./target/release/qq-viewer --db /path/to/nt_msg.db --nt-data /path/to/nt_data
```

## 界面功能

- 文件选择或拖放打开加密 / 明文 `nt_msg.db`，加密库自动尝试 `--key` / `.ntqq_key`，失败弹出密钥输入框
- Windows 专属可选：DPAPI 记住密钥、登录 QQ 后只读扫描进程内存提取候选密钥并校验
- 会话筛选（全部/私聊/群聊/数据线、标题/QQ/UID 关键字）
- 虚拟化消息流、按日分隔、左右气泡、图片缩略图点击放大
- 时间跳转、本会话搜索、发送者筛选
- 本地 FTS5 搜索缓存：顶部“同步缓存”增量同步，“缓存搜索”检索并跳转会话与时间点
- 导出当前会话为 HTML / MHTML
- 关闭 QQ 写入冲突（热 WAL）与坏页会话的错误提示、损坏诊断徽标；热 WAL 可显式忽略后仅读主库快照

## 内存与链接提示

GPUI 桌面二进制的 debug 链接（尤其是 GNU ld）内存占用较高；如果本地内存有限，
可使用 `lld`/`gold`、减少并行任务，或直接在 CI 中完成 release 链接验证。
GitHub Actions 工作流见 `.github/workflows/ci.yml`（Linux + Windows 编译与测试），
发版打包见 `.github/workflows/release.yml` 与 `docs/packaging.md`。

## 打包

```bash
cargo build --release -p qq-cli
cargo build --release -p qq-ui --features gpui
bash scripts/package-linux.sh
# 生成 dist/qq-viewer-linux-x64.tar.gz
```
