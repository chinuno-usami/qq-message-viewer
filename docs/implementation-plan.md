# QQ 聊天记录查看器（nt_msg.db / QQNT）实现计划

> 目标平台：Windows 10/11（x64）
> 技术栈：Rust + GPUI（`gpui` / `gpui-component`）
> 状态：v2.2 计划稿（数据源由旧版 `Msg3.0.db` 切换为 QQNT `nt_msg.db`，并内置数据库解密）；M0 样本勘察已完成，字段/解密/媒体结论见 `docs/schema-notes.md`
>
> **当前实现进度**：`qq-core` 已实现 M1 全部能力（纯 Rust SQLCipher4 页解密 + 1024 偏移只读 VFS、明文/加密统一只读访问、Protobuf wire/消息体解析、会话标题/方向、keyset 分页与坏页容错、媒体定位、统计/搜索/时间跳转、HTML/MHTML 导出、热 WAL 默认拒绝保护（可显式忽略 WAL 仅读主库））；`qq-cli` 提供 `list-sessions` / `dump-session` / `stats` / `validate-key` / `search` / `segment-types` / `export-html` 等；`qq-ui` 在 `UiState` 状态层之上已实现 Linux/Windows 共用 GPUI 桌面界面（`crates/qq-ui/src/app.rs`：文件选择/拖放打开加密或明文库、密钥弹窗、会话列表与筛选、虚拟化消息流、图片缩略图/放大、时间跳转、本会话搜索、搜索缓存同步与检索、HTML/MHTML 导出、后台线程加载）；已实现本地 FTS5 trigram 搜索缓存（增量/中断续传 + CLI `build-search-cache` / `search-cache`）；Windows 已实现 DPAPI 密钥保存（`qq-core/src/key_store.rs`）与可选 QQ 进程内存只读密钥提取（`qq-core/src/memory_key.rs`，32 位 hex ASCII/UTF-16LE 扫描 + 第 1 页 HMAC 校验）；已添加便携打包脚本、Linux/Windows GitHub Actions CI 与 tag 发布工作流（`.github/workflows/ci.yml`、`.github/workflows/release.yml`，说明见 `docs/linux-build.md` / `docs/windows-build.md` / `docs/packaging.md`）。剩余：在 GitHub Actions 上实机编译验证（本机当前无 GitHub remote/登录）与 Windows 实机 UI 手工验证。

---

## 0. 变更说明（v1 → v2）

原计划解析旧版 PCQQ `Msg3.0.db`（加密 SQLite + 自研 TLV 消息体）。因旧版 QQ 无法登录解密，改为使用 QQNT 导入后的 `nt_msg.db`。核心变化：

| 维度 | v1（Msg3.0.db） | v2（nt_msg.db） |
|---|---|---|
| 数据库加密 | SQLCipher 变体（旧 QQ 方案） | **SQLCipher 4**，文件前有 **1024 字节自定义头** |
| 消息表 | 动态发现含 `MsgContent` 列的表（私有命名） | 固定表：`c2c_msg_table` / `group_msg_table`（可能还有 `dataline_msg_table`），列名是数字字段号（如 `"40001"`） |
| 消息体格式 | 自研 TLV（u8 + u16 + payload） | **Protobuf**：`40800` 列 → `MsgBody.content` repeated `MsgContent` |
| 文本编码 | UTF-16LE | **UTF-8**（`45101`） |
| 会话/发送者/时间 | 需按样本推断 | 已逆向确定：私聊 `40021` 对端 UID、群聊 `40027` 群号、`40020` 发送者 UID、`40033` 发送者 QQ、`40050` 时间等（`40013` 不可靠，不能判断方向） |
| 会话标题/群名/备注 | 无额外来源 | 需辅以 `profile_info.db`（好友/备注）、`group_info.db`（群名/成员） |
| 媒体定位 | 旧目录 `Image` / `Audio` / `Video` | NTQQ 目录 `nt_qq\nt_data\...`（`Pic` / `Emoji` / `Ptt` / `File` 等），按 MD5 / 文件名 / 本地缓存路径匹配 |
| 搜索 | 流式解码过滤 | 可自建本地缓存索引（FTS5），或复用 `nt_msg_export.db` 的 `text` 列 |
| 表情/元素类型 | TLV type 1/2/3/6/7/18/26 | Protobuf `45002` 内容类型 1–21+（文本/图片/文件/语音/视频/表情/引用/灰条/红包/Ark/商城表情/转发/通话…） |

保持不变：只读查看、不改原库、Windows + GPUI 界面、虚拟化列表、后台加载、容错降级、修复另存。

> **v2.1 追加**：查看器内置解密能力，支持**直接打开原始 `nt_msg.db`**（1024 字节头 + SQLCipher 4）：手动输入密钥（默认可保存），或可选从运行中的 NTQQ 进程内存提取密钥（默认关闭）。外部工具解密明文库的方式仍保留为兼容路径。

