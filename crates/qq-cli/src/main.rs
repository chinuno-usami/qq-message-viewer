use std::path::{Path, PathBuf};
use std::process::ExitCode;

use qq_core::key_provider::Passphrase;
use qq_core::media::{apply_media_index, MediaIndex};
use qq_core::model::{Message, Segment, Session, SessionKind};
use qq_core::nt_db::{segment_type_counts, Cursor, NtDatabase, SearchFilter};
use qq_core::nt_sqlcipher::is_plain_sqlite;
use qq_core::search_cache::{CacheBuildOptions, CacheSearchFilter, SearchCache};

fn usage() -> &'static str {
    "qq-cli — QQNT nt_msg.db 只读调试/验证工具

用法:
  qq-cli [--db <nt_msg.db>] [--key-file <.ntqq_key>] [--key -] [--nt-data <dir>] [--ignore-wal] <command> [args]

  全局参数必须写在命令名之前。密钥来源优先级：--key-file > --key > 环境变量 QQ_NT_KEY
  > 数据库同目录/当前目录的 .ntqq_key。`--key -` 从标准输入读取；
  `--key <明文>` 仍可用，但会暴露在进程列表/shell 历史中，不推荐。

命令:
  validate-key                       校验密钥与数据库（sqlite_master / 关键表）
  list-sessions [--json] [--kind c2c|group|dataline] [--limit N]
  dump-session <session> [--kind c2c|group|dataline] [--limit N] [--before-time T]
               [--before-seq S] [--before-id ID] [--after-time T] [--after-seq S]
               [--after-id ID] [--around T] [--json] [--resolve-media]
  search <session> <keyword> [--kind ...] [--limit N] [--json] [--resolve-media]
  stats [--json] [--segment-sample N]
  segment-types <c2c|group|dataline> [--limit N] [--json]
  export-html <session> <out.html|out.mhtml> [--kind ...] [--limit N] [--mhtml]
              [--resolve-media|--no-media]   （默认解析媒体；.mhtml 扩展名自动使用 MHTML）
  build-search-cache <cache.db> [--clear] [--max-sessions N] [--max-messages N] [--page-size N] [--json]
  search-cache <cache.db> <keyword> [--table c2c|group|dataline] [--chat-id N]
               [--sender-uid U] [--sender-qq N] [--min-time T] [--max-time T] [--limit N] [--json]

说明:
  session 可以是 40027 会话键（数字）、QQ 号/群号、私聊对端 UID（u_xxx）或会话标题；
  按 id/uid/标题唯一匹配，匹配多个时会列出候选，可加 --kind 缩小范围。
  `--` 之后的参数一律视为位置参数，可用于搜索以 - 开头的关键词，
  例如: qq-cli search 12345 -- -keyword"
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match run(args) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("错误: {e}");
            ExitCode::from(1)
        }
    }
}

struct GlobalOpts {
    db: PathBuf,
    key: Option<String>,
    key_file: Option<PathBuf>,
    nt_data: Option<PathBuf>,
    ignore_wal: bool,
}

fn parse_global(args: &[String]) -> Result<(GlobalOpts, Vec<String>), String> {
    let mut opts = GlobalOpts {
        db: PathBuf::from("nt_msg.db"),
        key: None,
        key_file: None,
        nt_data: None,
        ignore_wal: false,
    };
    // 全局参数只在命令名之前解析：命令后的参数（包括与全局参数同名的关键词）原样交给子命令。
    let mut i = 0;
    while i < args.len() {
        let a = &args[i];
        let take = |i: &mut usize, name: &str| -> Result<String, String> {
            *i += 1;
            args.get(*i)
                .cloned()
                .ok_or_else(|| format!("{} 需要参数", name))
        };
        match a.as_str() {
            "--db" => opts.db = PathBuf::from(take(&mut i, "--db")?),
            "--key" => opts.key = Some(take(&mut i, "--key")?),
            "--key-file" => opts.key_file = Some(PathBuf::from(take(&mut i, "--key-file")?)),
            "--nt-data" => opts.nt_data = Some(PathBuf::from(take(&mut i, "--nt-data")?)),
            "--ignore-wal" => opts.ignore_wal = true,
            // 全局 `--`：结束全局参数解析，其后为命令及其参数
            "--" => {
                i += 1;
                break;
            }
            "--help" | "-h" => {
                println!("{}", usage());
                std::process::exit(0);
            }
            _ => break,
        }
        i += 1;
    }
    Ok((opts, args[i..].to_vec()))
}

/// 从标准输入读取一行密钥（`--key -`），避免密钥出现在进程列表/shell 历史。
fn read_key_from_stdin() -> Result<Passphrase, String> {
    let mut line = String::new();
    std::io::stdin()
        .read_line(&mut line)
        .map_err(|e| format!("从标准输入读取密钥失败: {e}"))?;
    let key = Passphrase::from_input(line.trim()).map_err(|e| e.to_string());
    // 尽力清零临时明文
    let mut bytes = line.into_bytes();
    bytes.fill(0);
    key
}

fn load_key(opts: &GlobalOpts) -> Result<Option<Passphrase>, String> {
    if let Some(path) = &opts.key_file {
        return Passphrase::from_file(path)
            .map(Some)
            .map_err(|e| e.to_string());
    }
    if let Some(val) = &opts.key {
        if val == "-" {
            return read_key_from_stdin().map(Some);
        }
        eprintln!(
            "警告: --key <明文> 会出现在进程列表与 shell 历史中，\
             建议改用 --key-file、--key -（标准输入）或环境变量 QQ_NT_KEY"
        );
        return Passphrase::from_input(val)
            .map(Some)
            .map_err(|e| e.to_string());
    }
    if let Some(val) = std::env::var_os("QQ_NT_KEY") {
        let val = val.to_string_lossy();
        // 去掉首尾空白/换行（常见于 `export QQ_NT_KEY=$(cat key)` 或复制粘贴）
        let val = val.trim();
        if !val.is_empty() {
            return Passphrase::from_input(val)
                .map(Some)
                .map_err(|e| e.to_string());
        }
    }
    // 未显式指定：尝试 db 同目录 / 当前目录的 .ntqq_key（仅加密库需要）
    if !is_plain_sqlite(&opts.db) {
        let mut candidates = Vec::new();
        if let Some(dir) = opts.db.parent() {
            candidates.push(dir.join(".ntqq_key"));
        }
        candidates.push(PathBuf::from(".ntqq_key"));
        for c in candidates {
            if c.is_file() {
                return Passphrase::from_file(&c)
                    .map(Some)
                    .map_err(|e| e.to_string());
            }
        }
    }
    Ok(None)
}

