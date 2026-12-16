//! 辅助库（profile_info.db / group_info.db）只读加载。
//! 只查询普通表，绝不触碰使用 pinyin_letter 分词器的 FTS5 虚表。

use std::collections::HashMap;
use std::path::Path;

use rusqlite::Connection;

use crate::key_provider::Passphrase;
use crate::nt_sqlcipher::open_database_connection;

#[derive(Debug, Clone, Default)]
pub struct ProfileInfo {
    pub uid: String,
    pub uin: i64,
    pub nickname: String,
    pub remark: String,
}

#[derive(Debug, Clone, Default)]
pub struct GroupInfo {
    pub group_id: i64,
    pub name: String,
    pub remark: String,
}

#[derive(Debug, Clone, Default)]
pub struct MemberInfo {
    pub card: String,
    pub nickname: String,
}

#[derive(Debug, Default, Clone)]
pub struct AuxData {
    pub profiles: HashMap<String, ProfileInfo>,
    pub profiles_by_uin: HashMap<i64, ProfileInfo>,
    pub groups: HashMap<i64, GroupInfo>,
    pub members: HashMap<(i64, String), MemberInfo>,
    pub warnings: Vec<String>,
}

fn table_exists(conn: &Connection, table: &str) -> bool {
    conn.query_row(
        "SELECT 1 FROM sqlite_master WHERE type='table' AND name=?1 LIMIT 1",
        [table],
        |_| Ok(()),
    )
    .is_ok()
}

fn col_exists(conn: &Connection, table: &str, col: &str) -> bool {
    let q = format!("PRAGMA table_info({})", table.replace('"', "\"\""));
    let Ok(mut stmt) = conn.prepare(&q) else {
        return false;
    };
    let Ok(rows) = stmt.query_map([], |r| r.get::<_, String>(1)) else {
        return false;
    };
    for name in rows.flatten() {
        if name == col {
            return true;
        }
    }
    false
}

fn str_val(row: &rusqlite::Row<'_>, idx: usize) -> String {
    match row.get_ref(idx) {
        Ok(rusqlite::types::ValueRef::Text(b)) => String::from_utf8_lossy(b).to_string(),
        Ok(rusqlite::types::ValueRef::Blob(b)) => String::from_utf8_lossy(b).to_string(),
        Ok(rusqlite::types::ValueRef::Integer(v)) => {
            if v != 0 {
                v.to_string()
            } else {
                String::new()
            }
        }
        Ok(rusqlite::types::ValueRef::Real(r)) => {
            if r != 0.0 {
                r.to_string()
            } else {
                String::new()
            }
        }
        _ => String::new(),
    }
}
fn i64_val(row: &rusqlite::Row<'_>, idx: usize) -> i64 {
    match row.get_ref(idx) {
        Ok(rusqlite::types::ValueRef::Integer(v)) => v,
        Ok(rusqlite::types::ValueRef::Real(r)) => r as i64,
        Ok(rusqlite::types::ValueRef::Text(b)) => {
            String::from_utf8_lossy(b).trim().parse().unwrap_or(0)
        }
        _ => 0,
    }
}

impl AuxData {
    /// 收集行结果：失败行不再静默丢弃，而是统计后以一条汇总写入 warnings。
    fn collect_rows<T>(
        &mut self,
        what: &str,
        rows: impl Iterator<Item = rusqlite::Result<T>>,
    ) -> Vec<T> {
        let mut out = Vec::new();
        let mut failed = 0usize;
        let mut first_err: Option<String> = None;
        for r in rows {
            match r {
                Ok(v) => out.push(v),
                Err(e) => {
                    failed += 1;
                    if first_err.is_none() {
                        first_err = Some(e.to_string());
                    }
                }
            }
        }
        if failed > 0 {
            self.warnings.push(format!(
                "{}: {} 行读取失败（首个错误: {}）",
                what,
                failed,
                first_err.unwrap_or_default()
            ));
        }
        out
    }

