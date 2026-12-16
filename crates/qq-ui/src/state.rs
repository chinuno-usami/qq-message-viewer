//! UI 状态层：不依赖 GPUI，可在任何前端/测试中使用。
//! 负责数据库会话、分页缓存、搜索、媒体匹配与导出。

use std::collections::HashSet;
use std::path::Path;

use qq_core::error::CoreResult;
use qq_core::export::{export_html_file, export_mhtml_file};
use qq_core::key_provider::Passphrase;
use qq_core::media::{apply_media_index, MediaIndex};
use qq_core::model::{Message, Session, SessionKind};
use qq_core::nt_db::{Cursor, DbStats, MessagePage, NtDatabase, SearchFilter};
use qq_core::search_cache::{
    CacheBuildOptions, CacheBuildStats, CacheSearchFilter, CachedMessage, SearchCache,
};

/// 当前会话内存中最多保留的消息条数；超出后丢弃远端，滚动到边界可再加载。
pub const MAX_LOADED_MESSAGES: usize = 5000;

/// 导出会话到 HTML / MHTML（可在后台线程调用）。
pub fn export_to_file(
    path: &Path,
    session: &Session,
    messages: &[Message],
    mhtml: bool,
) -> CoreResult<()> {
    if mhtml {
        export_mhtml_file(path, session, messages)
    } else {
        export_html_file(path, session, messages)
    }
}

/// 精确跳转/时间跳转的后台查询结果。
pub enum JumpTarget {
    /// 按 msg_id 精确命中（附 has_more_newer）。
    Message(MessagePage, bool),
    /// 未命中 msg_id，退化为时间定位（附 has_more_newer）。
    Time(MessagePage, bool),
}

pub struct UiState {
    pub db: Option<NtDatabase>,
    pub all_sessions: Vec<Session>,
    /// 经过筛选后的会话列表（UI 直接渲染）
    pub sessions: Vec<Session>,
    pub selected: Option<Session>,
    /// 当前会话消息，按时间/序号升序
    pub messages: Vec<Message>,
    pub page_size: usize,
    pub has_more_older: bool,
    pub has_more_newer: bool,
    pub damaged: bool,
    pub loading: bool,
    pub error: Option<String>,
    pub status: String,
    pub session_filter: String,
    pub kind_filter: Option<SessionKind>,
    pub search_query: String,
    pub search_results: Vec<Message>,
    pub media_index: Option<MediaIndex>,
    pub show_media: bool,
    pub stats: Option<DbStats>,
    /// 可选的本地 FTS5 搜索缓存（由上层按路径打开/同步）
    pub search_cache: Option<SearchCache>,
    pub cache_results: Vec<CachedMessage>,
    /// 已加载消息的媒体定位版本；每次对已加载消息重新应用索引时递增（供 UI 失效缓存）
    pub media_rev: u64,
}

impl Default for UiState {
    fn default() -> Self {
        Self {
            db: None,
            all_sessions: Vec::new(),
            sessions: Vec::new(),
            selected: None,
            messages: Vec::new(),
            page_size: 60,
            has_more_older: false,
            has_more_newer: false,
            damaged: false,
            loading: false,
            error: None,
            status: String::new(),
            session_filter: String::new(),
            kind_filter: None,
            search_query: String::new(),
            search_results: Vec::new(),
            media_index: None,
            show_media: true,
            stats: None,
            search_cache: None,
            cache_results: Vec::new(),
            media_rev: 0,
        }
    }
}

impl std::fmt::Debug for UiState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("UiState")
            .field("sessions", &self.sessions.len())
            .field("selected", &self.selected.as_ref().map(|s| &s.title))
            .field("messages", &self.messages.len())
            .field("has_more_older", &self.has_more_older)
            .field("has_more_newer", &self.has_more_newer)
            .field("damaged", &self.damaged)
            .finish()
    }
}

fn same_session(a: &Session, b: &Session) -> bool {
    a.id.table == b.id.table && a.id.chat_id == b.id.chat_id && a.id.peer_uid == b.id.peer_uid
}

impl UiState {
    pub fn new() -> Self {
        Self::default()
    }