fn open_db(opts: &GlobalOpts) -> Result<NtDatabase, String> {
    if !opts.db.is_file() {
        return Err(format!("数据库不存在: {}", opts.db.display()));
    }
    let key = load_key(opts)?;
    if !is_plain_sqlite(&opts.db) && key.is_none() {
        return Err(format!(
            "{} 是加密库，请通过 --key 或 --key-file 提供密钥（也可放置 .ntqq_key）",
            opts.db.display()
        ));
    }
    let db = NtDatabase::open_with_options(&opts.db, key.as_ref(), opts.ignore_wal)
        .map_err(|e| e.to_string())?;
    if opts.ignore_wal {
        if let Some(wal) = &db.hot_wal {
            eprintln!(
                "警告: 已忽略非空 WAL 文件 {}，仅读取主库最后一次 checkpoint 的快照，最新消息可能缺失",
                wal.display()
            );
        }
    }
    Ok(db)
}

fn opt_value(args: &[String], i: &mut usize, name: &str) -> Result<String, String> {
    *i += 1;
    args.get(*i)
        .cloned()
        .ok_or_else(|| format!("{} 需要参数", name))
}

/// 将位置参数填入第一个空槽；槽已满时报错。
fn fill_positional(slots: &mut [&mut Option<String>], value: &str) -> Result<(), String> {
    for slot in slots.iter_mut() {
        if slot.is_none() {
            **slot = Some(value.to_string());
            return Ok(());
        }
    }
    Err(format!("多余的参数 {}", value))
}

fn parse_kind(s: &str) -> Result<SessionKind, String> {
    match s.to_lowercase().as_str() {
        "c2c" | "private" | "私聊" => Ok(SessionKind::C2c),
        "group" | "群聊" | "群" => Ok(SessionKind::Group),
        "dataline" | "data" => Ok(SessionKind::Dataline),
        _ => Err(format!("未知会话类型: {s}（可用 c2c/group/dataline）")),
    }
}

fn find_session(
    db: &NtDatabase,
    selector: &str,
    kind: Option<SessionKind>,
) -> Result<Session, String> {
    let sessions = db.list_sessions().map_err(|e| e.to_string())?;
    select_session(&sessions, selector, kind)
}

fn kind_name(kind: SessionKind) -> &'static str {
    match kind {
        SessionKind::C2c => "c2c",
        SessionKind::Group => "group",
        SessionKind::Dataline => "dataline",
        SessionKind::Unknown => "unknown",
    }
}

/// 多匹配时的错误信息，附带候选列表（最多列出 20 个）。
fn ambiguous_error(what: &str, selector: &str, matches: &[&Session]) -> String {
    const MAX_LIST: usize = 20;
    let mut msg = format!(
        "{} {} 匹配多个会话（{} 个），请使用 --kind 或更精确的选择器：",
        what,
        selector,
        matches.len()
    );
    for s in matches.iter().take(MAX_LIST) {
        msg.push_str(&format!(
            "\n  {:<9} chat_id={} peer={} title={}",
            kind_name(s.kind),
            s.id.chat_id,
            s.id.peer_uid,
            s.title
        ));
    }
    if matches.len() > MAX_LIST {
        msg.push_str(&format!("\n  …（另有 {} 个）", matches.len() - MAX_LIST));
    }
    msg
}

/// 按选择器在会话列表中唯一匹配；任何一级出现多个候选都报错并列出候选，不静默取第一个。
fn select_session(
    sessions: &[Session],
    selector: &str,
    kind: Option<SessionKind>,
) -> Result<Session, String> {
    let filt: Vec<&Session> = sessions
        .iter()
        .filter(|s| kind.map(|k| s.kind == k).unwrap_or(true))
        .collect();
    let pick = |what: &str, matches: Vec<&Session>| -> Option<Result<Session, String>> {
        match matches.len() {
            0 => None,
            1 => Some(Ok(matches[0].clone())),
            _ => Some(Err(ambiguous_error(what, selector, &matches))),
        }
    };
    if let Ok(id) = selector.parse::<i64>() {
        // 优先精确会话键（40027）
        let by_id: Vec<&Session> = filt
            .iter()
            .copied()
            .filter(|s| s.id.chat_id == id)
            .collect();
        if let Some(r) = pick("会话键", by_id) {
            return r;
        }
        // 也可能传入的是 QQ 号/群号
        let by_qq: Vec<&Session> = filt
            .iter()
            .copied()
            .filter(|s| s.id.peer_qq == id || s.id.peer_uid == selector)
            .collect();
        if let Some(r) = pick("QQ 号/群号", by_qq) {
            return r;
        }
    }
    let by_uid: Vec<&Session> = filt
        .iter()
        .copied()
        .filter(|s| s.id.peer_uid == selector)
        .collect();
    if let Some(r) = pick("UID", by_uid) {
        return r;
    }
    let by_title: Vec<&Session> = filt
        .iter()
        .copied()
        .filter(|s| s.title == selector)
        .collect();
    if let Some(r) = pick("标题", by_title) {
        return r;
    }
    Err(format!(
        "找不到会话 {}（可先运行 list-sessions 查看会话键）",
        selector
    ))
}

/// nt_data 媒体根目录：显式 --nt-data，否则为数据库同目录下的 nt_data。
fn nt_data_root(opts: &GlobalOpts) -> PathBuf {
    opts.nt_data.clone().unwrap_or_else(|| {
        opts.db
            .parent()
            .unwrap_or_else(|| Path::new("."))
            .join("nt_data")
    })
}

