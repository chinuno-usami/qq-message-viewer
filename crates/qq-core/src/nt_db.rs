//! nt_msg.db 只读访问：会话索引、keyset 分页、坏页容错、搜索与统计。

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use rusqlite::types::Value;
use rusqlite::{params_from_iter, Connection};
use serde::Serialize;

use crate::aux_db::AuxData;
use crate::content::{parse_cached_messages_with_budget, parse_msg_body};
use crate::error::{CoreError, CoreResult};
use crate::key_provider::Passphrase;
use crate::model::{
    attach_forward_cache_with_status, message_plain_text, Message, Segment, Session, SessionId,
    SessionKind,
};
use crate::nt_sqlcipher::{has_hot_wal, open_database_connection, ReadOnlyConn};

const MSG_COLS: &str = "[40001],[40003],[40010],[40011],[40020],[40021],[40027],[40030],[40033],[40050],[40058],[40090],[40093],[40800],[40900]";
const MSG_COLS_LEGACY: &str = "[40001],[40003],[40010],[40011],[40020],[40021],[40027],[40030],[40033],[40050],[40058],[40090],[40093],[40800]";
/// 单次分页查询共享的缓存解析预算，避免一页多条大转发时总量失控。
const PAGE_CACHE_MESSAGE_BUDGET: usize = 1500;

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct Cursor {
    pub time: i64,
    pub seq: i64,
    pub msg_id: i64,
}

#[derive(Debug, Clone)]
pub enum PageAnchor {
    Latest,
    Before(Cursor),
    After(Cursor),
}

#[derive(Debug, Clone, Serialize)]
pub struct MessagePage {
    /// 始终按时间/序号升序返回（旧 → 新）
    pub messages: Vec<Message>,
    pub has_more: bool,
    /// 读取过程中是否跳过坏页/坏行
    pub damaged: bool,
    pub skipped: usize,
}

#[derive(Debug, Clone, Default)]
pub struct SearchFilter {
    pub keyword: Option<String>,
    pub sender_uid: Option<String>,
    pub sender_qq: Option<i64>,
    pub min_time: Option<i64>,
    pub max_time: Option<i64>,
}

#[derive(Debug, Clone, Serialize, Default)]
pub struct DbStats {
    pub path: String,
    pub sqlite_objects: i64,
    pub has_c2c: bool,
    pub has_group: bool,
    pub has_dataline: bool,
    pub c2c_count: Option<i64>,
    pub group_count: Option<i64>,
    pub dataline_count: Option<i64>,
    pub c2c_time_min: Option<i64>,
    pub c2c_time_max: Option<i64>,
    pub group_time_min: Option<i64>,
    pub group_time_max: Option<i64>,
    pub sessions_c2c: usize,
    pub sessions_group: usize,
    pub sessions_dataline: usize,
    pub damaged_sessions: usize,
    pub self_uid: Option<String>,
    pub self_uin: Option<i64>,
    pub hot_wal: Option<String>,
    pub aux_profiles: usize,
    pub aux_groups: usize,
    pub aux_members: usize,
    pub aux_warnings: Vec<String>,
}

#[derive(Debug, Clone, Default)]
struct RecentMeta {
    title: String,
    last_time: i64,
}

#[derive(Default)]
struct RecentIndex {
    by_key: HashMap<String, RecentMeta>,
}

struct RawRow {
    msg_id: i64,
    seq: i64,
    chat_type: i64,
    outer_type: i64,
    sender_uid: String,
    peer_uid: String,
    chat_id: i64,
    peer_qq: i64,
    sender_qq: i64,
    time: i64,
    date_bucket: i64,
    sender_card: String,
    sender_name: String,
    blob: Option<Vec<u8>>,
    cache_blob: Option<Vec<u8>>,
}

pub struct NtDatabase {
    path: PathBuf,
    conn: Box<dyn ReadOnlyConn>,
    pub aux: Arc<AuxData>,
    pub hot_wal: Option<PathBuf>,
    pub self_uid: Option<String>,
    pub self_uin: Option<i64>,
    has_c2c: bool,
    has_group: bool,
    has_dataline: bool,
    has_40900_c2c: bool,
    has_40900_group: bool,
    has_40900_dataline: bool,
    recent: RecentIndex,
    /// 容错分页时从 VFS 旁路取出的错误说明（最多保留 DAMAGE_NOTES_MAX 条）
    damage_notes: Mutex<Vec<String>>,
}

const DAMAGE_NOTES_MAX: usize = 64;

fn table_exists(conn: &Connection, table: &str) -> bool {
    conn.query_row(
        "SELECT 1 FROM sqlite_master WHERE type='table' AND name=?1 LIMIT 1",
        [table],
        |_| Ok(()),
    )
    .is_ok()
}

fn table_has_column(conn: &Connection, table: &str, column: &str) -> CoreResult<bool> {
    let pragma = format!("PRAGMA table_info({table})");
    let mut stmt = conn.prepare(&pragma).map_err(CoreError::classify_sqlite)?;
    let mut rows = stmt.query([]).map_err(CoreError::classify_sqlite)?;
    while let Some(row) = rows.next().map_err(CoreError::classify_sqlite)? {
        let name: String = row.get(1).map_err(CoreError::classify_sqlite)?;
        if name == column {
            return Ok(true);
        }
    }
    Ok(false)
}

fn val_str(v: Value) -> String {
    match v {
        Value::Text(s) => s,
        Value::Blob(b) => String::from_utf8_lossy(&b).to_string(),
        Value::Integer(i) => {
            if i != 0 {
                i.to_string()
            } else {
                String::new()
            }
        }
        Value::Real(r) => {
            if r != 0.0 {
                r.to_string()
            } else {
                String::new()
            }
        }
        Value::Null => String::new(),
    }
}
fn val_i64(v: Value) -> i64 {
    match v {
        Value::Integer(i) => i,
        Value::Real(r) => r as i64,
        Value::Text(s) => s.trim().parse().unwrap_or(0),
        _ => 0,
    }
}
fn row_val(row: &rusqlite::Row<'_>, idx: usize) -> Value {
    match row.get_ref(idx) {
        Ok(rusqlite::types::ValueRef::Null) | Err(_) => Value::Null,
        Ok(rusqlite::types::ValueRef::Integer(i)) => Value::Integer(i),
        Ok(rusqlite::types::ValueRef::Real(r)) => Value::Real(r),
        Ok(rusqlite::types::ValueRef::Text(b)) => {
            Value::Text(String::from_utf8_lossy(b).into_owned())
        }
        Ok(rusqlite::types::ValueRef::Blob(b)) => Value::Blob(b.to_vec()),
    }
}