    /// 打开数据库（明文或加密均可），可选加载 nt_data 媒体索引并默认选中第一个会话。
    pub fn open(
        db_path: &Path,
        key: Option<&Passphrase>,
        nt_data: Option<&Path>,
    ) -> CoreResult<Self> {
        Self::open_with_options(db_path, key, nt_data, false)
    }

    /// 打开数据库；`ignore_hot_wal = true` 时忽略未合并的 WAL，仅读主库快照。
    pub fn open_with_options(
        db_path: &Path,
        key: Option<&Passphrase>,
        nt_data: Option<&Path>,
        ignore_hot_wal: bool,
    ) -> CoreResult<Self> {
        let db = NtDatabase::open_with_options(db_path, key, ignore_hot_wal)?;
        let all_sessions = db.list_sessions()?;
        let media_index = nt_data.filter(|p| p.is_dir()).map(MediaIndex::build);
        let mut state = Self {
            db: Some(db),
            all_sessions,
            media_index,
            ..Self::default()
        };
        state.rebuild_visible_sessions();
        state.status = format!(
            "已打开 {}（{} 个会话）",
            db_path.display(),
            state.all_sessions.len()
        );
        if let Some(first) = state.sessions.first().cloned() {
            let _ = state.select_session(first);
        }
        Ok(state)
    }

    /// 记录操作结果：失败时写入 `error`，成功时清除上一次遗留的错误。
    /// 各 `*_inner` 成功路径不会自行设置 `error`，因此成功时清空是安全的。
    fn record<T>(&mut self, res: CoreResult<T>) -> CoreResult<T> {
        match &res {
            Ok(_) => self.error = None,
            Err(e) => self.error = Some(e.to_string()),
        }
        res
    }

    /// 后台结果是否仍属于当前选中会话（用于丢弃切换会话后迟到的分页/跳转结果）。
    pub fn is_current_session(&self, session: &Session) -> bool {
        self.selected
            .as_ref()
            .map(|s| same_session(s, session))
            .unwrap_or(false)
    }

    pub fn session_key(session: &Session) -> String {
        format!(
            "{}:{}:{}",
            session.id.table, session.id.chat_id, session.id.peer_uid
        )
    }

    fn rebuild_visible_sessions(&mut self) {
        let kw = self.session_filter.trim().to_lowercase();
        self.sessions = self
            .all_sessions
            .iter()
            .filter(|s| {
                if let Some(k) = self.kind_filter {
                    if s.kind != k {
                        return false;
                    }
                }
                if kw.is_empty() {
                    return true;
                }
                s.title.to_lowercase().contains(&kw)
                    || s.id.peer_uid.to_lowercase().contains(&kw)
                    || s.id.peer_qq.to_string().contains(&kw)
                    || s.id.chat_id.to_string().contains(&kw)
            })
            .cloned()
            .collect();
    }

    pub fn refresh_sessions(&mut self) -> CoreResult<()> {
        let res = self.refresh_sessions_inner();
        self.record(res)
    }

    fn refresh_sessions_inner(&mut self) -> CoreResult<()> {
        let db = self
            .db
            .as_ref()
            .ok_or_else(|| qq_core::error::CoreError::NotNtDatabase("未打开数据库".into()))?;
        let all = db.list_sessions()?;
        self.all_sessions = all;
        self.rebuild_visible_sessions();
        if let Some(sel) = self.selected.clone() {
            if let Some(fresh) = self.all_sessions.iter().find(|s| same_session(s, &sel)) {
                self.selected = Some(fresh.clone());
            } else {
                // 选中会话已不存在：清空与之绑定的消息、搜索结果与加载状态
                self.selected = None;
                self.messages.clear();
                self.search_results.clear();
                self.has_more_older = false;
                self.has_more_newer = false;
                self.damaged = false;
                self.loading = false;
            }
        }
        self.status = format!("已刷新会话列表（{} 个会话）", self.all_sessions.len());
        Ok(())
    }

    pub fn set_session_filter(&mut self, text: &str) {
        self.session_filter = text.to_string();
        self.rebuild_visible_sessions();
    }

    pub fn set_kind_filter(&mut self, kind: Option<SessionKind>) {
        self.kind_filter = kind;
        self.rebuild_visible_sessions();
    }

    pub fn select_index(&mut self, index: usize) -> CoreResult<()> {
        let Some(s) = self.sessions.get(index).cloned() else {
            self.error = Some(format!("会话索引越界: {}", index));
            return Ok(());
        };
        self.select_session(s)
    }

