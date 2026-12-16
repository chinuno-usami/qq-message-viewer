# QQ 聊天记录查看器（nt_msg.db / QQNT）

基于 Rust + GPUI 的**只读** QQNT 聊天记录桌面查看器，可直接打开原始加密 `nt_msg.db`
（内置纯 Rust SQLCipher 4 页解密，无需 SQLCipher/OpenSSL）和已解密明文库，支持 Linux 与 Windows。

## 功能

- 文件选择/拖放打开加密库或明文库，自动尝试 `.ntqq_key`；失败弹出密钥窗口
- Windows 可选：DPAPI 加密记住密钥、登录 QQ 后只读扫描进程内存提取候选密钥并校验
- 会话列表（全部/私聊/群聊/数据线、标题/QQ/UID 筛选）与诊断徽标
- 虚拟化消息流（按日分隔、左右气泡、图片缩略图/放大、引用/转发/灰条/文件/语音/视频/表情/卡片占位）
- 时间跳转、本会话搜索、本地 FTS5 trigram 搜索缓存（增量同步/中断续传、全局缓存搜索）
- 当前会话导出 HTML / MHTML（内嵌图片）
- 只读保护：热 WAL 提示拒绝、坏页/坏消息降级容错

## 快速开始

```bash
# Linux 依赖与构建见 docs/linux-build.md
cargo build --release -p qq-ui --features gpui
./target/release/qq-viewer --db /path/to/nt_msg.db --nt-data /path/to/nt_data
```

Windows（MSVC Developer Command Prompt / PowerShell）：

```powershell
cargo build --release -p qq-ui --features gpui
.\target\release\qq-viewer.exe
```

便携包内附带 `使用说明.txt`，详细说明见 [docs/usage.md](docs/usage.md)。

## 命令行工具

```bash
cargo build --release -p qq-cli
./target/release/qq-cli --help
./target/release/qq-cli --db nt_msg.db validate-key
./target/release/qq-cli --db nt_msg.db list-sessions --json
```

## 测试与构建

```bash
cargo test --workspace
cargo check -p qq-ui --features gpui
```

Linux/Windows GitHub Actions CI 见 `.github/workflows/ci.yml`；发版打包见 `.github/workflows/release.yml`。
平台构建与打包细节见 [docs/linux-build.md](docs/linux-build.md)、
[docs/windows-build.md](docs/windows-build.md)、[docs/packaging.md](docs/packaging.md)。

> 构建桌面查看器（`--features gpui`）时，语音解码依赖 `silk-codec`，其构建脚本通过
> `bindgen` 调用 `libclang`。Linux 需要安装 `clang` 与 `libclang-dev`；Windows 需要安装
> LLVM（确保 `libclang.dll` 可被找到，必要时设置 `LIBCLANG_PATH` 指向其 `bin` 目录）。

## 安全与限制

- 不会联网、不会写回原数据库；搜索缓存写入数据库同目录 `viewer-cache.sqlite`
- 密钥仅保存在内存（Drop 清零）；Windows 勾选“记住密钥”时用 DPAPI 当前用户加密落盘
- Windows 内存提取为显式可选操作：只读 `OpenProcess`/`ReadProcessMemory`，不注入、不 hook
- 不处理旧版 `Msg3.0.db`；不承诺数据恢复或取证效力
