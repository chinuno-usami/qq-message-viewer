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
    pub truncated: bool,
    pub damaged_sessions: usize,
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
        self.conn
            .execute_batch(SCHEMA_SQL)
            .map_err(CoreError::classify_sqlite)?;
        self.conn
            .execute_batch(FTS_SQL)
            .map_err(CoreError::classify_sqlite)?;
        Ok(())
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn clear(&mut self) -> CoreResult<()> {
        self.conn.execute_batch(
            "DROP TABLE IF EXISTS cached_messages_fts; DELETE FROM cached_messages; DELETE FROM cached_sessions;"
        ).map_err(CoreError::classify_sqlite)?;
        self.conn
            .execute_batch(SCHEMA_SQL)
            .map_err(CoreError::classify_sqlite)?;
        self.conn
            .execute_batch(FTS_SQL)
            .map_err(CoreError::classify_sqlite)?;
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

    /// 从主库同步到缓存（可重复调用：已完成会话只增量追加新消息，未完成会话继续向旧补齐）。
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
            let (n, truncated, damaged) = self.sync_session(db, session, page_size, budget)?;
            added += n;
            stats.messages_added = added;
            stats.sessions_processed += 1;
            stats.truncated |= truncated;
            if damaged {
                stats.damaged_sessions += 1;
            }
            if truncated {
                // 当前会话未处理完，或达到全局预算
                if options.max_messages.is_some() {
                    stats.truncated = true;
                    break;
                }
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

    fn save_cursor(&self, session: &Session, c: &SessionCursor) -> CoreResult<()> {
        self.conn.execute(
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

    fn insert_messages(&mut self, messages: &[Message]) -> CoreResult<usize> {
        if messages.is_empty() {
            return Ok(0);
        }
        let mut added = 0usize;
        {
            let tx = self
                .conn
                .transaction()
                .map_err(CoreError::classify_sqlite)?;
            for m in messages {
                let text = message_plain_text(m);
                let changed = tx.execute(
                    "INSERT OR IGNORE INTO cached_messages(msg_id,table_name,chat_id,peer_uid,time,seq,sender_uid,sender_qq,sender_name,sender_card,is_self,text) \
                     VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12)",
                    params![
                        m.msg_id, m.session.table, m.session.chat_id, m.session.peer_uid,
                        m.time, m.seq, m.sender_uid, m.sender_qq, m.sender_name, m.sender_card,
                        if m.is_self { 1 } else { 0 }, text,
                    ],
                ).map_err(CoreError::classify_sqlite)?;
                if changed > 0 {
                    tx.execute(
                        "INSERT INTO cached_messages_fts(rowid,text) VALUES(?1,?2)",
                        params![m.msg_id, text],
                    )
                    .map_err(CoreError::classify_sqlite)?;
                    added += 1;
                }
            }
            tx.commit().map_err(CoreError::classify_sqlite)?;
        }
        Ok(added)
    }

    /// 返回 `(added, truncated, damaged)`。
    fn sync_session(
        &mut self,
        db: &NtDatabase,
        session: &Session,
        page_size: usize,
        budget: Option<usize>,
    ) -> CoreResult<(usize, bool, bool)> {
        let mut added = 0usize;
        let mut damaged = false;
        let mut budget_left = budget;
        let mut cursor = self.load_cursor(session)?;

        // 1) 已有完整缓存：只向新追加
        if let Some(mut cur) = cursor.clone() {
            if cur.complete {
                let mut anchor = PageAnchor::After(Cursor {
                    time: cur.newest_time,
                    seq: cur.newest_seq,
                    msg_id: cur.newest_msg_id,
                });
                let mut truncated = false;
                loop {
                    let want = match budget_left {
                        Some(0) => {
                            truncated = true;
                            break;
                        }
                        Some(n) => page_size.min(n),
                        None => page_size,
                    };
                    let page = db.fetch_page(session, anchor, want)?;
                    damaged |= page.damaged;
                    if page.messages.is_empty() {
                        break;
                    }
                    let n = self.insert_messages(&page.messages)?;
                    added += n;
                    if let Some(b) = budget_left.as_mut() {
                        *b = b.saturating_sub(n);
                    }
                    let last = page.messages.last().unwrap();
                    cur.newest_time = last.time;
                    cur.newest_seq = last.seq;
                    cur.newest_msg_id = last.msg_id;
                    if !page.has_more {
                        break;
                    }
                    anchor = PageAnchor::After(Cursor {
                        time: last.time,
                        seq: last.seq,
                        msg_id: last.msg_id,
                    });
                }
                self.save_cursor(session, &cur)?;
                return Ok((added, truncated, damaged));
            }
        }

        // 2) 首次或未完成：需要向旧补齐
        let mut cur = match cursor.take() {
            Some(c) => c,
            None => {
                let want = match budget_left {
                    Some(0) => return Ok((added, true, damaged)),
                    Some(n) => page_size.min(n),
                    None => page_size,
                };
                let page = db.fetch_page(session, PageAnchor::Latest, want)?;
                damaged |= page.damaged;
                if page.messages.is_empty() {
                    let empty = SessionCursor {
                        complete: true,
                        newest_time: 0,
                        newest_seq: 0,
                        newest_msg_id: 0,
                        oldest_time: 0,
                        oldest_seq: 0,
                        oldest_msg_id: 0,
                    };
                    self.save_cursor(session, &empty)?;
                    return Ok((added, false, damaged));
                }
                let n = self.insert_messages(&page.messages)?;
                added += n;
                if let Some(b) = budget_left.as_mut() {
                    *b = b.saturating_sub(n);
                }
                let newest = page.messages.last().unwrap();
                let oldest = page.messages.first().unwrap();
                let c = SessionCursor {
                    complete: !page.has_more,
                    newest_time: newest.time,
                    newest_seq: newest.seq,
                    newest_msg_id: newest.msg_id,
                    oldest_time: oldest.time,
                    oldest_seq: oldest.seq,
                    oldest_msg_id: oldest.msg_id,
                };
                self.save_cursor(session, &c)?;
                if c.complete {
                    return Ok((added, false, damaged));
                }
                if budget_left == Some(0) {
                    return Ok((added, true, damaged));
                }
                c
            }
        };

        if !cur.complete {
            loop {
                if budget_left == Some(0) {
                    self.save_cursor(session, &cur)?;
                    return Ok((added, true, damaged));
                }
                let want = match budget_left {
                    Some(n) => page_size.min(n),
                    None => page_size,
                };
                let anchor = PageAnchor::Before(Cursor {
                    time: cur.oldest_time,
                    seq: cur.oldest_seq,
                    msg_id: cur.oldest_msg_id,
                });
                let page = db.fetch_page(session, anchor, want)?;
                damaged |= page.damaged;
                if page.messages.is_empty() {
                    cur.complete = true;
                    break;
                }
                let n = self.insert_messages(&page.messages)?;
                added += n;
                if let Some(b) = budget_left.as_mut() {
                    *b = b.saturating_sub(n);
                }
                let oldest = page.messages.first().unwrap();
                cur.oldest_time = oldest.time;
                cur.oldest_seq = oldest.seq;
                cur.oldest_msg_id = oldest.msg_id;
                if !page.has_more {
                    cur.complete = true;
                    break;
                }
                self.save_cursor(session, &cur)?;
            }
            self.save_cursor(session, &cur)?;
        }
        let truncated = budget_left == Some(0) && !cur.complete;
        Ok((added, truncated, damaged))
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
            args.push(format!("%{}%", escape_like(&q.to_lowercase())).into());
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