> **M0 样本现状（v2.2）**：当前 `nt_msg.db` 为 4.5 GiB，可读出私聊 89,135 条（96 个会话）、群聊 11,061,703 条（109 个会话）、数据线 1 条；时间跨度约 2017-12 至 2026-12。`profile_info` / `group_info` / `files_in_chat` / `rich_media` 均可用同一密钥解密；`nt_data` 已补充 Pic/File/Video/Ptt/Emoji（部分目录仅拷了一部分月份）。库中存在 **1 个全零坏页**（第 262,144 页），会导致整表扫描/受影响单群读取报 `database disk image is malformed`，查看器必须按会话查询并做坏页容错。

---

## 1. 目标与范围

### 1.1 目标

实现一个**只读**桌面查看器，可直接打开 QQNT 的原始加密 `nt_msg.db`（自动处理 1024 字节头与 SQLCipher 4 解密），也兼容已解密明文库；可附带 `profile_info.db`、`group_info.db`，以聊天软件形态浏览历史记录。

### 1.2 范围内

- 数据源：原始加密 `nt_msg.db`（默认，查看器内解密）或已解密明文 `nt_msg_plain.db`（兼容/调试）+ 可选的 `profile_info` / `group_info`（同密钥解密）
- 会话：C2C 私聊、群聊（`c2c_msg_table` / `group_msg_table`，按样本兼容 `dataline_msg_table`）
- 消息元素：文本、图片、QQ 表情、商城表情、语音、视频、文件、引用回复、转发、系统灰条、红包/Ark（降级卡片）、通话记录、未知字段占位
- 功能：会话列表、消息流（左右气泡）、时间跳转、关键词搜索、按发送者筛选、可选导出 HTML/MHTML
- 附件：根据消息字段匹配本地 `nt_data` 目录（图片/表情/语音/视频/文件）

### 1.3 非目标（明确不做）

- ❌ 不修改/不写回数据库、不做批量导出明文库（按需直接经 SQLCipher 只读查询）
- ❌ 默认不自动提取 key；可选的内存扫描功能不注入、不 hook 进程，且默认关闭
- ❌ 不读取旧版 `Msg3.0.db` / `Msg2.0.db` / `Msg3.0index.db`
- ❌ 不处理 `.qqxlog` 日志
- ❌ 不写回数据库、不联网、不承诺数据完整性与取证效力
- ❌ 不负责修复 QQNT 导入丢记录的问题（上游限制）
- ❌ 不做消息发送、编辑、删除

---

## 2. 前置条件与数据准备

### 2.1 输入方式

| 方式 | 文件 | 说明 |
|---|---|---|
| A（默认） | **原始加密 `nt_msg.db`** | 直接从 QQ 目录拷贝；查看器处理 1024 字节自定义头 + SQLCipher 4 解密 |
| B（兼容） | `nt_msg_plain.db`（明文） | 外部工具（`nt_msg_db_util/1.decrypt.py`）导出的明文库，用普通 SQLite 打开 |
| 可选 | `profile_info.db` / `group_info.db` | 好友备注、群名/群成员；原始库与主库同 key（同样剥 1024 头） |
| 可选 | `nt_qq\nt_data\...` 目录 | 本地图片/表情/语音/视频/文件，找不到则占位 |

> 打开前仍需**备份原始库**；若 QQ 正在运行，建议操作副本（避免读取到写入中的页/锁）。

### 2.2 内置解密（SQLCipher 4）

1. **密钥**：样本 `.ntqq_key` 为 32 位十六进制文本，**hex 解码后是 16 字节原始密钥**，作为 SQLCipher passphrase（不是 32 字节 ASCII 字符串；实测按 32 ASCII 字符做 PBKDF2 会失败）。查看器输入应兼容“32 位 hex → 16 字节”和“16 字节原始字符串”两种形式。来源二选一：
   - **手动输入（默认）**：首次打开弹窗输入，用 `SELECT count(*) FROM sqlite_master` 校验；可选用 Windows DPAPI（`CryptProtectData`）加密后存本地配置；内存中使用 `zeroize` 清零，绝不写日志/明文配置。
   - **自动提取（可选，默认关闭）**：按 `qq-win-db-key` 思路对已登录的 NTQQ 进程做只读内存扫描（不注入、不 hook）；需要同用户权限，可能被杀软拦截、随 QQ 版本失效，失败自动回退手动输入。
2. **1024 字节自定义头**：不复制整库。优先通过**自定义只读 SQLite VFS** 把文件偏移 +1024 映射给 SQLCipher（`xRead` 偏移转发、`xFileSize` 减 1024、只读/无锁）；实现复杂时可回退“流式剥离头生成临时副本”路径。
3. **SQLCipher 参数**（顺序严格，来自 `nt_msg_db_util`）：
   ```sql
   PRAGMA cipher_page_size = 4096;   -- 必须在 key 之前
   PRAGMA key = '...';
   PRAGMA kdf_iter = 4000;
   PRAGMA cipher_hmac_algorithm = HMAC_SHA1;
   PRAGMA cipher_kdf_algorithm = PBKDF2_HMAC_SHA512;
   ```
   - Rust 侧使用 `rusqlite` 的 `bundled-sqlcipher`（必要时 `bundled-sqlcipher-vendored-openssl`）特性，内置 SQLCipher。注意 16 字节原始二进制 passphrase 不能直接安全地拼进 SQL 文本：优先调用 `sqlite3_key(db, ptr, 16)`；或在应用侧按已验证公式算出 32 字节加密密钥后，用 SQLCipher 的 `x'<key32hex><salt16hex>'` 形式传入（跳过 PBKDF2，保留 HMAC KDF）。
   - 已验证的派生公式：`enc_key = PBKDF2-HMAC-SHA512(key16, salt16, 4000, 32)`，`hmac_key = PBKDF2-HMAC-SHA512(enc_key, salt16^0x3a, 2, 32)`；页格式为 4096 字节页、reserve 48 字节（IV 16 + HMAC-SHA1 20 + 12 填充），第 1 页前 16 字节是 salt，详见 `docs/schema-notes.md` §1。
