//! 本地 FTS5 搜索缓存（只读主库 → 可写缓存库，供后台建立与快速检索）。
//!
//! 设计：
//! - `cached_messages` 保存解码后的纯文本与定位字段；
//! - `cached_messages_fts` 使用 FTS5 trigram 分词器支持中文/英文子串检索；
//! - `cached_sessions` 保存每个会话的同步游标，支持中断后续传与增量追加；
//! - 查询 < 3 字符时（trigram 无法索引）回退到 `LIKE`。

use std::path::{Path, PathBuf};

use rusqlite::{params, Connection, OptionalExtension};
use serde::Serialize;

use crate::error::{CoreError, CoreResult};
use crate::model::{message_plain_text, Message, Session};
use crate::nt_db::{Cursor, NtDatabase, PageAnchor};

const SCHEMA_SQL: &str = r#"
CREATE TABLE IF NOT EXISTS cached_messages (
    msg_id INTEGER PRIMARY KEY,
    table_name TEXT NOT NULL,
    chat_id INTEGER NOT NULL,
    peer_uid TEXT NOT NULL,
    time INTEGER NOT NULL,
    seq INTEGER NOT NULL,
    sender_uid TEXT NOT NULL,
    sender_qq INTEGER NOT NULL,
    sender_name TEXT NOT NULL,
    sender_card TEXT NOT NULL,
    is_self INTEGER NOT NULL,
    text TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_cached_session_time ON cached_messages(table_name, chat_id, time);
CREATE INDEX IF NOT EXISTS idx_cached_session_seq ON cached_messages(table_name, chat_id, seq);
CREATE INDEX IF NOT EXISTS idx_cached_sender ON cached_messages(sender_uid);
CREATE TABLE IF NOT EXISTS cached_sessions (
    table_name TEXT NOT NULL,
    chat_id INTEGER NOT NULL,
    peer_uid TEXT NOT NULL,
    complete INTEGER NOT NULL,
    newest_time INTEGER NOT NULL,
    newest_seq INTEGER NOT NULL,
    newest_msg_id INTEGER NOT NULL,
    oldest_time INTEGER NOT NULL,
    oldest_seq INTEGER NOT NULL,
    oldest_msg_id INTEGER NOT NULL,
    PRIMARY KEY (table_name, chat_id)
);
"#;

const FTS_SQL: &str = r#"
CREATE VIRTUAL TABLE IF NOT EXISTS cached_messages_fts USING fts5(
    text,
    content='cached_messages',
    content_rowid='msg_id',
    tokenize='trigram'
);
"#;

/// 缓存结构/文本提取规则版本。变更 SCHEMA_SQL、FTS_SQL 或 `message_plain_text`
/// 时递增，旧缓存会在打开时自动清空重建。
const CACHE_SCHEMA_VERSION: i64 = 2;

/// 已完成会话每次增量同步时重新校对的“最新窗口”条数：
/// 覆盖近期的撤回/编辑与多端漫游补入。
const RECENT_RESCAN: usize = 200;

#[derive(Debug, Clone, Serialize)]
pub struct CachedMessage {
    pub msg_id: i64,
    pub table_name: String,
    pub chat_id: i64,
    pub peer_uid: String,
    pub time: i64,
    pub seq: i64,
    pub sender_uid: String,
    pub sender_qq: i64,
    pub sender_name: String,
    pub sender_card: String,
    pub is_self: bool,
    pub text: String,
}

#[derive(Debug, Clone, Default)]
pub struct CacheBuildOptions {
    /// 本次最多新增多少条消息（None = 不限制）。
    pub max_messages: Option<usize>,
    /// 本次最多处理多少个会话（None = 全部）。
    pub max_sessions: Option<usize>,
    pub page_size: usize,
}

impl CacheBuildOptions {
    pub fn new() -> Self {
        Self {
            max_messages: None,
            max_sessions: None,
            page_size: 512,
        }
    }
}

#[derive(Debug, Clone, Serialize, Default)]
pub struct CacheBuildStats {
    pub sessions_total: usize,
    pub sessions_processed: usize,
    pub messages_added: usize,
    /// 校对最新窗口时因主库已删除/撤回而从缓存移除的条数。
    pub messages_removed: usize,
    pub truncated: bool,
    pub damaged_sessions: usize,
    /// 最近一个因主库读取失败而被跳过的会话错误（用于提示）。
    pub last_error: Option<String>,
}

#[derive(Debug, Clone, Default)]
pub struct CacheSearchFilter {
    pub table_name: Option<String>,
    pub chat_id: Option<i64>,
    pub sender_uid: Option<String>,
    pub sender_qq: Option<i64>,
    pub min_time: Option<i64>,
    pub max_time: Option<i64>,
}

#[derive(Debug, Clone, Serialize, Default)]
pub struct CacheStats {
    pub messages: i64,
    pub sessions: i64,
    pub incomplete_sessions: i64,
    pub path: String,
}

#[derive(Debug, Clone)]
struct SessionCursor {
    complete: bool,
    newest_time: i64,
    newest_seq: i64,
    newest_msg_id: i64,
    oldest_time: i64,
    oldest_seq: i64,
    oldest_msg_id: i64,
}

pub struct SearchCache {
    conn: Connection,
    path: PathBuf,
}

impl SearchCache {
    pub fn open(path: &Path) -> CoreResult<Self> {
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent).map_err(CoreError::Io)?;
            }
        }
        let conn = Connection::open(path).map_err(CoreError::classify_sqlite)?;
        let _ = conn.execute_batch(
            "PRAGMA journal_mode=WAL; PRAGMA synchronous=NORMAL; PRAGMA temp_store=MEMORY;",
        );
        let cache = Self {
            conn,
            path: path.to_path_buf(),
        };
        cache.ensure_schema()?;
        Ok(cache)
    }

    pub fn open_in_memory() -> CoreResult<Self> {
        let conn = Connection::open_in_memory().map_err(CoreError::classify_sqlite)?;
        let cache = Self {
            conn,
            path: PathBuf::from(":memory:"),
        };
        cache.ensure_schema()?;
        Ok(cache)
    }

    fn ensure_schema(&self) -> CoreResult<()> {
        let version: i64 = self
            .conn
            .query_row("PRAGMA user_version", [], |r| r.get(0))
            .map_err(CoreError::classify_sqlite)?;
        if version != CACHE_SCHEMA_VERSION {
            // 版本不符（含无版本号的旧缓存）：缓存可从主库重建，直接丢弃重建。
            self.conn
                .execute_batch(
                    "BEGIN;
                     DROP TABLE IF EXISTS cached_messages_fts;
                     DROP TABLE IF EXISTS cached_messages;
                     DROP TABLE IF EXISTS cached_sessions;
                     COMMIT;",
                )
                .map_err(CoreError::classify_sqlite)?;
        }
        self.conn
            .execute_batch(SCHEMA_SQL)
            .map_err(CoreError::classify_sqlite)?;
        self.conn
            .execute_batch(FTS_SQL)
            .map_err(CoreError::classify_sqlite)?;
        if version != CACHE_SCHEMA_VERSION {
            self.conn
                .execute_batch(&format!("PRAGMA user_version = {CACHE_SCHEMA_VERSION};"))
                .map_err(CoreError::classify_sqlite)?;
        }
        Ok(())
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn clear(&mut self) -> CoreResult<()> {
        // 单事务内清空：中途崩溃不会留下缺失 FTS 表或半清空状态。
        let tx = self
            .conn
            .transaction()
            .map_err(CoreError::classify_sqlite)?;
        tx.execute_batch(
            "DELETE FROM cached_messages; DELETE FROM cached_sessions; \
             INSERT INTO cached_messages_fts(cached_messages_fts) VALUES('delete-all');",
        )
        .map_err(CoreError::classify_sqlite)?;
        tx.commit().map_err(CoreError::classify_sqlite)?;
        Ok(())
    }

    pub fn stats(&self) -> CoreResult<CacheStats> {
        let messages: i64 = self
            .conn
            .query_row("SELECT count(*) FROM cached_messages", [], |r| r.get(0))
            .map_err(CoreError::classify_sqlite)?;
        let sessions: i64 = self
            .conn
            .query_row("SELECT count(*) FROM cached_sessions", [], |r| r.get(0))
            .map_err(CoreError::classify_sqlite)?;
        let incomplete_sessions: i64 = self
            .conn
            .query_row(
                "SELECT count(*) FROM cached_sessions WHERE complete=0",
                [],
                |r| r.get(0),
            )
            .map_err(CoreError::classify_sqlite)?;
        Ok(CacheStats {
            messages,
            sessions,
            incomplete_sessions,
            path: self.path.display().to_string(),
        })
    }

    /// 从主库同步到缓存（可重复调用）。
    ///
    /// - 未完成会话：继续向旧补齐；
    /// - 已完成会话：重新校对最新 `RECENT_RESCAN` 条（捕获撤回/编辑/漫游补入），再追加更新的消息；
    /// - 单个会话读取失败不会中断其余会话，计入 `damaged_sessions` 并在下次同步重试。
    pub fn sync_db(
        &mut self,
        db: &NtDatabase,
        options: &CacheBuildOptions,
    ) -> CoreResult<CacheBuildStats> {
        let sessions = db.list_sessions()?;
        let mut stats = CacheBuildStats {
            sessions_total: sessions.len(),
            ..Default::default()
        };
        let page_size = options.page_size.max(1);
        let mut added = 0usize;
        for session in sessions.iter() {
            if let Some(max_s) = options.max_sessions {
                if stats.sessions_processed >= max_s {
                    stats.truncated = true;
                    break;
                }
            }
            let budget = options.max_messages.map(|m| m.saturating_sub(added));
            if budget == Some(0) {
                stats.truncated = true;
                break;
            }
            let outcome = match self.sync_session(db, session, page_size, budget) {
                Ok(o) => o,
                // 缓存库自身写入失败（磁盘满/只读等）继续下去也没有意义，直接上抛
                Err(SyncError::Cache(e)) => return Err(e),
                // 主库读取失败：跳过该会话，游标保持不变，下次重试
                Err(SyncError::Source(e)) => {
                    stats.sessions_processed += 1;
                    stats.damaged_sessions += 1;
                    stats.last_error = Some(format!("{}: {}", session.title, e));
                    continue;
                }
            };
            added += outcome.added;
            stats.messages_added = added;
            stats.messages_removed += outcome.removed;
            stats.sessions_processed += 1;
            stats.truncated |= outcome.truncated;
            if outcome.damaged {
                stats.damaged_sessions += 1;
            }
            if outcome.truncated && options.max_messages.is_some() {
                // 达到全局预算
                break;
            }
        }
        Ok(stats)
    }

    fn load_cursor(&self, session: &Session) -> CoreResult<Option<SessionCursor>> {
        let row = self.conn.query_row(
            "SELECT complete,newest_time,newest_seq,newest_msg_id,oldest_time,oldest_seq,oldest_msg_id \
             FROM cached_sessions WHERE table_name=?1 AND chat_id=?2",
            params![session.id.table, session.id.chat_id],
            |r| Ok(SessionCursor {
                complete: r.get::<_, i64>(0)? != 0,
                newest_time: r.get(1)?,
                newest_seq: r.get(2)?,
                newest_msg_id: r.get(3)?,
                oldest_time: r.get(4)?,
                oldest_seq: r.get(5)?,
                oldest_msg_id: r.get(6)?,
            }),
        ).optional().map_err(CoreError::classify_sqlite)?;
        Ok(row)
    }

    /// 在同一事务中写入一页消息并保存游标：中断时不会出现“消息已写入但游标未前进”。
    /// `upsert = true` 时已存在的消息若文本/发送者变化会被更新（含 FTS 索引）。
    fn commit_page(
        &mut self,
        session: &Session,
        messages: &[Message],
        cursor: &SessionCursor,
        upsert: bool,
    ) -> CoreResult<usize> {
        let tx = self
            .conn
            .transaction()
            .map_err(CoreError::classify_sqlite)?;
        let added = write_messages(&tx, messages, upsert)?;
        write_cursor(&tx, session, cursor)?;
        tx.commit().map_err(CoreError::classify_sqlite)?;
        Ok(added)
    }

    fn save_cursor(&self, session: &Session, c: &SessionCursor) -> CoreResult<()> {
        write_cursor(&self.conn, session, c)
    }

    fn sync_session(
        &mut self,
        db: &NtDatabase,
        session: &Session,
        page_size: usize,
        budget: Option<usize>,
    ) -> Result<SyncOutcome, SyncError> {
        let mut out = SyncOutcome::default();
        let mut budget_left = budget;
        let cursor = self.load_cursor(session).map_err(SyncError::Cache)?;

        // 1) 已有完整缓存：先从旧 newest 游标向新分页追加，再校对最新窗口。
        //    注意顺序：若先读 Latest 窗口并把 newest 推到窗口末尾，再 After(newest)
        //    就会跳过“旧 newest 与窗口起点之间”的消息（两次同步间新增 > RECENT_RESCAN 时永久丢失）。
        if let Some(mut cur) = cursor.clone().filter(|c| c.complete) {
            if !self.append_newer(db, session, &mut cur, page_size, &mut budget_left, &mut out)? {
                // 预算耗尽：游标停在已追加处，下次继续；本轮不做校对，避免越过缺口
                return Ok(out);
            }
            self.rescan_recent(db, session, &mut cur, &mut out)?;
            return Ok(out);
        }

        // 2) 首次或未完成：需要向旧补齐
        let mut cur = match cursor {
            Some(mut c) => {
                // 未完成会话期间也可能有新消息：先从 newest 向新追加，再继续向旧补齐
                if !self.append_newer(db, session, &mut c, page_size, &mut budget_left, &mut out)? {
                    return Ok(out);
                }
                c
            }
            None => {
                let want = match budget_left {
                    Some(0) => {
                        out.truncated = true;
                        return Ok(out);
                    }
                    Some(n) => page_size.min(n),
                    None => page_size,
                };
                let page = db
                    .fetch_page(session, PageAnchor::Latest, want)
                    .map_err(SyncError::Source)?;
                out.damaged |= page.damaged;
                let (Some(oldest), Some(newest)) = (page.messages.first(), page.messages.last())
                else {
                    // 空会话：只有在读取未受损时才认为“完成”，否则下次重试
                    if !page.damaged {
                        self.save_cursor(session, &SessionCursor::empty())
                            .map_err(SyncError::Cache)?;
                    }
                    return Ok(out);
                };
                let c = SessionCursor {
                    complete: !page.has_more && !page.damaged,
                    newest_time: newest.time,
                    newest_seq: newest.seq,
                    newest_msg_id: newest.msg_id,
                    oldest_time: oldest.time,
                    oldest_seq: oldest.seq,
                    oldest_msg_id: oldest.msg_id,
                };
                let n = self
                    .commit_page(session, &page.messages, &c, false)
                    .map_err(SyncError::Cache)?;
                out.added += n;
                if let Some(b) = budget_left.as_mut() {
                    *b = b.saturating_sub(n);
                }
                if c.complete {
                    return Ok(out);
                }
                c
            }
        };

        loop {
            let want = match budget_left {
                Some(0) => {
                    out.truncated = true;
                    return Ok(out);
                }
                Some(n) => page_size.min(n),
                None => page_size,
            };
            let page = db
                .fetch_page(session, PageAnchor::Before(cur.oldest()), want)
                .map_err(SyncError::Source)?;
            out.damaged |= page.damaged;
            let Some(oldest) = page.messages.first() else {
                // 空页：若读取受损（坏页导致提前结束），保持未完成以便下次重试
                if !page.damaged {
                    cur.complete = true;
                    self.save_cursor(session, &cur).map_err(SyncError::Cache)?;
                }
                return Ok(out);
            };
            cur.oldest_time = oldest.time;
            cur.oldest_seq = oldest.seq;
            cur.oldest_msg_id = oldest.msg_id;
            cur.complete = !page.has_more && !page.damaged;
            let n = self
                .commit_page(session, &page.messages, &cur, false)
                .map_err(SyncError::Cache)?;
            out.added += n;
            if let Some(b) = budget_left.as_mut() {
                *b = b.saturating_sub(n);
            }
            if !page.has_more {
                return Ok(out);
            }
        }
    }

    /// 从 `cur.newest` 起向新分页追加（每页与游标同事务提交）。
    /// 返回 `false` 表示预算耗尽（`out.truncated` 已置位），调用方应停止本会话。
    fn append_newer(
        &mut self,
        db: &NtDatabase,
        session: &Session,
        cur: &mut SessionCursor,
        page_size: usize,
        budget_left: &mut Option<usize>,
        out: &mut SyncOutcome,
    ) -> Result<bool, SyncError> {
        loop {
            let want = match *budget_left {
                Some(0) => {
                    out.truncated = true;
                    return Ok(false);
                }
                Some(n) => page_size.min(n),
                None => page_size,
            };
            let page = db
                .fetch_page(session, PageAnchor::After(cur.newest()), want)
                .map_err(SyncError::Source)?;
            out.damaged |= page.damaged;
            let Some(last) = page.messages.last() else {
                return Ok(true);
            };
            cur.newest_time = last.time;
            cur.newest_seq = last.seq;
            cur.newest_msg_id = last.msg_id;
            let n = self
                .commit_page(session, &page.messages, cur, false)
                .map_err(SyncError::Cache)?;
            out.added += n;
            if let Some(b) = budget_left.as_mut() {
                *b = b.saturating_sub(n);
            }
            if !page.has_more {
                return Ok(true);
            }
        }
    }

    /// 校对最新 `RECENT_RESCAN` 条（不计入预算）：更新编辑过的文本，
    /// 并删除缓存中位于该窗口范围内、但主库已不存在（删除/撤回）的消息。
    fn rescan_recent(
        &mut self,
        db: &NtDatabase,
        session: &Session,
        cur: &mut SessionCursor,
        out: &mut SyncOutcome,
    ) -> Result<(), SyncError> {
        let recent = db
            .fetch_page(session, PageAnchor::Latest, RECENT_RESCAN)
            .map_err(SyncError::Source)?;
        out.damaged |= recent.damaged;
        if let Some(last) = recent.messages.last() {
            if cursor_after(session, last, cur) {
                cur.newest_time = last.time;
                cur.newest_seq = last.seq;
                cur.newest_msg_id = last.msg_id;
            }
        }
        // 受损读取会跳过坏行，不能据此判定“主库已删除”，只做 upsert
        let prune = if recent.damaged {
            None
        } else {
            // has_more=false 表示窗口即整个会话：窗口外的缓存行同样已不存在
            Some((recent.has_more, recent.messages.first().map(msg_cursor)))
        };
        let tx = self
            .conn
            .transaction()
            .map_err(|e| SyncError::Cache(CoreError::classify_sqlite(e)))?;
        out.added += write_messages(&tx, &recent.messages, true).map_err(SyncError::Cache)?;
        if let Some((has_more, lower)) = prune {
            let lower = if has_more { lower } else { None };
            out.removed += delete_stale(&tx, session, &recent.messages, lower.as_ref())
                .map_err(SyncError::Cache)?;
        }
        write_cursor(&tx, session, cur).map_err(SyncError::Cache)?;
        tx.commit()
            .map_err(|e| SyncError::Cache(CoreError::classify_sqlite(e)))?;
        Ok(())
    }

    /// 搜索缓存；`limit` 默认 100（0 按 100 处理）。结果按时间/序号倒序（最新命中优先）。
    pub fn search(
        &self,
        query: &str,
        filter: &CacheSearchFilter,
        limit: usize,
    ) -> CoreResult<Vec<CachedMessage>> {
        let q = query.trim();
        if q.is_empty() {
            return Ok(Vec::new());
        }
        let limit = if limit == 0 { 100 } else { limit.min(2000) };
        let chars = q.chars().count();
        let mut args: Vec<rusqlite::types::Value> = Vec::new();
        let use_fts = chars >= 3;
        let mut sql = String::new();
        if use_fts {
            let escaped = q.replace('"', "\"\"");
            sql.push_str("SELECT m.msg_id,m.table_name,m.chat_id,m.peer_uid,m.time,m.seq,m.sender_uid,m.sender_qq,m.sender_name,m.sender_card,m.is_self,m.text \
                         FROM cached_messages_fts JOIN cached_messages m ON m.rowid = cached_messages_fts.rowid \
                         WHERE cached_messages_fts MATCH ?");
            args.push(format!("\"{}\"", escaped).into());
        } else {
            sql.push_str("SELECT m.msg_id,m.table_name,m.chat_id,m.peer_uid,m.time,m.seq,m.sender_uid,m.sender_qq,m.sender_name,m.sender_card,m.is_self,m.text \
                         FROM cached_messages m WHERE lower(m.text) LIKE ? ESCAPE '\\'");
            // 注意：SQLite 内置 lower() 仅转换 ASCII，因此查询侧也只做 ASCII 小写，
            // 保证两边折叠规则一致：非 ASCII 字母按原样（区分大小写）匹配，
            // 中文无大小写不受影响；需要完整 Unicode 折叠时应启用 ICU 扩展。
            args.push(format!("%{}%", escape_like(&q.to_ascii_lowercase())).into());
        }
        if let Some(t) = &filter.table_name {
            sql.push_str(" AND m.table_name = ?");
            args.push(t.clone().into());
        }
        if let Some(c) = filter.chat_id {
            sql.push_str(" AND m.chat_id = ?");
            args.push(c.into());
        }
        if let Some(u) = &filter.sender_uid {
            sql.push_str(" AND m.sender_uid = ?");
            args.push(u.clone().into());
        }
        if let Some(qq) = filter.sender_qq {
            sql.push_str(" AND m.sender_qq = ?");
            args.push(qq.into());
        }
        if let Some(t) = filter.min_time {
            sql.push_str(" AND m.time >= ?");
            args.push(t.into());
        }
        if let Some(t) = filter.max_time {
            sql.push_str(" AND m.time <= ?");
            args.push(t.into());
        }
        sql.push_str(" ORDER BY m.time DESC, m.seq DESC, m.msg_id DESC LIMIT ?");
        args.push((limit as i64).into());

        let mut stmt = self
            .conn
            .prepare(&sql)
            .map_err(CoreError::classify_sqlite)?;
        let rows = stmt
            .query_map(rusqlite::params_from_iter(args.iter()), |r| {
                Ok(CachedMessage {
                    msg_id: r.get(0)?,
                    table_name: r.get(1)?,
                    chat_id: r.get(2)?,
                    peer_uid: r.get(3)?,
                    time: r.get(4)?,
                    seq: r.get(5)?,
                    sender_uid: r.get(6)?,
                    sender_qq: r.get(7)?,
                    sender_name: r.get(8)?,
                    sender_card: r.get(9)?,
                    is_self: r.get::<_, i64>(10)? != 0,
                    text: r.get(11)?,
                })
            })
            .map_err(CoreError::classify_sqlite)?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row.map_err(CoreError::classify_sqlite)?);
        }
        Ok(out)
    }
}