/// 构建媒体索引；目录不存在时返回 None（`warn` 为真时在 stderr 提示）。
fn load_media_index(opts: &GlobalOpts, warn: bool) -> Option<MediaIndex> {
    let root = nt_data_root(opts);
    if root.is_dir() {
        Some(MediaIndex::build(&root))
    } else {
        if warn {
            eprintln!("提示: nt_data 目录不存在: {}", root.display());
        }
        None
    }
}

fn run(args: Vec<String>) -> Result<(), String> {
    let (opts, rest) = parse_global(&args)?;
    let Some(cmd) = rest.first() else {
        println!("{}", usage());
        return Ok(());
    };
    match cmd.as_str() {
        "help" | "--help" | "-h" => {
            println!("{}", usage());
            Ok(())
        }
        "validate-key" => cmd_validate(&opts),
        "list-sessions" => cmd_list_sessions(&opts, &rest[1..]),
        "dump-session" => cmd_dump_session(&opts, &rest[1..]),
        "search" => cmd_search(&opts, &rest[1..]),
        "stats" => cmd_stats(&opts, &rest[1..]),
        "segment-types" => cmd_segment_types(&opts, &rest[1..]),
        "export-html" => cmd_export_html(&opts, &rest[1..]),
        "build-search-cache" => cmd_build_search_cache(&opts, &rest[1..]),
        "search-cache" => cmd_search_cache(&rest[1..]),
        other => Err(format!("未知命令 {}（使用 --help 查看用法）", other)),
    }
}

fn cmd_validate(opts: &GlobalOpts) -> Result<(), String> {
    let db = open_db(opts)?;
    let stats = db.stats();
    println!(
        "OK: {} (sqlite_master={} c2c={} group={} dataline={})",
        opts.db.display(),
        stats.sqlite_objects,
        stats.has_c2c,
        stats.has_group,
        stats.has_dataline
    );
    println!("self_uid={:?} self_uin={:?}", db.self_uid, db.self_uin);
    if let Some(w) = &db.hot_wal {
        println!(
            "提示: 发现非空 WAL 文件 {}，建议关闭 QQ 或使用副本/快照读取最新数据",
            w.display()
        );
    }
    if !db.aux.warnings.is_empty() {
        println!("aux 警告: {:?}", db.aux.warnings);
    }
    Ok(())
}

fn cmd_list_sessions(opts: &GlobalOpts, args: &[String]) -> Result<(), String> {
    let mut json = false;
    let mut kind: Option<SessionKind> = None;
    let mut limit: Option<usize> = None;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--json" => json = true,
            "--kind" => kind = Some(parse_kind(&opt_value(args, &mut i, "--kind")?)?),
            "--limit" => {
                limit = Some(
                    opt_value(args, &mut i, "--limit")?
                        .parse()
                        .map_err(|_| "--limit 需要整数".to_string())?,
                )
            }
            other => return Err(format!("未知参数 {}", other)),
        }
        i += 1;
    }
    let db = open_db(opts)?;
    let mut sessions = db.list_sessions().map_err(|e| e.to_string())?;
    if let Some(k) = kind {
        sessions.retain(|s| s.kind == k);
    }
    if let Some(n) = limit {
        sessions.truncate(n);
    }
    if json {
        println!(
            "{}",
            serde_json::to_string_pretty(&sessions).map_err(|e| e.to_string())?
        );
    } else {
        println!(
            "{:<10} {:>14} {:>10} {:<19} {:<22} peer",
            "kind", "chat_id", "count", "last_time", "title"
        );
        for s in &sessions {
            let kind_s = kind_name(s.kind);
            let mut title = s.title.clone();
            if s.damaged {
                title.push_str(" [部分损坏]");
            }
            println!(
                "{:<10} {:>14} {:>10} {:<19} {:<22} {}",
                kind_s,
                s.id.chat_id,
                s.msg_count,
                fmt_time(s.last_msg_time),
                truncate(&title, 30),
                s.id.peer_uid
            );
        }
    }
    Ok(())
}