4. **打开方式**：`SQLITE_OPEN_READ_ONLY`；不创建 `-journal`/`-wal`，不写原库。
5. **错误分类**：密钥错误（SQLCipher 校验失败）、文件不是 NTQQ 库（缺 1024 头/版本不符）、页面损坏（可读部分继续）、被占用（提示关闭 QQ 或复制副本）分别给出明确 UI 提示。

### 2.3 外部工具解密（兼容路径）

仍支持 `QQBackup/qq-win-db-key` + `QQBackup/nt_msg_db_util` 生成的明文库；要点同上（key、1024 头、PRAGMA 顺序、逐表容错导出）。

### 2.4 解密后自检

- **内置解密**：SQLCipher 打开成功且 `SELECT count(*) FROM sqlite_master` 返回正常，关键表 `c2c_msg_table` / `group_msg_table` 存在
- **明文库**：`sqlite3 nt_msg_plain.db "select count(*) from c2c_msg_table;"` 可执行；前 16 字节为 `SQLite format 3\0`，无 1024 字节头
- **不要**在当前样本上做整表 `PRAGMA quick_check;` 或 `SELECT count(*) FROM group_msg_table;`（会因 1 个坏页报 `database disk image is malformed`）；启动自检只查 `sqlite_master` 与关键表存在性，并做单会话抽样。

> 数据现状：当前样本共约 1115 万条消息（私聊 89,135 + 群聊 11,061,703 + 数据线 1），已足以直接做真实规模性能/容错验证；样本本身有 1 个全零坏页，详见 `docs/schema-notes.md` §7。

### 2.5 伴随文件处理

| 文件 | 作用 | 查看器是否需要 |
|---|---|---|
| `nt_msg.db-wal` | SQLite WAL 预写日志；QQ 运行中/未正常退出时，最新已提交事务可能只存在于此 | **需要**：存在且非空时必须与主库一起读取/拷贝 |
| `nt_msg.db-shm` | WAL 共享内存索引，可由 `-wal` 重建 | 拷贝快照时建议一起带；缺失时需可写副本重建 |
| `nt_msg.db-first.material` / `nt_msg.db-last.material` | QQ NT 私有辅助文件，无公开文档；与 SQLite 解密/读取无关（推测为 QQ 自用的首尾校验/修复材料） | **不需要**，但建议随原目录备份 |

实现要求：
- 只读打开主库时若发现同名非空 `-wal`，不得直接 `immutable=1`（会忽略 WAL 丢最新数据）；应提示关闭 QQ，或自动做**快照**：把 `db + wal + shm` 复制到缓存目录，在副本上允许 SQLite 完成 WAL 恢复/checkpoint 后读取。
- 偏移 VFS 只对主库文件加 1024 偏移；`-wal` / `-shm` 由 SQLCipher 正常读写，不能加偏移。
- 原库目录中的 `.material`、FTS 库（`*_fts.db`）等不需要读取。

---

## 3. 数据层设计

### 3.1 数据库组成

```
nt_msg.db（原始加密，查看器内解密）
├── c2c_msg_table        私聊消息（每行一条；列名为数字字段号）
├── group_msg_table      群聊消息
├── dataline_msg_table   数据线/特殊会话
├── recent_contact_v3_table  最近会话（71 行，仅覆盖当前最近会话）
└── nt_uid_mapping_table / kv 表等（MVP 不依赖）
profile_info.db          好友资料/备注（同 key 解密；profile_info_v6 / v2 / buddy_list）
group_info.db            群资料/成员（同 key 解密；group_list / group_detail_info_ver1 / group_member3）
files_in_chat.db         文件消息元数据索引（36,914 行，可选增强）
rich_media.db            媒体缓存元数据（MVP 可不读）
```

### 3.2 消息表关键列（已由 M0 样本验证，详见 `docs/schema-notes.md` §3）