    pub fn select_session(&mut self, session: Session) -> CoreResult<()> {
        let res = self.select_session_inner(session);
        self.record(res)
    }

    fn select_session_inner(&mut self, session: Session) -> CoreResult<()> {
        let limit = self.page_size;
        let page = {
            let db = self
                .db
                .as_ref()
                .ok_or_else(|| qq_core::error::CoreError::NotNtDatabase("未打开数据库".into()))?;
            db.latest(&session, limit)?
        };
        self.apply_selected_page(session, page);
        Ok(())
    }

    /// 应用后台取回的“选中会话首页”结果。
    pub fn apply_selected_page(&mut self, session: Session, mut page: MessagePage) -> usize {
        self.apply_media(&mut page.messages);
        let n = page.messages.len();
        self.selected = Some(session);
        self.messages = page.messages;
        self.has_more_older = page.has_more;
        self.has_more_newer = false;
        self.damaged = page.damaged;
        self.search_results.clear();
        self.loading = false;
        self.status = format!("已载入 {} 条消息", n);
        n
    }

    pub fn load_older(&mut self) -> CoreResult<usize> {
        let res = self.load_older_inner();
        self.record(res)
    }

    fn load_older_inner(&mut self) -> CoreResult<usize> {
        if !self.has_more_older || self.messages.is_empty() {
            return Ok(0);
        }
        let session = self
            .selected
            .clone()
            .ok_or_else(|| qq_core::error::CoreError::NotNtDatabase("未选择会话".into()))?;
        let first = self.messages.first().unwrap();
        let cursor = Cursor {
            time: first.time,
            seq: first.seq,
            msg_id: first.msg_id,
        };
        let limit = self.page_size;
        let page = {
            let db = self
                .db
                .as_ref()
                .ok_or_else(|| qq_core::error::CoreError::NotNtDatabase("未打开数据库".into()))?;
            db.before(&session, &cursor, limit)?
        };
        Ok(self.apply_older_page(page))
    }

    /// 当前会话更早一页的游标（供后台取数使用）。
    pub fn older_cursor(&self) -> Option<Cursor> {
        if !self.has_more_older {
            return None;
        }
        self.messages.first().map(|m| Cursor {
            time: m.time,
            seq: m.seq,
            msg_id: m.msg_id,
        })
    }

    /// 当前会话更新一页的游标（供后台取数使用）。
    pub fn newer_cursor(&self) -> Option<Cursor> {
        if !self.has_more_newer {
            return None;
        }
        self.messages.last().map(|m| Cursor {
            time: m.time,
            seq: m.seq,
            msg_id: m.msg_id,
        })
    }

    /// 应用后台取回的“更早一页”结果，返回本次取回条数。
    pub fn apply_older_page(&mut self, mut page: MessagePage) -> usize {
        self.apply_media(&mut page.messages);
        let added = page.messages.len();
        self.damaged |= page.damaged;
        // 新页只可能与当前头部重叠：只对边界附近去重，避免每次全量建集合
        let window = (added * 2).max(64).min(self.messages.len());
        let existing: HashSet<i64> = self.messages[..window].iter().map(|m| m.msg_id).collect();
        let older: Vec<Message> = page
            .messages
            .into_iter()
            .filter(|m| !existing.contains(&m.msg_id))
            .collect();
        // 空页或整页重复说明游标已无法前进，停止继续向旧加载，避免无限重复请求
        self.has_more_older = page.has_more && !older.is_empty();
        if !older.is_empty() {
            let current = std::mem::take(&mut self.messages);
            self.messages = older;
            self.messages.extend(current);
        }
        // 窗口化：超过上限时丢弃最新一端（可再通过“加载更新”取回）
        if self.messages.len() > MAX_LOADED_MESSAGES {
            self.messages.truncate(MAX_LOADED_MESSAGES);
            self.has_more_newer = true;
        }
        self.status = format!("已加载更早消息 +{}（共 {} 条）", added, self.messages.len());
        added
    }

    /// 带会话校验的 [`Self::apply_older_page`]：结果不属于当前会话时丢弃并返回 `None`。
    pub fn apply_older_page_for(&mut self, session: &Session, page: MessagePage) -> Option<usize> {
        if !self.is_current_session(session) {
            return None;
        }
        Some(self.apply_older_page(page))
    }