fn cmd_dump_session(opts: &GlobalOpts, args: &[String]) -> Result<(), String> {
    let mut selector: Option<String> = None;
    let mut kind: Option<SessionKind> = None;
    let mut limit: usize = 50;
    let mut json = false;
    let mut resolve_media = false;
    let mut before: Option<(i64, i64, i64)> = None;
    let mut after: Option<(i64, i64, i64)> = None;
    let mut around: Option<i64> = None;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--json" => json = true,
            "--resolve-media" => resolve_media = true,
            "--limit" => {
                limit = opt_value(args, &mut i, "--limit")?
                    .parse()
                    .map_err(|_| "--limit 需要整数".to_string())?
            }
            "--kind" => kind = Some(parse_kind(&opt_value(args, &mut i, "--kind")?)?),
            "--around" => {
                around = Some(
                    opt_value(args, &mut i, "--around")?
                        .parse()
                        .map_err(|_| "--around 需要 Unix 时间戳".to_string())?,
                )
            }
            "--before-time" | "--before-seq" | "--before-id" => {
                let name = args[i].clone();
                let v: i64 = opt_value(args, &mut i, &name)?
                    .parse()
                    .map_err(|_| format!("{} 需要整数", name))?;
                let e = before.get_or_insert((0, 0, 0));
                match name.as_str() {
                    "--before-time" => e.0 = v,
                    "--before-seq" => e.1 = v,
                    _ => e.2 = v,
                }
            }
            "--after-time" | "--after-seq" | "--after-id" => {
                let name = args[i].clone();
                let v: i64 = opt_value(args, &mut i, &name)?
                    .parse()
                    .map_err(|_| format!("{} 需要整数", name))?;
                let e = after.get_or_insert((0, 0, 0));
                match name.as_str() {
                    "--after-time" => e.0 = v,
                    "--after-seq" => e.1 = v,
                    _ => e.2 = v,
                }
            }
            // `--` 之后全部视为位置参数
            "--" => {
                for a in &args[i + 1..] {
                    fill_positional(&mut [&mut selector], a)?;
                }
                break;
            }
            other if !other.starts_with('-') && selector.is_none() => {
                selector = Some(other.to_string())
            }
            other => return Err(format!("未知参数 {}", other)),
        }
        i += 1;
    }
    let selector = selector.ok_or_else(|| "dump-session 需要 <session> 参数".to_string())?;
    let db = open_db(opts)?;
    let session = find_session(&db, &selector, kind)?;
    let page = if let Some(ts) = around {
        db.around_time(&session, ts, limit)
            .map_err(|e| e.to_string())?
    } else if let Some(b) = before {
        let c = Cursor {
            time: b.0,
            seq: b.1,
            msg_id: b.2,
        };
        db.before(&session, &c, limit).map_err(|e| e.to_string())?
    } else if let Some(a) = after {
        let c = Cursor {
            time: a.0,
            seq: a.1,
            msg_id: a.2,
        };
        db.after(&session, &c, limit).map_err(|e| e.to_string())?
    } else {
        db.latest(&session, limit).map_err(|e| e.to_string())?
    };
    let mut messages = page.messages;
    let media_index = if resolve_media {
        load_media_index(opts, true)
    } else {
        None
    };
    if let Some(idx) = &media_index {
        for m in messages.iter_mut() {
            apply_media_index(m, idx);
        }
    }
    if json {
        println!(
            "{}",
            serde_json::to_string_pretty(&messages).map_err(|e| e.to_string())?
        );
    } else {
        println!(
            "会话: {} [{:?}] chat_id={} peer={} count={} damaged_session={}",
            session.title,
            session.kind,
            session.id.chat_id,
            session.id.peer_uid,
            session.msg_count,
            session.damaged
        );
        if page.damaged {
            println!(
                "注意: 本页读取遇到坏页，已跳过 {} 行（damaged=true）",
                page.skipped
            );
        }
        for m in &messages {
            print_message(m);
        }
    }
    Ok(())
}

fn print_message(m: &Message) {
    let who = if m.is_self {
        "我".to_string()
    } else if !m.sender_card.is_empty() {
        m.sender_card.clone()
    } else if !m.sender_name.is_empty() {
        m.sender_name.clone()
    } else if m.sender_qq != 0 {
        m.sender_qq.to_string()
    } else {
        m.sender_uid.clone()
    };
    let body = format_segments(m);
    println!(
        "[{}] #{} {} ({}) [seq={}]",
        fmt_time(m.time),
        m.msg_id,
        who,
        m.sender_uid,
        m.seq
    );
    println!("    {}", body);
}

fn format_segments(m: &Message) -> String {
    if m.segments.is_empty() {
        return "[空消息/系统占位]".into();
    }
    m.segments
        .iter()
        .map(format_segment)
        .collect::<Vec<_>>()
        .join(" | ")
}

fn format_segment(seg: &Segment) -> String {
    match seg {
        Segment::Text { text, .. } => text.clone(),
        Segment::Image {
            md5,
            file_name,
            local_path,
            ..
        } => {
            let mut s = format!(
                "[图片 {}",
                if file_name.is_empty() { md5 } else { file_name }
            );
            if let Some(p) = local_path {
                s.push_str(&format!(" -> {}", p));
            }
            s.push(']');
            s
        }
        Segment::File {
            name,
            size,
            md5,
            local_path,
            ..
        } => {
            let mut s = format!("[文件 {} {} bytes", name, size);
            if !md5.trim().is_empty() {
                s.push_str(&format!(" md5={}", md5.trim()));
            }
            if let Some(p) = local_path {
                s.push_str(&format!(" -> {}", p));
            }
            s.push(']');
            s
        }
        Segment::Voice {
            md5,
            file_name,
            local_path,
            duration_ms,
        } => {
            let mut s = format!("[语音 {}", file_name);
            let duration = duration_ms.map(|d| format!("{}ms", d)).unwrap_or_default();
            if !duration.is_empty() {
                s.push(' ');
                s.push_str(&duration);
            }
            if !md5.trim().is_empty() {
                s.push_str(&format!(" md5={}", md5.trim()));
            }
            if let Some(p) = local_path {
                s.push_str(&format!(" -> {}", p));
            }
            s.push(']');
            s
        }
        Segment::Video {
            file_name,
            md5,
            width,
            height,
            duration,
            local_path,
            ..
        } => {
            let mut s = format!(
                "[视频 {} {}x{} {}s",
                file_name,
                width,
                height,
                duration.unwrap_or(0)
            );
            if !md5.trim().is_empty() {
                s.push_str(&format!(" md5={}", md5.trim()));
            }
            if let Some(p) = local_path {
                s.push_str(&format!(" -> {}", p));
            }
            s.push(']');
            s
        }
        Segment::Face { id, text } => {
            if text.is_empty() {
                format!("[QQ表情 {}]", id)
            } else {
                format!("[QQ表情 {} {}]", id, text)
            }
        }
        Segment::MarketFace {
            pack_id,
            resid,
            name,
            width,
            height,
        } => format!(
            "[商城表情 {} pack={} resid={} {}x{}]",
            name, pack_id, resid, width, height
        ),
        Segment::Reply {
            target_msg_id,
            target_time,
            summary,
            sender_name,
            inner,
            ..
        } => {
            let inner_s = inner
                .iter()
                .map(format_segment)
                .collect::<Vec<_>>()
                .join(" ");
            let body = if !summary.is_empty() {
                summary.clone()
            } else {
                inner_s
            };
            format!(
                "[引用 #{} {} {}] {}",
                target_msg_id,
                fmt_time(*target_time),
                sender_name,
                body
            )
        }
        Segment::GrayTip { text } => format!("[灰条] {}", text),
        Segment::Forward { json, .. } => format!("[转发/卡片] {}", truncate(json, 120)),
        Segment::RichText { text } => text.clone(),
        Segment::Ark { xml, name, .. } => format!("[Ark 卡片 {}] {}", name, summarize_xml(xml)),
        Segment::RedBag { summary } => format!("[红包] {}", summary),
        Segment::Call {
            call_type,
            duration,
            summary,
        } => format!("[通话 type={} {}s] {}", call_type, duration, summary),
        Segment::Unknown {
            content_type,
            raw_len,
        } => format!("[未知段 type={} {} bytes]", content_type, raw_len),
        Segment::Corrupted { msg_id } => format!("[消息内容损坏 #{}]", msg_id),
    }
}