/// 单会话同步结果。
#[derive(Debug, Default)]
struct SyncOutcome {
    added: usize,
    removed: usize,
    truncated: bool,
    damaged: bool,
}

/// 区分“主库读取失败”（跳过该会话）与“缓存库写入失败”（中止整个同步）。
enum SyncError {
    Source(CoreError),
    Cache(CoreError),
}

impl SessionCursor {
    fn empty() -> Self {
        Self {
            complete: true,
            newest_time: 0,
            newest_seq: 0,
            newest_msg_id: 0,
            oldest_time: 0,
            oldest_seq: 0,
            oldest_msg_id: 0,
        }
    }
    fn newest(&self) -> Cursor {
        Cursor {
            time: self.newest_time,
            seq: self.newest_seq,
            msg_id: self.newest_msg_id,
        }
    }
    fn oldest(&self) -> Cursor {
        Cursor {
            time: self.oldest_time,
            seq: self.oldest_seq,
            msg_id: self.oldest_msg_id,
        }
    }
}

/// 会话分页主键列：与主库 `fetch_page` 一致（c2c 按 time，群/数据线按 seq，次序 msg_id）。
fn session_key_is_time(session: &Session) -> bool {
    session.id.table == "c2c_msg_table"
}

fn msg_cursor(m: &Message) -> Cursor {
    Cursor {
        time: m.time,
        seq: m.seq,
        msg_id: m.msg_id,
    }
}