    pub fn load_newer(&mut self) -> CoreResult<usize> {
        let res = self.load_newer_inner();
        self.record(res)
    }

    fn load_newer_inner(&mut self) -> CoreResult<usize> {
        if !self.has_more_newer || self.messages.is_empty() {
            return Ok(0);
        }
        let session = self
            .selected
            .clone()
            .ok_or_else(|| qq_core::error::CoreError::NotNtDatabase("未选择会话".into()))?;
        let last = self.messages.last().unwrap();
        let cursor = Cursor {
            time: last.time,
            seq: last.seq,
            msg_id: last.msg_id,
        };
        let limit = self.page_size;
        let page = {
            let db = self
                .db
                .as_ref()
                .ok_or_else(|| qq_core::error::CoreError::NotNtDatabase("未打开数据库".into()))?;
            db.after(&session, &cursor, limit)?
        };
        Ok(self.apply_newer_page(page))
    }

    /// 应用后台取回的“更新一页”结果，返回本次取回条数。
    pub fn apply_newer_page(&mut self, mut page: MessagePage) -> usize {
        self.apply_media(&mut page.messages);
        let added = page.messages.len();
        self.damaged |= page.damaged;
        let len = self.messages.len();
        let window = (added * 2).max(64).min(len);
        let existing: HashSet<i64> = self.messages[len - window..]
            .iter()
            .map(|m| m.msg_id)
            .collect();
        let mut appended = 0usize;
        for m in page.messages {
            if !existing.contains(&m.msg_id) {
                self.messages.push(m);
                appended += 1;
            }
        }
        // 空页或整页重复说明游标已无法前进，停止继续向新加载
        self.has_more_newer = page.has_more && appended > 0;
        // 窗口化：超过上限时丢弃最旧一端（可再通过“加载更早”取回）
        if self.messages.len() > MAX_LOADED_MESSAGES {
            let drop_n = self.messages.len() - MAX_LOADED_MESSAGES;
            self.messages.drain(..drop_n);
            self.has_more_older = true;
        }
        self.status = format!("已加载更新消息 +{}（共 {} 条）", added, self.messages.len());
        added
    }

    /// 带会话校验的 [`Self::apply_newer_page`]：结果不属于当前会话时丢弃并返回 `None`。
    pub fn apply_newer_page_for(&mut self, session: &Session, page: MessagePage) -> Option<usize> {
        if !self.is_current_session(session) {
            return None;
        }
        Some(self.apply_newer_page(page))
    }

    pub fn jump_to_time(&mut self, timestamp: i64) -> CoreResult<()> {
        let res = self.jump_to_time_inner(timestamp);
        self.record(res)
    }

    fn jump_to_time_inner(&mut self, timestamp: i64) -> CoreResult<()> {
        let session = self
            .selected
            .clone()
            .ok_or_else(|| qq_core::error::CoreError::NotNtDatabase("未选择会话".into()))?;
        let limit = self.page_size;
        let (page, has_newer) = {
            let db = self
                .db
                .as_ref()
                .ok_or_else(|| qq_core::error::CoreError::NotNtDatabase("未打开数据库".into()))?;
            Self::fetch_time_page(db, &session, timestamp, limit)?
        };
        self.apply_time_jump(timestamp, page, has_newer);
        Ok(())
    }

    /// 供后台线程调用：查询时间点附近一页，并计算是否还有更新消息。
    pub fn fetch_time_page(
        db: &NtDatabase,
        session: &Session,
        timestamp: i64,
        limit: usize,
    ) -> CoreResult<(MessagePage, bool)> {
        let mut page = db.around_time(session, timestamp, limit)?;
        let has_newer = if let Some(last) = page.messages.last() {
            let c = Cursor {
                time: last.time,
                seq: last.seq,
                msg_id: last.msg_id,
            };
            !db.after(session, &c, 1)?.messages.is_empty()
        } else {
            false
        };
        page.has_more &= page.messages.len() >= limit;
        Ok((page, has_newer))
    }