fn summarize_xml(xml: &str) -> String {
    if let Some(pos) = xml.find("brief=\"") {
        let rest = &xml[pos + 7..];
        if let Some(end) = rest.find('"') {
            return rest[..end].to_string();
        }
    }
    truncate(xml, 100)
}

fn cmd_search(opts: &GlobalOpts, args: &[String]) -> Result<(), String> {
    let mut selector: Option<String> = None;
    let mut keyword: Option<String> = None;
    let mut kind: Option<SessionKind> = None;
    let mut limit: usize = 20;
    let mut json = false;
    let mut resolve_media = false;
    let mut filter = SearchFilter::default();
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--json" => json = true,
            "--resolve-media" => resolve_media = true,
            "--limit" => {
                limit = opt_value(args, &mut i, "--limit")?
                    .parse()
                    .map_err(|_| "--limit 需要整数".to_string())?
            }
            "--kind" => kind = Some(parse_kind(&opt_value(args, &mut i, "--kind")?)?),
            "--sender-uid" => filter.sender_uid = Some(opt_value(args, &mut i, "--sender-uid")?),
            "--sender-qq" => {
                filter.sender_qq = Some(
                    opt_value(args, &mut i, "--sender-qq")?
                        .parse()
                        .map_err(|_| "--sender-qq 需要整数".to_string())?,
                )
            }
            "--min-time" => {
                filter.min_time = Some(
                    opt_value(args, &mut i, "--min-time")?
                        .parse()
                        .map_err(|_| "--min-time 需要整数".to_string())?,
                )
            }
            "--max-time" => {
                filter.max_time = Some(
                    opt_value(args, &mut i, "--max-time")?
                        .parse()
                        .map_err(|_| "--max-time 需要整数".to_string())?,
                )
            }
            // `--` 之后全部视为位置参数（可搜索以 - 开头的关键词）
            "--" => {
                for a in &args[i + 1..] {
                    fill_positional(&mut [&mut selector, &mut keyword], a)?;
                }
                break;
            }
            other if !other.starts_with('-') && selector.is_none() => {
                selector = Some(other.to_string())
            }
            other if !other.starts_with('-') && keyword.is_none() => {
                keyword = Some(other.to_string())
            }
            other => return Err(format!("未知参数 {}", other)),
        }
        i += 1;
    }
    let selector = selector.ok_or_else(|| "search 需要 <session> 参数".to_string())?;
    filter.keyword = keyword;
    let db = open_db(opts)?;
    let session = find_session(&db, &selector, kind)?;
    let mut hits = db
        .search_session(&session, &filter, limit)
        .map_err(|e| e.to_string())?;
    if resolve_media {
        if let Some(idx) = load_media_index(opts, false) {
            for m in hits.iter_mut() {
                apply_media_index(m, &idx);
            }
        }
    }
    if json {
        println!(
            "{}",
            serde_json::to_string_pretty(&hits).map_err(|e| e.to_string())?
        );
    } else {
        println!("在会话 {} 中命中 {} 条:", session.title, hits.len());
        for m in &hits {
            print_message(m);
        }
    }
    Ok(())
}

fn cmd_stats(opts: &GlobalOpts, args: &[String]) -> Result<(), String> {
    let mut json = false;
    let mut segment_sample: Option<usize> = None;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--json" => json = true,
            "--segment-sample" => {
                segment_sample = Some(
                    opt_value(args, &mut i, "--segment-sample")?
                        .parse()
                        .map_err(|_| "--segment-sample 需要整数".to_string())?,
                )
            }
            other => return Err(format!("未知参数 {}", other)),
        }
        i += 1;
    }
    let db = open_db(opts)?;
    let stats = db.stats();
    if json {
        let mut v = serde_json::to_value(&stats).map_err(|e| e.to_string())?;
        if let Some(n) = segment_sample {
            // 与文本模式一致：统计失败直接报错，而不是静默输出空结果
            let counts =
                segment_type_counts(&db, "c2c_msg_table", Some(n)).map_err(|e| e.to_string())?;
            v["c2c_segment_sample"] = serde_json::to_value(counts).map_err(|e| e.to_string())?;
        }
        println!(
            "{}",
            serde_json::to_string_pretty(&v).map_err(|e| e.to_string())?
        );
    } else {
        println!("数据库: {}", stats.path);
        println!("sqlite_master 对象数: {}", stats.sqlite_objects);
        println!(
            "表: c2c={} group={} dataline={}",
            stats.has_c2c, stats.has_group, stats.has_dataline
        );
        println!(
            "消息数: c2c={:?} group={:?} dataline={:?}",
            stats.c2c_count, stats.group_count, stats.dataline_count
        );
        println!(
            "时间范围: c2c={:?}..{:?} group={:?}..{:?}",
            stats.c2c_time_min.map(fmt_time),
            stats.c2c_time_max.map(fmt_time),
            stats.group_time_min.map(fmt_time),
            stats.group_time_max.map(fmt_time)
        );
        println!(
            "会话数: c2c={} group={} dataline={} damaged={}",
            stats.sessions_c2c,
            stats.sessions_group,
            stats.sessions_dataline,
            stats.damaged_sessions
        );
        println!(
            "self_uid={:?} self_uin={:?}",
            stats.self_uid, stats.self_uin
        );
        println!(
            "aux: profiles={} groups={} members={} warnings={:?}",
            stats.aux_profiles, stats.aux_groups, stats.aux_members, stats.aux_warnings
        );
        if let Some(w) = &stats.hot_wal {
            println!("hot_wal: {}", w);
        }
        if let Some(n) = segment_sample {
            let counts =
                segment_type_counts(&db, "c2c_msg_table", Some(n)).map_err(|e| e.to_string())?;
            let mut v: Vec<_> = counts.into_iter().collect();
            v.sort_by_key(|x| x.0);
            println!("c2c 前 {} 行 45002 分布: {:?}", n, v);
        }
    }
    Ok(())
}