fn load_recent(conn: &Connection) -> RecentIndex {
    let mut idx = RecentIndex::default();
    if !table_exists(conn, "recent_contact_v3_table") {
        return idx;
    }
    let q = "SELECT [40021],[40094],[40050] FROM recent_contact_v3_table";
    let Ok(mut stmt) = conn.prepare(q) else {
        return idx;
    };
    let Ok(rows) = stmt.query_map([], |r| {
        Ok((
            val_str(row_val(r, 0)),
            val_str(row_val(r, 1)),
            val_i64(row_val(r, 2)),
        ))
    }) else {
        return idx;
    };
    for (key, title, last_time) in rows.flatten() {
        if key.is_empty() {
            continue;
        }
        let e = idx.by_key.entry(key).or_default();
        if e.title.is_empty() {
            e.title = title;
        }
        if last_time > e.last_time {
            e.last_time = last_time;
        }
    }
    idx
}

impl NtDatabase {
    pub fn open(path: &Path, key: Option<&Passphrase>) -> CoreResult<Self> {
        Self::open_with_options(path, key, false)
    }

    /// 打开数据库。`ignore_hot_wal = true` 时显式忽略未合并的 `-wal`，
    /// 仅读取主库最后一次 checkpoint 的只读快照（可能缺少最新消息）。
    pub fn open_with_options(
        path: &Path,
        key: Option<&Passphrase>,
        ignore_hot_wal: bool,
    ) -> CoreResult<Self> {
        Self::open_internal(path, key, ignore_hot_wal, None)
    }

    /// 打开一个共享已加载辅助数据/本机身份的后台只读连接。
    ///
    /// UI 的后台任务（搜索、缓存同步、翻页）用它避免每次重扫 `c2c_msg_table`
    /// 推断本机身份、也避免重复解析 `profile_info.db` / `group_info.db`。
    pub fn open_shared(
        path: &Path,
        key: Option<&Passphrase>,
        ignore_hot_wal: bool,
        aux: Arc<AuxData>,
        self_uid: Option<String>,
        self_uin: Option<i64>,
    ) -> CoreResult<Self> {
        Self::open_internal(path, key, ignore_hot_wal, Some((aux, self_uid, self_uin)))
    }