    /// 供后台线程调用：按 msg_id 精确定位，未命中则退化到时间定位。
    pub fn fetch_jump_page(
        db: &NtDatabase,
        session: &Session,
        msg_id: i64,
        timestamp: i64,
        limit: usize,
    ) -> CoreResult<JumpTarget> {
        if msg_id > 0 {
            if let Some((page, has_newer)) = db.around_message(session, msg_id, limit)? {
                return Ok(JumpTarget::Message(page, has_newer));
            }
        }
        let (page, has_newer) = Self::fetch_time_page(db, session, timestamp, limit)?;
        Ok(JumpTarget::Time(page, has_newer))
    }

    /// 应用后台取回的“时间跳转”结果。
    /// 搜索结果属于同一会话，跳转后仍有效（点击搜索结果跳转时也走此路径），因此保留不清。
    pub fn apply_time_jump(&mut self, timestamp: i64, mut page: MessagePage, has_newer: bool) {
        self.apply_media(&mut page.messages);
        self.messages = page.messages;
        self.has_more_older = page.has_more;
        self.has_more_newer = has_newer;
        self.damaged = page.damaged;
        self.loading = false;
        self.status = if self.messages.is_empty() {
            format!("时间点 {} 附近没有消息", timestamp)
        } else {
            format!("已跳转到时间点 {}（{} 条）", timestamp, self.messages.len())
        };
    }

    /// 带会话校验的 [`Self::apply_time_jump`]：结果不属于当前会话时丢弃并返回 `false`。
    pub fn apply_time_jump_for(
        &mut self,
        session: &Session,
        timestamp: i64,
        page: MessagePage,
        has_newer: bool,
    ) -> bool {
        if !self.is_current_session(session) {
            return false;
        }
        self.apply_time_jump(timestamp, page, has_newer);
        true
    }

    /// 应用后台取回的精确跳转结果，返回目标消息在 `messages` 中的索引。
    pub fn apply_jump(&mut self, msg_id: i64, timestamp: i64, target: JumpTarget) -> usize {
        match target {
            JumpTarget::Message(mut page, has_newer) => {
                self.apply_media(&mut page.messages);
                let index = page
                    .messages
                    .iter()
                    .position(|m| m.msg_id == msg_id)
                    .unwrap_or_else(|| page.messages.len().saturating_sub(1));
                self.messages = page.messages;
                self.has_more_older = page.has_more;
                self.has_more_newer = has_newer;
                self.damaged = page.damaged;
                self.loading = false;
                self.error = None;
                self.status = if self.messages.is_empty() {
                    format!("未能载入消息 #{} 附近的内容", msg_id)
                } else {
                    format!(
                        "已定位到消息 #{}（第 {} 条，共 {} 条）",
                        msg_id,
                        index + 1,
                        self.messages.len()
                    )
                };
                index
            }
            JumpTarget::Time(page, has_newer) => {
                self.apply_time_jump(timestamp, page, has_newer);
                let index = self
                    .messages
                    .iter()
                    .rposition(|m| m.time <= timestamp)
                    .unwrap_or_else(|| self.messages.len().saturating_sub(1));
                self.status = if self.messages.is_empty() {
                    format!("未找到消息 #{}，该时间点附近也没有消息", msg_id)
                } else {
                    format!(
                        "未找到消息 #{}，已按时间定位到最近一条（第 {} 条）",
                        msg_id,
                        index + 1
                    )
                };
                index
            }
        }
    }

    /// 带会话校验的 [`Self::apply_jump`]：结果不属于当前会话时丢弃并返回 `None`。
    pub fn apply_jump_for(
        &mut self,
        session: &Session,
        msg_id: i64,
        timestamp: i64,
        target: JumpTarget,
    ) -> Option<usize> {
        if !self.is_current_session(session) {
            return None;
        }
        Some(self.apply_jump(msg_id, timestamp, target))
    }

    /// 跳转到指定会话并应用该会话内的精确/时间定位结果。
    pub fn apply_open_at_message(
        &mut self,
        session: Session,
        msg_id: i64,
        timestamp: i64,
        target: JumpTarget,
    ) -> usize {
        let same = self
            .selected
            .as_ref()
            .map(|s| same_session(s, &session))
            .unwrap_or(false);
        if !same {
            self.selected = Some(session);
            self.search_results.clear();
            self.loading = false;
        }
        self.apply_jump(msg_id, timestamp, target)
    }