fn cmd_segment_types(opts: &GlobalOpts, args: &[String]) -> Result<(), String> {
    let Some(table_arg) = args.first() else {
        return Err("segment-types 需要 <c2c|group|dataline>".into());
    };
    let table = match table_arg.as_str() {
        "c2c" => "c2c_msg_table",
        "group" => "group_msg_table",
        "dataline" => "dataline_msg_table",
        other => other,
    };
    let mut limit = None;
    let mut json = false;
    let mut i = 1;
    while i < args.len() {
        match args[i].as_str() {
            "--limit" => {
                limit = Some(
                    opt_value(args, &mut i, "--limit")?
                        .parse()
                        .map_err(|_| "--limit 需要整数".to_string())?,
                )
            }
            "--json" => json = true,
            other => return Err(format!("未知参数 {}", other)),
        }
        i += 1;
    }
    let db = open_db(opts)?;
    let counts = segment_type_counts(&db, table, limit).map_err(|e| e.to_string())?;
    let mut v: Vec<_> = counts.into_iter().collect();
    v.sort_by_key(|x| x.0);
    if json {
        println!(
            "{}",
            serde_json::to_string_pretty(&v).map_err(|e| e.to_string())?
        );
    } else {
        println!("{} 45002 元素分布:", table);
        for (ct, n) in v {
            println!("  {:>3}  {:>10}  {}", ct, n, segment_type_name(ct));
        }
    }
    Ok(())
}

fn cmd_export_html(opts: &GlobalOpts, args: &[String]) -> Result<(), String> {
    let mut selector: Option<String> = None;
    let mut out_path: Option<String> = None;
    let mut kind: Option<SessionKind> = None;
    let mut limit: usize = 2000;
    let mut mhtml = false;
    let mut resolve_media = true;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--kind" => kind = Some(parse_kind(&opt_value(args, &mut i, "--kind")?)?),
            "--limit" => {
                limit = opt_value(args, &mut i, "--limit")?
                    .parse()
                    .map_err(|_| "--limit 需要整数".to_string())?
            }
            "--mhtml" => mhtml = true,
            "--resolve-media" => resolve_media = true,
            "--no-media" => resolve_media = false,
            "--" => {
                for a in &args[i + 1..] {
                    fill_positional(&mut [&mut selector, &mut out_path], a)?;
                }
                break;
            }
            other if !other.starts_with('-') && selector.is_none() => {
                selector = Some(other.to_string())
            }
            other if !other.starts_with('-') && out_path.is_none() => {
                out_path = Some(other.to_string())
            }
            other => return Err(format!("未知参数 {}", other)),
        }
        i += 1;
    }
    let selector = selector.ok_or_else(|| "export-html 需要 <session> 参数".to_string())?;
    let out_path =
        out_path.ok_or_else(|| "export-html 需要 <out.html|out.mhtml> 参数".to_string())?;
    let db = open_db(opts)?;
    let session = find_session(&db, &selector, kind)?;
    let page = db.latest(&session, limit).map_err(|e| e.to_string())?;
    let mut messages = page.messages;
    if resolve_media {
        if let Some(idx) = load_media_index(opts, false) {
            for m in messages.iter_mut() {
                apply_media_index(m, &idx);
            }
        }
    }
    let path = Path::new(&out_path);
    // 显式 --mhtml 或 .mhtml 扩展名都按 MHTML 导出；提示文案与实际格式一致
    let mhtml = mhtml || out_path.to_lowercase().ends_with(".mhtml");
    if mhtml {
        qq_core::export::export_mhtml_file(path, &session, &messages).map_err(|e| e.to_string())?;
    } else {
        qq_core::export::export_html_file(path, &session, &messages).map_err(|e| e.to_string())?;
    }
    println!(
        "已导出 {} 条消息到 {}（{}）",
        messages.len(),
        path.display(),
        if mhtml { "MHTML" } else { "HTML" }
    );
    Ok(())
}

fn segment_type_name(ct: i32) -> &'static str {
    match ct {
        1 => "文本",
        2 => "图片",
        3 => "文件",
        4 => "语音",
        5 => "视频",
        6 => "QQ表情",
        7 => "引用",
        8 => "戳一戳/灰条",
        9 => "红包",
        10 => "合并转发",
        11 => "商城表情",
        14 => "富文本/卡片",
        16 => "XML/Ark",
        21 => "通话记录",
        _ => "未知",
    }
}

fn truncate(s: &str, n: usize) -> String {
    if s.chars().count() <= n {
        s.to_string()
    } else {
        s.chars().take(n).collect::<String>() + "…"
    }
}

/// Unix 秒 → UTC+8 的 YYYY-MM-DD HH:MM:SS
fn fmt_time(ts: i64) -> String {
    if ts <= 0 {
        // 有些字段可能传入毫秒；简单兼容
        return "-".to_string();
    }
    // 超出 9999-12-31 的异常值（损坏数据/毫秒误传）直接原样输出，避免算术溢出
    const MAX_TS: i64 = 253_402_300_799 - 8 * 3600;
    if ts > MAX_TS {
        return format!("<无效时间 {}>", ts);
    }
    let secs = ts + 8 * 3600;
    let days = secs.div_euclid(86400);
    let rem = secs.rem_euclid(86400);
    let (h, m, s) = (rem / 3600, (rem % 3600) / 60, rem % 60);
    let (y, mo, d) = civil_from_days(days);
    format!("{:04}-{:02}-{:02} {:02}:{:02}:{:02}", y, mo, d, h, m, s)
}