    fn open_internal(
        path: &Path,
        key: Option<&Passphrase>,
        ignore_hot_wal: bool,
        shared: Option<(Arc<AuxData>, Option<String>, Option<i64>)>,
    ) -> CoreResult<Self> {
        if !path.is_file() {
            return Err(CoreError::Io(std::io::Error::new(
                std::io::ErrorKind::NotFound,
                format!("找不到数据库文件: {}", path.display()),
            )));
        }
        let hot_wal = has_hot_wal(path);
        if let Some(wal) = &hot_wal {
            if !ignore_hot_wal {
                return Err(CoreError::HotWal {
                    path: path.display().to_string(),
                    wal: wal.display().to_string(),
                });
            }
        }
        let conn = open_database_connection(path, key)?;
        let has_c2c = table_exists(conn.conn(), "c2c_msg_table");
        let has_group = table_exists(conn.conn(), "group_msg_table");
        let has_dataline = table_exists(conn.conn(), "dataline_msg_table");
        if !has_c2c && !has_group && !has_dataline {
            return Err(CoreError::MissingTable(
                "c2c_msg_table / group_msg_table".into(),
            ));
        }
        let mut open_notes = Vec::new();
        let mut detect_40900 = |table: &str, exists: bool| -> bool {
            if !exists {
                return false;
            }
            match table_has_column(conn.conn(), table, "40900") {
                Ok(v) => v,
                Err(e) => {
                    open_notes.push(format!(
                        "检测 {table} 的 40900 列失败，已按旧版结构继续读取: {e}"
                    ));
                    false
                }
            }
        };
        let has_40900_c2c = detect_40900("c2c_msg_table", has_c2c);
        let has_40900_group = detect_40900("group_msg_table", has_group);
        let has_40900_dataline = detect_40900("dataline_msg_table", has_dataline);
        drop(detect_40900);
        let (aux, self_uid, self_uin) = match shared {
            Some((aux, uid, uin)) => (aux, uid, uin),
            None => {
                let aux = AuxData::load_dir(path.parent().unwrap_or_else(|| Path::new(".")), key);
                let (uid, uin) = detect_self_identity(conn.conn(), has_c2c);
                (Arc::new(aux), uid, uin)
            }
        };
        let recent = load_recent(conn.conn());
        Ok(Self {
            path: path.to_path_buf(),
            conn,
            aux,
            hot_wal,
            self_uid,
            self_uin,
            has_c2c,
            has_group,
            has_dataline,
            has_40900_c2c,
            has_40900_group,
            has_40900_dataline,
            recent,
            damage_notes: Mutex::new(open_notes),
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }
    /// 取出（并清空）容错读取期间记录的坏页/读取错误说明。
    pub fn take_damage_notes(&self) -> Vec<String> {
        self.damage_notes
            .lock()
            .map(|mut g| std::mem::take(&mut *g))
            .unwrap_or_default()
    }
    /// 把 VFS 最近错误写入 damage_notes，并清空 VFS 状态，避免残留误导后续错误映射。
    fn record_vfs_damage(&self) {
        if let Some((e, n)) = self.conn.take_vfs_error() {
            if let Ok(mut g) = self.damage_notes.lock() {
                if g.len() < DAMAGE_NOTES_MAX {
                    g.push(format!("{}（本次容错读取共 {} 次 VFS 错误）", e, n));
                }
            }
        }
    }
    pub fn has_c2c(&self) -> bool {
        self.has_c2c
    }
    pub fn has_group(&self) -> bool {
        self.has_group
    }
    pub fn has_dataline(&self) -> bool {
        self.has_dataline
    }
    pub fn connection(&self) -> &Connection {
        self.conn.conn()
    }

    pub fn set_self_identity(&mut self, uid: Option<String>, uin: Option<i64>) {
        self.self_uid = uid;
        self.self_uin = uin;
    }

    fn c2c_title(&self, peer_uid: &str, peer_qq: i64) -> String {
        if let Some(t) = self.aux.friend_display(peer_uid, peer_qq) {
            if !t.is_empty() {
                return t;
            }
        }
        if let Some(r) = self.recent.by_key.get(peer_uid) {
            if !r.title.is_empty() {
                return r.title.clone();
            }
        }
        if peer_qq != 0 {
            peer_qq.to_string()
        } else if !peer_uid.is_empty() {
            peer_uid.to_string()
        } else {
            "(未知会话)".into()
        }
    }

    fn group_title(&self, group_id: i64) -> String {
        if let Some(t) = self.aux.group_display(group_id) {
            if !t.is_empty() {
                return t;
            }
        }
        let key = group_id.to_string();
        if let Some(r) = self.recent.by_key.get(&key) {
            if !r.title.is_empty() {
                return r.title.clone();
            }
        }
        key
    }

    /// 列出全部会话（C2C / 群 / 数据线），按最后消息时间倒序。
    pub fn list_sessions(&self) -> CoreResult<Vec<Session>> {
        let mut sessions: Vec<Session> = Vec::new();
        let conn = self.conn.conn();
        if self.has_c2c {
            let sql = "SELECT [40027],[40021],max([40030]),count(*),max([40050]),max([40001]) FROM c2c_msg_table GROUP BY [40027],[40021]";
            match conn.prepare(sql) {
                Ok(mut stmt) => {
                    let rows = stmt.query_map([], |r| {
                        Ok((
                            val_i64(row_val(r, 0)),
                            val_str(row_val(r, 1)),
                            val_i64(row_val(r, 2)),
                            val_i64(row_val(r, 3)),
                            val_i64(row_val(r, 4)),
                            val_i64(row_val(r, 5)),
                        ))
                    });
                    match rows {
                        Ok(rows) => {
                            let mut had_err = false;
                            for row in rows {
                                match row {
                                    Ok((chat_id, peer_uid, peer_qq, count, last_time, last_id)) => {
                                        let title = self.c2c_title(&peer_uid, peer_qq);
                                        sessions.push(Session {
                                            id: SessionId {
                                                table: "c2c_msg_table".into(),
                                                chat_id,
                                                peer_uid,
                                                peer_qq,
                                            },
                                            kind: SessionKind::C2c,
                                            title,
                                            last_msg_time: last_time,
                                            last_msg_id: last_id,
                                            msg_count: count,
                                            damaged: false,
                                        });
                                    }
                                    Err(_) => {
                                        had_err = true;
                                        break;
                                    }
                                }
                            }
                            if had_err {
                                sessions.retain(|x| x.kind != SessionKind::C2c);
                                self.fallback_sessions(
                                    "c2c_msg_table",
                                    SessionKind::C2c,
                                    &mut sessions,
                                );
                            }
                        }
                        Err(_) => {
                            self.fallback_sessions("c2c_msg_table", SessionKind::C2c, &mut sessions)
                        }
                    }
                }
                Err(_) => self.fallback_sessions("c2c_msg_table", SessionKind::C2c, &mut sessions),
            }
        }
        if self.has_group {
            // 只使用覆盖索引 (40027,40003) 做 GROUP BY count(*)，避免对 1100 万行做表格页回表。
            let sql = "SELECT [40027], count(*) FROM group_msg_table GROUP BY [40027]";
            let mut counts: Option<Vec<(i64, i64)>> = None;
            if let Ok(mut stmt) = conn.prepare(sql) {
                if let Ok(rows) =
                    stmt.query_map([], |r| Ok((val_i64(row_val(r, 0)), val_i64(row_val(r, 1)))))
                {
                    let mut list = Vec::new();
                    let mut had_err = false;
                    for row in rows {
                        match row {
                            Ok(v) => list.push(v),
                            Err(_) => {
                                had_err = true;
                                break;
                            }
                        }
                    }
                    if !had_err {
                        counts = Some(list);
                    }
                }
            }
            match counts {
                Some(list) => {
                    let last_sql = "SELECT [40030],[40050],[40001] FROM group_msg_table WHERE [40027]=?1 ORDER BY [40003] DESC LIMIT 1";
                    for (chat_id, count) in list {
                        let (peer_qq, last_time, last_id, damaged) =
                            match conn.query_row(last_sql, [chat_id], |r| {
                                Ok((
                                    val_i64(row_val(r, 0)),
                                    val_i64(row_val(r, 1)),
                                    val_i64(row_val(r, 2)),
                                ))
                            }) {
                                Ok((qq, t, id)) => (qq, t, id, false),
                                Err(_) => (0, 0, 0, true),
                            };
                        sessions.push(self.make_group_session(
                            chat_id, peer_qq, count, last_time, last_id, damaged,
                        ));
                    }
                }
                None => {
                    self.fallback_sessions("group_msg_table", SessionKind::Group, &mut sessions)
                }
            }
        }
        if self.has_dataline {
            let sql = "SELECT [40027],[40021],max([40030]),count(*),max([40050]),max([40001]) FROM dataline_msg_table GROUP BY [40027],[40021]";
            if let Ok(mut stmt) = conn.prepare(sql) {
                let rows = stmt.query_map([], |r| {
                    Ok((
                        val_i64(row_val(r, 0)),
                        val_str(row_val(r, 1)),
                        val_i64(row_val(r, 2)),
                        val_i64(row_val(r, 3)),
                        val_i64(row_val(r, 4)),
                        val_i64(row_val(r, 5)),
                    ))
                });
                if let Ok(rows) = rows {
                    for row in rows {
                        let Ok((chat_id, peer_uid, peer_qq, count, last_time, last_id)) = row
                        else {
                            continue;
                        };
                        let title = if !peer_uid.is_empty() {
                            peer_uid.clone()
                        } else {
                            "数据线".into()
                        };
                        sessions.push(Session {
                            id: SessionId {
                                table: "dataline_msg_table".into(),
                                chat_id,
                                peer_uid,
                                peer_qq,
                            },
                            kind: SessionKind::Dataline,
                            title,
                            last_msg_time: last_time,
                            last_msg_id: last_id,
                            msg_count: count,
                            damaged: false,
                        });
                    }
                }
            }
        }
        sessions.sort_by(|a, b| {
            b.last_msg_time
                .cmp(&a.last_msg_time)
                .then_with(|| a.title.cmp(&b.title))
        });
        Ok(sessions)
    }

    fn make_group_session(
        &self,
        chat_id: i64,
        peer_qq: i64,
        count: i64,
        last_time: i64,
        last_id: i64,
        damaged: bool,
    ) -> Session {
        let peer_uid = chat_id.to_string();
        let title = self.group_title(chat_id);
        Session {
            id: SessionId {
                table: "group_msg_table".into(),
                chat_id,
                peer_uid,
                peer_qq: if peer_qq != 0 { peer_qq } else { chat_id },
            },
            kind: SessionKind::Group,
            title,
            last_msg_time: last_time,
            last_msg_id: last_id,
            msg_count: count,
            damaged,
        }
    }

    /// 聚合查询触发坏页时：先取 distinct 会话键，再逐会话统计；坏会话降级标记。
    fn fallback_sessions(&self, table: &str, kind: SessionKind, out: &mut Vec<Session>) {
        let conn = self.conn.conn();
        let mut ids: Vec<i64> = Vec::new();
        for q in [
            format!("SELECT DISTINCT [40027] FROM {table}"),
            format!("SELECT [40027] FROM {table} GROUP BY [40027]"),
        ] {
            if let Ok(mut stmt) = conn.prepare(&q) {
                if let Ok(rows) = stmt.query_map([], |r| Ok(val_i64(row_val(r, 0)))) {
                    let v: Vec<i64> = rows.flatten().filter(|x| *x != 0).collect();
                    if !v.is_empty() {
                        ids = v;
                        break;
                    }
                }
            }
        }
        ids.sort_unstable();
        ids.dedup();
        for chat_id in ids {
            let stat_sql = format!(
                "SELECT max([40030]),count(*),max([40050]),max([40001]),max([40021]) FROM {table} WHERE [40027]=?1"
            );
            let mut damaged = false;
            let (peer_qq, count, last_time, last_id, peer_uid) =
                match conn.query_row(&stat_sql, [chat_id], |r| {
                    Ok((
                        val_i64(row_val(r, 0)),
                        val_i64(row_val(r, 1)),
                        val_i64(row_val(r, 2)),
                        val_i64(row_val(r, 3)),
                        val_str(row_val(r, 4)),
                    ))
                }) {
                    Ok(v) => v,
                    Err(_) => {
                        damaged = true;
                        (0, 0, 0, 0, String::new())
                    }
                };
            match kind {
                SessionKind::C2c => {
                    let title = self.c2c_title(&peer_uid, peer_qq);
                    out.push(Session {
                        id: SessionId {
                            table: table.into(),
                            chat_id,
                            peer_uid,
                            peer_qq,
                        },
                        kind,
                        title,
                        last_msg_time: last_time,
                        last_msg_id: last_id,
                        msg_count: count,
                        damaged,
                    });
                }
                SessionKind::Group => {
                    let mut s = self
                        .make_group_session(chat_id, peer_qq, count, last_time, last_id, damaged);
                    if !peer_uid.is_empty() {
                        s.id.peer_uid = peer_uid;
                    }
                    out.push(s);
                }
                _ => {
                    out.push(Session {
                        id: SessionId {
                            table: table.into(),
                            chat_id,
                            peer_uid,
                            peer_qq,
                        },
                        kind,
                        title: if chat_id == 0 {
                            "数据线".into()
                        } else {
                            chat_id.to_string()
                        },
                        last_msg_time: last_time,
                        last_msg_id: last_id,
                        msg_count: count,
                        damaged,
                    });
                }
            }
        }
    }

    fn table_and_key_col(session: &Session) -> CoreResult<(&'static str, &'static str)> {
        match session.id.table.as_str() {
            "c2c_msg_table" => Ok(("c2c_msg_table", "[40050]")),
            "group_msg_table" => Ok(("group_msg_table", "[40003]")),
            "dataline_msg_table" => Ok(("dataline_msg_table", "[40003]")),
            other => Err(CoreError::MissingTable(other.to_string())),
        }
    }

    fn cursor_key(cursor: &Cursor, is_c2c: bool) -> i64 {
        if is_c2c {
            cursor.time
        } else {
            cursor.seq
        }
    }

    fn push_anchor_cond(
        col: &str,
        anchor: &PageAnchor,
        is_c2c: bool,
        args: &mut Vec<Value>,
    ) -> String {
        match anchor {
            PageAnchor::Latest => String::new(),
            PageAnchor::Before(c) => {
                let k = Self::cursor_key(c, is_c2c);
                args.push(Value::Integer(k));
                args.push(Value::Integer(k));
                args.push(Value::Integer(c.msg_id));
                format!(" AND ({col} < ? OR ({col} = ? AND [40001] < ?))")
            }
            PageAnchor::After(c) => {
                let k = Self::cursor_key(c, is_c2c);
                args.push(Value::Integer(k));
                args.push(Value::Integer(k));
                args.push(Value::Integer(c.msg_id));
                format!(" AND ({col} > ? OR ({col} = ? AND [40001] > ?))")
            }
        }
    }

    fn fetch_raw(
        &self,
        session: &Session,
        anchor: &PageAnchor,
        limit: usize,
    ) -> CoreResult<MessagePage> {
        let (table, key_col) = Self::table_and_key_col(session)?;
        let is_c2c = session.id.table == "c2c_msg_table";
        let mut args: Vec<Value> = vec![Value::Integer(session.id.chat_id)];
        let cond = Self::push_anchor_cond(key_col, anchor, is_c2c, &mut args);
        let order_dir = match anchor {
            PageAnchor::After(_) => "ASC",
            _ => "DESC",
        };
        args.push(Value::Integer((limit + 1) as i64));
        let conn = self.conn.conn();
        let has_cache_col = match table {
            "c2c_msg_table" => self.has_40900_c2c,
            "group_msg_table" => self.has_40900_group,
            "dataline_msg_table" => self.has_40900_dataline,
            _ => false,
        };
        let cols = if has_cache_col {
            MSG_COLS
        } else {
            MSG_COLS_LEGACY
        };
        let sql = format!(
            "SELECT {cols} FROM {table} WHERE [40027] = ?{cond} ORDER BY {key_col} {order_dir}, [40001] {order_dir} LIMIT ?"
        );
        let mut stmt = conn.prepare(&sql).map_err(CoreError::classify_sqlite)?;
        let mut rows = stmt
            .query(params_from_iter(args.iter()))
            .map_err(CoreError::classify_sqlite)?;
        let mut raw: Vec<RawRow> = Vec::new();
        while let Some(row) = rows.next().map_err(CoreError::classify_sqlite)? {
            raw.push(RawRow {
                msg_id: val_i64(row_val(row, 0)),
                seq: val_i64(row_val(row, 1)),
                chat_type: val_i64(row_val(row, 2)),
                outer_type: val_i64(row_val(row, 3)),
                sender_uid: val_str(row_val(row, 4)),
                peer_uid: val_str(row_val(row, 5)),
                chat_id: val_i64(row_val(row, 6)),
                peer_qq: val_i64(row_val(row, 7)),
                sender_qq: val_i64(row_val(row, 8)),
                time: val_i64(row_val(row, 9)),
                date_bucket: val_i64(row_val(row, 10)),
                sender_card: val_str(row_val(row, 11)),
                sender_name: val_str(row_val(row, 12)),
                blob: match row.get_ref(13) {
                    Ok(rusqlite::types::ValueRef::Blob(b)) => Some(b.to_vec()),
                    Ok(rusqlite::types::ValueRef::Text(b)) => Some(b.to_vec()),
                    _ => None,
                },
                cache_blob: match row.get_ref(14) {
                    Ok(rusqlite::types::ValueRef::Blob(b)) => Some(b.to_vec()),
                    Ok(rusqlite::types::ValueRef::Text(b)) => Some(b.to_vec()),
                    _ => None,
                },
            });
        }
        let has_more = raw.len() > limit;
        if has_more {
            raw.truncate(limit);
        }
        let mut cache_budget = PAGE_CACHE_MESSAGE_BUDGET;
        let mut messages: Vec<Message> = raw
            .into_iter()
            .map(|r| self.build_message(session, r, &mut cache_budget))
            .collect();
        if !matches!(anchor, PageAnchor::After(_)) {
            messages.reverse();
        }
        Ok(MessagePage {
            messages,
            has_more,
            damaged: false,
            skipped: 0,
        })
    }

    fn build_message(&self, session: &Session, r: RawRow, cache_budget: &mut usize) -> Message {
        let mut segments = match &r.blob {
            Some(b) if !b.is_empty() => match parse_msg_body(b) {
                Ok(segs) => segs,
                Err(_) => vec![Segment::Corrupted { msg_id: r.msg_id }],
            },
            _ => Vec::new(),
        };
        if let Some(cache) = r.cache_blob.as_deref() {
            let parsed = parse_cached_messages_with_budget(cache, cache_budget);
            attach_forward_cache_with_status(&mut segments, parsed.messages, parsed.truncated);
        }
        let mut sender_name = r.sender_name;
        let mut sender_card = r.sender_card;
        if session.kind == SessionKind::Group {
            if sender_card.is_empty() {
                if let Some(c) = self.aux.member_card(session.id.chat_id, &r.sender_uid) {
                    sender_card = c;
                }
            }
            if sender_name.is_empty() {
                if let Some(n) = self.aux.member_display(session.id.chat_id, &r.sender_uid) {
                    sender_name = n;
                }
            }
        }
        if sender_name.is_empty() {
            if let Some(n) = self.aux.friend_display(&r.sender_uid, r.sender_qq) {
                sender_name = n;
            }
        }
        let is_self = match (&self.self_uid, &self.self_uin) {
            (Some(su), _) if !su.is_empty() && !r.sender_uid.is_empty() => su == &r.sender_uid,
            (_, Some(sq)) if *sq != 0 && r.sender_qq != 0 => *sq == r.sender_qq,
            _ => false,
        };
        let sid = if session.id.chat_id == r.chat_id
            && (session.id.peer_uid == r.peer_uid || r.peer_uid.is_empty())
        {
            session.id.clone()
        } else {
            SessionId {
                table: session.id.table.clone(),
                chat_id: r.chat_id,
                peer_uid: if r.peer_uid.is_empty() {
                    session.id.peer_uid.clone()
                } else {
                    r.peer_uid
                },
                peer_qq: if r.peer_qq != 0 {
                    r.peer_qq
                } else {
                    session.id.peer_qq
                },
            }
        };
        Message {
            msg_id: r.msg_id,
            seq: r.seq,
            session: sid,
            time: r.time,
            date_bucket: r.date_bucket,
            sender_uid: r.sender_uid,
            sender_qq: r.sender_qq,
            sender_name,
            sender_card,
            is_self,
            outer_type: r.outer_type,
            chat_type: r.chat_type,
            segments,
        }
    }

    /// 分页读取。坏页自动缩小批次并跳过坏行，返回可读部分并标记 damaged。
    pub fn fetch_page(
        &self,
        session: &Session,
        anchor: PageAnchor,
        limit: usize,
    ) -> CoreResult<MessagePage> {
        if limit == 0 {
            return Ok(MessagePage {
                messages: Vec::new(),
                has_more: false,
                damaged: false,
                skipped: 0,
            });
        }
        let limit = limit.min(2000);
        match self.fetch_raw(session, &anchor, limit) {
            Ok(p) => Ok(p),
            Err(e) if e.is_corrupt() => self.fetch_tolerant(session, anchor, limit),
            Err(e) => Err(e),
        }
    }

    fn fetch_tolerant(
        &self,
        session: &Session,
        anchor: PageAnchor,
        limit: usize,
    ) -> CoreResult<MessagePage> {
        let is_c2c = session.id.table == "c2c_msg_table";
        let older = !matches!(anchor, PageAnchor::After(_));
        let mut current = anchor;
        let mut collected: Vec<Vec<Message>> = Vec::new();
        let mut remaining = limit;
        let mut batch = remaining.clamp(1, 64);
        let mut damaged = false;
        let mut skipped = 0usize;
        let mut has_more = false;
        let mut guard = 0usize;
        loop {
            if remaining == 0 || guard > limit * 4 + 128 {
                break;
            }
            guard += 1;
            let want = remaining.min(batch);
            match self.fetch_raw(session, &current, want) {
                Ok(page) => {
                    let n = page.messages.len();
                    has_more = page.has_more;
                    if n == 0 {
                        break;
                    }
                    let next_cursor = if older {
                        // 最旧一条作为下一批 before 锚点
                        let m = page.messages.first().unwrap();
                        Cursor {
                            time: m.time,
                            seq: m.seq,
                            msg_id: m.msg_id,
                        }
                    } else {
                        let m = page.messages.last().unwrap();
                        Cursor {
                            time: m.time,
                            seq: m.seq,
                            msg_id: m.msg_id,
                        }
                    };
                    collected.push(page.messages);
                    remaining = remaining.saturating_sub(n);
                    if !page.has_more {
                        break;
                    }
                    current = if older {
                        PageAnchor::Before(next_cursor)
                    } else {
                        PageAnchor::After(next_cursor)
                    };
                    batch = remaining.clamp(1, 64);
                }
                Err(e) if e.is_corrupt() => {
                    damaged = true;
                    if batch > 1 {
                        batch = (batch / 2).max(1);
                        continue;
                    }
                    // 单行批次仍失败：尝试只读索引键跳过坏行
                    match self.key_only_next(session, &current, is_c2c, older) {
                        Ok(Some(bad)) => {
                            skipped += 1;
                            current = if older {
                                PageAnchor::Before(bad)
                            } else {
                                PageAnchor::After(bad)
                            };
                            batch = remaining.clamp(1, 64);
                        }
                        Ok(None) => {
                            // 索引中已无更多候选行：确实到头
                            has_more = false;
                            break;
                        }
                        Err(_) => {
                            // 连索引都读不出：无法确认是否到头，保守视为仍有更多（可重试）
                            has_more = true;
                            damaged = true;
                            break;
                        }
                    }
                }
                Err(e) => {
                    self.record_vfs_damage();
                    return Err(e);
                }
            }
        }
        // 容错读取结束：take 一次 VFS 错误写入说明
        self.record_vfs_damage();
        let mut messages: Vec<Message> = if older {
            collected.into_iter().rev().flatten().collect()
        } else {
            collected.into_iter().flatten().collect()
        };
        if messages.len() > limit {
            if older {
                let excess = messages.len() - limit;
                messages.drain(0..excess);
            } else {
                messages.truncate(limit);
            }
        }
        Ok(MessagePage {
            messages,
            has_more,
            damaged,
            skipped,
        })
    }

    /// 仅读索引键找下一个候选行（不读取可能损坏的表格页）。
    fn key_only_next(
        &self,
        session: &Session,
        anchor: &PageAnchor,
        is_c2c: bool,
        older: bool,
    ) -> CoreResult<Option<Cursor>> {
        let (table, key_col) = Self::table_and_key_col(session)?;
        let mut args: Vec<Value> = vec![Value::Integer(session.id.chat_id)];
        // 统一转换为 Before/After 条件
        let cond_anchor = match (anchor, older) {
            (PageAnchor::Latest, true) => PageAnchor::Latest,
            (PageAnchor::Before(c), true) => PageAnchor::Before(c.clone()),
            (PageAnchor::After(c), false) => PageAnchor::After(c.clone()),
            (PageAnchor::Latest, false) => PageAnchor::Latest,
            (PageAnchor::Before(c), false) => PageAnchor::After(c.clone()),
            (PageAnchor::After(c), true) => PageAnchor::Before(c.clone()),
        };
        let cond = Self::push_anchor_cond(key_col, &cond_anchor, is_c2c, &mut args);
        let dir = if older { "DESC" } else { "ASC" };
        let sql = format!(
            "SELECT {key_col},[40001] FROM {table} WHERE [40027] = ?{cond} ORDER BY {key_col} {dir}, [40001] {dir} LIMIT 1"
        );
        let conn = self.conn.conn();
        let mut stmt = conn.prepare(&sql).map_err(CoreError::classify_sqlite)?;
        let mut rows = stmt
            .query(params_from_iter(args.iter()))
            .map_err(CoreError::classify_sqlite)?;
        let mut out = None;
        if let Some(row) = rows.next().map_err(CoreError::classify_sqlite)? {
            let k = val_i64(row_val(row, 0));
            let msg_id = val_i64(row_val(row, 1));
            out = Some(if is_c2c {
                Cursor {
                    time: k,
                    seq: 0,
                    msg_id,
                }
            } else {
                Cursor {
                    time: 0,
                    seq: k,
                    msg_id,
                }
            });
        }
        Ok(out)
    }

    pub fn latest(&self, session: &Session, limit: usize) -> CoreResult<MessagePage> {
        self.fetch_page(session, PageAnchor::Latest, limit)
    }

    pub fn before(
        &self,
        session: &Session,
        cursor: &Cursor,
        limit: usize,
    ) -> CoreResult<MessagePage> {
        self.fetch_page(session, PageAnchor::Before(cursor.clone()), limit)
    }

    pub fn after(
        &self,
        session: &Session,
        cursor: &Cursor,
        limit: usize,
    ) -> CoreResult<MessagePage> {
        self.fetch_page(session, PageAnchor::After(cursor.clone()), limit)
    }

    /// 时间跳转：取目标时间之前（含）最近的一页消息。
    pub fn around_time(
        &self,
        session: &Session,
        timestamp: i64,
        limit: usize,
    ) -> CoreResult<MessagePage> {
        let (table, _key_col) = Self::table_and_key_col(session)?;
        let is_c2c = session.id.table == "c2c_msg_table";
        let conn = self.conn.conn();
        // 先找该时间点附近的键值（只查索引列），再转成 keyset 分页
        let cursor = if is_c2c {
            let sql = format!("SELECT [40050],[40001] FROM {table} WHERE [40027]=? AND [40050]<=? ORDER BY [40050] DESC,[40001] DESC LIMIT 1");
            conn.query_row(
                &sql,
                rusqlite::params![session.id.chat_id, timestamp],
                |r| Ok((val_i64(row_val(r, 0)), val_i64(row_val(r, 1)))),
            )
            .ok()
            .map(|(k, msg_id)| Cursor {
                time: k,
                seq: 0,
                msg_id,
            })
        } else {
            // 群聊/数据线按会话序号排序，历史数据量大：优先用 (40027,40058) 日期桶索引
            // 把扫描限制在目标当天，避免从最新一条一路倒扫到很久以前。
            let pair = match group_cursor_by_bucket(conn, table, session.id.chat_id, timestamp) {
                Ok(found) => found,
                Err(()) => {
                    let sql = format!("SELECT [40003],[40001] FROM {table} WHERE [40027]=? AND [40050]<=? ORDER BY [40003] DESC,[40001] DESC LIMIT 1");
                    conn.query_row(
                        &sql,
                        rusqlite::params![session.id.chat_id, timestamp],
                        |r| Ok((val_i64(row_val(r, 0)), val_i64(row_val(r, 1)))),
                    )
                    .ok()
                }
            };
            pair.map(|(k, msg_id)| Cursor {
                time: 0,
                seq: k,
                msg_id,
            })
        };
        match cursor {
            Some(c) => {
                // before 锚点是严格小于；把 msg_id 加 1 使锚点行本身包含在结果中
                let inclusive = Cursor {
                    msg_id: c.msg_id.saturating_add(1),
                    ..c
                };
                self.before(session, &inclusive, limit)
            }
            None => self.latest(session, limit),
        }
    }

    /// 精确消息定位：按主键 `[40001]` 找到消息所在位置，返回包含该消息及其前后上下文的一页。
    /// 若消息不存在或不属于当前会话则返回 `Ok(None)`。
    pub fn around_message(
        &self,
        session: &Session,
        msg_id: i64,
        limit: usize,
    ) -> CoreResult<Option<(MessagePage, bool)>> {
        if msg_id <= 0 || limit == 0 {
            return Ok(None);
        }
        let (table, key_col) = Self::table_and_key_col(session)?;
        let is_c2c = session.id.table == "c2c_msg_table";
        let conn = self.conn.conn();
        let sql = format!("SELECT [40027],{key_col},[40001] FROM {table} WHERE [40001]=? LIMIT 1");
        let row = conn.query_row(&sql, rusqlite::params![msg_id], |r| {
            Ok((
                val_i64(row_val(r, 0)),
                val_i64(row_val(r, 1)),
                val_i64(row_val(r, 2)),
            ))
        });
        let (chat_id, key, id) = match row {
            Ok(v) => v,
            Err(rusqlite::Error::QueryReturnedNoRows) => return Ok(None),
            Err(e) => return Err(CoreError::classify_sqlite(e)),
        };
        if chat_id != session.id.chat_id {
            return Ok(None);
        }
        let cursor = if is_c2c {
            Cursor {
                time: key,
                seq: 0,
                msg_id: id,
            }
        } else {
            Cursor {
                time: 0,
                seq: key,
                msg_id: id,
            }
        };
        let older_limit = (limit / 2).max(1).min(limit);
        let newer_limit = limit.saturating_sub(older_limit);
        let inclusive = Cursor {
            msg_id: id.saturating_add(1),
            ..cursor.clone()
        };
        let older = self.before(session, &inclusive, older_limit)?;
        let mut messages = older.messages;
        let mut has_more_older = older.has_more;
        let has_more_newer;
        let mut damaged = older.damaged;
        let mut skipped = older.skipped;
        if newer_limit > 0 {
            let newer = self.after(session, &cursor, newer_limit)?;
            has_more_newer = newer.has_more;
            damaged |= newer.damaged;
            skipped += newer.skipped;
            messages.extend(newer.messages);
        } else {
            let last = cursor.clone();
            has_more_newer = !self.after(session, &last, 1)?.messages.is_empty();
        }
        if messages.is_empty() {
            has_more_older = false;
        }
        Ok(Some((
            MessagePage {
                messages,
                has_more: has_more_older,
                damaged,
                skipped,
            },
            has_more_newer,
        )))
    }

    /// 会话内搜索（后台线程调用；最新命中优先）。
    pub fn search_session(
        &self,
        session: &Session,
        filter: &SearchFilter,
        limit: usize,
    ) -> CoreResult<Vec<Message>> {
        if limit == 0 {
            return Ok(Vec::new());
        }
        let kw = filter
            .keyword
            .as_ref()
            .map(|s| s.to_lowercase())
            .filter(|s| !s.is_empty());
        let mut hits: Vec<Message> = Vec::new();
        let mut anchor = PageAnchor::Latest;
        let page_size = 256usize;
        loop {
            let page = match self.fetch_page(session, anchor.clone(), page_size) {
                Ok(p) => p,
                // 已有命中：返回部分结果，避免中途错误丢弃已找到的消息
                Err(_) if !hits.is_empty() => break,
                Err(e) => return Err(e),
            };
            if page.messages.is_empty() {
                break;
            }
            for msg in page.messages.iter().rev() {
                if let Some(k) = &kw {
                    let text = message_plain_text(msg).to_lowercase();
                    if !text.contains(k) {
                        continue;
                    }
                }
                if let Some(su) = &filter.sender_uid {
                    if su != &msg.sender_uid {
                        continue;
                    }
                }
                if let Some(sq) = filter.sender_qq {
                    if sq != msg.sender_qq {
                        continue;
                    }
                }
                if let Some(t) = filter.min_time {
                    if msg.time < t {
                        continue;
                    }
                }
                if let Some(t) = filter.max_time {
                    if msg.time > t {
                        continue;
                    }
                }
                hits.push(msg.clone());
                if hits.len() >= limit {
                    return Ok(hits);
                }
            }
            let oldest = page.messages.first().unwrap();
            anchor = PageAnchor::Before(Cursor {
                time: oldest.time,
                seq: oldest.seq,
                msg_id: oldest.msg_id,
            });
            if !page.has_more {
                break;
            }
        }
        Ok(hits)
    }

    /// 诊断统计（避免整表扫描 group 大表；坏页时可选字段为 None 或降级）。
    pub fn stats(&self) -> DbStats {
        let conn = self.conn.conn();
        let mut s = DbStats {
            path: self.path.display().to_string(),
            has_c2c: self.has_c2c,
            has_group: self.has_group,
            has_dataline: self.has_dataline,
            self_uid: self.self_uid.clone(),
            self_uin: self.self_uin,
            hot_wal: self.hot_wal.as_ref().map(|p| p.display().to_string()),
            aux_profiles: self.aux.profiles.len(),
            aux_groups: self.aux.groups.len(),
            aux_members: self.aux.members.len(),
            aux_warnings: self.aux.warnings.clone(),
            ..Default::default()
        };
        s.sqlite_objects = conn
            .query_row("SELECT count(*) FROM sqlite_master", [], |r| r.get(0))
            .unwrap_or(0);
        if self.has_c2c {
            s.c2c_count = conn
                .query_row("SELECT count(*) FROM c2c_msg_table", [], |r| {
                    r.get::<_, i64>(0)
                })
                .ok();
            if let Ok((mn, mx)) = conn.query_row(
                "SELECT min([40050]),max([40050]) FROM c2c_msg_table",
                [],
                |r| Ok((r.get::<_, Option<i64>>(0)?, r.get::<_, Option<i64>>(1)?)),
            ) {
                s.c2c_time_min = mn;
                s.c2c_time_max = mx;
            }
        }
        if self.has_dataline {
            s.dataline_count = conn
                .query_row("SELECT count(*) FROM dataline_msg_table", [], |r| {
                    r.get::<_, i64>(0)
                })
                .ok();
        }
        let sessions = self.list_sessions().unwrap_or_default();
        // 大表统计由会话列表汇总，避免再扫描 1100 万行
        let mut group_total: i64 = 0;
        let mut group_max_time: Option<i64> = None;
        let mut group_min_time: Option<i64> = None;
        for sess in &sessions {
            match sess.kind {
                SessionKind::C2c => s.sessions_c2c += 1,
                SessionKind::Group => {
                    s.sessions_group += 1;
                    group_total += sess.msg_count.max(0);
                    if sess.last_msg_time > 0 {
                        group_max_time = Some(
                            group_max_time
                                .map_or(sess.last_msg_time, |v| v.max(sess.last_msg_time)),
                        );
                    }
                    if !sess.damaged {
                        let q = "SELECT [40050] FROM group_msg_table WHERE [40027]=?1 ORDER BY [40003] ASC LIMIT 1";
                        if let Ok(Some(t)) =
                            conn.query_row(q, [sess.id.chat_id], |r| r.get::<_, Option<i64>>(0))
                        {
                            group_min_time = Some(group_min_time.map_or(t, |v| v.min(t)));
                        }
                    }
                }
                SessionKind::Dataline => s.sessions_dataline += 1,
                SessionKind::Unknown => {}
            }
            if sess.damaged {
                s.damaged_sessions += 1;
            }
        }
        if self.has_group {
            s.group_count = Some(group_total);
            s.group_time_min = group_min_time;
            s.group_time_max = group_max_time;
        }
        s
    }

    /// 按发送者/时间范围筛选会话消息（流式分页，最多返回 limit 条）。
    pub fn filter_messages(
        &self,
        session: &Session,
        filter: &SearchFilter,
        limit: usize,
    ) -> CoreResult<Vec<Message>> {
        let kw = filter
            .keyword
            .as_ref()
            .map(|s| s.to_lowercase())
            .filter(|s| !s.is_empty());
        let has_other = filter.sender_uid.is_some()
            || filter.sender_qq.is_some()
            || filter.min_time.is_some()
            || filter.max_time.is_some();
        if kw.is_none() && !has_other {
            return Ok(self.latest(session, limit)?.messages);
        }
        self.search_session(session, filter, limit)
    }
}

/// 按 `[40058]` 日期桶索引定位 `[40050] <= timestamp` 的最新群消息键（`[40003]`,`[40001]`）。
///
/// 前置条件：`[40058]` 是该条消息本地日期桶（`<= [40050]`）。
/// - `Err(())`：前提不满足（列缺失、该会话没有非空桶值、桶值异常为 0 等），
///   由调用方回退到按 `[40003]` 倒序的原始查询；
/// - `Ok(None)`：桶数据可用且确认目标时间之前没有消息（目标早于最早一条）；
/// - `Ok(Some((seq, msg_id)))`：找到目标时间之前最新一条消息的键。
fn group_cursor_by_bucket(
    conn: &Connection,
    table: &str,
    chat_id: i64,
    timestamp: i64,
) -> Result<Option<(i64, i64)>, ()> {
    // 该会话是否真有可用的日期桶值（列不存在 / 无数据都视为不可用）
    let has_bucket_q =
        format!("SELECT 1 FROM {table} WHERE [40027]=?1 AND [40058] IS NOT NULL LIMIT 1");
    if conn
        .query_row(&has_bucket_q, [chat_id], |r| r.get::<_, i64>(0))
        .is_err()
    {
        return Err(());
    }
    let max_bucket_q =
        format!("SELECT max([40058]) FROM {table} WHERE [40027]=?1 AND [40058] <= ?2");
    let mut bucket: i64 = match conn.query_row(
        max_bucket_q.as_str(),
        rusqlite::params![chat_id, timestamp],
        |r| r.get::<_, Option<i64>>(0),
    ) {
        Ok(Some(b)) => b,
        Ok(None) => return Ok(None),
        Err(_) => return Err(()),
    };
    if bucket <= 0 {
        // 时间过小或桶值退化为 0（无日期区分能力），回退原始查询
        return Err(());
    }
    // 注意：不能在这里写 ORDER BY [40003] DESC，否则查询规划器会改走
    // (40027,40003) 索引从最新消息倒扫；不排序时等值条件 (40027,40058)
    // 让规划器走日期桶索引，只读出目标当天的行，再在内存里取最大 (seq,msg_id)。
    let day_q = format!(
        "SELECT [40003],[40001] FROM {table} WHERE [40027]=?1 AND [40058]=?2 AND [40050]<=?3"
    );
    let prev_q = format!("SELECT max([40058]) FROM {table} WHERE [40027]=?1 AND [40058] < ?2");
    // 正常情况下最多回退一天：目标时间恰好早于当天第一条消息时，取前一天最后一条。
    for _ in 0..3 {
        let mut stmt = match conn.prepare(&day_q) {
            Ok(s) => s,
            Err(_) => return Err(()),
        };
        let rows = match stmt.query_map(rusqlite::params![chat_id, bucket, timestamp], |r| {
            Ok((val_i64(row_val(r, 0)), val_i64(row_val(r, 1))))
        }) {
            Ok(rows) => rows,
            Err(_) => return Err(()),
        };
        let mut best: Option<(i64, i64)> = None;
        for row in rows {
            let key = match row {
                Ok(k) => k,
                Err(_) => return Err(()),
            };
            if best.is_none_or(|b| key > b) {
                best = Some(key);
            }
        }
        if let Some(v) = best {
            return Ok(Some(v));
        }
        let prev = match conn.query_row(prev_q.as_str(), rusqlite::params![chat_id, bucket], |r| {
            r.get::<_, Option<i64>>(0)
        }) {
            Ok(v) => v,
            Err(_) => return Err(()),
        };
        match prev {
            Some(p) if p > 0 && p < bucket => bucket = p,
            _ => return Ok(None),
        }
    }
    Err(())
}

fn detect_self_identity(conn: &Connection, has_c2c: bool) -> (Option<String>, Option<i64>) {
    if !has_c2c {
        return (None, None);
    }
    // 启发式：私聊表中出现在最多不同对端会话里的发送者 UID 即本机 UID
    let q = "SELECT [40020], count(distinct [40021]) c FROM c2c_msg_table WHERE [40020] IS NOT NULL AND [40020]<>'' GROUP BY [40020] ORDER BY c DESC LIMIT 1";
    let uid = conn
        .query_row(q, [], |r| Ok(val_str(row_val(r, 0))))
        .ok()
        .filter(|s| !s.is_empty());
    let uin = match &uid {
        Some(u) => conn.query_row(
            "SELECT [40033] FROM c2c_msg_table WHERE [40020]=?1 AND [40033] IS NOT NULL AND [40033]<>0 LIMIT 1",
            [u],
            |r| r.get::<_, i64>(0),
        ).ok(),
        None => None,
    };
    (uid, uin)
}

/// 统计 `40800` 元素类型分布（抽样或全表；调用方自行决定范围）。
pub fn segment_type_counts(
    db: &NtDatabase,
    table: &str,
    limit: Option<usize>,
) -> CoreResult<HashMap<i32, usize>> {
    let table = match table {
        "c2c_msg_table" | "group_msg_table" | "dataline_msg_table" => table,
        _ => return Err(CoreError::MissingTable(table.to_string())),
    };
    let mut counts: HashMap<i32, usize> = HashMap::new();
    let conn = db.connection();
    let sql = match limit {
        Some(n) => format!("SELECT [40800] FROM {table} LIMIT {}", n),
        None => format!("SELECT [40800] FROM {table}"),
    };
    let mut stmt = conn.prepare(&sql).map_err(CoreError::classify_sqlite)?;
    let mut rows = stmt.query([]).map_err(CoreError::classify_sqlite)?;
    while let Some(row) = rows.next().map_err(CoreError::classify_sqlite)? {
        let blob = match row_val(row, 0) {
            Value::Blob(b) => b,
            Value::Text(s) => s.into_bytes(),
            _ => continue,
        };
        if blob.is_empty() {
            continue;
        }
        if let Ok(fields) = crate::wire::parse_fields(&blob) {
            for f in fields {
                if f.number == 40800 && f.wire_type == 2 {
                    if let Ok(sub) = crate::wire::parse_fields(&f.bytes) {
                        if let Some(v) = sub.iter().find(|x| x.number == 45002 && x.wire_type == 0)
                        {
                            // 超出 i32 范围的类型值归为未知（-1），避免截断后误计入其它类型
                            let ty = i32::try_from(v.varint_value).unwrap_or(-1);
                            *counts.entry(ty).or_default() += 1;
                        }
                    }
                }
            }
        }
    }
    Ok(counts)
}

/// 用于生成/测试的会话辅助函数：从消息列表提取唯一发送者。
pub fn unique_senders(messages: &[Message]) -> HashSet<String> {
    messages
        .iter()
        .map(|m| m.sender_uid.clone())
        .filter(|s| !s.is_empty())
        .collect()
}