    /// 在当前会话按关键词/发送者/时间范围搜索（同步；大库建议在后台线程调用）。
    pub fn search_current_with(
        &mut self,
        filter: &SearchFilter,
        limit: usize,
    ) -> CoreResult<usize> {
        let res = self.search_current_inner(filter.clone(), limit);
        self.record(res)
    }

    fn search_current_inner(&mut self, filter: SearchFilter, limit: usize) -> CoreResult<usize> {
        let session = self
            .selected
            .clone()
            .ok_or_else(|| qq_core::error::CoreError::NotNtDatabase("未选择会话".into()))?;
        let mut hits = {
            let db = self
                .db
                .as_ref()
                .ok_or_else(|| qq_core::error::CoreError::NotNtDatabase("未打开数据库".into()))?;
            db.search_session(&session, &filter, limit)?
        };
        self.apply_media(&mut hits);
        let n = hits.len();
        self.search_results = hits;
        self.status = format!("搜索完成，命中 {} 条", n);
        Ok(n)
    }

    pub fn search_current(&mut self, keyword: &str, limit: usize) -> CoreResult<usize> {
        self.search_query = keyword.to_string();
        let filter = SearchFilter {
            keyword: Some(keyword.to_string()),
            ..Default::default()
        };
        self.search_current_with(&filter, limit)
    }

    pub fn clear_search(&mut self) {
        self.search_query.clear();
        self.search_results.clear();
    }

    /// 应用后台搜索返回的本会话结果（自动套用当前媒体索引）。
    pub fn set_search_results(&mut self, query: String, mut hits: Vec<Message>) -> usize {
        self.apply_media(&mut hits);
        let n = hits.len();
        self.search_query = query;
        self.search_results = hits;
        self.error = None;
        self.status = format!("搜索完成，命中 {} 条", n);
        n
    }

    /// 应用后台缓存搜索返回的结果。
    pub fn set_cache_results(&mut self, query: String, hits: Vec<CachedMessage>) -> usize {
        let n = hits.len();
        self.search_query = query;
        self.cache_results = hits;
        self.error = None;
        self.status = format!("缓存搜索完成，命中 {} 条", n);
        n
    }

    /// 在当前会话中精确跳到指定消息，返回该消息在 `messages` 中的索引。
    /// `msg_id` 无效或不在当前会话时退化为按时间定位。
    pub fn jump_to_message_id(&mut self, msg_id: i64, timestamp: i64) -> CoreResult<usize> {
        let res = self.jump_to_message_id_inner(msg_id, timestamp);
        self.record(res)
    }

    fn jump_to_message_id_inner(&mut self, msg_id: i64, timestamp: i64) -> CoreResult<usize> {
        let session = self
            .selected
            .clone()
            .ok_or_else(|| qq_core::error::CoreError::NotNtDatabase("未选择会话".into()))?;
        let limit = self.page_size;
        let target = {
            let db = self
                .db
                .as_ref()
                .ok_or_else(|| qq_core::error::CoreError::NotNtDatabase("未打开数据库".into()))?;
            Self::fetch_jump_page(db, &session, msg_id, timestamp, limit)?
        };
        Ok(self.apply_jump(msg_id, timestamp, target))
    }

    /// 打开/创建本地 FTS5 搜索缓存。
    /// 挂上已在后台线程打开的搜索缓存（避免在 UI 线程打开 SQLite）。
    pub fn set_search_cache(&mut self, cache: SearchCache) {
        self.search_cache = Some(cache);
    }

    pub fn open_search_cache(&mut self, path: &Path) -> CoreResult<()> {
        let res = SearchCache::open(path).map(|c| {
            self.search_cache = Some(c);
        });
        self.record(res)
    }

    /// 将当前数据库增量同步到搜索缓存（大库应在后台线程调用）。
    pub fn sync_search_cache(
        &mut self,
        options: &CacheBuildOptions,
    ) -> CoreResult<CacheBuildStats> {
        let res =
            (|| {
                let db = self.db.as_ref().ok_or_else(|| {
                    qq_core::error::CoreError::NotNtDatabase("未打开数据库".into())
                })?;
                let cache = self.search_cache.as_mut().ok_or_else(|| {
                    qq_core::error::CoreError::NotNtDatabase("未打开搜索缓存".into())
                })?;
                cache.sync_db(db, options)
            })();
        self.record(res)
    }