/// 天数 → 公历日期；调用方须保证 `z` 在合理范围（fmt_time 已限制到 9999 年内）。
fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719468;
    let era = if z >= 0 { z } else { z - 146096 } / 146097;
    let doe = (z - era * 146097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    ((if m <= 2 { y + 1 } else { y }), m as u32, d as u32)
}

fn table_name_for_kind(kind: SessionKind) -> &'static str {
    match kind {
        SessionKind::C2c => "c2c_msg_table",
        SessionKind::Group => "group_msg_table",
        SessionKind::Dataline => "dataline_msg_table",
        SessionKind::Unknown => "unknown",
    }
}

fn cmd_build_search_cache(opts: &GlobalOpts, args: &[String]) -> Result<(), String> {
    let mut cache_path: Option<PathBuf> = None;
    let mut options = CacheBuildOptions::new();
    let mut clear = false;
    let mut json = false;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--clear" => clear = true,
            "--json" => json = true,
            "--max-sessions" => {
                options.max_sessions = Some(
                    opt_value(args, &mut i, "--max-sessions")?
                        .parse()
                        .map_err(|_| "--max-sessions 需要整数".to_string())?,
                )
            }
            "--max-messages" => {
                options.max_messages = Some(
                    opt_value(args, &mut i, "--max-messages")?
                        .parse()
                        .map_err(|_| "--max-messages 需要整数".to_string())?,
                )
            }
            "--page-size" => {
                let n: usize = opt_value(args, &mut i, "--page-size")?
                    .parse()
                    .map_err(|_| "--page-size 需要整数".to_string())?;
                if n == 0 {
                    return Err("--page-size 必须大于 0".into());
                }
                options.page_size = n;
            }
            other if !other.starts_with('-') && cache_path.is_none() => {
                cache_path = Some(PathBuf::from(other))
            }
            other => return Err(format!("未知参数 {}", other)),
        }
        i += 1;
    }
    let cache_path =
        cache_path.ok_or_else(|| "build-search-cache 需要 <cache.db> 参数".to_string())?;
    let db = open_db(opts)?;
    let mut cache = SearchCache::open(&cache_path).map_err(|e| e.to_string())?;
    if clear {
        cache.clear().map_err(|e| e.to_string())?;
    }
    let stats = cache.sync_db(&db, &options).map_err(|e| e.to_string())?;
    let cache_stats = cache.stats().map_err(|e| e.to_string())?;
    if json {
        let out = serde_json::json!({ "build": stats, "cache": cache_stats });
        println!(
            "{}",
            serde_json::to_string_pretty(&out).map_err(|e| e.to_string())?
        );
    } else {
        println!("搜索缓存: {}", cache_path.display());
        println!(
            "本次新增 {} 条；已处理 {}/{} 个会话；truncated={} damaged_sessions={}",
            stats.messages_added,
            stats.sessions_processed,
            stats.sessions_total,
            stats.truncated,
            stats.damaged_sessions
        );
        println!(
            "缓存总计: {} 条消息，{} 个会话（未完成 {}）",
            cache_stats.messages, cache_stats.sessions, cache_stats.incomplete_sessions
        );
    }
    Ok(())
}

