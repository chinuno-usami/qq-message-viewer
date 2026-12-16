use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use qq_core::model::SessionKind;
use qq_core::nt_db::SearchFilter;
use qq_core::search_cache::{CacheBuildOptions, CacheSearchFilter};
use qq_ui::UiState;
use rusqlite::Connection;

fn temp_dir(tag: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!(
        "qq-ui-test-{}-{}-{}",
        tag,
        std::process::id(),
        nanos
    ));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}
fn varint(mut v: u64) -> Vec<u8> {
    let mut out = Vec::new();
    loop {
        let mut b = (v & 0x7f) as u8;
        v >>= 7;
        if v != 0 {
            b |= 0x80;
        }
        out.push(b);
        if v == 0 {
            break;
        }
    }
    out
}
fn f_varint(num: u32, v: u64) -> Vec<u8> {
    let mut o = varint(((num as u64) << 3) | 0);
    o.extend(varint(v));
    o
}
fn f_bytes(num: u32, data: &[u8]) -> Vec<u8> {
    let mut o = varint(((num as u64) << 3) | 2);
    o.extend(varint(data.len() as u64));
    o.extend_from_slice(data);
    o
}
fn body_text(s: &str) -> Vec<u8> {
    let mut c = f_varint(45002, 1);
    c.extend(f_bytes(45101, s.as_bytes()));
    f_bytes(40800, &c)
}

fn build_db(dir: &Path) -> PathBuf {
    let path = dir.join("nt_msg.db");
    let conn = Connection::open(&path).unwrap();
    conn.execute_batch(
        r#"
CREATE TABLE c2c_msg_table(
  [40001] INTEGER PRIMARY KEY,
  [40003] INTEGER,[40010] INTEGER,[40011] INTEGER,
  [40020] TEXT,[40021] TEXT,[40027] INTEGER,[40030] INTEGER,
  [40033] INTEGER,[40050] INTEGER,[40058] INTEGER,
  [40090] TEXT,[40093] TEXT,[40800] BLOB
);
CREATE INDEX c2c_msg_table_idx40027_40050 ON c2c_msg_table([40027],[40050]);
"#,
    )
    .unwrap();
    let insert = "INSERT INTO c2c_msg_table VALUES (?1,?2,1,2,?3,?4,?5,?6,?7,?8,?9,'',?10,?11)";
    for i in 1..=5i64 {
        let sender = if i % 2 == 1 { "u_me" } else { "u_alice" };
        let qq = if i % 2 == 1 { 1 } else { 1001 };
        conn.execute(
            insert,
            rusqlite::params![
                i,
                i,
                sender,
                "u_alice",
                10i64,
                1001i64,
                qq,
                1000 + i * 1000,
                1000,
                "Alice",
                body_text(&format!("hello {}", i))
            ],
        )
        .unwrap();
    }
    // 第二个会话，确保 self_uid 启发式稳定
    conn.execute(
        insert,
        rusqlite::params![
            10i64,
            1i64,
            "u_me",
            "u_bob",
            11i64,
            1002i64,
            1i64,
            2000i64,
            2000i64,
            "Bob",
            body_text("second session")
        ],
    )
    .unwrap();
    drop(conn);
    path
}

