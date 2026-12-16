# Windows 构建与 Linux 交叉编译说明

## 1. 依赖准备（Windows 本机）

1. 安装 Rust（MSVC toolchain）：`rustup default stable-msvc`
2. 安装 Visual Studio Build Tools（MSVC + Windows 10/11 SDK）
3. 本仓库 `qq-core` 在 `cfg(windows)` 下对 `rusqlite` 启用了 `bundled` 特性，
   由 `cc` 编译内置 SQLite，**不依赖系统 sqlite3 / pkg-config**。
4. 安装 LLVM（提供 `libclang.dll`）：桌面查看器的 SILK 语音解码依赖 `silk-codec`，
   其 `bindgen` 构建脚本需要 `libclang`。若不在默认 PATH，请设置 `LIBCLANG_PATH`
   指向 LLVM 的 `bin` 目录（例如 `C:\Program Files\LLVM\bin`）。
5. GPUI 视图接入后，release 构建需要 Windows SDK 中的 `fxc.exe` 编译 D3D11 shader；
   请使用带 Windows SDK 的 Developer Command Prompt 构建：

```powershell
cargo build --release -p qq-cli
cargo build --release -p qq-ui --features gpui
```

GPUI 视图层已接入：`crates/qq-ui/src/app.rs` 为 Linux/Windows 共用实现，
Windows 下使用同一命令构建桌面程序：

```powershell
cargo build --release -p qq-ui --features gpui
```

产物为 `target\release\qq-viewer.exe`（CLI 为 `qq-cli.exe`）。GitHub Actions 已配置
Windows CI 编译验证（`.github/workflows/ci.yml`）。

密钥保存与提取（仅 Windows）：

- 勾选“记住密钥”后使用 `CryptProtectData`（DPAPI，当前用户）加密保存到
  `%LOCALAPPDATA%\qq-message-viewer\ntqq_key.dpapi`；保存记录与数据库路径绑定，
  移动/重命名数据库后需重新输入；取消勾选并确认即删除。
- 登录 QQ 后可在密钥窗口显式点击“从 QQ 进程提取”：只读扫描 `QQ.exe` / `QQNT.exe`
  内存，以 `\x09HMAC_SHA1` 锚点定位其附近的 16 字节 raw key 候选，并用当前库第 1 页
  SQLCipher HMAC 校验；不注入、不 hook，失败会留在窗口供手动输入。
- 内存提取需要与 QQ 同一用户权限，可能被杀软拦截或随 QQ 版本失效。

## 2. 从 Linux 交叉编译到 Windows（MSVC）

可行，推荐使用 [`cargo-xwin`](https://github.com/rust-cross/cargo-xwin)：

```bash
# 1) 安装 Windows 目标
rustup target add x86_64-pc-windows-msvc

# 2) 安装 cargo-xwin（会自动下载 MSVC CRT / Windows SDK 头文件与库）
cargo install cargo-xwin --locked

# 3) Linux 上需要 LLVM 工具（clang-cl / lld-link / llvm-lib / llvm-rc）
#    Debian/Ubuntu 示例：sudo apt install clang lld llvm

# 4) 编译核心与 CLI
cargo xwin build --release -p qq-core -p qq-cli --target x86_64-pc-windows-msvc

# 或使用仓库脚本
./scripts/build-windows-cross.sh
```

说明：

- `cargo-xwin` 负责提供 MSVC 目标所需的 CRT/SDK；`rusqlite` 的 bundled SQLite 会通过
  `clang-cl` 交叉编译（`cc` crate 自动读取 target 环境）。
- 若 GPUI 布局/渲染依赖 Windows SDK 的 `fxc.exe`，Linux 上可用 Wine 运行 SDK 中的
  `fxc.exe`，或改在 Windows 机器/CI 上做最终 release 链接；纯 `cargo check` 与
  `qq-core`/`qq-cli` 不依赖 `fxc.exe`。
- Windows 便携打包可执行 `pwsh scripts/package-windows.ps1`，产物为
  `dist\qq-viewer-windows-x64.zip`（包含 `qq-viewer.exe`、`qq-cli.exe` 与 `使用说明.txt`）。
- 也可使用 `x86_64-pc-windows-gnu` + mingw-w64，但 GPUI/DirectX 与 MSVC ABI 兼容性
  不如 MSVC 路线，不作为推荐方案。
- 交叉编译产物为未签名 exe；首次运行可能触发 SmartScreen。发布打包见计划 M4。

## 3. 当前沙盒环境说明

当前开发环境（Linux）未安装 `x86_64-pc-windows-msvc` 标准库、`cargo-xwin`、
`lld-link` 与 `fxc.exe`，且本机 rustup 镜像缺少该 target，因此无法在此环境实际产出
Windows exe。已完成交叉编译准备：

- `qq-core` / `qq-ui` 的 SQLite 依赖按 target 区分：Linux 使用系统 sqlite3，Windows 使用 bundled；
- 其余核心依赖（aes/sha1/sha2/serde/纯 Rust 解密 VFS）均为纯 Rust；
- 提供 `scripts/build-windows-cross.sh`，在具备上述工具链的环境中可直接执行。