fn cmd_search_cache(args: &[String]) -> Result<(), String> {
    let mut cache_path: Option<String> = None;
    let mut keyword: Option<String> = None;
    let mut filter = CacheSearchFilter::default();
    let mut limit: usize = 50;
    let mut json = false;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--json" => json = true,
            "--limit" => {
                limit = opt_value(args, &mut i, "--limit")?
                    .parse()
                    .map_err(|_| "--limit 需要整数".to_string())?
            }
            "--table" => {
                let k = parse_kind(&opt_value(args, &mut i, "--table")?)?;
                filter.table_name = Some(table_name_for_kind(k).into());
            }
            "--chat-id" => {
                filter.chat_id = Some(
                    opt_value(args, &mut i, "--chat-id")?
                        .parse()
                        .map_err(|_| "--chat-id 需要整数".to_string())?,
                )
            }
            "--sender-uid" => filter.sender_uid = Some(opt_value(args, &mut i, "--sender-uid")?),
            "--sender-qq" => {
                filter.sender_qq = Some(
                    opt_value(args, &mut i, "--sender-qq")?
                        .parse()
                        .map_err(|_| "--sender-qq 需要整数".to_string())?,
                )
            }
            "--min-time" => {
                filter.min_time = Some(
                    opt_value(args, &mut i, "--min-time")?
                        .parse()
                        .map_err(|_| "--min-time 需要整数".to_string())?,
                )
            }
            "--max-time" => {
                filter.max_time = Some(
                    opt_value(args, &mut i, "--max-time")?
                        .parse()
                        .map_err(|_| "--max-time 需要整数".to_string())?,
                )
            }
            // `--` 之后全部视为位置参数（可搜索以 - 开头的关键词）
            "--" => {
                for a in &args[i + 1..] {
                    fill_positional(&mut [&mut cache_path, &mut keyword], a)?;
                }
                break;
            }
            other if !other.starts_with('-') && cache_path.is_none() => {
                cache_path = Some(other.to_string())
            }
            other if !other.starts_with('-') && keyword.is_none() => {
                keyword = Some(other.to_string())
            }
            other => return Err(format!("未知参数 {}", other)),
        }
        i += 1;
    }
    let cache_path =
        PathBuf::from(cache_path.ok_or_else(|| "search-cache 需要 <cache.db> 参数".to_string())?);
    let keyword = keyword.ok_or_else(|| "search-cache 需要 <keyword> 参数".to_string())?;
    let cache = SearchCache::open(&cache_path).map_err(|e| e.to_string())?;
    let hits = cache
        .search(&keyword, &filter, limit)
        .map_err(|e| e.to_string())?;
    if json {
        println!(
            "{}",
            serde_json::to_string_pretty(&hits).map_err(|e| e.to_string())?
        );
    } else {
        println!("命中 {} 条:", hits.len());
        for m in &hits {
            let who = if m.is_self {
                "我".to_string()
            } else if !m.sender_card.is_empty() {
                m.sender_card.clone()
            } else if !m.sender_name.is_empty() {
                m.sender_name.clone()
            } else if m.sender_qq != 0 {
                m.sender_qq.to_string()
            } else {
                m.sender_uid.clone()
            };
            println!(
                "[{}] #{} [{} chat={}] {}: {}",
                fmt_time(m.time),
                m.msg_id,
                m.table_name,
                m.chat_id,
                who,
                truncate(&m.text, 200)
            );
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn v(args: &[&str]) -> Vec<String> {
        args.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn global_flags_stop_at_command() {
        let (opts, rest) = parse_global(&v(&[
            "--db",
            "a.db",
            "--ignore-wal",
            "search",
            "s",
            "--db",
            "--ignore-wal",
        ]))
        .unwrap();
        assert_eq!(opts.db, PathBuf::from("a.db"));
        assert!(opts.ignore_wal);
        // 命令后的同名参数原样保留给子命令（例如作为搜索关键词）
        assert_eq!(rest, v(&["search", "s", "--db", "--ignore-wal"]));
    }

    #[test]
    fn global_flags_after_command_are_not_consumed() {
        let (opts, rest) = parse_global(&v(&["list-sessions", "--key", "abc"])).unwrap();
        assert!(opts.key.is_none());
        assert_eq!(rest, v(&["list-sessions", "--key", "abc"]));
    }

    fn sess(
        table: &str,
        kind: SessionKind,
        chat_id: i64,
        qq: i64,
        uid: &str,
        title: &str,
    ) -> Session {
        Session {
            id: qq_core::model::SessionId {
                table: table.into(),
                chat_id,
                peer_uid: uid.into(),
                peer_qq: qq,
            },
            kind,
            title: title.into(),
            last_msg_time: 0,
            last_msg_id: 0,
            msg_count: 0,
            damaged: false,
        }
    }

    fn sample_sessions() -> Vec<Session> {
        vec![
            sess("c2c_msg_table", SessionKind::C2c, 10, 1001, "u_a", "Alice"),
            sess("group_msg_table", SessionKind::Group, 10, 2001, "", "群A"),
            sess("group_msg_table", SessionKind::Group, 10, 2002, "", "群B"),
            sess("c2c_msg_table", SessionKind::C2c, 11, 1002, "u_b", "Bob"),
            sess("c2c_msg_table", SessionKind::C2c, 12, 1003, "u_c", "Bob"),
        ]
    }

    #[test]
    fn numeric_selector_ambiguity_lists_candidates() {
        let ss = sample_sessions();
        // 不带 --kind：同一会话键出现在多个表
        let err = select_session(&ss, "10", None).unwrap_err();
        assert!(err.contains("匹配多个会话"), "{err}");
        assert!(err.contains("Alice") && err.contains("群A"), "{err}");
        // 带 --kind 仍多匹配：报错而不是静默取第一个
        let err = select_session(&ss, "10", Some(SessionKind::Group)).unwrap_err();
        assert!(err.contains("匹配多个会话"), "{err}");
        assert!(err.contains("群A") && err.contains("群B"), "{err}");
        // --kind 收窄到唯一
        let s = select_session(&ss, "10", Some(SessionKind::C2c)).unwrap();
        assert_eq!(s.title, "Alice");
        // 按 QQ 号、UID 唯一匹配
        assert_eq!(select_session(&ss, "1002", None).unwrap().title, "Bob");
        assert_eq!(select_session(&ss, "u_c", None).unwrap().id.chat_id, 12);
        // 标题多匹配
        let err = select_session(&ss, "Bob", None).unwrap_err();
        assert!(
            err.contains("匹配多个会话") && err.contains("chat_id=12"),
            "{err}"
        );
        assert!(select_session(&ss, "nobody", None)
            .unwrap_err()
            .contains("找不到会话"));
    }

    #[test]
    fn fmt_time_does_not_overflow() {
        assert_eq!(fmt_time(0), "-");
        assert_eq!(fmt_time(-5), "-");
        assert_eq!(fmt_time(i64::MIN), "-");
        assert!(fmt_time(i64::MAX).contains("无效时间"));
        // 毫秒误传（远超 9999 年）
        assert!(fmt_time(1_700_000_000_000_000).contains("无效时间"));
        assert_eq!(fmt_time(1_700_000_000), "2023-11-15 06:13:20");
        assert_eq!(fmt_time(253_402_300_799 - 8 * 3600), "9999-12-31 23:59:59");
    }

    #[test]
    fn double_dash_makes_rest_positional() {
        let mut a: Option<String> = None;
        let mut b: Option<String> = None;
        fill_positional(&mut [&mut a, &mut b], "s").unwrap();
        fill_positional(&mut [&mut a, &mut b], "-kw").unwrap();
        assert_eq!(a.as_deref(), Some("s"));
        assert_eq!(b.as_deref(), Some("-kw"));
        assert!(fill_positional(&mut [&mut a, &mut b], "x").is_err());

        // 以 - 开头的关键词在 `--` 之前仍被视为未知参数
        let err = cmd_search_cache(&v(&["cache.db", "-kw"])).unwrap_err();
        assert!(err.contains("未知参数"), "{err}");
        // `--` 后可正常作为关键词（缓存路径不存在于只读目录时也会先过参数解析）
        let err = cmd_search_cache(&v(&["--", "/nonexistent-dir/x/cache.db", "-kw", "extra"]))
            .unwrap_err();
        assert!(err.contains("多余的参数"), "{err}");
    }

    #[test]
    fn global_double_dash_ends_global_flags() {
        let (opts, rest) = parse_global(&v(&["--ignore-wal", "--", "search", "s"])).unwrap();
        assert!(opts.ignore_wal);
        assert_eq!(rest, v(&["search", "s"]));
    }

    #[test]
    fn usage_mentions_no_media() {
        assert!(usage().contains("--no-media"));
    }
}