#[test]
fn state_paging_search_and_export() {
    let dir = temp_dir("state");
    let path = build_db(&dir);
    let mut state = UiState::open(&path, None, None).unwrap();
    assert_eq!(state.all_sessions.len(), 2);
    assert_eq!(state.sessions.len(), 2);
    assert_eq!(state.selected.as_ref().unwrap().id.chat_id, 10);
    assert_eq!(state.messages.len(), 5);

    // 用小页大小重选，验证向旧/向新分页
    state.page_size = 2;
    let first = state.sessions[0].clone();
    state.select_session(first.clone()).unwrap();
    assert_eq!(state.messages.len(), 2);
    assert_eq!(state.messages[0].msg_id, 4);
    assert_eq!(state.messages[1].msg_id, 5);
    assert!(state.has_more_older);
    assert_eq!(state.load_older().unwrap(), 2);
    assert_eq!(
        state.messages.iter().map(|m| m.msg_id).collect::<Vec<_>>(),
        vec![2, 3, 4, 5]
    );
    assert_eq!(state.load_older().unwrap(), 1);
    assert_eq!(
        state.messages.iter().map(|m| m.msg_id).collect::<Vec<_>>(),
        vec![1, 2, 3, 4, 5]
    );

    // 时间跳转包含目标时间最近一页，并可向新加载
    state.jump_to_time(4000).unwrap();
    assert_eq!(
        state.messages.iter().map(|m| m.msg_id).collect::<Vec<_>>(),
        vec![2, 3]
    );
    assert!(state.has_more_older);
    assert!(state.has_more_newer);
    assert_eq!(state.load_newer().unwrap(), 2);
    assert_eq!(
        state.messages.iter().map(|m| m.msg_id).collect::<Vec<_>>(),
        vec![2, 3, 4, 5]
    );
    assert!(!state.has_more_newer);

    // 搜索
    assert_eq!(state.search_current("hello", 10).unwrap(), 5);
    assert_eq!(state.search_results[0].msg_id, 5);
    let filter = SearchFilter {
        keyword: Some("hello".into()),
        sender_uid: Some("u_me".into()),
        ..Default::default()
    };
    assert_eq!(state.search_current_with(&filter, 10).unwrap(), 3);
    state.clear_search();
    assert!(state.search_results.is_empty());

    // 会话筛选
    state.set_session_filter("Bob");
    assert_eq!(state.sessions.len(), 1);
    assert_eq!(state.sessions[0].id.chat_id, 11);
    state.set_session_filter("");
    state.set_kind_filter(Some(SessionKind::Group));
    assert!(state.sessions.is_empty());
    state.set_kind_filter(None);
    assert_eq!(state.sessions.len(), 2);

    // 导出 HTML
    state.select_session(first).unwrap();
    let out = dir.join("out.html");
    state.export_html(&out, false).unwrap();
    let html = std::fs::read_to_string(&out).unwrap();
    assert!(html.contains("hello 5"));
    assert!(html.contains("Alice"));
    // 刷新统计
    let stats = state.refresh_stats().unwrap();
    assert_eq!(stats.c2c_count, Some(6));
    assert_eq!(stats.sessions_c2c, 2);

    // FTS5 搜索缓存接入状态层
    let cache_path = dir.join("search-cache.sqlite");
    state.open_search_cache(&cache_path).unwrap();
    let build = state.sync_search_cache(&CacheBuildOptions::new()).unwrap();
    assert_eq!(build.messages_added, 6);
    assert_eq!(
        state
            .search_cached("hello", &CacheSearchFilter::default(), 10)
            .unwrap(),
        5
    );
    assert_eq!(state.cache_results[0].msg_id, 5);
    assert_eq!(
        state
            .search_cached("second", &CacheSearchFilter::default(), 10)
            .unwrap(),
        1
    );
    state.clear_cache_results();
    assert!(state.cache_results.is_empty());

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn jump_to_exact_message_and_from_cache() {
    let dir = temp_dir("jump-exact");
    let path = build_db(&dir);
    let mut state = UiState::open(&path, None, None).unwrap();
    state.page_size = 2;

    // 精确消息定位：目标消息在页内，且同时提供前后上下文
    let ix = state.jump_to_message_id(4, 5000).unwrap();
    assert_eq!(ix, 0);
    assert_eq!(
        state.messages.iter().map(|m| m.msg_id).collect::<Vec<_>>(),
        vec![4, 5]
    );
    assert!(state.has_more_older);
    assert!(!state.has_more_newer);

    let ix = state.jump_to_message_id(3, 5000).unwrap();
    assert_eq!(ix, 0);
    assert_eq!(
        state.messages.iter().map(|m| m.msg_id).collect::<Vec<_>>(),
        vec![3, 4]
    );
    assert!(state.has_more_older);
    assert!(state.has_more_newer);

    // 缓存结果跨会话精确定位到 msg_id，而不是只按时间近似
    let cache_path = dir.join("search-cache.sqlite");
    state.open_search_cache(&cache_path).unwrap();
    state.sync_search_cache(&CacheBuildOptions::new()).unwrap();
    assert_eq!(
        state
            .search_cached("second", &CacheSearchFilter::default(), 10)
            .unwrap(),
        1
    );
    let hit = state.cache_results[0].clone();
    let ix = state
        .open_session_at_message(&hit.table_name, hit.chat_id, hit.msg_id, hit.time)
        .unwrap();
    assert_eq!(state.selected.as_ref().unwrap().id.chat_id, 11);
    assert_eq!(state.messages[ix].msg_id, 10);

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn hot_wal_can_be_explicitly_ignored() {
    let dir = temp_dir("hot-wal");
    let path = build_db(&dir);
    let wal = PathBuf::from(format!("{}-wal", path.display()));
    std::fs::write(&wal, b"fake-wal-bytes").unwrap();

    assert!(UiState::open(&path, None, None).is_err());
    let state = UiState::open_with_options(&path, None, None, true).unwrap();
    assert_eq!(state.all_sessions.len(), 2);
    assert!(state.db.as_ref().unwrap().hot_wal.is_some());
    let _ = std::fs::remove_dir_all(&dir);
}

fn synthetic_page(ids: std::ops::Range<i64>, has_more: bool) -> qq_core::nt_db::MessagePage {
    let sid = qq_core::model::SessionId {
        table: "c2c_msg_table".into(),
        chat_id: 1,
        peer_uid: "u".into(),
        peer_qq: 1,
    };
    let messages = ids
        .map(|i| qq_core::model::Message {
            msg_id: i,
            seq: i,
            session: sid.clone(),
            time: i,
            date_bucket: 0,
            sender_uid: "u".into(),
            sender_qq: 1,
            sender_name: String::new(),
            sender_card: String::new(),
            is_self: false,
            outer_type: 2,
            chat_type: 1,
            segments: Vec::new(),
        })
        .collect();
    qq_core::nt_db::MessagePage {
        messages,
        has_more,
        damaged: false,
        skipped: 0,
    }
}

#[test]
fn loaded_messages_are_windowed() {
    use qq_ui::state::MAX_LOADED_MESSAGES;
    let session = qq_core::model::Session {
        id: qq_core::model::SessionId {
            table: "c2c_msg_table".into(),
            chat_id: 1,
            peer_uid: "u".into(),
            peer_qq: 1,
        },
        kind: SessionKind::C2c,
        title: "t".into(),
        last_msg_time: 0,
        last_msg_id: 0,
        msg_count: 0,
        damaged: false,
    };
    let mut st = UiState::new();
    let top = 1_000_000i64;
    st.apply_selected_page(session, synthetic_page(top - 500..top, true));
    // 不断加载更早，内存中条数不超过上限，最新端被裁掉并允许再加载更新
    let mut hi = top - 500;
    for _ in 0..20 {
        st.apply_older_page(synthetic_page(hi - 500..hi, true));
        hi -= 500;
    }
    assert_eq!(st.messages.len(), MAX_LOADED_MESSAGES);
    assert!(st.has_more_newer);
    assert_eq!(st.messages.first().unwrap().msg_id, hi);
    // 重叠页去重
    let first = st.messages.first().unwrap().msg_id;
    st.apply_older_page(synthetic_page(first - 10..first + 10, true));
    assert_eq!(st.messages.first().unwrap().msg_id, first - 10);
    let ids: std::collections::HashSet<i64> = st.messages.iter().map(|m| m.msg_id).collect();
    assert_eq!(ids.len(), st.messages.len());
    // 反向加载更新，最旧端被裁掉
    let mut lo = st.messages.last().unwrap().msg_id + 1;
    for _ in 0..20 {
        st.apply_newer_page(synthetic_page(lo..lo + 500, true));
        lo += 500;
    }
    assert_eq!(st.messages.len(), MAX_LOADED_MESSAGES);
    assert!(st.has_more_older);
    assert_eq!(st.messages.last().unwrap().msg_id, lo - 1);
}