    fn query_warn(&mut self, what: &str, e: rusqlite::Error) {
        self.warnings.push(format!("{}: 查询失败: {}", what, e));
    }
    /// 从主库同目录加载可选的 profile_info.db / group_info.db；失败仅记录警告。
    pub fn load_dir(dir: &Path, key: Option<&Passphrase>) -> Self {
        let mut data = AuxData::default();
        let profile = dir.join("profile_info.db");
        if profile.is_file() {
            if let Err(e) = data.load_profile_file(&profile, key) {
                data.warnings.push(format!("profile_info.db: {}", e));
            }
        }
        let group = dir.join("group_info.db");
        if group.is_file() {
            if let Err(e) = data.load_group_file(&group, key) {
                data.warnings.push(format!("group_info.db: {}", e));
            }
        }
        data
    }

    pub fn load_profile_file(
        &mut self,
        path: &Path,
        key: Option<&Passphrase>,
    ) -> Result<(), String> {
        let conn = open_database_connection(path, key).map_err(|e| e.to_string())?;
        let conn = conn.conn();
        for table in ["profile_info_v6", "profile_info_v2"] {
            if !table_exists(conn, table) {
                continue;
            }
            let q = format!("SELECT [1000],[1002],[20002],[20009] FROM {table}");
            let mut stmt = match conn.prepare(&q) {
                Ok(s) => s,
                Err(e) => {
                    self.query_warn(table, e);
                    continue;
                }
            };
            let rows = match stmt.query_map([], |r| {
                Ok(ProfileInfo {
                    uid: str_val(r, 0),
                    uin: i64_val(r, 1),
                    nickname: str_val(r, 2),
                    remark: str_val(r, 3),
                })
            }) {
                Ok(rows) => self.collect_rows(table, rows),
                Err(e) => {
                    self.query_warn(table, e);
                    continue;
                }
            };
            for p in rows {
                if p.uid.is_empty() {
                    continue;
                }
                // v6 优先；v2 只补充缺失字段
                let entry = self
                    .profiles
                    .entry(p.uid.clone())
                    .or_insert_with(|| p.clone());
                if entry.nickname.is_empty() {
                    entry.nickname = p.nickname.clone();
                }
                if entry.remark.is_empty() {
                    entry.remark = p.remark.clone();
                }
                if entry.uin == 0 {
                    entry.uin = p.uin;
                }
                if p.uin != 0 {
                    self.profiles_by_uin
                        .entry(p.uin)
                        .or_insert_with(|| p.clone());
                }
            }
        }
        if table_exists(conn, "buddy_list") {
            let q = "SELECT [1000],[1002] FROM buddy_list";
            let rows = conn.prepare(q).and_then(|mut stmt| {
                stmt.query_map([], |r| Ok((str_val(r, 0), i64_val(r, 1))))
                    .map(|rows| rows.collect::<Vec<_>>())
            });
            match rows {
                Err(e) => self.query_warn("buddy_list", e),
                Ok(rows) => {
                    for (uid, uin) in self.collect_rows("buddy_list", rows.into_iter()) {
                        if uid.is_empty() || uin == 0 {
                            continue;
                        }
                        if let Some(p) = self.profiles.get(&uid) {
                            self.profiles_by_uin.entry(uin).or_insert_with(|| p.clone());
                        }
                    }
                }
            }
        }
        Ok(())
    }