| 列 | 含义 | 备注 |
|---|---|---|
| `40001` | 消息唯一 ID（主键） | 64 位整数 |
| `40003` | 会话内消息序号 | 会话内递增，配合 `(40027,40003)` 索引按序分页 |
| `40010` | chatType | 私聊 `1`、群聊 `2`、数据线/其他 `8` 等 |
| `40011` | 外层消息粗分类 | 2=普通、3=文件、5=戳一戳/灰条、6=语音、7=视频、8=XML、9=引用、11=转发、17=商城表情、19=通话；**渲染以 40800 内 45002 为准** |
| `40012` | subMsgType/格式 | 视消息类型而定 |
| `40013` | 状态/方向类字段，**不可靠** | 私聊常见 0/1/2/3/4/5，群聊样本大量异常值（如 `361020124`）；**不要用于方向判断** |
| `40020` | 发送者 UID（`u_...`） | 系统消息/部分戳一戳可能为空 |
| `40021` | 对端标识：私聊=对方 UID；群聊=群号字符串 | 私聊会话稳定键 |
| `40027` | 会话键：群聊=群号整数；私聊=本地 chatId 整数 | 私聊的 `40021↔40027` 一一对应；查询用 `40027` 走索引，跨库识别用 `40021` |
| `40030` | 对端 QQ / 群号整数 | c2c=对方 QQ，group=群号 |
| `40033` | 发送者 QQ 号（UIN） | 与 `40020` 对应，可能为空/0 |
| `40050` | 消息时间（Unix 秒） | 排序/时间显示 |
| `40058` | 本地日期桶（UTC+8 当日 0 点 Unix 秒） | 时间跳转/按日分组 |
| `40090` | 群名片（群聊发送者） | 可空 |
| `40093` | 发送者昵称/备注 | 可空，空则查 aux 库或显示 QQ 号 |
| `40800` | 消息体 Protobuf BLOB | **核心字段**，见 §3.3 |
| `40600` | 扩展/系统 protobuf | `40011=1` 且 `40800` 为空的行通常只有极小 40600 |
| `40850` / `40851` / `40900` / `40601` / `40801` | 扩展/Reaction 等 | MVP 可先忽略 |

- 所有数字列名在 SQL 中需加引号或方括号：`SELECT [40001],[40050],[40800] FROM c2c_msg_table`。
- **方向判断**：发送者是本机 ⇔ `40020 == self_uid`（或 `40033 == self_uin`），与本机 UID/UIN 比较；**不要用 `40013`**。`self_uid` 可从配置/aux 推断，样本启发式：私聊表中出现于最多不同对端会话的发送者 UID 即本机 UID。
- **会话键**：私聊用 `40021` 标识对端（查询时用对应的 `40027` 走索引）；群聊用 `40027`（群号）。

### 3.3 消息体 Protobuf（`40800`，M0 实测修订）

`[40800]` 列是 protobuf 流，顶层是 **repeated field 40800**（wire type 2），每个元素是一个嵌套 `MsgContent`；一条消息可包含多个元素（引用块+正文、文本+图片等），必须按顺序全部保留：

```protobuf
message MsgBody {
  repeated MsgContent content = 40800; // 可多段（图文混排等），按出现顺序保留
}
```

`MsgContent` 通用字段：

| 字段 | 类型 | 含义 |
|---|---|---|
| `45001` | int64 | 段级 ID（≠ 主表 `40001`） |
| `45002` | int32 | 内容类型（见下表） |
| `45003` | int32 | 媒体/系统子类型 |

`45002` 内容类型（M0 样本实测）：

| 值 | 类型 | 已验证关键字段 |
|---|---|---|
| 1 | 文本 | `45101` UTF-8 正文；`45102` @类型/标记；`45103` @目标 UIN；`45105` @目标 UID |
| 2 | 图片 | `45402` 文件名、`45405` 大小、`45406` MD5、`45411/45412` 宽高、`45503/45504` 资源 ID / 下载令牌（非 MD5，旧数据图片段仅在 45503 存合法 MD5 时兼容兜底）、`45802~45804` CDN URL、`45812` 本地缓存路径 |
| 3 | 文件 | `45402/45403` 文件名、`45405` 大小、`45406` MD5、`45419` 扩展名、`45503` 资源 ID / fileToken（非 MD5） |
| 4 | 语音（Ptt） | `45402` 文件名（`.amr`）、`45406` MD5、`45419` 扩展名、`45503` 资源 ID / 下载令牌（非 MD5）、`45907/45909/45925` 语音扩展 |
| 5 | 视频 | `45402` 文件名（`.mp4`）、`45405` 大小、`45406` MD5、`45410` 类型、`45413/45414` 宽高、`45415` 时长、`45503` 资源 ID / 下载令牌（非 MD5）、`45862` 封面/资源 MD5 |
| 6 | QQ 表情 | `47601` 表情 ID（整数）、`47602` 外显文本（部分版本） |
| 7 | 引用回复块 | `47401` 被引用消息 ID、`47402` 被引用序号、`47404` 被引用时间、`47413` 摘要/编辑文本、`47421` 被引用发送者昵称、`47422` 被引用消息 ID、`47423` repeated 嵌套 `MsgContent`（被引用内容） |
| 8 | 戳一戳/灰条 | `48210` repeated `{1005:uid,1006:昵称}`、`48211/48212/48213` 动作、`48214` XML、`48215/48216`、`48271` JSON 摘要、`48542` 时间戳 |
| 9 | 红包 | 样本近期未观察到，保留旧假设并兼容未知字段 |
| 10 | 合并转发/聊天记录卡片 | `47901` JSON（`com.tencent.multimsg`）、`47902` 资源 ID、`47904` UUID |
| 11 | 商城表情/大表情 | `80810` 表情包 ID、`80824` 资源 ID、`80900` 表情名称（如 `[棒]`）、`80903` 摘要、`80909/80910` 宽高 |
| 14 | 富文本/卡片（AI 回复类） | `48701` 正文文本、`48702/48703/48704` 扩展 |
| 16 | 旧协议 XML / Ark 卡片 | `48601` 资源 ID、`48602` XML（含 `brief`、`action="viewMultiMsg"` 等）、`48603` 文件名/UUID |
| 21 | 语音/视频通话记录 | `48151` 通话类型、`48152` 时长、`48153/48157` 摘要文本、`48154/48156` 扩展 |
| 其他 | 未知 | 保留原始 bytes 与字段号，占位显示 |