/// 消息是否排在游标 newest 之后（与主库分页排序一致）。
fn cursor_after(session: &Session, m: &Message, c: &SessionCursor) -> bool {
    if session_key_is_time(session) {
        (m.time, m.msg_id) > (c.newest_time, c.newest_msg_id)
    } else {
        (m.seq, m.msg_id) > (c.newest_seq, c.newest_msg_id)
    }
}

/// 删除缓存中该会话位于 `lower` 之后（含）的、但不在 `keep` 里的消息（同步 FTS），返回删除条数。
/// `lower = None` 表示整个会话范围。
fn delete_stale(
    conn: &Connection,
    session: &Session,
    keep: &[Message],
    lower: Option<&Cursor>,
) -> CoreResult<usize> {
    let keep: std::collections::HashSet<i64> = keep.iter().map(|m| m.msg_id).collect();
    let key_col = if session_key_is_time(session) {
        "time"
    } else {
        "seq"
    };
    let mut sql =
        String::from("SELECT msg_id,text FROM cached_messages WHERE table_name=?1 AND chat_id=?2");
    let mut args: Vec<rusqlite::types::Value> =
        vec![session.id.table.clone().into(), session.id.chat_id.into()];
    if let Some(c) = lower {
        let k = if session_key_is_time(session) {
            c.time
        } else {
            c.seq
        };
        sql.push_str(&format!(
            " AND ({key_col} > ?3 OR ({key_col} = ?3 AND msg_id >= ?4))"
        ));
        args.push(k.into());
        args.push(c.msg_id.into());
    }
    let stale: Vec<(i64, String)> = {
        let mut stmt = conn.prepare(&sql).map_err(CoreError::classify_sqlite)?;
        let rows = stmt
            .query_map(rusqlite::params_from_iter(args.iter()), |r| {
                Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?))
            })
            .map_err(CoreError::classify_sqlite)?;
        let mut v = Vec::new();
        for row in rows {
            let (id, text) = row.map_err(CoreError::classify_sqlite)?;
            if !keep.contains(&id) {
                v.push((id, text));
            }
        }
        v
    };
    for (id, text) in &stale {
        conn.execute(
            "INSERT INTO cached_messages_fts(cached_messages_fts,rowid,text) VALUES('delete',?1,?2)",
            params![id, text],
        )
        .map_err(CoreError::classify_sqlite)?;
        conn.execute("DELETE FROM cached_messages WHERE msg_id=?1", params![id])
            .map_err(CoreError::classify_sqlite)?;
    }
    Ok(stale.len())
}

