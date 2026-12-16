# 便携打包与发布

## 本地打包

先构建 release 产物：

```bash
cargo build --release -p qq-cli --features bundled-sqlite
cargo build --release -p qq-ui --features gpui,bundled-sqlite
```

Linux 发布包应启用 `bundled-sqlite`：静态链接内置 SQLite（含 FTS5 trigram），
不依赖目标机 `libsqlite3`（系统 SQLite 需 >= 3.34 才支持搜索缓存）。Windows 始终使用内置 SQLite。

Linux：

```bash
bash scripts/package-linux.sh
# 输出 dist/qq-viewer-linux-x64.tar.gz
```

Windows（PowerShell）：

```powershell
pwsh scripts/package-windows.ps1
# 输出 dist\qq-viewer-windows-x64.zip
```

便携包目录包含：

- `qq-viewer` / `qq-viewer.exe`
- `qq-cli` / `qq-cli.exe`
- `使用说明.txt`
- `README.md`、`USAGE.md`

不包含任何密钥、数据库或样本数据。

## GitHub Actions

- `.github/workflows/ci.yml`：push / PR / 手动触发，Linux 与 Windows 运行
  `cargo test --workspace --locked`、release 构建并上传便携包 artifact。
- `.github/workflows/release.yml`：推送 `v*` tag 或手动触发，构建并打包两平台产物，
  若为 tag 则通过 GitHub Release 附加两个压缩包。

发版前建议检查：

```bash
cargo fmt --check
cargo test --workspace
cargo check -p qq-ui --features gpui
```