解析策略：

- **不能强依赖 proto 生成的严格 schema**：未知字段、多态、不同 NT 版本的字段增减必须容忍；注意旧稿中回复字段写作 477xx，当前样本实测为 **474xx / 47423**，解析器应同时保留未知字段。
- 建议实现「wire 级解析器」：先读 `(field_number, wire_type)` 通用结构，对已知字段做类型化解析，未知字段原样保留；遇到 group wire type 3/4、截断、畸形长度必须跳过且不 panic。
- repeated `MsgContent` 必须按顺序保留为多段；`45101` 文本是 UTF-8；引用块 `47423` 内也可递归解析出嵌套 `MsgContent`。
- 单条 `40800` 解析失败 → 该条显示 `[消息内容损坏 #msg_id]`，不影响其他消息；`40011=1` 且 `40800` 为空的行显示占位/跳过。
- 样本分布（c2c 全量 89,135 行）：文本元素 63,104、图片 27,858、引用 4,516、戳一戳/灰条 1,357、商城表情 1,230、QQ 表情 624、转发 503、文件 165、语音 159、富文本 151、XML 81、视频 58；详见 `docs/schema-notes.md` §4.3。

### 3.4 附件定位（NTQQ 存储布局，M0 实测）

NTQQ 数据目录通常为 `<QQ个人文件夹>\nt_qq\nt_data\...`，样本实测：

- 图片：`Pic\<YYYY-MM>\Ori\<md5>.<ext>`（另有 `Thumb` / `ThumbTemp` / `OriTemp`）
- 语音：`Ptt\<YYYY-MM>\Ori\<md5>.amr`（另有 `OriTemp`）；已实测 `45406` MD5 与文件名一致
- 视频：`Video\<YYYY-MM>\Ori\<md5>.mp4`（当前样本仅拷贝 2026-12）
- 表情：`Emoji\BaseEmojiSyastems`、`Emoji\emoji-recv\<YYYY-MM>\Ori`、`Emoji\emoji-related`、`Emoji\marketface\<packId>\<md5>[_thu.png]`、`Emoji\personal_emoji\Ori`
- 文件缩略图：`File\Thumb`；文件本体/元数据可查 `files_in_chat.db`

匹配优先级：
1. 消息字段里的本地缓存路径（如 `45812`、`45403`）直接存在 → 用（注意 Windows 盘符路径映射到用户选择的 `nt_data` 目录）
2. 按 MD5（`45406` / `45862` / 嵌套字段）或文件名（`45402`）在 `nt_data` 下索引查找（**统一小写归一**，样本存在大小写不一致）；启动时后台建一次 media index 并缓存
3. CDN URL（`45802~45804`）仅作展示，不联网下载
4. 找不到 → 占位卡片显示类型 + 文件信息（文件名/大小/MD5）

> 当前用户拷贝的媒体是部分数据（Pic/Video 仅 2026-12，Emoji/emoji-recv 仅部分，File 只有缩略图等）；旧消息媒体缺失是正常现象，UI 必须优雅占位。

### 3.5 内部数据模型

```rust
struct Session {
    id: SessionId,          // 私聊=40021（查询映射到 40027）；群聊=40027（群号）
    kind: SessionKind,      // C2c / Group / Channel / Official / Unknown
    peer_id: String,        // 对方 QQ / 群号
    title: String,          // 备注/群名/昵称（来自 aux 库或 40093）
    last_msg_time: i64,
    msg_count: u64,
}

struct Message {
    msg_id: i64,            // 40001
    session: SessionId,
    time: i64,              // 40050
    date_bucket: i64,       // 40058
    sender_uid: String,     // 40020
    sender_qq: String,      // 40033
    sender_name: String,    // 40093 / aux 库
    is_self: bool,          // 40020 == self_uid（或 40033 == self_uin）
    msg_type: i64,          // 40011
    segments: Vec<Segment>, // 40800 → MsgContent[]
}

enum Segment {
    Text(String),
    Image { md5: Vec<u8>, file_name: String, local_path: Option<String>, width: u32, height: u32 },
    Face { id: i64, text: String },
    MarketFace { /* ... */ },
    Voice { md5: Vec<u8>, file_name: String, duration: u32 },
    Video { md5: Vec<u8>, cover: Option<String>, duration: u32, width: u32, height: u32 },
    File { name: String, size: u64, md5: Vec<u8>, local_path: Option<String> },
    Reply { target_time: i64, summary: String, inner: Box<Segment> },
    GrayTip(String),
    RedBag { /* ... */ },
    Ark(String),
    LiveRecord { call_type: i32, duration_ms: i64, summary: String },
    Unknown { content_type: i32, raw_len: usize },
}
```