fn write_cursor(conn: &Connection, session: &Session, c: &SessionCursor) -> CoreResult<()> {
    conn.execute(
        "INSERT INTO cached_sessions(table_name,chat_id,peer_uid,complete,newest_time,newest_seq,newest_msg_id,oldest_time,oldest_seq,oldest_msg_id) \
         VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10) \
         ON CONFLICT(table_name,chat_id) DO UPDATE SET peer_uid=excluded.peer_uid,complete=excluded.complete,\
         newest_time=excluded.newest_time,newest_seq=excluded.newest_seq,newest_msg_id=excluded.newest_msg_id,\
         oldest_time=excluded.oldest_time,oldest_seq=excluded.oldest_seq,oldest_msg_id=excluded.oldest_msg_id",
        params![
            session.id.table, session.id.chat_id, session.id.peer_uid, if c.complete { 1 } else { 0 },
            c.newest_time, c.newest_seq, c.newest_msg_id,
            c.oldest_time, c.oldest_seq, c.oldest_msg_id,
        ],
    ).map_err(CoreError::classify_sqlite)?;
    Ok(())
}

/// 写入消息与 FTS 索引，返回新增条数。`upsert` 时同步更新已变化的文本/发送者。
fn write_messages(conn: &Connection, messages: &[Message], upsert: bool) -> CoreResult<usize> {
    let mut added = 0usize;
    for m in messages {
        let text = message_plain_text(m);
        let existing: Option<(String, String, String)> = if upsert {
            conn.query_row(
                "SELECT text,sender_name,sender_card FROM cached_messages WHERE msg_id=?1",
                params![m.msg_id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()
            .map_err(CoreError::classify_sqlite)?
        } else {
            None
        };
        if let Some((old_text, old_name, old_card)) = existing {
            if old_text != text || old_name != m.sender_name || old_card != m.sender_card {
                // external-content FTS：先用旧文本删除索引项，再写入新文本
                conn.execute(
                    "INSERT INTO cached_messages_fts(cached_messages_fts,rowid,text) VALUES('delete',?1,?2)",
                    params![m.msg_id, old_text],
                )
                .map_err(CoreError::classify_sqlite)?;
                conn.execute(
                    "UPDATE cached_messages SET text=?2,sender_name=?3,sender_card=?4 WHERE msg_id=?1",
                    params![m.msg_id, text, m.sender_name, m.sender_card],
                )
                .map_err(CoreError::classify_sqlite)?;
                conn.execute(
                    "INSERT INTO cached_messages_fts(rowid,text) VALUES(?1,?2)",
                    params![m.msg_id, text],
                )
                .map_err(CoreError::classify_sqlite)?;
            }
            continue;
        }
        let changed = conn.execute(
            "INSERT OR IGNORE INTO cached_messages(msg_id,table_name,chat_id,peer_uid,time,seq,sender_uid,sender_qq,sender_name,sender_card,is_self,text) \
             VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12)",
            params![
                m.msg_id, m.session.table, m.session.chat_id, m.session.peer_uid,
                m.time, m.seq, m.sender_uid, m.sender_qq, m.sender_name, m.sender_card,
                if m.is_self { 1 } else { 0 }, text,
            ],
        ).map_err(CoreError::classify_sqlite)?;
        if changed > 0 {
            conn.execute(
                "INSERT INTO cached_messages_fts(rowid,text) VALUES(?1,?2)",
                params![m.msg_id, text],
            )
            .map_err(CoreError::classify_sqlite)?;
            added += 1;
        }
    }
    Ok(added)
}

fn escape_like(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '\\' | '%' | '_' => {
                out.push('\\');
                out.push(c);
            }
            _ => out.push(c),
        }
    }
    out
}
