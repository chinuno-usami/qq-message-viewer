use std::fs::OpenOptions;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use aes::cipher::{BlockEncrypt, KeyInit};
use aes::Aes256;
use qq_core::error::CoreError;
use qq_core::key_provider::{derive_enc_key, pbkdf2_hmac_sha512, Passphrase};
use qq_core::model::{Segment, SessionKind};
use qq_core::nt_db::{NtDatabase, SearchFilter};
use qq_core::nt_sqlcipher::{CIPHER_PAGE_SIZE, NT_HEADER_LEN};
use qq_core::search_cache::{CacheBuildOptions, CacheSearchFilter, SearchCache};
use rusqlite::Connection;
use sha1::{Digest, Sha1};

fn temp_dir(tag: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!(
        "qq-core-test-{}-{}-{}",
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
    let mut out = varint((num as u64) << 3);
    out.extend(varint(v));
    out
}
fn f_bytes(num: u32, data: &[u8]) -> Vec<u8> {
    let mut out = varint(((num as u64) << 3) | 2);
    out.extend(varint(data.len() as u64));
    out.extend_from_slice(data);
    out
}
fn content_text(s: &str) -> Vec<u8> {
    let mut c = f_varint(45001, 1);
    c.extend(f_varint(45002, 1));
    c.extend(f_bytes(45101, s.as_bytes()));
    c
}
fn msg_body_text(s: &str) -> Vec<u8> {
    f_bytes(40800, &content_text(s))
}

const SCHEMA_SQL: &str = r#"
CREATE TABLE c2c_msg_table(
  [40001] INTEGER PRIMARY KEY,
  [40002] INTEGER,[40003] INTEGER,[40010] INTEGER,[40011] INTEGER,
  [40012] INTEGER,[40013] INTEGER,[40020] TEXT,[40026] INTEGER,[40021] TEXT,
  [40027] INTEGER,[40040] INTEGER,[40041] INTEGER,[40050] INTEGER,[40052] INTEGER,
  [40090] TEXT,[40093] TEXT,[40800] BLOB,[40900] BLOB,[40105] INTEGER,
  [40005] INTEGER,[40058] INTEGER,[40006] INTEGER,[40100] INTEGER,
  [40600] BLOB,[40060] INTEGER,[40850] INTEGER,[40851] INTEGER,
  [40601] BLOB,[40801] BLOB,[40605] BLOB,[40030] INTEGER,[40033] INTEGER,
  [40062] BLOB,[40083] INTEGER,[40084] INTEGER,[40008] INTEGER,[40009] INTEGER
);
CREATE INDEX c2c_msg_table_idx40027_40050 ON c2c_msg_table([40027],[40050]);
CREATE TABLE group_msg_table(
  [40001] INTEGER PRIMARY KEY,
  [40002] INTEGER,[40003] INTEGER,[40010] INTEGER,[40011] INTEGER,
  [40012] INTEGER,[40013] INTEGER,[40020] TEXT,[40026] INTEGER,[40021] TEXT,
  [40027] INTEGER,[40040] INTEGER,[40041] INTEGER,[40050] INTEGER,[40052] INTEGER,
  [40090] TEXT,[40093] TEXT,[40800] BLOB,[40900] BLOB,[40105] INTEGER,
  [40005] INTEGER,[40058] INTEGER,[40006] INTEGER,[40100] INTEGER,
  [40600] BLOB,[40060] INTEGER,[40850] INTEGER,[40851] INTEGER,
  [40601] BLOB,[40801] BLOB,[40605] BLOB,[40030] INTEGER,[40033] INTEGER,
  [40062] BLOB,[40083] INTEGER,[40084] INTEGER,[40008] INTEGER,[40009] INTEGER
);
CREATE INDEX group_msg_table_idx40027_40003 ON group_msg_table([40027],[40003]);
CREATE INDEX group_msg_table_idx40027_40058 ON group_msg_table([40027],[40058]);
CREATE TABLE dataline_msg_table(
  [40001] INTEGER PRIMARY KEY,[40003] INTEGER,[40010] INTEGER,[40011] INTEGER,
  [40020] TEXT,[40021] TEXT,[40027] INTEGER,[40030] INTEGER,[40033] INTEGER,
  [40050] INTEGER,[40058] INTEGER,[40090] TEXT,[40093] TEXT,[40800] BLOB
);
CREATE TABLE recent_contact_v3_table([40021] TEXT,[40094] TEXT,[40050] INTEGER);
"#;

#[allow(clippy::too_many_arguments)]
fn insert_msg(
    conn: &Connection,
    table: &str,
    id: i64,
    seq: i64,
    chat_id: i64,
    peer_uid: &str,
    sender_uid: &str,
    sender_qq: i64,
    peer_qq: i64,
    time: i64,
    outer: i64,
    card: &str,
    name: &str,
    blob: Option<&[u8]>,
) {
    let chat_type = if table == "group_msg_table" { 2 } else { 1 };
    let sql = format!("INSERT INTO {table} ([40001],[40003],[40010],[40011],[40020],[40021],[40027],[40030],[40033],[40050],[40058],[40090],[40093],[40800]) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14)");
    conn.execute(
        &sql,
        rusqlite::params![
            id,
            seq,
            chat_type,
            outer,
            sender_uid,
            peer_uid,
            chat_id,
            peer_qq,
            sender_qq,
            time,
            time / 86400 * 86400,
            card,
            name,
            blob
        ],
    )
    .unwrap();
}

fn build_aux(dir: &Path) {
    let p = dir.join("profile_info.db");
    let conn = Connection::open(&p).unwrap();
    conn.execute_batch("CREATE TABLE profile_info_v6([1000] TEXT PRIMARY KEY,[1001] TEXT,[1002] INTEGER,[20002] TEXT,[20009] TEXT);").unwrap();
    conn.execute(
        "INSERT INTO profile_info_v6 VALUES ('u_alice','a',1001,'AliceNick','阿丽丝备注')",
        [],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO profile_info_v6 VALUES ('u_bob','b',1002,'BobNick','')",
        [],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO profile_info_v6 VALUES ('u_me','me',1,'我自己','')",
        [],
    )
    .unwrap();
    drop(conn);

    let g = dir.join("group_info.db");
    let conn = Connection::open(&g).unwrap();
    conn.execute_batch(
        "CREATE TABLE group_list([60001] INTEGER PRIMARY KEY,[60007] TEXT,[60026] TEXT);",
    )
    .unwrap();
    conn.execute("INSERT INTO group_list VALUES (5001,'测试群','')", [])
        .unwrap();
    conn.execute_batch("CREATE TABLE group_member3([60001] INTEGER,[1000] TEXT,[64003] TEXT,[20002] TEXT,[1002] INTEGER);").unwrap();
    conn.execute(
        "INSERT INTO group_member3 VALUES (5001,'u_alice','群名片A','AliceNick',1001)",
        [],
    )
    .unwrap();
    drop(conn);
}

fn build_small_db(dir: &Path) -> PathBuf {
    build_aux(dir);
    let db_path = dir.join("nt_msg.db");
    let conn = Connection::open(&db_path).unwrap();
    // SQLCipher 4 每页保留 48 字节；真实库的明文页同样带 reserve，页 1 头部记录保留区大小。
    unsafe {
        let mut n: i32 = 48;
        let rc = rusqlite::ffi::sqlite3_file_control(
            conn.handle(),
            c"main".as_ptr() as *const _,
            38, // SQLITE_FCNTL_RESERVE_BYTES
            &mut n as *mut _ as *mut _,
        );
        assert_eq!(rc, 0, "set reserve bytes failed");
    }
    conn.execute_batch(SCHEMA_SQL).unwrap();
    // c2c: self u_me appears across 3 peers => heuristic picks u_me/qq=1
    insert_msg(
        &conn,
        "c2c_msg_table",
        1,
        1,
        10,
        "u_alice",
        "u_me",
        1,
        1001,
        1000,
        2,
        "",
        "我自己",
        Some(&msg_body_text("hello alice")),
    );
    insert_msg(
        &conn,
        "c2c_msg_table",
        2,
        2,
        10,
        "u_alice",
        "u_alice",
        1001,
        1001,
        2000,
        2,
        "",
        "Alice",
        Some(&msg_body_text("alice reply 你好")),
    );
    insert_msg(
        &conn,
        "c2c_msg_table",
        3,
        3,
        10,
        "u_alice",
        "u_me",
        1,
        1001,
        3000,
        2,
        "",
        "我自己",
        Some(&msg_body_text("third")),
    );
    insert_msg(
        &conn,
        "c2c_msg_table",
        4,
        1,
        11,
        "u_bob",
        "u_me",
        1,
        1002,
        1100,
        2,
        "",
        "我自己",
        Some(&msg_body_text("hi bob")),
    );
    insert_msg(
        &conn,
        "c2c_msg_table",
        5,
        1,
        12,
        "u_carol",
        "u_me",
        1,
        1003,
        1200,
        2,
        "",
        "我自己",
        Some(&msg_body_text("hi carol")),
    );
    // malformed + unknown + empty
    insert_msg(
        &conn,
        "c2c_msg_table",
        6,
        4,
        10,
        "u_alice",
        "u_alice",
        1001,
        1001,
        4000,
        2,
        "",
        "Alice",
        Some(&[0x80, 0x80]),
    );
    insert_msg(
        &conn,
        "c2c_msg_table",
        7,
        5,
        10,
        "u_alice",
        "u_alice",
        1001,
        1001,
        5000,
        2,
        "",
        "Alice",
        Some(&f_bytes(40800, &{
            let mut c = f_varint(45002, 99);
            c.extend(f_bytes(99999, b"raw"));
            c
        })),
    );
    insert_msg(
        &conn,
        "c2c_msg_table",
        8,
        6,
        10,
        "u_alice",
        "u_alice",
        1001,
        1001,
        6000,
        1,
        "",
        "Alice",
        None,
    );
    // group
    let group_body = {
        let mut c = f_varint(45002, 1);
        c.extend(f_bytes(45101, "群消息内容 hello".as_bytes()));
        f_bytes(40800, &c)
    };
    insert_msg(
        &conn,
        "group_msg_table",
        100,
        10,
        5001,
        "5001",
        "u_alice",
        1001,
        5001,
        7000,
        2,
        "",
        "Alice",
        Some(&group_body),
    );
    insert_msg(
        &conn,
        "group_msg_table",
        101,
        20,
        5001,
        "5001",
        "u_me",
        1,
        5001,
        8000,
        2,
        "",
        "我自己",
        Some(&msg_body_text("我在群里")),
    );
    // recent title for u_carol fallback
    conn.execute(
        "INSERT INTO recent_contact_v3_table VALUES ('u_carol','卡罗尔备注',1250)",
        [],
    )
    .unwrap();
    drop(conn);
    db_path
}

#[test]
fn sessions_titles_paging_and_aux() {
    let dir = temp_dir("small");
    let db_path = build_small_db(&dir);
    let db = NtDatabase::open(&db_path, None).unwrap();
    assert_eq!(db.self_uid.as_deref(), Some("u_me"));
    assert_eq!(db.self_uin, Some(1));

    let sessions = db.list_sessions().unwrap();
    assert_eq!(
        sessions
            .iter()
            .filter(|s| s.kind == SessionKind::C2c)
            .count(),
        3
    );
    assert_eq!(
        sessions
            .iter()
            .filter(|s| s.kind == SessionKind::Group)
            .count(),
        1
    );
    let alice = sessions
        .iter()
        .find(|s| s.id.table == "c2c_msg_table" && s.id.chat_id == 10)
        .unwrap();
    assert_eq!(alice.title, "阿丽丝备注");
    assert_eq!(alice.msg_count, 6);
    let bob = sessions.iter().find(|s| s.id.chat_id == 11).unwrap();
    assert_eq!(bob.title, "BobNick");
    let carol = sessions.iter().find(|s| s.id.chat_id == 12).unwrap();
    assert_eq!(carol.title, "卡罗尔备注");
    let group = sessions
        .iter()
        .find(|s| s.kind == SessionKind::Group)
        .unwrap();
    assert_eq!(group.id.chat_id, 5001);
    assert_eq!(group.title, "测试群");
    assert_eq!(group.msg_count, 2);

    // paging ascending, latest 02
    let page = db.latest(alice, 2).unwrap();
    assert_eq!(page.messages.len(), 2);
    assert!(page.has_more);
    assert_eq!(page.messages[0].msg_id, 7);
    assert_eq!(page.messages[1].msg_id, 8);
    // damaged / unknown / empty decode
    assert!(matches!(
        page.messages[0].segments[0],
        Segment::Unknown {
            content_type: 99,
            ..
        }
    ));
    assert!(page.messages[1].segments.is_empty());
    // reply with malformed in middle: fetch before id7 => id6 corrupt
    let before = db
        .before(
            alice,
            &qq_core::nt_db::Cursor {
                time: 6000,
                seq: 6,
                msg_id: 8,
            },
            3,
        )
        .unwrap();
    assert_eq!(
        before.messages.iter().map(|m| m.msg_id).collect::<Vec<_>>(),
        vec![3, 6, 7]
    );
    assert!(matches!(
        before.messages[1].segments[0],
        Segment::Corrupted { msg_id: 6 }
    ));
    // direction
    let self_msg = page.messages[1].clone();
    assert!(!self_msg.is_self);
    let first = db.latest(alice, 1).unwrap(); // id8
    assert!(!first.messages[0].is_self);
    let older = db
        .before(
            alice,
            &qq_core::nt_db::Cursor {
                time: 2000,
                seq: 2,
                msg_id: 2,
            },
            1,
        )
        .unwrap();
    assert_eq!(older.messages[0].msg_id, 1);
    assert!(older.messages[0].is_self);
    let after = db
        .after(
            alice,
            &qq_core::nt_db::Cursor {
                time: 2000,
                seq: 2,
                msg_id: 2,
            },
            2,
        )
        .unwrap();
    assert_eq!(
        after.messages.iter().map(|m| m.msg_id).collect::<Vec<_>>(),
        vec![3, 6]
    );

    // group member card from aux
    let gpage = db.latest(group, 5).unwrap();
    assert_eq!(gpage.messages.len(), 2);
    assert_eq!(gpage.messages[0].sender_card, "群名片A");
    assert_eq!(gpage.messages[0].sender_name, "Alice");
    assert!(gpage.messages[1].is_self);

    // search + sender filter
    let filter = SearchFilter {
        keyword: Some("alice".into()),
        ..Default::default()
    };
    let hits = db.search_session(alice, &filter, 10).unwrap();
    assert_eq!(
        hits.iter().map(|m| m.msg_id).collect::<Vec<_>>(),
        vec![2, 1]
    );
    let filter = SearchFilter {
        sender_uid: Some("u_alice".into()),
        keyword: Some("你好".into()),
        ..Default::default()
    };
    let hits = db.search_session(alice, &filter, 10).unwrap();
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].msg_id, 2);

    // around_time
    let ar = db.around_time(alice, 2500, 2).unwrap();
    assert_eq!(
        ar.messages.iter().map(|m| m.msg_id).collect::<Vec<_>>(),
        vec![1, 2]
    );

    // stats
    let st = db.stats();
    assert_eq!(st.sessions_c2c, 3);
    assert_eq!(st.sessions_group, 1);
    assert_eq!(st.aux_profiles, 3);
    assert_eq!(st.aux_groups, 1);

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn hot_wal_is_rejected_not_ignored() {
    let dir = temp_dir("wal");
    let db_path = build_small_db(&dir);
    let wal = PathBuf::from(format!("{}-wal", db_path.display()));
    std::fs::write(&wal, b"fake-wal-bytes").unwrap();
    let err = match NtDatabase::open(&db_path, None) {
        Ok(_) => panic!("expected HotWal error"),
        Err(e) => e,
    };
    assert!(matches!(err, CoreError::HotWal { .. }), "got {:?}", err);

    // 显式忽略 WAL 时仍可读取主库旧快照，并保留 hot_wal 提示。
    let db = NtDatabase::open_with_options(&db_path, None, true).unwrap();
    assert!(db.hot_wal.is_some());
    assert!(!db.list_sessions().unwrap().is_empty());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn corrupt_page_tolerant_paging() {
    let dir = temp_dir("corrupt");
    let auxdir = dir.clone();
    build_aux(&auxdir);
    let db_path = dir.join("nt_msg.db");
    let conn = Connection::open(&db_path).unwrap();
    // SQLCipher 4 每页保留 48 字节；真实库的明文页同样带 reserve，页 1 头部记录保留区大小。
    unsafe {
        let mut n: i32 = 48;
        let rc = rusqlite::ffi::sqlite3_file_control(
            conn.handle(),
            c"main".as_ptr() as *const _,
            38, // SQLITE_FCNTL_RESERVE_BYTES
            &mut n as *mut _ as *mut _,
        );
        assert_eq!(rc, 0, "set reserve bytes failed");
    }
    conn.execute_batch(SCHEMA_SQL).unwrap();
    conn.pragma_update(None, "page_size", 4096).unwrap();
    conn.execute_batch("BEGIN").unwrap();
    let payload = "x".repeat(200);
    let body = msg_body_text(&payload);
    for i in 1..=800i64 {
        insert_msg(
            &conn,
            "c2c_msg_table",
            i,
            i,
            77,
            "u_alice",
            if i % 3 == 0 { "u_me" } else { "u_alice" },
            if i % 3 == 0 { 1 } else { 1001 },
            1001,
            1000 + i * 10,
            2,
            "",
            "Alice",
            Some(&body),
        );
    }
    conn.execute_batch("COMMIT").unwrap();
    conn.execute("INSERT INTO c2c_msg_table ([40001],[40003],[40010],[40011],[40020],[40021],[40027],[40030],[40033],[40050],[40058],[40090],[40093],[40800]) SELECT 9000,1,1,2,'u_me','u_bob',78,1002,1,2000,0,'','',NULL", []).unwrap();
    conn.execute("INSERT INTO c2c_msg_table ([40001],[40003],[40010],[40011],[40020],[40021],[40027],[40030],[40033],[40050],[40058],[40090],[40093],[40800]) SELECT 9001,1,1,2,'u_me','u_carol',79,1003,1,2100,0,'','',NULL", []).unwrap();
    // find a leaf page of c2c_msg_table via dbstat
    let leaf: i64 = conn.query_row(
        "SELECT pageno FROM dbstat WHERE name='c2c_msg_table' AND pagetype='leaf' ORDER BY pageno LIMIT 1 OFFSET 1",
        [],
        |r| r.get(0),
    ).unwrap();
    drop(conn);
    // corrupt (zero) that leaf page
    {
        let mut f = OpenOptions::new()
            .read(true)
            .write(true)
            .open(&db_path)
            .unwrap();
        f.seek(SeekFrom::Start(((leaf - 1) * 4096) as u64)).unwrap();
        let zeros = vec![0u8; 4096];
        f.write_all(&zeros).unwrap();
        f.sync_all().unwrap();
    }
    let db = NtDatabase::open(&db_path, None).unwrap();
    let sessions = db.list_sessions().unwrap();
    let target = sessions
        .iter()
        .find(|s| s.id.chat_id == 77)
        .unwrap()
        .clone();
    let mut cursor: Option<qq_core::nt_db::Cursor> = None;
    let mut total = 0usize;
    let mut damaged = false;
    for _ in 0..20 {
        let page = match &cursor {
            None => db.latest(&target, 100).unwrap(),
            Some(c) => db.before(&target, c, 100).unwrap(),
        };
        if page.messages.is_empty() {
            break;
        }
        damaged |= page.damaged;
        total += page.messages.len();
        let first = page.messages.first().unwrap();
        cursor = Some(qq_core::nt_db::Cursor {
            time: first.time,
            seq: first.seq,
            msg_id: first.msg_id,
        });
        if !page.has_more && !page.damaged {
            break;
        }
    }
    assert!(
        damaged,
        "expected corrupt page to be detected and tolerated"
    );
    assert!(total > 100 && total <= 800, "readable messages={}", total);
    let _ = std::fs::remove_dir_all(&dir);
}

// ---------- synthetic SQLCipher 4 encryption for end-to-end decrypt test ----------

fn hmac_sha1(key: &[u8], ct: &[u8], iv: &[u8], pgno: u32) -> [u8; 20] {
    let mut k = [0u8; 64];
    k[..key.len()].copy_from_slice(key);
    let mut ipad = [0u8; 64];
    let mut opad = [0u8; 64];
    for i in 0..64 {
        ipad[i] = k[i] ^ 0x36;
        opad[i] = k[i] ^ 0x5c;
    }
    let mut inner = Sha1::new();
    inner.update(ipad);
    inner.update(ct);
    inner.update(iv);
    inner.update(pgno.to_le_bytes());
    let inner = inner.finalize();
    let mut outer = Sha1::new();
    outer.update(opad);
    outer.update(inner);
    let out = outer.finalize();
    let mut arr = [0u8; 20];
    arr.copy_from_slice(&out);
    arr
}

fn cbc_encrypt(key: &[u8; 32], iv: &[u8; 16], plain: &[u8]) -> Vec<u8> {
    let cipher = Aes256::new_from_slice(key).unwrap();
    let mut out = Vec::with_capacity(plain.len());
    let mut prev = *iv;
    for chunk in plain.as_chunks::<16>().0 {
        let mut block = [0u8; 16];
        for i in 0..16 {
            block[i] = chunk[i] ^ prev[i];
        }
        let ga = aes::cipher::generic_array::GenericArray::from_mut_slice(&mut block);
        cipher.encrypt_block(ga);
        out.extend_from_slice(&block);
        prev = block;
    }
    out
}

fn encrypt_nt_db(plain_path: &Path, out_path: &Path, pass: &[u8]) {
    let mut plain = Vec::new();
    std::fs::File::open(plain_path)
        .unwrap()
        .read_to_end(&mut plain)
        .unwrap();
    assert_eq!(plain.len() % CIPHER_PAGE_SIZE, 0);
    assert_eq!(&plain[..16], b"SQLite format 3\0");
    let salt = [0x5au8; 16];
    let enc_key = derive_enc_key(pass, &salt);
    let mut salt_hmac = salt;
    for b in salt_hmac.iter_mut() {
        *b ^= 0x3a;
    }
    let hk = pbkdf2_hmac_sha512(&enc_key, &salt_hmac, 2, 32);
    let mut hmac_key = [0u8; 32];
    hmac_key.copy_from_slice(&hk[..32]);
    let mut out = vec![0u8; NT_HEADER_LEN as usize];
    // 1024 字节自定义头（样本为任意格式，这里填 0）
    for (idx, page) in plain.chunks(CIPHER_PAGE_SIZE).enumerate() {
        let pgno = (idx + 1) as u32;
        let iv = [(pgno as u8).wrapping_mul(7); 16];
        let (ct, mut raw) = if pgno == 1 {
            let ct = cbc_encrypt(&enc_key, &iv, &page[16..CIPHER_PAGE_SIZE - 48]);
            (ct, salt.to_vec())
        } else {
            (
                cbc_encrypt(&enc_key, &iv, &page[..CIPHER_PAGE_SIZE - 48]),
                Vec::new(),
            )
        };
        raw.extend_from_slice(&ct);
        raw.extend_from_slice(&iv);
        let mac = hmac_sha1(&hmac_key, &ct, &iv, pgno);
        raw.extend_from_slice(&mac);
        raw.extend_from_slice(&[0u8; 12]);
        assert_eq!(raw.len(), CIPHER_PAGE_SIZE);
        out.extend_from_slice(&raw);
    }
    std::fs::write(out_path, out).unwrap();
}

#[test]
fn encrypted_db_open_and_wrong_key() {
    let dir = temp_dir("enc");
    let plain = build_small_db(&dir);
    let enc = dir.join("nt_enc.db");
    let pass = Passphrase::from_input("00112233445566778899aabbccddeeff").unwrap();
    encrypt_nt_db(&plain, &enc, pass.as_slice());

    // plain file must not start with sqlite magic
    let mut head = [0u8; 16];
    std::fs::File::open(&enc)
        .unwrap()
        .read_exact(&mut head)
        .unwrap();
    assert_ne!(&head, b"SQLite format 3\0");

    {
        let mut f = std::fs::File::open(&enc).unwrap();
        f.seek(SeekFrom::Start(NT_HEADER_LEN)).unwrap();
        let mut rawp = vec![0u8; CIPHER_PAGE_SIZE];
        f.read_exact(&mut rawp).unwrap();
        let mut salt = [0u8; 16];
        salt.copy_from_slice(&rawp[..16]);
        let dec = qq_core::nt_sqlcipher::PageDecryptor::new(pass.as_slice(), salt);
        let got = dec.decrypt_page(1, &rawp).unwrap();
        let plain_bytes = std::fs::read(&plain).unwrap();
        assert_eq!(
            &got[..],
            &plain_bytes[..CIPHER_PAGE_SIZE],
            "decrypted page1 mismatch"
        );
    }
    let db = NtDatabase::open(&enc, Some(&pass)).unwrap();
    let sessions = db.list_sessions().unwrap();
    assert_eq!(sessions.len(), 4);
    let alice = sessions.iter().find(|s| s.id.chat_id == 10).unwrap();
    assert_eq!(alice.title, "阿丽丝备注");
    let page = db.latest(alice, 2).unwrap();
    assert_eq!(
        page.messages.iter().map(|m| m.msg_id).collect::<Vec<_>>(),
        vec![7, 8]
    );

    // wrong key
    let wrong = Passphrase::from_input("ffffffffffffffffffffffffffffffff").unwrap();
    let err = match NtDatabase::open(&enc, Some(&wrong)) {
        Ok(_) => panic!("expected wrong key error"),
        Err(e) => e,
    };
    assert!(matches!(err, CoreError::WrongKey(_)), "got {:?}", err);
    // missing key
    let err = match NtDatabase::open(&enc, None) {
        Ok(_) => panic!("expected missing key error"),
        Err(e) => e,
    };
    assert!(matches!(err, CoreError::MissingKey { .. }), "got {:?}", err);

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn search_cache_fts_incremental_and_resume() {
    let dir = temp_dir("cache");
    let db_path = build_small_db(&dir);
    let cache_path = dir.join("cache.sqlite");
    let mut cache = SearchCache::open(&cache_path).unwrap();
    let db = NtDatabase::open(&db_path, None).unwrap();

    // 首次全量同步
    let opts = CacheBuildOptions::new();
    let build = cache.sync_db(&db, &opts).unwrap();
    assert_eq!(build.messages_added, 10, "stats={:?}", cache.stats());
    assert_eq!(build.sessions_processed, 4);
    let st = cache.stats().unwrap();
    assert_eq!(st.messages, 10);
    assert_eq!(st.incomplete_sessions, 0);

    // 2 字中文走 LIKE fallback
    let hits = cache
        .search("你好", &CacheSearchFilter::default(), 10)
        .unwrap();
    assert_eq!(hits.iter().map(|m| m.msg_id).collect::<Vec<_>>(), vec![2]);
    assert_eq!(hits[0].text, "alice reply 你好");

    // >=3 字符走 FTS5 trigram，跨会话、按时间倒序
    let hits = cache
        .search("hello", &CacheSearchFilter::default(), 10)
        .unwrap();
    assert_eq!(
        hits.iter().map(|m| m.msg_id).collect::<Vec<_>>(),
        vec![100, 1]
    );
    let filter = CacheSearchFilter {
        table_name: Some("c2c_msg_table".into()),
        chat_id: Some(10),
        ..Default::default()
    };
    let hits = cache.search("hello", &filter, 10).unwrap();
    assert_eq!(hits.iter().map(|m| m.msg_id).collect::<Vec<_>>(), vec![1]);
    // 发送者/时间过滤
    let filter = CacheSearchFilter {
        sender_uid: Some("u_alice".into()),
        min_time: Some(1500),
        max_time: Some(2500),
        ..Default::default()
    };
    let hits = cache.search("alice", &filter, 10).unwrap();
    assert_eq!(hits.iter().map(|m| m.msg_id).collect::<Vec<_>>(), vec![2]);
    // LIKE 特殊字符不应泄漏通配符
    assert!(cache
        .search("100%", &CacheSearchFilter::default(), 10)
        .unwrap()
        .is_empty());

    // 追加新消息后增量同步只新增 1 条
    drop(db);
    {
        let conn = Connection::open(&db_path).unwrap();
        insert_msg(
            &conn,
            "c2c_msg_table",
            9,
            7,
            10,
            "u_alice",
            "u_alice",
            1001,
            1001,
            6500,
            2,
            "",
            "Alice",
            Some(&msg_body_text("new message 新增")),
        );
    }
    let db = NtDatabase::open(&db_path, None).unwrap();
    let build = cache.sync_db(&db, &opts).unwrap();
    assert_eq!(build.messages_added, 1, "stats={:?}", cache.stats());
    let hits = cache
        .search("新增", &CacheSearchFilter::default(), 10)
        .unwrap();
    assert_eq!(hits.iter().map(|m| m.msg_id).collect::<Vec<_>>(), vec![9]);
    drop(db);

    // 中断续传：max_messages=1 首次只拉 1 条且标 incomplete，再次 sync 补齐其余
    let mut cache2 = SearchCache::open_in_memory().unwrap();
    let opts = CacheBuildOptions {
        max_messages: Some(1),
        max_sessions: Some(1),
        page_size: 1,
    };
    let db = NtDatabase::open(&db_path, None).unwrap();
    let b1 = cache2.sync_db(&db, &opts).unwrap();
    assert_eq!(b1.messages_added, 1);
    assert!(b1.truncated);
    let st = cache2.stats().unwrap();
    assert_eq!(st.messages, 1);
    assert_eq!(st.incomplete_sessions, 1);
    let b2 = cache2.sync_db(&db, &CacheBuildOptions::new()).unwrap();
    assert_eq!(b2.messages_added, 10, "stats={:?}", cache2.stats());
    assert_eq!(cache2.stats().unwrap().incomplete_sessions, 0);
    assert_eq!(
        cache2
            .search("hello", &CacheSearchFilter::default(), 10)
            .unwrap()
            .len(),
        2
    );
    drop(db);

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn search_cache_rescans_recent_edits_and_versions_schema() {
    let dir = temp_dir("cache-rescan");
    let db_path = build_small_db(&dir);
    let cache_path = dir.join("cache.sqlite");
    {
        let mut cache = SearchCache::open(&cache_path).unwrap();
        let db = NtDatabase::open(&db_path, None).unwrap();
        cache.sync_db(&db, &CacheBuildOptions::new()).unwrap();
        assert_eq!(
            cache
                .search("hello alice", &CacheSearchFilter::default(), 10)
                .unwrap()
                .len(),
            1
        );
    }
    // 主库中消息 1 被编辑（内容变化）
    {
        let conn = Connection::open(&db_path).unwrap();
        conn.execute(
            "UPDATE c2c_msg_table SET [40800]=?1 WHERE [40001]=1",
            rusqlite::params![msg_body_text("edited content 已编辑")],
        )
        .unwrap();
    }
    {
        let mut cache = SearchCache::open(&cache_path).unwrap();
        let db = NtDatabase::open(&db_path, None).unwrap();
        let b = cache.sync_db(&db, &CacheBuildOptions::new()).unwrap();
        assert_eq!(b.messages_added, 0, "编辑不应计为新增");
        assert!(cache
            .search("hello alice", &CacheSearchFilter::default(), 10)
            .unwrap()
            .is_empty());
        let hits = cache
            .search("已编辑", &CacheSearchFilter::default(), 10)
            .unwrap();
        assert_eq!(hits.iter().map(|m| m.msg_id).collect::<Vec<_>>(), vec![1]);
        let hits = cache
            .search("edited content", &CacheSearchFilter::default(), 10)
            .unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(cache.stats().unwrap().messages, 10);
    }
    // 旧版本（user_version 不符）缓存打开时自动重建
    {
        let conn = Connection::open(&cache_path).unwrap();
        conn.execute_batch("PRAGMA user_version = 0;").unwrap();
    }
    {
        let mut cache = SearchCache::open(&cache_path).unwrap();
        assert_eq!(cache.stats().unwrap().messages, 0);
        let db = NtDatabase::open(&db_path, None).unwrap();
        let b = cache.sync_db(&db, &CacheBuildOptions::new()).unwrap();
        assert_eq!(b.messages_added, 10);
        // clear() 后 FTS 仍可用
        cache.clear().unwrap();
        assert_eq!(cache.stats().unwrap().messages, 0);
        assert!(cache
            .search("edited content", &CacheSearchFilter::default(), 10)
            .unwrap()
            .is_empty());
        cache.sync_db(&db, &CacheBuildOptions::new()).unwrap();
        assert_eq!(
            cache
                .search("edited content", &CacheSearchFilter::default(), 10)
                .unwrap()
                .len(),
            1
        );
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn open_shared_reuses_aux_and_self_identity() {
    let dir = temp_dir("shared");
    let db_path = build_small_db(&dir);
    let db = NtDatabase::open(&db_path, None).unwrap();
    assert_eq!(db.self_uid.as_deref(), Some("u_me"));
    assert_eq!(db.self_uin, Some(1));
    let aux = db.aux.clone();
    let sessions = db.list_sessions().unwrap();
    let group = sessions
        .iter()
        .find(|s| s.id.table == "group_msg_table")
        .unwrap()
        .clone();
    // 删除辅助库文件，证明 open_shared 不会重新解析 profile/group
    let _ = std::fs::remove_file(dir.join("profile_info.db"));
    let _ = std::fs::remove_file(dir.join("group_info.db"));
    let shared =
        NtDatabase::open_shared(&db_path, None, false, aux, db.self_uid.clone(), db.self_uin)
            .unwrap();
    assert_eq!(shared.self_uid, db.self_uid);
    assert_eq!(shared.self_uin, db.self_uin);
    let filter = SearchFilter {
        keyword: Some("hello".into()),
        ..Default::default()
    };
    let hits = shared.search_session(&group, &filter, 10).unwrap();
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].sender_card, "群名片A");
    // 本机身份被复用：u_me 的消息 is_self
    let filter = SearchFilter {
        keyword: Some("我在群里".into()),
        ..Default::default()
    };
    let hits = shared.search_session(&group, &filter, 10).unwrap();
    assert_eq!(hits.len(), 1);
    assert!(hits[0].is_self, "shared self identity should mark u_me");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn group_around_time_uses_date_bucket_index() {
    let dir = temp_dir("bucket");
    let db_path = dir.join("nt_msg.db");
    let conn = Connection::open(&db_path).unwrap();
    conn.execute_batch(SCHEMA_SQL).unwrap();
    let base: i64 = 1_704_038_400; // 某天 UTC+8 本地 0 点（且 > 0）
    let bucket = |day: i64| base + day * 86_400;
    for day in 0..3i64 {
        for k in 0..5i64 {
            let id = 1000 + day * 10 + k;
            let seq = day * 10 + k + 1;
            let time = bucket(day) + k * 3600 + 60;
            let body = msg_body_text(&format!("d{day}k{k}"));
            conn.execute(
                "INSERT INTO group_msg_table ([40001],[40003],[40010],[40011],[40020],[40021],[40027],[40030],[40033],[40050],[40058],[40090],[40093],[40800]) VALUES (?1,?2,2,2,?3,'5001',500,5001,1001,?4,?5,'','Alice',?6)",
                rusqlite::params![id, seq, format!("u_{}", 1000 + k), time, bucket(day), body],
            )
            .unwrap();
        }
    }
    // 查询计划确实使用 (40027,40058) 日期桶索引
    let plan: Vec<String> = conn
        .prepare("EXPLAIN QUERY PLAN SELECT [40003],[40001] FROM group_msg_table WHERE [40027]=?1 AND [40058]=?2 AND [40050]<=?3")
        .unwrap()
        .query_map(rusqlite::params![500i64, bucket(1), bucket(1) + 10], |r| r.get::<_, String>(3))
        .unwrap()
        .map(|r| r.unwrap())
        .collect();
    assert!(
        plan.iter().any(|p| p.contains("idx40027_40058")),
        "planner should use date bucket index, got: {:?}",
        plan
    );
    drop(conn);

    let db = NtDatabase::open(&db_path, None).unwrap();
    let session = db
        .list_sessions()
        .unwrap()
        .into_iter()
        .find(|s| s.id.table == "group_msg_table")
        .unwrap();
    let ids = |ts: i64, limit: usize| -> Vec<i64> {
        db.around_time(&session, ts, limit)
            .unwrap()
            .messages
            .iter()
            .map(|m| m.msg_id)
            .collect()
    };
    // 目标落在第 2 天 k=2 之后：应包含截至 1012 的最近 4 条
    let ts = bucket(1) + 2 * 3600 + 100;
    assert_eq!(ids(ts, 4), vec![1004, 1010, 1011, 1012]);
    // 目标早于第 2 天第一条：应回退到前一天最后一条 1004
    let ts = bucket(1) + 10;
    assert_eq!(ids(ts, 4), vec![1001, 1002, 1003, 1004]);
    // 目标早于全部消息：回退 latest（最后 limit 条）
    let ts = bucket(0) - 500;
    assert_eq!(ids(ts, 3), vec![1022, 1023, 1024]);
    // 目标恰为最后一条
    let ts = bucket(2) + 4 * 3600 + 60;
    assert_eq!(ids(ts, 2), vec![1023, 1024]);

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn weird_path_with_percent_space_and_unicode_opens() {
    let dir = temp_dir("weird %20 空格 中文");
    let _db_path = build_small_db(&dir);
    // 明文路径含 %20/空格/中文：URI 编码后不能被二次解码破坏
    let db = NtDatabase::open(&_db_path, None).unwrap();
    assert_eq!(db.list_sessions().unwrap().len(), 4);
    drop(db);
    // 加密路径同样含特殊字符（自研 VFS 走普通路径，不走 URI）
    let enc = dir.join("enc %20 中文.db");
    let pass = Passphrase::from_input("00112233445566778899aabbccddeeff").unwrap();
    encrypt_nt_db(&_db_path, &enc, pass.as_slice());
    let db = NtDatabase::open(&enc, Some(&pass)).unwrap();
    assert_eq!(db.list_sessions().unwrap().len(), 4);
    drop(db);
    let _ = std::fs::remove_dir_all(&dir);
}

/// 与 search_cache.rs 中 RECENT_RESCAN 保持一致（私有常量，测试里以更大的数量覆盖）。
const RECENT_RESCAN: i64 = 200;

/// 向 c2c 会话 chat_id=10 追加 `n` 条消息；msg_id 从 `start_id` 起，时间晰于已有消息。
fn append_alice_msgs(db_path: &Path, start_id: i64, n: i64, text_of: impl Fn(i64) -> String) {
    let conn = Connection::open(db_path).unwrap();
    conn.execute_batch("BEGIN").unwrap();
    for i in 0..n {
        let id = start_id + i;
        insert_msg(
            &conn,
            "c2c_msg_table",
            id,
            id,
            10,
            "u_alice",
            "u_alice",
            1001,
            1001,
            100_000 + id,
            2,
            "",
            "Alice",
            Some(&msg_body_text(&text_of(id))),
        );
    }
    conn.execute_batch("COMMIT").unwrap();
}

fn main_db_count(db_path: &Path) -> i64 {
    let conn = Connection::open(db_path).unwrap();
    let mut total = 0;
    for t in ["c2c_msg_table", "group_msg_table"] {
        total += conn
            .query_row(&format!("SELECT COUNT(*) FROM {t}"), [], |r| {
                r.get::<_, i64>(0)
            })
            .unwrap_or(0);
    }
    total
}

#[test]
fn search_cache_catches_up_more_than_rescan_window() {
    let dir = temp_dir("cache-gap");
    let db_path = build_small_db(&dir);
    let mut cache = SearchCache::open_in_memory().unwrap();
    {
        let db = NtDatabase::open(&db_path, None).unwrap();
        cache.sync_db(&db, &CacheBuildOptions::new()).unwrap();
    }
    assert_eq!(cache.stats().unwrap().incomplete_sessions, 0);
    // 两次同步之间新增超过 RECENT_RESCAN 条：中间段不在最新窗口内，也必须进缓存
    let n = RECENT_RESCAN + 50;
    let mid = 10_000 + 20;
    append_alice_msgs(&db_path, 10_000, n, |id| {
        if id == mid {
            "gapmarker 中间消息".into()
        } else {
            format!("bulk {id}")
        }
    });
    let db = NtDatabase::open(&db_path, None).unwrap();
    let b = cache
        .sync_db(
            &db,
            &CacheBuildOptions {
                page_size: 37,
                ..CacheBuildOptions::new()
            },
        )
        .unwrap();
    assert_eq!(b.messages_added as i64, n, "stats={:?}", cache.stats());
    assert_eq!(b.messages_removed, 0);
    let st = cache.stats().unwrap();
    assert_eq!(st.messages, main_db_count(&db_path));
    assert_eq!(st.incomplete_sessions, 0);
    let hits = cache
        .search("gapmarker", &CacheSearchFilter::default(), 10)
        .unwrap();
    assert_eq!(hits.iter().map(|m| m.msg_id).collect::<Vec<_>>(), vec![mid]);
    // 再次同步应幂等
    let b = cache.sync_db(&db, &CacheBuildOptions::new()).unwrap();
    assert_eq!((b.messages_added, b.messages_removed), (0, 0));
    drop(db);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn search_cache_incomplete_session_picks_up_new_messages() {
    let dir = temp_dir("cache-incomplete");
    let db_path = build_small_db(&dir);
    let mut cache = SearchCache::open_in_memory().unwrap();
    let opts = CacheBuildOptions {
        max_messages: Some(1),
        max_sessions: Some(1),
        page_size: 1,
    };
    {
        let db = NtDatabase::open(&db_path, None).unwrap();
        let b = cache.sync_db(&db, &opts).unwrap();
        assert!(b.truncated);
        assert_eq!(cache.stats().unwrap().incomplete_sessions, 1);
    }
    // 未完成期间主库新增消息
    append_alice_msgs(&db_path, 20_000, 3, |id| format!("latecomer {id}"));
    {
        // 再截断一轮，然后完整同步
        let db = NtDatabase::open(&db_path, None).unwrap();
        cache.sync_db(&db, &opts).unwrap();
    }
    append_alice_msgs(&db_path, 20_003, 2, |id| format!("latecomer {id}"));
    let db = NtDatabase::open(&db_path, None).unwrap();
    cache.sync_db(&db, &CacheBuildOptions::new()).unwrap();
    let st = cache.stats().unwrap();
    assert_eq!(st.incomplete_sessions, 0);
    assert_eq!(st.messages, main_db_count(&db_path), "stats={st:?}");
    let mut ids = cache
        .search("latecomer", &CacheSearchFilter::default(), 50)
        .unwrap()
        .iter()
        .map(|m| m.msg_id)
        .collect::<Vec<_>>();
    ids.sort();
    assert_eq!(ids, (20_000..20_005).collect::<Vec<_>>());
    drop(db);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn search_cache_removes_deleted_recent_message() {
    let dir = temp_dir("cache-delete");
    let db_path = build_small_db(&dir);
    let mut cache = SearchCache::open_in_memory().unwrap();
    {
        let db = NtDatabase::open(&db_path, None).unwrap();
        cache.sync_db(&db, &CacheBuildOptions::new()).unwrap();
    }
    assert_eq!(
        cache
            .search("hello alice", &CacheSearchFilter::default(), 10)
            .unwrap()
            .len(),
        1
    );
    // 主库删除最近窗口内的消息 1（撤回/删除）
    {
        let conn = Connection::open(&db_path).unwrap();
        let n = conn
            .execute("DELETE FROM c2c_msg_table WHERE [40001]=1", [])
            .unwrap();
        assert_eq!(n, 1);
    }
    let db = NtDatabase::open(&db_path, None).unwrap();
    let b = cache.sync_db(&db, &CacheBuildOptions::new()).unwrap();
    assert_eq!(b.messages_removed, 1, "b={b:?}");
    assert_eq!(b.messages_added, 0);
    assert_eq!(cache.stats().unwrap().messages, main_db_count(&db_path));
    // FTS 与 LIKE 路径都不应再命中
    assert!(cache
        .search("hello alice", &CacheSearchFilter::default(), 10)
        .unwrap()
        .is_empty());
    assert!(cache
        .search("hello", &CacheSearchFilter::default(), 10)
        .unwrap()
        .iter()
        .all(|m| m.msg_id != 1));
    // 再同步不重复计数
    let b = cache.sync_db(&db, &CacheBuildOptions::new()).unwrap();
    assert_eq!(b.messages_removed, 0);
    drop(db);
    let _ = std::fs::remove_dir_all(&dir);
}

fn export_fixture_message(
    segments: Vec<Segment>,
) -> (qq_core::model::Session, qq_core::model::Message) {
    use qq_core::model::{Message, Session, SessionId};
    let sid = SessionId {
        table: "c2c_msg_table".into(),
        chat_id: 10,
        peer_uid: "u_alice".into(),
        peer_qq: 1001,
    };
    let session = Session {
        id: sid.clone(),
        kind: SessionKind::C2c,
        title: "导出测试".into(),
        last_msg_time: 1_700_000_000,
        last_msg_id: 1,
        msg_count: 1,
        damaged: false,
    };
    let msg = Message {
        msg_id: 1,
        seq: 1,
        session: sid,
        time: 1_700_000_000,
        date_bucket: 0,
        sender_uid: "u_alice".into(),
        sender_qq: 1001,
        sender_name: "Alice".into(),
        sender_card: String::new(),
        is_self: false,
        outer_type: 2,
        chat_type: 1,
        segments,
    };
    (session, msg)
}

#[test]
fn export_html_and_mhtml_end_to_end_reject_path_escape() {
    use qq_core::export::{base64_encode, export_html_file, export_mhtml_file};
    use qq_core::media::{apply_media_index, MediaIndex};

    let dir = temp_dir("export");
    let nt_data = dir.join("nt_data");
    let pic_dir = nt_data.join("Pic").join("2024-01").join("Ori");
    std::fs::create_dir_all(&pic_dir).unwrap();
    // nt_data 内的合法图片（宽 640 -> 显示按比例缩放到 320x240）
    let inside_bytes = b"\x89PNG\r\n\x1a\ninside-image-payload".to_vec();
    std::fs::write(pic_dir.join("good.png"), &inside_bytes).unwrap();
    // nt_data 之外的“敏感”文件，带 PNG magic 以确保仅靠路径约束拦截
    let secret_bytes = b"\x89PNG\r\n\x1a\nTOP-SECRET-OUTSIDE".to_vec();
    let secret = dir.join("secret_outside.png");
    std::fs::write(&secret, &secret_bytes).unwrap();

    let img = |raw: String, name: &str, w: i64, h: i64| Segment::Image {
        md5: String::new(),
        file_name: name.into(),
        local_path: None,
        raw_local_path: Some(raw),
        size: 0,
        width: w,
        height: h,
    };
    let (session, mut msg) = export_fixture_message(vec![
        Segment::Text {
            text: "导出 <b>正文</b>".into(),
            at_qq: None,
            at_uid: None,
        },
        img(
            r"C:\Users\x\Documents\Tencent Files\1\nt_data\Pic\2024-01\Ori\good.png".into(),
            "good.png",
            640,
            480,
        ),
        // ../ 穿越到 nt_data 之外
        img(
            r"C:\Users\x\Documents\Tencent Files\1\nt_data\..\secret_outside.png".into(),
            "a.png",
            0,
            0,
        ),
        img("nt_data/Pic/../../secret_outside.png".into(), "b.png", 0, 0),
        // 本机绝对路径但不在 nt_data 内
        img(secret.to_string_lossy().to_string(), "c.png", 0, 0),
    ]);
    let idx = MediaIndex::build(&nt_data);
    apply_media_index(&mut msg, &idx);
    let resolved: Vec<Option<String>> = msg
        .segments
        .iter()
        .filter_map(|s| match s {
            Segment::Image { local_path, .. } => Some(local_path.clone()),
            _ => None,
        })
        .collect();
    assert!(resolved[0].is_some(), "合法图片应被解析: {resolved:?}");
    assert!(
        resolved[1..].iter().all(|p| p.is_none()),
        "逃逸路径不得解析: {resolved:?}"
    );

    // HTML：合法图片以 file:/// 引用并按比例缩放；逃逸文件不被引用
    let html_path = dir.join("out.html");
    export_html_file(&html_path, &session, &[msg.clone()]).unwrap();
    let html = std::fs::read_to_string(&html_path).unwrap();
    assert!(html.contains("导出 &lt;b&gt;正文&lt;/b&gt;"));
    assert!(html.contains("good.png\""));
    assert!(html.contains("width=\"320\" height=\"240\""));
    assert!(!html.contains("secret_outside"));
    assert_eq!(html.matches("<img ").count(), 1);

    // MHTML：仅合法图片被内嵌，Content-ID 与 cid: 引用一致
    let mhtml_path = dir.join("out.mhtml");
    export_mhtml_file(&mhtml_path, &session, &[msg]).unwrap();
    let mhtml = std::fs::read_to_string(&mhtml_path).unwrap();
    assert!(mhtml.starts_with("MIME-Version: 1.0\r\n"));
    assert_eq!(mhtml.matches("Content-ID: <img0>\r\n").count(), 1);
    assert!(!mhtml.contains("Content-ID: <img1>"));
    assert!(mhtml.contains(&base64_encode(&inside_bytes)));
    assert!(!mhtml.contains(&base64_encode(&secret_bytes)));
    assert!(mhtml.lines().all(|l| l.len() <= 998));
    assert!(mhtml.trim_end().ends_with("--"));
    // 解出 HTML 正文，确认引用 cid:img0
    let body_start = mhtml.find("index.html\r\n\r\n").unwrap() + "index.html\r\n\r\n".len();
    let body_b64: String = mhtml[body_start..]
        .lines()
        .take_while(|l| !l.is_empty())
        .collect();
    assert!(body_b64.len() > 100);
    let html_in_mhtml = decode_b64(&body_b64);
    let html_in_mhtml = String::from_utf8(html_in_mhtml).unwrap();
    assert!(html_in_mhtml.contains("src=\"cid:img0\""));
    assert!(!html_in_mhtml.contains("secret_outside"));
    let _ = std::fs::remove_dir_all(&dir);
}

/// 测试用的极简 base64 解码（仅标准字母表）。
fn decode_b64(s: &str) -> Vec<u8> {
    let val = |c: u8| -> u32 {
        match c {
            b'A'..=b'Z' => (c - b'A') as u32,
            b'a'..=b'z' => (c - b'a' + 26) as u32,
            b'0'..=b'9' => (c - b'0' + 52) as u32,
            b'+' => 62,
            b'/' => 63,
            _ => 0,
        }
    };
    let bytes: Vec<u8> = s.bytes().filter(|c| !c.is_ascii_whitespace()).collect();
    let mut out = Vec::new();
    for chunk in bytes.chunks(4) {
        let pad = chunk.iter().filter(|&&c| c == b'=').count();
        let n = chunk.iter().fold(0u32, |acc, &c| (acc << 6) | val(c));
        let n = n << (6 * (4 - chunk.len() as u32));
        let full = [(n >> 16) as u8, (n >> 8) as u8, n as u8];
        out.extend_from_slice(&full[..3 - pad.min(2)]);
    }
    out
}

#[test]
fn legacy_table_without_40900_column_still_fetches_messages() {
    let dir = temp_dir("legacy-40900");
    let db_path = dir.join("nt_msg.db");
    let conn = Connection::open(&db_path).unwrap();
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
    conn.execute(
        "INSERT INTO c2c_msg_table VALUES (?1,?2,1,2,?3,?4,?5,?6,?7,?8,?9,'',?10,?11)",
        rusqlite::params![
            1i64,
            1i64,
            "u_me",
            "u_alice",
            10i64,
            1001i64,
            1i64,
            1000i64,
            1000i64,
            "Alice",
            msg_body_text("legacy text")
        ],
    )
    .unwrap();
    drop(conn);

    let db = NtDatabase::open(&db_path, None).unwrap();
    let sessions = db.list_sessions().unwrap();
    assert_eq!(sessions.len(), 1);
    let page = db.latest(&sessions[0], 10).unwrap();
    assert_eq!(page.messages.len(), 1);
    assert!(matches!(
        &page.messages[0].segments[0],
        Segment::Text { text, .. } if text == "legacy text"
    ));
    let _ = std::fs::remove_dir_all(&dir);
}