### 3.6 查询、搜索与性能

- `rusqlite`（`bundled-sqlcipher`）只读打开：原始库经 1024 头偏移只读 VFS + SQLCipher PRAGMA；明文库走普通只读 + `immutable=1`。SQLCipher 页解密开销对浏览影响很小。
- 首次打开构建会话索引（内存 + 可选本地缓存 `viewer-cache.sqlite`）：
  - 私聊按 `40021` 识别对端、映射到 `40027` 走索引；群聊直接用 `40027`；标题从 aux 库或 `recent_contact_v3_table` / `40093` 取
  - **禁止**启动时全表 `count(*)` / `PRAGMA quick_check` 消息大表：样本 `group_msg_table` 有 1106 万行且有 1 个全零坏页，整表扫描会报错；会话统计按会话/索引分段，坏会话降级跳过
  - 群聊查询用 `WHERE [40027]=? ORDER BY [40003]`（索引 `(40027,40003)`）；私聊用 `WHERE [40027]=? ORDER BY [40050]`（索引 `(40027,40050)`）
- 分页：按 `(40003, rowid)` / `(40050, rowid)` keyset 分页（避免大 OFFSET）；遇到 `SQLITE_CORRUPT` 按更小的 rowid 区间重试并跳过坏批，后台线程拉取 → UI 线程渲染
- 搜索：
  - `nt_msg_plain.db` 中正文是 Protobuf，不能直接 SQL `LIKE` 搜文本；改用后台解码或本地缓存索引表（存 `msg_id`, `session`, `text` + FTS5），首次打开后台构建，保留进度提示
  - 如果用户同时提供 `nt_msg_db_util` 生成的 `nt_msg_export.db`（已含 `text` 列与 FTS5），可直接复用（可选增强）
- 所有 DB 操作在后台线程；只读连接可多线程/分连接；注意 SQLite 单连接串行化
- 性能预期：当前样本群聊 11,061,703 行、单群最高约 152 万行，已可直接做真实规模测试；需关注首屏耗时、滚动流畅度与内存上限（虚拟列表只保留可视区消息）

### 3.7 参考实现

- `QQBackup/nt_msg_db_util`：解密脚本、字段文档（`db_docs/`）、protobuf 解析器、`nt_msg_export.db` 导出
- `QQDecrypt` 文档站：`database/db_file_analysis/nt_msg/*`、`group_info`、`profile_info`
- `WeQ` 文档（weq-devs.github.io）：`nt_msg` 行布局、`elements/*` 字段详解、辅助库说明
- `shuakami/qq-chat-exporter`、`Mythologyli/qq-nt-db` 等：NT 解密/导出先例

---

## 4. 界面设计（GPUI）

沿用 v1 布局：

```
┌─────────────────────────────────────────────────────┐
│ 顶栏：当前 db 路径 / 搜索框 / 时间跳转 / 设置        │
├──────────────┬──────────────────────────────────────┤
│ 会话列表     │ 消息流（虚拟列表，左右气泡）         │
│ - 头像       │  时间分隔条                          │
│ - 会话名     │  发送者昵称 + 消息段                 │
│ - 最后时间   │  文本/图片/表情/语音/视频/文件占位   │
│ - 最后预览   │  引用回复/灰条/系统消息              │
└──────────────┴──────────────────────────────────────┘
```

新增/调整点（相比 v1）：

- 群聊消息显示群昵称（`group_member3.64003`）优先于 QQ 昵称/`40093`
- 支持引用回复块（引用摘要 + 嵌套内容）、文件卡片、通话记录、灰条、红包/Ark 降级卡片
- 多段消息按 `MsgContent` 顺序渲染（图文混排）
- 会话列表标题优先：好友备注（`buddy_list`/`profile_info_v6`）→ 群名（`group_detail_info_ver1`）→ 昵称 → QQ 号/群号
- 搜索框/IME、DPI、虚拟列表、懒加载图片等注意事项与 v1 相同
- 顶部可显示数据诊断徽标：总消息数、时间范围、坏行/未知段数量（方便定位导入不全问题）

---

## 5. 里程碑

### M0：样本勘察（1–2 天）

- [x] 解密出 `nt_msg_plain.db`（以及 `profile_info` / `group_info` / `files_in_chat` / `rich_media` 明文副本，仅用于本地勘察）
- [x] 验证内置解密路线：纯 Rust SQLCipher4 页解密 + 1024 头偏移只读 VFS 直接打开原始 `nt_msg.db`，确认参数与 key 校验（已由样本与合成加密库测试验证）
- [x] 导出表清单、每表列名/行数/时间范围、`40010/40011/45002` 分布
- [x] 抽取 `40800` 样本，验证字段号与解析器假设（文本/图片/表情/引用/系统等）
- [x] 确认 `nt_data` 实际目录与图片/语音匹配方式（已验证 Ptt MD5 精确匹配、Pic 本地路径匹配、Emoji 结构）
- [x] 输出 `docs/schema-notes.md`（含坏页/容错结论）

