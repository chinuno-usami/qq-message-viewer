# 使用说明

## 1. 打开数据库

1. 关闭 QQ，或复制 `nt_msg.db`（连同非空的 `-wal`/`-shm`）到工作目录。
2. 启动 `qq-viewer`：
   - 点击“打开数据库”或把 `.db` 文件拖入窗口；
   - 也可 `qq-viewer --db <path> [--key <key>|--key-file <.ntqq_key>] [--nt-data <nt_data>]`。
3. 加密库密钥获取顺序：
   - `--key` / `--key-file`；
   - 数据库同目录或当前目录 `.ntqq_key`；
   - Windows 已通过 DPAPI 保存的密钥；
   - 手动输入窗口（可读取 `.ntqq_key` 文件）。
4. 媒体目录可点击“媒体目录”选择 `nt_data`，也可拖入目录；找不到文件时显示占位。

## 2. 加密库密钥

`.ntqq_key` 通常是 32 位十六进制文本（解码为 16 字节原始密钥）。程序也兼容 64 位十六进制或普通文本密钥。

### Windows DPAPI 记住密钥

密钥输入窗口中勾选“记住密钥（DPAPI 加密保存）”。只在数据库成功打开后才调用
`CryptProtectData` 加密写入：

```
%LOCALAPPDATA%\qq-message-viewer\ntqq_key.dpapi
```

仅当前 Windows 用户可解密。取消勾选会删除该文件。Linux 不提供持久化（仅内存）。

### Windows 可选：从 QQ 进程内存提取

先登录 QQ，然后在密钥窗口点击“从 QQ 进程提取”（默认关闭，必须显式点击）：

- 以只读方式枚举 `QQ.exe` / `QQNT.exe`（优先加载了 `wrapper.node` 的进程），
  `OpenProcess(PROCESS_VM_READ | PROCESS_QUERY_INFORMATION)`
- `VirtualQueryEx` 枚举可读的私有/映射内存，`ReadProcessMemory` 分块读取
- 以内存中的 `\x09HMAC_SHA1` 锚点为基准，只检查锚点附近 16 字节对齐的候选窗口
  （原生客户端 raw key 紧邻锚点；必要时再检查密集锚点中心附近），并用当前库第 1 页
  SQLCipher HMAC 校验，只有确实能解密该库的候选才会被采用
- 不注入、不 hook、不修改 QQ 进程；需要与 QQ 同一用户权限
- 可能被杀软拦截或随 QQ 版本失效，失败会留在密钥窗口供手动输入

## 3. 界面操作

- 左侧：会话筛选（全部/私聊/群聊/数据线）+ 标题/QQ/UID 搜索框；点击会话加载最新 60 条
- 消息区：滚动虚拟列表；“加载更早/加载更新”按页扩展；图片点击放大，点击任意位置关闭
- 搜索栏：输入关键词与可选发送者 UID/QQ；“本会话搜索”直接查询当前库；
  “同步缓存”增量建立本地 FTS5 缓存（单次最多约 20 会话/5 万条，可多次点击继续）；
  “缓存搜索”全局检索，点击结果跳转会话与时间点
- 时间跳转：`YYYY-MM-DD HH:MM[:SS]` 或 Unix 秒
- 导出：HTML / MHTML（含已匹配的本地图片 base64 内嵌）

## 4. 故障与容错

- **热 WAL**：发现非空 `nt_msg.db-wal` 默认拒绝只读直开，因为当前只读解密 VFS 不处理
  WAL，直接打开会丢掉 WAL 中尚未 checkpoint 的最新事务；请关闭 QQ 让其 checkpoint，
  或复制 db + wal + shm 到可写副本恢复后读取。若只需查看主库旧快照，可在界面弹窗选择
  “忽略 WAL，仅读取主库”，或在 CLI 加 `--ignore-wal`（会缺少最新消息）。
- **坏页**：会话/分页读取遇到损坏页会跳过坏批并标记 `damaged`，界面显示损坏会话数与当前分页提示。
- **密钥错误**：区分未提供密钥、密钥错误、文件损坏；错误信息不包含密钥内容。
- **没有媒体**：媒体段降级为占位卡片，仍可查看文本与元数据。