    /// 在本地搜索缓存中检索，结果存入 `cache_results`。
    pub fn search_cached(
        &mut self,
        query: &str,
        filter: &CacheSearchFilter,
        limit: usize,
    ) -> CoreResult<usize> {
        let res = (|| {
            let cache = self
                .search_cache
                .as_ref()
                .ok_or_else(|| qq_core::error::CoreError::NotNtDatabase("未打开搜索缓存".into()))?;
            cache.search(query, filter, limit)
        })();
        match res {
            Ok(hits) => {
                let n = hits.len();
                self.cache_results = hits;
                self.error = None;
                self.status = format!("缓存搜索完成，命中 {} 条", n);
                Ok(n)
            }
            Err(e) => {
                self.error = Some(e.to_string());
                Err(e)
            }
        }
    }

    pub fn clear_cache_results(&mut self) {
        self.cache_results.clear();
    }

    /// 设置/替换媒体索引，并重新填充当前消息与搜索结果的本地路径。
    pub fn set_media_index(&mut self, idx: Option<MediaIndex>) {
        self.media_index = idx;
        if self.show_media {
            self.apply_media_to_loaded();
        }
    }

    /// 切换是否解析/显示媒体；重新应用索引以便首次加载时也生效。
    pub fn set_show_media(&mut self, show: bool) {
        self.show_media = show;
        if show {
            self.apply_media_to_loaded();
        }
    }

    fn apply_media_to_loaded(&mut self) {
        let Some(idx) = self.media_index.as_ref() else {
            return;
        };
        self.media_rev = self.media_rev.wrapping_add(1);
        for m in self.messages.iter_mut() {
            apply_media_index(m, idx);
        }
        for m in self.search_results.iter_mut() {
            apply_media_index(m, idx);
        }
    }

    /// 从搜索缓存结果跳转到对应会话与消息，返回目标消息在当前列表中的索引。
    pub fn open_session_at_message(
        &mut self,
        table_name: &str,
        chat_id: i64,
        msg_id: i64,
        timestamp: i64,
    ) -> CoreResult<usize> {
        let target = self
            .all_sessions
            .iter()
            .find(|s| s.id.table == table_name && s.id.chat_id == chat_id)
            .cloned();
        let Some(session) = target else {
            let msg = format!("未找到缓存结果对应的会话 {table_name}:{chat_id}");
            self.error = Some(msg.clone());
            return Err(qq_core::error::CoreError::NotNtDatabase(msg));
        };
        let limit = self.page_size;
        let target = {
            let db = self
                .db
                .as_ref()
                .ok_or_else(|| qq_core::error::CoreError::NotNtDatabase("未打开数据库".into()))?;
            Self::fetch_jump_page(db, &session, msg_id, timestamp, limit)?
        };
        Ok(self.apply_open_at_message(session, msg_id, timestamp, target))
    }

    /// 从搜索缓存结果跳转到对应会话与时间点。
    pub fn open_session_at_time(
        &mut self,
        table_name: &str,
        chat_id: i64,
        timestamp: i64,
    ) -> CoreResult<()> {
        self.open_session_at_message(table_name, chat_id, 0, timestamp)
            .map(|_| ())
    }

    pub fn refresh_stats(&mut self) -> Option<DbStats> {
        let stats = self.db.as_ref().map(|db| db.stats());
        self.stats = stats.clone();
        stats
    }

    pub fn export_html(&self, path: &Path, mhtml: bool) -> CoreResult<()> {
        let (session, messages) = self.export_snapshot()?;
        export_to_file(path, &session, &messages, mhtml)
    }

    /// 为后台导出拷贝当前会话与已加载消息（避免在 UI 线程做文件 IO）。
    pub fn export_snapshot(&self) -> CoreResult<(Session, Vec<Message>)> {
        let session = self
            .selected
            .clone()
            .ok_or_else(|| qq_core::error::CoreError::NotNtDatabase("未选择会话".into()))?;
        Ok((session, self.messages.clone()))
    }

    fn apply_media(&self, messages: &mut [Message]) {
        if !self.show_media {
            return;
        }
        if let Some(idx) = self.media_index.as_ref() {
            for m in messages.iter_mut() {
                apply_media_index(m, idx);
            }
        }
    }
}