**验收**：能明确说出会话分组键、方向判断、标题来源、各类媒体定位路径。

### M1：`qq-core` 解析库 + CLI（3–4 天）

- [x] Cargo workspace：`qq-core`、`qq-cli`、`qq-ui`
- [x] SQLite 只读访问层 + 表/列探测
- [x] 内置解密层：SQLCipher 打开、1024 头偏移 VFS（回退：剥离头临时副本）、密钥校验（32 位 hex → 16 字节原始 passphrase / `sqlite3_key` 或 raw key+salt）与错误分类、aux 库同 key 打开
- [x] 通用 Protobuf wire 解析器（含未知字段保留）+ `40800` `MsgBody/MsgContent` 解析
- [x] 会话索引、keyset 分页、方向/发送者/标题解析（含 aux 库）
- [x] 媒体索引与定位
- [x] `qq-cli`：`list-sessions` / `dump-session` / `stats`（另含 `validate-key`/`search`/`segment-types`/`export-html`）

**验收**：CLI 正确输出会话与各类消息段，畸形/未知数据不 panic。

### M2：GPUI 最小可用界面（3–4 天）

- [ ] gpui Windows 工程跑通（MSVC + D3D11；release 需 `fxc.exe`；已配置 CI 编译验证）
- [x] 打开原始加密库/明文库（文件选择/拖放）+ 首次密钥输入弹窗（校验、诊断提示）+ Windows DPAPI 加密记住密钥
- [x] 可选：从运行中的 NTQQ 进程内存提取 key（默认关闭，用户显式点击；只读扫描 + 候选 HMAC 校验，失败回退手动）
- [x] 会话列表 + 消息流虚拟化 + 后台加载（Linux GPUI 视图已实现）
- [x] 文本/图片/表情/占位渲染

**验收**：会话切换流畅，中文显示正常。

### M3：富媒体与检索（3–4 天）

- [x] 图片缩略图/放大、表情映射、文件/语音/视频占位（播放可选；表情以占位展示）
- [x] 引用/转发/系统消息/多段消息渲染
- [x] 本地搜索缓存索引（FTS5 trigram，支持增量同步与中断续传；CLI `build-search-cache`/`search-cache` 与 GPUI 顶部同步/缓存搜索已接入）
- [x] 时间跳转、发送者筛选、可选导出 HTML/MHTML（核心/CLI/GPUI 均已接入）

**验收**：真实样本中媒体正确匹配；搜索可用；坏消息降级显示。

### M4：打磨与发布（2–3 天）

- [x] 主题、DPI/多显示器、IME（显式配色 + GPUI/gpui-component 原生 IME/DPI；需 Windows 实机手工复核）
- [x] 大库性能（真实 4.5 GiB 样本验证分页/容错/媒体匹配；虚拟列表只保留可视区；后台线程加载）
- [x] 便携打包 + 使用说明（`scripts/package-linux.sh` / `scripts/package-windows.ps1`、`packaging/使用说明.txt`、`docs/usage.md`、`docs/packaging.md`）
- [x] 复查：只读、不联网、不改原库（`OpenFlags::SQLITE_OPEN_READ_ONLY` + `immutable=1` / 只读解密 VFS；无网络依赖）

---

## 6. 技术选型

| 用途 | 选择 | 说明 |
|---|---|---|
| UI | `gpui` 0.3.x + `gpui-component` 1.x | 锁版本，封装隔离层 |
| SQLite | `rusqlite`（`bundled-sqlcipher` / `bundled-sqlcipher-vendored-openssl`） | 原始库直接 SQLCipher 只读打开；需验证 MSVC 下 OpenSSL 构建耗时 |
| Protobuf | 手写 wire 解析器（或 `prost` + wire fallback） | 需要容忍未知字段/多态 |
| 图片 | `image` + `gif` | 懒加载 + 缩略图缓存 |
| 时间 | `chrono` | 展示本地时区；日期桶用 `40058`（UTC+8） |
| 错误 | `thiserror` / `anyhow` | core / UI 分开 |
| 日志 | `tracing` + `tracing-subscriber` | 解析异常样本定位 |
| 序列化 | `serde` / `serde_json` | 配置、缓存、表情表 |
| 搜索 | SQLite FTS5（本地缓存库） | 可选复用 export db |
| 密钥安全 | `zeroize` + Windows DPAPI（`CryptProtectData`）/ `windows` crate | 密钥不落明文、不进日志 |
| 内存读取（可选） | `windows` crate（`OpenProcess`/`ReadProcessMemory`） | 仅只读扫描，不注入、不 hook |

---

## 7. 测试策略