    pub fn load_group_file(&mut self, path: &Path, key: Option<&Passphrase>) -> Result<(), String> {
        let conn = open_database_connection(path, key).map_err(|e| e.to_string())?;
        let conn = conn.conn();
        for table in ["group_list", "group_detail_info_ver1"] {
            if !table_exists(conn, table) {
                continue;
            }
            let remark_col = if col_exists(conn, table, "60026") {
                "[60026]"
            } else {
                "NULL"
            };
            let q = format!("SELECT [60001],[60007],{remark_col} FROM {table}");
            let mut stmt = match conn.prepare(&q) {
                Ok(s) => s,
                Err(e) => {
                    self.query_warn(table, e);
                    continue;
                }
            };
            let rows = match stmt.query_map([], |r| {
                Ok(GroupInfo {
                    group_id: i64_val(r, 0),
                    name: str_val(r, 1),
                    remark: str_val(r, 2),
                })
            }) {
                Ok(rows) => self.collect_rows(table, rows),
                Err(e) => {
                    self.query_warn(table, e);
                    continue;
                }
            };
            for g in rows {
                if g.group_id == 0 {
                    continue;
                }
                let e = self.groups.entry(g.group_id).or_insert_with(|| g.clone());
                if e.name.is_empty() {
                    e.name = g.name.clone();
                }
                if e.remark.is_empty() {
                    e.remark = g.remark.clone();
                }
            }
        }
        if table_exists(conn, "group_member3") {
            let q = "SELECT [60001],[1000],[64003],[20002] FROM group_member3";
            let rows = conn.prepare(q).and_then(|mut stmt| {
                stmt.query_map([], |r| {
                    Ok((i64_val(r, 0), str_val(r, 1), str_val(r, 2), str_val(r, 3)))
                })
                .map(|rows| rows.collect::<Vec<_>>())
            });
            match rows {
                Err(e) => self.query_warn("group_member3", e),
                Ok(rows) => {
                    for (gid, uid, card, nick) in
                        self.collect_rows("group_member3", rows.into_iter())
                    {
                        if gid == 0 || uid.is_empty() {
                            continue;
                        }
                        self.members.insert(
                            (gid, uid),
                            MemberInfo {
                                card,
                                nickname: nick,
                            },
                        );
                    }
                }
            }
        }
        Ok(())
    }

    pub fn friend_display(&self, uid: &str, uin: i64) -> Option<String> {
        if !uid.is_empty() {
            if let Some(p) = self.profiles.get(uid) {
                if !p.remark.is_empty() {
                    return Some(p.remark.clone());
                }
                if !p.nickname.is_empty() {
                    return Some(p.nickname.clone());
                }
            }
        }
        if uin != 0 {
            if let Some(p) = self.profiles_by_uin.get(&uin) {
                if !p.remark.is_empty() {
                    return Some(p.remark.clone());
                }
                if !p.nickname.is_empty() {
                    return Some(p.nickname.clone());
                }
            }
        }
        None
    }

    pub fn friend_remark_or_nick(&self, uid: &str, uin: i64) -> Option<String> {
        self.friend_display(uid, uin)
    }

    pub fn group_display(&self, group_id: i64) -> Option<String> {
        let g = self.groups.get(&group_id)?;
        if !g.remark.is_empty() {
            return Some(g.remark.clone());
        }
        if !g.name.is_empty() {
            return Some(g.name.clone());
        }
        None
    }

    pub fn member_display(&self, group_id: i64, uid: &str) -> Option<String> {
        let m = self.members.get(&(group_id, uid.to_string()))?;
        if !m.card.is_empty() {
            return Some(m.card.clone());
        }
        if !m.nickname.is_empty() {
            return Some(m.nickname.clone());
        }
        None
    }

    pub fn member_card(&self, group_id: i64, uid: &str) -> Option<String> {
        let m = self.members.get(&(group_id, uid.to_string()))?;
        if !m.card.is_empty() {
            Some(m.card.clone())
        } else {
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn row_failures_are_summarized_in_warnings() {
        let mut data = AuxData::default();
        let rows: Vec<rusqlite::Result<i32>> = vec![
            Ok(1),
            Err(rusqlite::Error::InvalidQuery),
            Ok(2),
            Err(rusqlite::Error::InvalidQuery),
        ];
        let out = data.collect_rows("t", rows.into_iter());
        assert_eq!(out, vec![1, 2]);
        assert_eq!(data.warnings.len(), 1, "多行失败只写一条汇总");
        assert!(data.warnings[0].contains("2 行"));

        let ok: Vec<rusqlite::Result<i32>> = vec![Ok(3)];
        data.collect_rows("t2", ok.into_iter());
        assert_eq!(data.warnings.len(), 1, "全部成功不产生警告");
    }
}