- **单元测试**：protobuf wire 解析（已知字段、未知字段、截断、非法长度）、`45002` 各类型、多段合并、方向判断、媒体匹配
- **黄金测试**：匿名化 `40800` bytes → 期望 `Segment`（`tests/fixtures/`）
- **集成测试**：构造最小 `nt_msg` 结构库（含 `c2c_msg_table`/`group_msg_table` 数字列），验证索引/分页/搜索
- **性能测试**：合成百万行库，测启动、滚动、搜索
- **手工清单**：中文 IME、高 DPI、缺媒体、坏行、空会话、图片大图、群聊/私聊混排

---

## 8. 风险与待确认项

| 项 | 风险 | 应对 |
|---|---|---|
| 样本存在 1 个全零坏页（page 262144） | **高（已知）** | 不整表扫描；按会话/区间查询并捕获 `SQLITE_CORRUPT`；受影响会话展示可读部分 + 损坏提示；可选行级恢复导出 |
| 样本规模大（群消息 1106 万行，单群百万级） | 中 | 依赖会话索引与 keyset 分页；虚拟列表；合成/真实样本做性能基准 |
| NT 字段/版本差异 | 中 | 未知字段保留 + 容错解析；字段文档跟随 `docs/schema-notes.md` / `nt_msg_db_util` |
| 辅助库字段/解密 | 中 | 可选加载；FTS 虚表使用 `pinyin_letter 1` 分词器不可查询；拿不到时用 `40093`/QQ号 兜底 |
| 媒体目录命名差异 | 中 | M0 已实测主要布局；多级匹配（本地路径→MD5→小写归一→文件名）；缺失占位 |
| 搜索性能 | 中 | 后台建 FTS5 缓存/复用 export db |
| Protobuf 畸形/多态 | 中 | wire 级解析 + 单条降级，禁止 panic |
| 上游数据缺失/损坏 | **高（已知）** | 查看器只展示可读数据；UI 显示会话/消息统计与损坏诊断，提示用户数据可能不全 |
| SQLCipher/OpenSSL 构建 | 中 | vendored OpenSSL 在 Windows MSVC 下构建较重；M0 验证可行性，备选系统 OpenSSL 或自研只读 SQLCipher4 页解密层 |
| 自动提取 key / 杀软 | 中 | 默认手动输入；内存扫描作为可选功能，不注入，明确风险提示 |
| 直接打开运行中的原库 | 中 | QQ 写入中可能读到不一致页；提示关闭 QQ 或打开副本；只读不锁写 |
| GPUI Windows/IME/构建 | 低-中 | 锁版本、隔离封装、专项测试、ARM `--release` 需 `fxc.exe` |

---

## 9. 损坏与修复策略

- 样本已确认：`nt_msg.db` 第 262,144 页（1-based，源文件偏移 1,073,738,752）为 4096 字节全零，HMAC 校验失败；其余 1,171,300 页均正常。整表扫描 `group_msg_table` 和受影响单群完整读取会报 `database disk image is malformed`。
- 内置解密层直接读原始库：SQLCipher 页校验失败/坏页时按 rowid 区间重试，记录坏行数；无法继续时给出诊断并提示“用 `nt_msg_db_util/1.decrypt.py` 跳过坏行导出明文副本后再打开”。
- 对明文 `nt_msg_plain.db`（或已打开的解密连接）：
  - 打开探测：`sqlite_master`、关键表存在性、抽样查询
  - 表级错误 → 跳过该表并提示；行级 `40800` 解码错误 → 占位 `[消息损坏 #msg_id]`；页级错误 → 按 rowid 区间重试
  - 需要修复时：只操作副本，`sqlite3 broken.db ".recover" | sqlite3 recovered.db` 或分批抽取，修复产物另存
- 只读 + `immutable=1`；不修改原库。

---

## 10. 目录结构（预期）

```
qq-message-viewer/
├── Cargo.toml                  # workspace
├── docs/
│   ├── implementation-plan.md  # 本文档
│   └── schema-notes.md         # M0 产出
├── crates/
│   ├── qq-core/                # 解析/DB/模型（无 UI 依赖）
│   │   ├── src/
│   │   │   ├── model.rs        # Session / Message / Segment
│   │   │   ├── nt_sqlcipher.rs # SQLCipher 打开/PRAGMA/错误分类
│   │   │   ├── vfs_offset.rs   # 1024 字节头偏移只读 VFS
│   │   │   ├── key_provider.rs # 手动输入 / DPAPI 存储 / 可选进程扫描
│   │   │   ├── wire.rs         # Protobuf wire 基础读取
│   │   │   ├── content.rs      # 40800 MsgBody/MsgContent 解析
│   │   │   ├── nt_db.rs        # nt_msg 表访问/索引/分页
│   │   │   ├── aux_db.rs       # profile_info / group_info
│   │   │   ├── media.rs        # nt_data 索引与定位
│   │   │   └── export.rs       # HTML / MHTML 导出
│   │   └── tests/fixtures/
│   ├── qq-cli/                 # 调试/验证 CLI
│   └── qq-ui/                  # 状态层 + 后续 gpui 视图
│       └── src/state.rs        # UiState（已实现；lib.rs 导出）
```
