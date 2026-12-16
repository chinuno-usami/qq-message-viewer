//! GPUI 桌面界面（Linux/Windows 共用）。
//!
//! 状态层在 `UiState`，视图层只负责渲染与把用户操作转发给状态层。
//! 重型操作（打开数据库、构建媒体索引、同步搜索缓存）在后台线程执行，
//! 主线程只更新界面状态。

use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;

use chrono::{Local, TimeZone};
use gpui::prelude::{FluentBuilder as _, *};
use gpui::{
    div, img, px, rgb, size, uniform_list, AnyElement, App, Bounds, ClickEvent, ClipboardItem,
    Context, Entity, ExternalPaths, FontWeight, Image, ImageFormat, IntoElement, ObjectFit, Pixels,
    Render, ScrollStrategy, Size, Subscription, TextStyleRefinement, WhiteSpace, Window,
    WindowBounds, WindowOptions,
};
use gpui_base::SelectableText;
use gpui_component::button::{Button, ButtonVariants as _};
use gpui_component::checkbox::Checkbox;
use gpui_component::date_picker::{DatePicker, DatePickerEvent, DatePickerState};
use gpui_component::input::{Input, InputEvent, InputState};
use gpui_component::{
    v_virtual_list, Disableable as _, Root, Sizable as _, VirtualListScrollHandle,
};
use qq_core::aux_db::AuxData;
use qq_core::error::{CoreError, CoreResult};
use qq_core::key_provider::Passphrase;
use qq_core::media::MediaIndex;
use qq_core::model::{message_plain_text, Message, Segment, Session, SessionKind};
use qq_core::nt_db::{NtDatabase, SearchFilter};
use qq_core::nt_sqlcipher::is_plain_sqlite;
use qq_core::search_cache::{CacheBuildOptions, CacheBuildStats, CacheSearchFilter, SearchCache};
use qq_core::{key_store, memory_key};

use crate::state::UiState;
use crate::theme;

/// 后台任务打开只读连接所需的共享参数（辅助库/本机身份来自主连接，避免重扫与重复解析）。
struct BgDb {
    path: PathBuf,
    key: Option<Passphrase>,
    ignore_hot_wal: bool,
    aux: Arc<AuxData>,
    self_uid: Option<String>,
    self_uin: Option<i64>,
}

impl BgDb {
    fn open(&self) -> CoreResult<NtDatabase> {
        NtDatabase::open_shared(
            &self.path,
            self.key.as_ref(),
            self.ignore_hot_wal,
            self.aux.clone(),
            self.self_uid.clone(),
            self.self_uin,
        )
    }
}

#[derive(Clone, Default)]
struct StartupArgs {
    db: Option<PathBuf>,
    key: Option<String>,
    key_file: Option<PathBuf>,
    nt_data: Option<PathBuf>,
    help: bool,
}

impl StartupArgs {
    fn parse(args: &[String]) -> Self {
        let mut out = StartupArgs::default();
        let mut i = 0;
        while i < args.len() {
            let a = &args[i];
            let take = |i: &mut usize| -> Option<String> {
                *i += 1;
                args.get(*i).cloned()
            };
            match a.as_str() {
                "--db" => out.db = take(&mut i).map(PathBuf::from),
                "--key" => {
                    out.key = take(&mut i);
                    eprintln!(
                        "警告: --key <明文> 会出现在进程列表与 shell 历史中，建议改用 --key-file 或环境变量 QQ_NT_KEY"
                    );
                }
                "--key-file" => out.key_file = take(&mut i).map(PathBuf::from),
                "--nt-data" => out.nt_data = take(&mut i).map(PathBuf::from),
                "--help" | "-h" => out.help = true,
                _ if !a.starts_with('-') && out.db.is_none() => out.db = Some(PathBuf::from(a)),
                _ => {}
            }
            i += 1;
        }
        if out.key.is_none() && out.key_file.is_none() {
            out.key = std::env::var("QQ_NT_KEY")
                .ok()
                .filter(|k| !k.trim().is_empty());
        }
        out
    }
}

fn usage() -> &'static str {
    "qq-viewer — QQNT 聊天记录只读查看器

用法:
  qq-viewer [--db <nt_msg.db>] [--key-file <.ntqq_key>] [--nt-data <目录>]

密钥也可通过环境变量 QQ_NT_KEY 提供；--key <明文> 仍可用但会暴露在进程列表中，不推荐。

不传 --db 时可在界面中点击“打开数据库”或直接拖入文件。
加密库默认尝试同目录 .ntqq_key，失败会弹出密钥输入框。"
}

pub fn run() {
    let startup = StartupArgs::parse(&std::env::args().skip(1).collect::<Vec<_>>());
    if startup.help {
        println!("{}", usage());
        return;
    }
    gpui_platform::application().run(move |cx: &mut App| {
        gpui_component::init(cx);
        gpui_component::set_locale("zh-CN");
        let bounds = Bounds::centered(None, size(px(1280.), px(820.)), cx);
        let startup_for_window = startup.clone();
        cx.open_window(
            WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(bounds)),
                window_min_size: Some(size(px(960.), px(620.))),
                ..Default::default()
            },
            move |window, cx| {
                let view = cx.new(|cx| ViewerApp::new(window, cx, startup_for_window.clone()));
                cx.new(|cx| Root::new(view, window, cx))
            },
        )
        .detach_and_log_err(cx);
        cx.activate(true);
    });
}

fn ui_font() -> &'static str {
    if cfg!(target_os = "windows") {
        "Microsoft YaHei"
    } else {
        "Noto Sans CJK SC"
    }
}

fn fmt_timestamp(ts: i64) -> String {
    if ts <= 0 {
        return "-".into();
    }
    Local
        .timestamp_opt(ts, 0)
        .single()
        .map(|dt| dt.format("%Y-%m-%d %H:%M").to_string())
        .unwrap_or_else(|| ts.to_string())
}

fn fmt_time_short(ts: i64) -> String {
    if ts <= 0 {
        return String::new();
    }
    Local
        .timestamp_opt(ts, 0)
        .single()
        .map(|dt| {
            let now = Local::now();
            if dt.date_naive() == now.date_naive() {
                dt.format("%H:%M").to_string()
            } else if dt.format("%Y").to_string() == now.format("%Y").to_string() {
                dt.format("%m-%d %H:%M").to_string()
            } else {
                dt.format("%Y-%m-%d").to_string()
            }
        })
        .unwrap_or_else(|| ts.to_string())
}

fn fmt_date_bucket(ts: i64) -> String {
    if ts <= 0 {
        return "未知日期".into();
    }
    Local
        .timestamp_opt(ts, 0)
        .single()
        .map(|dt| dt.format("%Y 年 %m 月 %d 日").to_string())
        .unwrap_or_else(|| ts.to_string())
}

fn human_size(n: i64) -> String {
    if n < 1024 {
        return format!("{} B", n);
    }
    let kb = n as f64 / 1024.0;
    if kb < 1024.0 {
        return format!("{:.1} KB", kb);
    }
    let mb = kb / 1024.0;
    if mb < 1024.0 {
        return format!("{:.1} MB", mb);
    }
    format!("{:.2} GB", mb / 1024.0)
}

fn kind_label(kind: SessionKind) -> &'static str {
    match kind {
        SessionKind::C2c => "私聊",
        SessionKind::Group => "群聊",
        SessionKind::Dataline => "数据线",
        SessionKind::Unknown => "其他",
    }
}

/// 旧版默认缓存位置（数据库同目录）；仅在应用缓存目录不可用时回退使用。
fn legacy_cache_path_for(db_path: &Path) -> PathBuf {
    db_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."))
        .join("viewer-cache.sqlite")
}

/// 应用自身的缓存根目录（只用 std::env，不引入额外依赖）。
fn app_cache_root() -> Option<PathBuf> {
    let non_empty = |k: &str| {
        std::env::var_os(k)
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
    };
    if cfg!(target_os = "windows") {
        non_empty("LOCALAPPDATA").map(|p| p.join("qq-message-viewer").join("cache"))
    } else if cfg!(target_os = "macos") {
        non_empty("HOME").map(|p| p.join("Library/Caches/qq-message-viewer"))
    } else {
        non_empty("XDG_CACHE_HOME")
            .filter(|p| p.is_absolute())
            .or_else(|| non_empty("HOME").map(|h| h.join(".cache")))
            .map(|p| p.join("qq-message-viewer"))
    }
}

/// 搜索缓存路径：默认放在应用缓存目录，文件名取数据库绝对路径 SHA-256 的前 16 位十六进制；
/// 目录不可用/创建失败时回退到数据库同目录。会做文件系统操作，应在后台线程调用。
///
/// 注意：缓存中保存的是解密后的明文消息内容。
fn cache_path_for(db_path: &Path) -> PathBuf {
    use sha2::{Digest, Sha256};
    let Some(root) = app_cache_root() else {
        return legacy_cache_path_for(db_path);
    };
    if std::fs::create_dir_all(&root).is_err() {
        return legacy_cache_path_for(db_path);
    }
    let abs = std::fs::canonicalize(db_path).unwrap_or_else(|_| {
        std::env::current_dir()
            .map(|d| d.join(db_path))
            .unwrap_or_else(|_| db_path.to_path_buf())
    });
    let digest = Sha256::digest(abs.as_os_str().as_encoded_bytes());
    let name: String = digest.iter().take(8).map(|b| format!("{b:02x}")).collect();
    root.join(format!("{name}.sqlite"))
}

/// 定位已有搜索缓存：优先新位置，其次兼容旧版同目录位置。返回 (缓存路径, 是否已存在)。
fn locate_cache(db_path: &Path) -> (PathBuf, bool) {
    let new_path = cache_path_for(db_path);
    if new_path.is_file() {
        return (new_path, true);
    }
    let legacy = legacy_cache_path_for(db_path);
    if legacy.is_file() {
        return (legacy, true);
    }
    (new_path, false)
}

/// 打开数据库的请求（所有文件系统探测都在后台线程完成）。
struct OpenRequest {
    path: PathBuf,
    key_text: Option<String>,
    key_file: Option<PathBuf>,
    nt_data: Option<PathBuf>,
    /// 未显式指定 nt_data 时是否根据数据库位置推断
    infer_nt_data: bool,
}

/// 后台预检结果：决定直接打开还是弹出密钥窗口。
enum OpenPrep {
    Open(Option<Passphrase>),
    NeedKey(Option<String>),
}

/// 后台打开数据库成功后的结果（含可选的已有搜索缓存）。
struct OpenOutcome {
    state: UiState,
    cache_path: PathBuf,
}

/// 打开会话列表后缓存的汇总统计，避免每帧遍历全部会话。
#[derive(Clone, Copy, Default)]
struct SessionStats {
    total_msgs: i64,
    damaged: usize,
}

impl SessionStats {
    fn compute(state: &UiState) -> Self {
        Self {
            total_msgs: state.all_sessions.iter().map(|s| s.msg_count.max(0)).sum(),
            damaged: state.all_sessions.iter().filter(|s| s.damaged).count(),
        }
    }
}

fn read_key_candidates(path: &Path) -> Option<String> {
    // 与 CLI 一致：优先尝试数据库同目录 / 当前目录的 .ntqq_key
    let mut candidates = Vec::new();
    if let Some(dir) = path.parent() {
        candidates.push(dir.join(".ntqq_key"));
    }
    candidates.push(PathBuf::from(".ntqq_key"));
    for c in candidates {
        if c.is_file() {
            if let Ok(s) = std::fs::read_to_string(&c) {
                let trimmed = s.trim().to_string();
                if !trimmed.is_empty() {
                    return Some(trimmed);
                }
            }
        }
    }
    None
}

fn infer_nt_data(db_path: &Path) -> Option<PathBuf> {
    let dir = db_path.parent()?;
    for name in ["nt_data", "nt_data/nt_data"] {
        let p = dir.join(name);
        if p.is_dir() {
            return Some(p);
        }
    }
    None
}

fn parse_timestamp_input(text: &str) -> Option<i64> {
    let s = text.trim();
    if s.is_empty() {
        return None;
    }
    if s.chars().all(|c| c.is_ascii_digit()) {
        return s.parse::<i64>().ok();
    }
    let formats = [
        "%Y-%m-%d %H:%M:%S",
        "%Y-%m-%d %H:%M",
        "%Y/%m/%d %H:%M:%S",
        "%Y/%m/%d %H:%M",
        "%Y-%m-%d",
        "%Y/%m/%d",
    ];
    for fmt in formats {
        if fmt.contains("%H") {
            if let Ok(ndt) = chrono::NaiveDateTime::parse_from_str(s, fmt) {
                if let Some(dt) = Local.from_local_datetime(&ndt).single() {
                    return Some(dt.timestamp());
                }
            }
        } else if let Ok(nd) = chrono::NaiveDate::parse_from_str(s, fmt) {
            let ndt = nd.and_hms_opt(0, 0, 0)?;
            if let Some(dt) = Local.from_local_datetime(&ndt).single() {
                return Some(dt.timestamp());
            }
        }
    }
    None
}

#[derive(Clone)]
struct DetailOverlay {
    title: String,
    content: String,
}

/// 消息高度估算缓存键：消息列表边界/长度、媒体显示开关与媒体定位版本任一变化即重算。
#[derive(Clone, Copy, PartialEq, Eq)]
struct SizeCacheKey {
    session_hash: u64,
    len: usize,
    first_id: i64,
    last_id: i64,
    show_media: bool,
    media_rev: u64,
}

fn stable_text_hash(text: &str) -> u64 {
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    text.hash(&mut hasher);
    hasher.finish()
}

fn selectable_text(
    id: String,
    text: String,
    color: u32,
    font_size: f32,
    line_height: f32,
) -> SelectableText {
    SelectableText::new(id, text).text_style(TextStyleRefinement {
        color: Some(rgb(color).into()),
        font_size: Some(px(font_size).into()),
        line_height: Some(px(line_height).into()),
        white_space: Some(WhiteSpace::Normal),
        ..Default::default()
    })
}

fn detect_image_format(bytes: &[u8]) -> Option<ImageFormat> {
    if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        return Some(ImageFormat::Png);
    }
    if bytes.starts_with(b"\xff\xd8\xff") {
        return Some(ImageFormat::Jpeg);
    }
    if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        return Some(ImageFormat::Gif);
    }
    if bytes.len() >= 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        return Some(ImageFormat::Webp);
    }
    if bytes.starts_with(b"BM") {
        return Some(ImageFormat::Bmp);
    }
    if bytes.starts_with(b"II*\0") || bytes.starts_with(b"MM\0*") {
        return Some(ImageFormat::Tiff);
    }
    if bytes.starts_with(b"\0\0\x01\0") {
        return Some(ImageFormat::Ico);
    }
    let head = String::from_utf8_lossy(&bytes[..bytes.len().min(256)]).to_lowercase();
    if head.contains("<svg") {
        return Some(ImageFormat::Svg);
    }
    None
}

fn reveal_in_file_manager(path: &Path) -> std::io::Result<()> {
    #[cfg(target_os = "windows")]
    {
        std::process::Command::new("explorer")
            .arg("/select,")
            .arg(path)
            .spawn()
            .map(|_| ())
    }
    #[cfg(target_os = "macos")]
    {
        std::process::Command::new("open")
            .arg("-R")
            .arg(path)
            .spawn()
            .map(|_| ())
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        let target = if path.is_dir() {
            path
        } else {
            path.parent().unwrap_or(path)
        };
        std::process::Command::new("xdg-open")
            .arg(target)
            .spawn()
            .map(|_| ())
    }
    #[cfg(not(any(windows, unix)))]
    {
        let _ = path;
        Err(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "当前平台不支持打开文件夹",
        ))
    }
}

fn open_with_default_app(path: &Path) -> std::io::Result<()> {
    #[cfg(target_os = "windows")]
    {
        std::process::Command::new("explorer")
            .arg(path)
            .spawn()
            .map(|_| ())
    }
    #[cfg(target_os = "macos")]
    {
        std::process::Command::new("open")
            .arg(path)
            .spawn()
            .map(|_| ())
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        std::process::Command::new("xdg-open")
            .arg(path)
            .spawn()
            .map(|_| ())
    }
    #[cfg(not(any(windows, unix)))]
    {
        let _ = path;
        Err(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "当前平台不支持打开文件",
        ))
    }
}

fn pretty_detail_content(content: &str) -> String {
    let trimmed = content.trim();
    if trimmed.starts_with('{') || trimmed.starts_with('[') {
        if let Ok(value) = serde_json::from_str::<serde_json::Value>(trimmed) {
            if let Ok(pretty) = serde_json::to_string_pretty(&value) {
                return pretty;
            }
        }
    }
    content.to_string()
}

fn wrapped_line_count(text: &str, chars_per_line: usize) -> usize {
    let cpl = chars_per_line.max(1);
    let mut lines = 0usize;
    for line in text.split('\n') {
        lines += line.chars().count().max(1).div_ceil(cpl);
    }
    lines.max(1)
}

fn estimated_text_height(text: &str, chars_per_line: usize, line_h: f32) -> f32 {
    wrapped_line_count(text, chars_per_line) as f32 * line_h + 10.0
}

fn estimate_message_height(msg: &Message, show_media: bool, day_change: bool) -> Pixels {
    let mut h = 18.0; // 消息行内边距
    if day_change {
        h += 28.0;
    }
    h += 22.0; // 发送者/时间行
    let mut seg_h = 0.0f32;
    for seg in &msg.segments {
        let part = match seg {
            Segment::Text { text, .. } => estimated_text_height(text, 30, 20.0),
            Segment::RichText { text } => estimated_text_height(text, 30, 20.0),
            Segment::Image {
                md5,
                file_name,
                local_path,
                width,
                height,
                ..
            } => {
                let exists = show_media && local_path.is_some();
                if exists {
                    158.0
                } else {
                    let label = format!(
                        "[图片] {} · {}x{} · md5={}",
                        if file_name.is_empty() {
                            "(未命名)"
                        } else {
                            file_name.as_str()
                        },
                        width,
                        height,
                        md5
                    );
                    estimated_text_height(&label, 34, 17.0) + 12.0
                }
            }
            Segment::Reply { summary, inner, .. } => {
                let body_h = if summary.is_empty() {
                    inner
                        .iter()
                        .take(4)
                        .map(|inner_seg| match inner_seg {
                            Segment::Image {
                                md5,
                                file_name,
                                local_path,
                                width,
                                height,
                                ..
                            } => {
                                let exists = show_media && local_path.is_some();
                                if exists {
                                    158.0
                                } else {
                                    let label = format!(
                                        "[图片] {} · {}x{} · md5={}",
                                        if file_name.is_empty() {
                                            "(未命名)"
                                        } else {
                                            file_name.as_str()
                                        },
                                        width,
                                        height,
                                        md5
                                    );
                                    estimated_text_height(&label, 30, 17.0) + 12.0
                                }
                            }
                            Segment::Text { text, .. } | Segment::RichText { text } => {
                                estimated_text_height(text, 26, 18.0)
                            }
                            Segment::File { name, .. } => {
                                estimated_text_height(&format!("[文件] {}", name), 26, 18.0) + 4.0
                            }
                            Segment::Voice { file_name, .. } => {
                                estimated_text_height(&format!("[语音] {}", file_name), 26, 18.0)
                            }
                            _ => 44.0,
                        })
                        .sum::<f32>()
                        + 8.0
                } else {
                    estimated_text_height(summary, 28, 18.0)
                };
                body_h + 44.0
            }
            Segment::GrayTip { text } => estimated_text_height(text, 40, 17.0) + 8.0,
            Segment::Forward { json } => {
                let preview: String = json.chars().take(120).collect();
                estimated_text_height(&format!("[合并转发/卡片] {preview}"), 34, 17.0) + 18.0
            }
            Segment::Ark { xml, name } => {
                let brief = xml
                    .find("brief=\"")
                    .and_then(|pos| {
                        let rest = &xml[pos + 7..];
                        rest.find('"').map(|end| rest[..end].to_string())
                    })
                    .unwrap_or_else(|| xml.chars().take(100).collect());
                estimated_text_height(&format!("[卡片 {name}] {brief}"), 32, 17.0) + 18.0
            }
            Segment::File {
                name,
                md5,
                size,
                local_path,
                ..
            } => {
                let title = format!(
                    "[文件] {}",
                    if name.is_empty() {
                        "(未命名)"
                    } else {
                        name.as_str()
                    }
                );
                let meta = format!("{} · md5={}", human_size(*size), md5);
                let mut card_h = estimated_text_height(&title, 28, 19.0)
                    + estimated_text_height(&meta, 36, 17.0)
                    + 18.0;
                if let Some(p) = local_path.as_ref() {
                    card_h += estimated_text_height(p, 36, 17.0) + 6.0;
                    if !p.is_empty() {
                        card_h += 34.0;
                    }
                }
                card_h
            }
            Segment::Voice {
                md5,
                file_name,
                duration_ms,
                local_path,
            } => {
                let title = format!(
                    "[语音] {} {}",
                    if file_name.is_empty() {
                        "(未命名)"
                    } else {
                        file_name.as_str()
                    },
                    duration_ms
                        .map(|d| format!("{:.1}s", d as f64 / 1000.0))
                        .unwrap_or_default()
                );
                let meta = format!(
                    "md5={}{}",
                    md5,
                    local_path
                        .as_ref()
                        .map(|p| format!(" · {}", p))
                        .unwrap_or_default()
                );
                let mut card_h = estimated_text_height(&title, 28, 19.0)
                    + estimated_text_height(&meta, 34, 17.0);
                if local_path.is_some() {
                    card_h += 36.0;
                } else {
                    card_h += 4.0;
                }
                card_h + 8.0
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
                let title = format!(
                    "[视频] {} · {}x{} · {}s",
                    if file_name.is_empty() {
                        "(未命名)"
                    } else {
                        file_name.as_str()
                    },
                    width,
                    height,
                    duration.unwrap_or(0)
                );
                let meta = format!(
                    "md5={}{}",
                    md5,
                    local_path
                        .as_ref()
                        .map(|p| format!(" · {}", p))
                        .unwrap_or_default()
                );
                estimated_text_height(&title, 28, 19.0)
                    + estimated_text_height(&meta, 34, 17.0)
                    + 10.0
            }
            Segment::Face { id, text } => {
                let label = if text.is_empty() {
                    format!("[QQ 表情 {}]", id)
                } else {
                    format!("[QQ 表情 {}] {}", id, text)
                };
                estimated_text_height(&label, 32, 18.0) + 6.0
            }
            Segment::MarketFace { pack_id, name, .. } => {
                let label = format!(
                    "[商城表情] {} (pack={})",
                    if name.is_empty() {
                        "(未命名)"
                    } else {
                        name.as_str()
                    },
                    pack_id
                );
                estimated_text_height(&label, 32, 18.0) + 6.0
            }
            Segment::Unknown {
                content_type,
                raw_len,
            } => {
                let label = format!("[未知消息段 type={} {} bytes]", content_type, raw_len);
                estimated_text_height(&label, 34, 17.0) + 10.0
            }
            Segment::Corrupted { msg_id } => {
                estimated_text_height(&format!("[消息内容损坏 #{}]", msg_id), 34, 17.0) + 10.0
            }
            Segment::RedBag { summary } => {
                let label = format!(
                    "[红包] {}",
                    if summary.is_empty() {
                        "(无摘要)"
                    } else {
                        summary.as_str()
                    }
                );
                estimated_text_height(&label, 32, 18.0) + 8.0
            }
            Segment::Call {
                call_type,
                duration,
                summary,
            } => {
                let label = format!("[通话] type={} {}s {}", call_type, duration, summary);
                estimated_text_height(&label, 32, 18.0) + 8.0
            }
        };
        seg_h += part + 6.0;
    }
    if seg_h <= 0.0 {
        seg_h = 28.0;
    }
    h += seg_h;
    h = h.max(58.0);
    px(h)
}

pub struct ViewerApp {
    state: UiState,
    session_filter_input: Entity<InputState>,
    search_input: Entity<InputState>,
    sender_input: Entity<InputState>,
    date_picker: Entity<DatePickerState>,
    key_input: Entity<InputState>,
    _subscriptions: Vec<Subscription>,

    current_db_path: Option<PathBuf>,
    current_nt_data: Option<PathBuf>,
    passphrase: Option<Passphrase>,
    /// 因未合并 WAL 而暂停的打开请求（路径、密钥、nt_data），供“忽略 WAL 继续”使用
    pending_open: Option<(PathBuf, Option<Passphrase>, Option<PathBuf>)>,
    pending_key_path: Option<PathBuf>,
    pending_key_nt_data: Option<PathBuf>,

    show_key_dialog: bool,
    show_hot_wal_dialog: bool,
    key_dialog_error: Option<String>,
    remember_key: bool,
    /// 用户在本次密钥窗口中是否主动切换过“记住密钥”（只有主动取消勾选才删除已存密钥）
    remember_key_touched: bool,
    extracting_key: bool,
    save_key_on_success: bool,
    pending_notice: Option<String>,
    loading_text: Option<String>,
    cache_syncing: bool,
    cache_path: Option<PathBuf>,
    /// 当前 cache_path 处是否已有可搜索的缓存（打开/同步成功后为 true）
    cache_available: bool,
    exporting: bool,
    /// 打开会话列表时缓存的汇总统计
    session_stats: SessionStats,
    /// 媒体目录索引代际
    media_seq: u64,
    /// 密钥提取任务代际
    extract_seq: u64,
    /// 每次打开数据库递增；后台任务回调据此丢弃来自旧库的结果
    open_seq: u64,
    /// 消息高度估算缓存（避免每帧全量重算）
    size_cache: Option<(SizeCacheKey, Rc<Vec<Size<Pixels>>>)>,
    preview_image: Option<PathBuf>,
    message_scroll: VirtualListScrollHandle,
    show_search_results: bool,
    ignore_hot_wal: bool,
    searching: bool,
    search_seq: u64,
    nav_seq: u64,
    highlight_msg_id: Option<i64>,
    detail_overlay: Option<DetailOverlay>,
}

impl ViewerApp {
    fn new(window: &mut Window, cx: &mut Context<Self>, startup: StartupArgs) -> Self {
        window.set_window_title("QQ 聊天记录查看器");

        let session_filter_input =
            cx.new(|cx| InputState::new(window, cx).placeholder("筛选会话（标题 / QQ / UID）"));
        let search_input = cx.new(|cx| InputState::new(window, cx).placeholder("输入关键词…"));
        let sender_input =
            cx.new(|cx| InputState::new(window, cx).placeholder("发送者 UID / QQ（可选）"));
        let date_picker = cx.new(|cx| {
            DatePickerState::new(window, cx)
                .date_format("%Y-%m-%d")
                .number_of_months(1)
        });
        let key_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("32 位十六进制密钥或文本密钥")
                .masked(true)
        });

        let mut subscriptions = Vec::new();
        subscriptions.push(cx.subscribe(
            &session_filter_input,
            |this: &mut Self, _, event: &InputEvent, cx| {
                if matches!(event, InputEvent::Change) {
                    let text = this.session_filter_input.read(cx).value().to_string();
                    this.state.set_session_filter(&text);
                    cx.notify();
                }
            },
        ));
        subscriptions.push(cx.subscribe(
            &search_input,
            |this: &mut Self, _, event: &InputEvent, cx| {
                if matches!(event, InputEvent::PressEnter { .. }) {
                    this.on_search_current_impl(cx);
                    cx.notify();
                }
            },
        ));
        subscriptions.push(cx.subscribe(
            &date_picker,
            |this: &mut Self, _, event: &DatePickerEvent, cx| {
                let DatePickerEvent::Change(value) = event;
                if let Some(text) = value.format("%Y-%m-%d") {
                    this.on_date_picked(text.as_ref(), cx);
                    cx.notify();
                }
            },
        ));
        subscriptions.push(cx.subscribe_in(
            &key_input,
            window,
            |this: &mut Self, _, event: &InputEvent, window, cx| {
                if matches!(event, InputEvent::PressEnter { .. }) {
                    // 在事件回调中处理（而不是在 render 中改状态/启动任务）
                    this.confirm_key(window, cx);
                    cx.notify();
                }
            },
        ));

        let mut app = Self {
            state: UiState::new(),
            session_filter_input,
            search_input,
            sender_input,
            date_picker,
            key_input,
            _subscriptions: subscriptions,
            current_db_path: None,
            current_nt_data: None,
            passphrase: None,
            pending_open: None,
            pending_key_path: None,
            pending_key_nt_data: None,
            show_key_dialog: false,
            show_hot_wal_dialog: false,
            key_dialog_error: None,
            remember_key: false,
            remember_key_touched: false,
            extracting_key: false,
            save_key_on_success: false,
            pending_notice: None,
            loading_text: None,
            cache_syncing: false,
            cache_path: None,
            cache_available: false,
            exporting: false,
            session_stats: SessionStats::default(),
            media_seq: 0,
            extract_seq: 0,
            open_seq: 0,
            size_cache: None,
            preview_image: None,
            message_scroll: VirtualListScrollHandle::new(),
            show_search_results: false,
            ignore_hot_wal: false,
            searching: false,
            search_seq: 0,
            nav_seq: 0,
            highlight_msg_id: None,
            detail_overlay: None,
        };

        if let Some(db) = startup.db.clone() {
            // 读密钥文件、推断 nt_data 等 IO 均放到后台预检任务中
            let infer = startup.nt_data.is_none();
            app.open_database(
                OpenRequest {
                    path: db,
                    key_text: startup.key.clone(),
                    key_file: startup.key_file.clone(),
                    nt_data: startup.nt_data.clone(),
                    infer_nt_data: infer,
                },
                window,
                cx,
            );
        } else if let Some(dir) = startup.nt_data.clone() {
            app.start_media_dir(dir, cx);
        }

        app
    }

    fn bg_db(&self) -> Option<BgDb> {
        let db = self.state.db.as_ref()?;
        Some(BgDb {
            path: db.path().to_path_buf(),
            key: self.passphrase.clone(),
            ignore_hot_wal: self.ignore_hot_wal,
            aux: db.aux.clone(),
            self_uid: db.self_uid.clone(),
            self_uin: db.self_uin,
        })
    }

    fn next_nav_seq(&mut self) -> u64 {
        self.nav_seq = self.nav_seq.wrapping_add(1);
        self.nav_seq
    }

    /// 打开数据库：文件存在性、明文检测、读取密钥文件/候选 .ntqq_key、已保存密钥、
    /// nt_data 推断全部在后台完成；主线程只根据预检结果决定直接打开或弹出密钥窗口。
    fn open_database(&mut self, req: OpenRequest, window: &mut Window, cx: &mut Context<Self>) {
        self.state.error = None;
        self.show_hot_wal_dialog = false;
        self.loading_text = Some("正在检查数据库…".into());
        // 新一轮打开：使在途的打开/预检结果失效（start_open_with_options 会再次递增）
        self.open_seq = self.open_seq.wrapping_add(1);
        let open_seq = self.open_seq;
        let path = req.path.clone();
        let task = cx.background_spawn(async move {
            if !req.path.is_file() {
                return Err(format!("数据库不存在: {}", req.path.display()));
            }
            let nt_data = req.nt_data.clone().or_else(|| {
                req.infer_nt_data
                    .then(|| infer_nt_data(&req.path))
                    .flatten()
            });
            if is_plain_sqlite(&req.path) {
                return Ok((nt_data, OpenPrep::Open(None)));
            }
            let mut key_text = req.key_text.clone();
            if key_text.is_none() {
                if let Some(kf) = req.key_file.as_ref() {
                    match std::fs::read_to_string(kf) {
                        Ok(t) => key_text = Some(t),
                        Err(e) => {
                            return Ok((
                                nt_data,
                                OpenPrep::NeedKey(Some(format!("读取密钥文件失败: {e}"))),
                            ))
                        }
                    }
                }
            }
            if key_text.is_none() {
                key_text = read_key_candidates(&req.path);
            }
            if let Some(mut text) = key_text {
                let r = Passphrase::from_input(text.trim());
                zeroize::Zeroize::zeroize(&mut text);
                return Ok(match r {
                    Ok(k) => (nt_data, OpenPrep::Open(Some(k))),
                    Err(e) => (nt_data, OpenPrep::NeedKey(Some(e.to_string()))),
                });
            }
            Ok(match key_store::load_saved_key() {
                Ok(Some(saved)) => (nt_data, OpenPrep::Open(Some(saved))),
                Ok(None) => (nt_data, OpenPrep::NeedKey(None)),
                Err(e) => (
                    nt_data,
                    OpenPrep::NeedKey(Some(format!("读取已保存密钥失败: {e}"))),
                ),
            })
        });
        cx.spawn_in(window, async move |this, cx| {
            let result = task.await;
            let _ = this.update_in(cx, |view, window, cx| {
                if view.open_seq != open_seq {
                    return;
                }
                view.loading_text = None;
                match result {
                    Err(msg) => {
                        view.state.error = Some(msg);
                        view.state.status = "打开失败".into();
                    }
                    Ok((nt_data, OpenPrep::Open(key))) => view.start_open(path, key, nt_data, cx),
                    Ok((nt_data, OpenPrep::NeedKey(err))) => {
                        if let Some(e) = err.as_ref() {
                            view.state.error = Some(e.clone());
                        }
                        view.open_key_dialog(path, nt_data, err, window, cx);
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn open_key_dialog(
        &mut self,
        path: PathBuf,
        nt_data: Option<PathBuf>,
        error: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.pending_key_path = Some(path);
        self.pending_key_nt_data = nt_data;
        self.remember_key_touched = false;
        self.key_dialog_error = error;
        self.show_key_dialog = true;
        // 使在途的密钥提取结果失效（结果只能用于发起它的那次密钥窗口）
        self.extract_seq = self.extract_seq.wrapping_add(1);
        self.extracting_key = false;
        self.key_input
            .update(cx, |state, cx| state.focus(window, cx));
        cx.notify();
    }

    fn start_open(
        &mut self,
        path: PathBuf,
        key: Option<Passphrase>,
        nt_data: Option<PathBuf>,
        cx: &mut Context<Self>,
    ) {
        self.start_open_with_options(path, key, nt_data, false, cx);
    }

    /// 后台打开数据库。当前库的路径/密钥/缓存等状态只在打开**成功**后才替换：
    /// 失败时旧库仍保持一致可用（避免旧库 state 搭配新库路径/密钥）。
    fn start_open_with_options(
        &mut self,
        path: PathBuf,
        key: Option<Passphrase>,
        nt_data: Option<PathBuf>,
        ignore_hot_wal: bool,
        cx: &mut Context<Self>,
    ) {
        self.show_key_dialog = false;
        self.show_hot_wal_dialog = false;
        self.key_dialog_error = None;
        self.state.error = None;
        self.loading_text = Some("正在打开数据库并构建索引…".into());
        self.state.status = format!("正在打开 {} …", path.display());
        // 新的打开操作：使在途的打开/媒体索引结果失效
        self.open_seq = self.open_seq.wrapping_add(1);
        let open_seq = self.open_seq;

        let key_for_task = key.clone();
        let nt_data_for_task = nt_data.clone();
        let path_for_task = path.clone();
        let task = cx.background_spawn(async move {
            let mut state = UiState::open_with_options(
                &path_for_task,
                key_for_task.as_ref(),
                nt_data_for_task.as_deref(),
                ignore_hot_wal,
            )?;
            // 已有搜索缓存（新位置优先，兼容旧版同目录位置）也在后台打开，不阻止打开
            let (cache_path, exists) = locate_cache(&path_for_task);
            if exists {
                let _ = state.open_search_cache(&cache_path);
                state.error = None;
            }
            Ok::<_, CoreError>(OpenOutcome { state, cache_path })
        });

        cx.spawn(async move |this, cx| {
            let result = task.await;
            let _ = this.update(cx, |view, cx| {
                if view.open_seq != open_seq {
                    // 已有更新的打开操作，丢弃旧结果
                    return;
                }
                view.loading_text = None;
                match result {
                    Ok(OpenOutcome { state, cache_path }) => {
                        // 打开成功：此时才切换到新库，并使旧库的在途导航/搜索/同步结果失效
                        view.nav_seq = view.nav_seq.wrapping_add(1);
                        view.search_seq = view.search_seq.wrapping_add(1);
                        view.media_seq = view.media_seq.wrapping_add(1);
                        view.searching = false;
                        view.cache_syncing = false;
                        view.size_cache = None;
                        view.preview_image = None;
                        view.show_search_results = false;
                        view.detail_overlay = None;
                        view.highlight_msg_id = None;
                        view.current_db_path = Some(path.clone());
                        view.current_nt_data = nt_data.clone();
                        view.passphrase = key.clone();
                        view.ignore_hot_wal = ignore_hot_wal;
                        view.pending_open = None;
                        view.cache_available = state.search_cache.is_some();
                        view.cache_path = Some(cache_path);
                        // 密钥窗口对应的待定路径不再需要
                        view.pending_key_path = None;
                        view.pending_key_nt_data = None;
                        view.session_stats = SessionStats::compute(&state);
                        view.state = state;
                        view.message_scroll.scroll_to_bottom();
                        view.state.status = format!(
                            "已打开 {}（{} 个会话）",
                            path.display(),
                            view.state.all_sessions.len()
                        );
                        if let Some(wal) = view.state.db.as_ref().and_then(|db| db.hot_wal.as_ref())
                        {
                            view.state.status.push_str(&format!(
                                " · 警告: 已忽略未合并 WAL {}，最新消息可能缺失",
                                wal.display()
                            ));
                        }
                        if view.save_key_on_success {
                            view.save_key_on_success = false;
                            if let Some(key) = view.passphrase.as_ref() {
                                if let Err(e) = key_store::save_key(key) {
                                    view.pending_notice = Some(format!("保存密钥失败: {e}"));
                                }
                            }
                        }
                        if let Some(notice) = view.pending_notice.take() {
                            view.state.status.push_str(" · ");
                            view.state.status.push_str(&notice);
                        }
                    }
                    Err(e) => {
                        view.save_key_on_success = false;
                        view.pending_notice = None;
                        let is_key_error =
                            matches!(&e, CoreError::MissingKey { .. } | CoreError::WrongKey(_));
                        let is_hot_wal = matches!(&e, CoreError::HotWal { .. });
                        view.state.error = Some(e.to_string());
                        view.state.status = "打开失败".into();
                        if is_hot_wal {
                            // 记住本次待打开参数，供“忽略 WAL 继续打开”使用（不影响当前已打开的库）
                            view.pending_open = Some((path.clone(), key.clone(), nt_data.clone()));
                            view.show_hot_wal_dialog = true;
                        } else if is_key_error {
                            // 密钥错误总是针对“本次”打开的库，不复用之前的待定路径
                            view.pending_key_path = Some(path.clone());
                            view.pending_key_nt_data = nt_data.clone();
                            view.remember_key_touched = false;
                            view.extract_seq = view.extract_seq.wrapping_add(1);
                            view.extracting_key = false;
                            view.show_key_dialog = true;
                            view.key_dialog_error = Some(e.to_string());
                        }
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn confirm_key(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let text = self.key_input.read(cx).value().to_string();
        if text.trim().is_empty() {
            self.key_dialog_error = Some("密钥不能为空".into());
            return;
        }
        let key = match Passphrase::from_input(&text) {
            Ok(k) => k,
            Err(e) => {
                self.key_dialog_error = Some(e.to_string());
                return;
            }
        };
        let Some(path) = self.pending_key_path.clone() else {
            self.key_dialog_error = Some("没有待打开的数据库".into());
            return;
        };
        // 清空输入框中的明文（Passphrase 负责内存清零）
        self.key_input
            .update(cx, |state, cx| state.set_value("", window, cx));
        self.save_key_on_success = self.remember_key && key_store::is_supported();
        // 只有用户在本窗口主动取消勾选时才删除已保存密钥；
        // 临时输入其他库的密钥不应清掉已存密钥。
        if key_store::is_supported() && self.remember_key_touched && !self.remember_key {
            let _ = key_store::clear_saved_key();
        }
        let nt_data = self.pending_key_nt_data.clone();
        self.start_open(path, Some(key), nt_data, cx);
    }

    fn start_media_dir(&mut self, dir: PathBuf, cx: &mut Context<Self>) {
        self.loading_text = Some("正在索引媒体目录…".into());
        self.state.error = None;
        // 代际：连续选择目录或期间切换数据库时，只接受最新一次的索引结果
        self.media_seq = self.media_seq.wrapping_add(1);
        let media_seq = self.media_seq;
        let open_seq = self.open_seq;
        let dir_for_task = dir.clone();
        let task = cx.background_spawn(async move {
            // 目录检查同样放在后台，避免网络盘等阻塞界面
            dir_for_task
                .is_dir()
                .then(|| MediaIndex::build(&dir_for_task))
        });
        cx.spawn(async move |this, cx| {
            let idx = task.await;
            let _ = this.update(cx, |view, cx| {
                if view.media_seq != media_seq || view.open_seq != open_seq {
                    return;
                }
                view.loading_text = None;
                let Some(idx) = idx else {
                    view.state.error = Some(format!("媒体目录不存在: {}", dir.display()));
                    cx.notify();
                    return;
                };
                let empty = idx.is_empty();
                view.current_nt_data = Some(dir.clone());
                view.state.set_media_index(Some(idx));
                view.state.status = if empty {
                    "媒体目录中没有找到可索引文件（已保留占位）".into()
                } else {
                    format!("媒体索引已更新（{}）", dir.display())
                };
                cx.notify();
            });
        })
        .detach();
    }

    fn on_open_db(&mut self, _: &ClickEvent, window: &mut Window, cx: &mut Context<Self>) {
        // 异步文件对话框：不阻塞 GPUI 事件循环
        let dialog = rfd::AsyncFileDialog::new()
            .set_title("选择 nt_msg.db（加密或明文均可）")
            .add_filter("QQ 数据库", &["db", "sqlite", "sqlite3"])
            .pick_file();
        cx.spawn_in(window, async move |this, cx| {
            let Some(handle) = dialog.await else { return };
            let path = handle.path().to_path_buf();
            let _ = this.update_in(cx, |view, window, cx| {
                let nt_data = view.current_nt_data.clone();
                let infer = nt_data.is_none();
                view.open_database(
                    OpenRequest {
                        path,
                        key_text: None,
                        key_file: None,
                        nt_data,
                        infer_nt_data: infer,
                    },
                    window,
                    cx,
                );
                cx.notify();
            });
        })
        .detach();
    }

    fn on_media_dir(&mut self, _: &ClickEvent, _window: &mut Window, cx: &mut Context<Self>) {
        let dialog = rfd::AsyncFileDialog::new()
            .set_title("选择 QQ 的 nt_data 目录")
            .pick_folder();
        cx.spawn(async move |this, cx| {
            let Some(handle) = dialog.await else { return };
            let dir = handle.path().to_path_buf();
            let _ = this.update(cx, |view, cx| {
                view.start_media_dir(dir, cx);
                cx.notify();
            });
        })
        .detach();
    }

    fn on_toggle_media(&mut self, _: &ClickEvent, _window: &mut Window, cx: &mut Context<Self>) {
        let next = !self.state.show_media;
        self.state.set_show_media(next);
        self.state.status = if next {
            "已显示媒体".into()
        } else {
            "已隐藏媒体（仅显示占位卡片）".into()
        };
        cx.notify();
    }

    fn on_key_file_pick(&mut self, _: &ClickEvent, window: &mut Window, cx: &mut Context<Self>) {
        let dialog = rfd::AsyncFileDialog::new()
            .set_title("选择 .ntqq_key 文件")
            .pick_file();
        cx.spawn_in(window, async move |this, cx| {
            let Some(handle) = dialog.await else { return };
            let path = handle.path().to_path_buf();
            // 读取放在后台线程
            let read = cx
                .background_spawn(async move { std::fs::read_to_string(&path) })
                .await;
            let _ = this.update_in(cx, |view, window, cx| {
                match read {
                    Ok(mut text) => {
                        let trimmed = text.trim().to_string();
                        zeroize::Zeroize::zeroize(&mut text);
                        view.key_input
                            .update(cx, |state, cx| state.set_value(trimmed, window, cx));
                        view.key_input
                            .update(cx, |state, cx| state.focus(window, cx));
                        view.key_dialog_error = None;
                    }
                    Err(e) => {
                        view.key_dialog_error = Some(format!("读取密钥文件失败: {e}"));
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn on_hot_wal_cancel(&mut self, _: &ClickEvent, _window: &mut Window, cx: &mut Context<Self>) {
        self.show_hot_wal_dialog = false;
        self.pending_open = None;
        self.state.error = None;
        self.state.status = "已取消打开".into();
        cx.notify();
    }

    fn on_hot_wal_ignore(&mut self, _: &ClickEvent, _window: &mut Window, cx: &mut Context<Self>) {
        self.show_hot_wal_dialog = false;
        let Some((path, key, nt_data)) = self.pending_open.take() else {
            self.state.error = Some("没有待打开的数据库".into());
            cx.notify();
            return;
        };
        self.start_open_with_options(path, key, nt_data, true, cx);
        cx.notify();
    }

    fn on_key_cancel(&mut self, _: &ClickEvent, _window: &mut Window, cx: &mut Context<Self>) {
        self.show_key_dialog = false;
        // 取消后丢弃在途的密钥提取结果
        self.extract_seq = self.extract_seq.wrapping_add(1);
        self.extracting_key = false;
        self.key_dialog_error = None;
        self.save_key_on_success = false;
        self.state.status = "已取消打开".into();
        cx.notify();
    }

    fn on_key_confirm(&mut self, _: &ClickEvent, window: &mut Window, cx: &mut Context<Self>) {
        self.confirm_key(window, cx);
        cx.notify();
    }

    fn on_extract_key(&mut self, _: &ClickEvent, _window: &mut Window, cx: &mut Context<Self>) {
        if self.extracting_key {
            return;
        }
        let Some(path) = self.pending_key_path.clone() else {
            self.key_dialog_error = Some("没有待打开的数据库".into());
            cx.notify();
            return;
        };
        self.extracting_key = true;
        self.key_dialog_error = None;
        self.state.status = "正在只读扫描 QQ 进程内存…".into();
        self.extract_seq = self.extract_seq.wrapping_add(1);
        let extract_seq = self.extract_seq;
        let path_for_task = path.clone();
        let task =
            cx.background_spawn(
                async move { memory_key::extract_key_from_qq_process(&path_for_task) },
            );
        cx.spawn(async move |this, cx| {
            let result = task.await;
            let _ = this.update(cx, |view, cx| {
                // 只接受最新一次、且仍针对同一待打开库的提取结果
                if view.extract_seq != extract_seq
                    || !view.show_key_dialog
                    || view.pending_key_path.as_deref() != Some(path.as_path())
                {
                    return;
                }
                view.extracting_key = false;
                match result {
                    Ok(key) => {
                        let nt_data = view.pending_key_nt_data.clone();
                        view.save_key_on_success = view.remember_key && key_store::is_supported();
                        view.start_open(path, Some(key), nt_data, cx);
                    }
                    Err(e) => {
                        view.key_dialog_error = Some(e.to_string());
                    }
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    fn sender_filter_values(&self, cx: &App) -> (Option<String>, Option<i64>) {
        let sender = self.sender_input.read(cx).value().trim().to_string();
        if sender.is_empty() {
            return (None, None);
        }
        if sender.chars().all(|c| c.is_ascii_digit()) {
            if let Ok(qq) = sender.parse::<i64>() {
                return (None, Some(qq));
            }
        }
        (Some(sender), None)
    }

    fn on_search_current(&mut self, _: &ClickEvent, _window: &mut Window, cx: &mut Context<Self>) {
        self.on_search_current_impl(cx);
        cx.notify();
    }

    fn on_search_current_impl(&mut self, cx: &mut Context<Self>) {
        if self.searching {
            return;
        }
        let keyword = self.search_input.read(cx).value().trim().to_string();
        let (sender_uid, sender_qq) = self.sender_filter_values(cx);
        if keyword.is_empty() && sender_uid.is_none() && sender_qq.is_none() {
            self.state.error = Some("请输入搜索关键词或发送者筛选条件".into());
            self.state.status = "搜索条件为空".into();
            return;
        }
        let Some(session) = self.state.selected.clone() else {
            self.state.error = Some("请先选择会话".into());
            return;
        };
        let Some(bg) = self.bg_db() else {
            self.state.error = Some("尚未打开数据库".into());
            return;
        };
        let filter = SearchFilter {
            keyword: if keyword.is_empty() {
                None
            } else {
                Some(keyword.clone())
            },
            sender_uid,
            sender_qq,
            min_time: None,
            max_time: None,
        };
        self.state.error = None;
        self.state.clear_search();
        self.state.clear_cache_results();
        self.state.search_query = keyword.clone();
        self.state.status = "正在后台搜索当前会话…".into();
        self.show_search_results = true;
        self.searching = true;
        self.search_seq = self.search_seq.wrapping_add(1);
        let seq = self.search_seq;
        let query_for_status = keyword;
        let task = cx.background_spawn(async move {
            let db = bg.open()?;
            db.search_session(&session, &filter, 300)
        });
        cx.spawn(async move |this, cx| {
            let result: CoreResult<Vec<Message>> = task.await;
            let _ = this.update(cx, |view, cx| {
                if view.search_seq != seq {
                    return;
                }
                view.searching = false;
                match result {
                    Ok(hits) => {
                        view.state.set_search_results(query_for_status, hits);
                        view.show_search_results = true;
                    }
                    Err(e) => {
                        view.state.error = Some(e.to_string());
                        view.state.status = "搜索失败".into();
                    }
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    fn on_search_cache(&mut self, _: &ClickEvent, _window: &mut Window, cx: &mut Context<Self>) {
        if self.searching {
            return;
        }
        let keyword = self.search_input.read(cx).value().trim().to_string();
        if keyword.is_empty() {
            self.state.error = Some("缓存搜索需要输入关键词".into());
            cx.notify();
            return;
        }
        // 缓存路径在打开数据库时（后台）已确定；未同步过则提示先同步
        let cache_path = self.cache_path.clone().filter(|_| self.cache_available);
        let Some(cache_path) = cache_path else {
            self.state.error = Some("尚未同步搜索缓存，请先点击“同步缓存”".into());
            cx.notify();
            return;
        };
        let (sender_uid, sender_qq) = self.sender_filter_values(cx);
        let filter = CacheSearchFilter {
            sender_uid,
            sender_qq,
            ..Default::default()
        };
        self.state.error = None;
        self.state.clear_search();
        self.state.clear_cache_results();
        self.state.search_query = keyword.clone();
        self.state.status = "正在后台搜索缓存…".into();
        self.show_search_results = true;
        self.searching = true;
        self.search_seq = self.search_seq.wrapping_add(1);
        let seq = self.search_seq;
        let query = keyword.clone();
        let task = cx.background_spawn(async move {
            let cache = SearchCache::open(&cache_path)?;
            cache.search(&query, &filter, 300)
        });
        cx.spawn(async move |this, cx| {
            let result = task.await;
            let _ = this.update(cx, |view, cx| {
                if view.search_seq != seq {
                    return;
                }
                view.searching = false;
                match result {
                    Ok(hits) => {
                        view.state.set_cache_results(keyword, hits);
                        view.show_search_results = true;
                    }
                    Err(e) => {
                        view.state.error = Some(e.to_string());
                        view.state.status = "缓存搜索失败".into();
                    }
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    fn on_clear_search(&mut self, _: &ClickEvent, window: &mut Window, cx: &mut Context<Self>) {
        self.search_seq = self.search_seq.wrapping_add(1);
        self.searching = false;
        self.state.clear_search();
        self.state.clear_cache_results();
        self.search_input
            .update(cx, |state, cx| state.set_value("", window, cx));
        self.show_search_results = false;
        self.state.status = "已清除搜索".into();
        cx.notify();
    }

    fn on_date_picked(&mut self, text: &str, cx: &mut Context<Self>) {
        let Some(ts) = parse_timestamp_input(text) else {
            self.state.error = Some("日期格式无效".into());
            return;
        };
        self.jump_to_timestamp(ts, cx);
    }

    fn jump_to_timestamp(&mut self, ts: i64, cx: &mut Context<Self>) {
        let Some(session) = self.state.selected.clone() else {
            self.state.error = Some("请先选择会话".into());
            cx.notify();
            return;
        };
        let Some(bg) = self.bg_db() else {
            self.state.error = Some("未打开数据库".into());
            cx.notify();
            return;
        };
        self.state.error = None;
        let limit = self.state.page_size;
        let seq = self.next_nav_seq();
        let target_session = session.clone();
        let task = cx.background_spawn(async move {
            let db = bg.open()?;
            UiState::fetch_time_page(&db, &session, ts, limit)
        });
        cx.spawn(async move |this, cx| {
            let result: CoreResult<(qq_core::nt_db::MessagePage, bool)> = task.await;
            let _ = this.update(cx, |view, cx| {
                if view.nav_seq != seq {
                    return;
                }
                match result {
                    Ok((page, has_newer)) => {
                        // 迟到结果若已不属于当前会话则丢弃
                        if !view
                            .state
                            .apply_time_jump_for(&target_session, ts, page, has_newer)
                        {
                            return;
                        }
                        if !view.state.messages.is_empty() {
                            let ix = view
                                .state
                                .messages
                                .iter()
                                .rposition(|m| m.time <= ts)
                                .unwrap_or_else(|| view.state.messages.len().saturating_sub(1));
                            view.highlight_msg_id = view.state.messages.get(ix).map(|m| m.msg_id);
                            view.message_scroll
                                .scroll_to_item(ix, ScrollStrategy::Center);
                        }
                    }
                    Err(e) => {
                        view.state.error = Some(e.to_string());
                    }
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    fn on_load_older(&mut self, _: &ClickEvent, _window: &mut Window, cx: &mut Context<Self>) {
        let (Some(session), Some(cursor)) =
            (self.state.selected.clone(), self.state.older_cursor())
        else {
            return;
        };
        let Some(bg) = self.bg_db() else {
            self.state.error = Some("未打开数据库".into());
            cx.notify();
            return;
        };
        let limit = self.state.page_size;
        let seq = self.next_nav_seq();
        let target_session = session.clone();
        let task = cx.background_spawn(async move {
            let db = bg.open()?;
            db.before(&session, &cursor, limit)
        });
        cx.spawn(async move |this, cx| {
            let result: CoreResult<qq_core::nt_db::MessagePage> = task.await;
            let _ = this.update(cx, |view, cx| {
                if view.nav_seq != seq {
                    return;
                }
                match result {
                    Ok(page) => {
                        view.state.error = None;
                        let added = view.state.apply_older_page_for(&target_session, page);
                        if added.unwrap_or(0) > 0 {
                            view.message_scroll.scroll_to_item(0, ScrollStrategy::Top);
                        }
                    }
                    Err(e) => view.state.error = Some(e.to_string()),
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    fn on_load_newer(&mut self, _: &ClickEvent, _window: &mut Window, cx: &mut Context<Self>) {
        let (Some(session), Some(cursor)) =
            (self.state.selected.clone(), self.state.newer_cursor())
        else {
            return;
        };
        let Some(bg) = self.bg_db() else {
            self.state.error = Some("未打开数据库".into());
            cx.notify();
            return;
        };
        let limit = self.state.page_size;
        let seq = self.next_nav_seq();
        let target_session = session.clone();
        let task = cx.background_spawn(async move {
            let db = bg.open()?;
            db.after(&session, &cursor, limit)
        });
        cx.spawn(async move |this, cx| {
            let result: CoreResult<qq_core::nt_db::MessagePage> = task.await;
            let _ = this.update(cx, |view, cx| {
                if view.nav_seq != seq {
                    return;
                }
                match result {
                    Ok(page) => {
                        view.state.error = None;
                        let added = view.state.apply_newer_page_for(&target_session, page);
                        if added.unwrap_or(0) > 0 {
                            view.message_scroll.scroll_to_bottom();
                        }
                    }
                    Err(e) => view.state.error = Some(e.to_string()),
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    fn on_sync_cache(&mut self, _: &ClickEvent, _window: &mut Window, cx: &mut Context<Self>) {
        if self.cache_syncing {
            return;
        }
        // cache_path 在打开数据库成功时确定（与当前库一致，避免写入其他库的缓存）
        let Some(cache_path) = self.cache_path.clone() else {
            self.state.error = Some("请先打开数据库".into());
            cx.notify();
            return;
        };
        self.cache_syncing = true;
        self.state.error = None;
        // 注意：搜索缓存保存的是解密后的明文消息，位于应用缓存目录
        self.state.status = format!(
            "正在增量同步搜索缓存（明文，位于 {}；单次最多约 20 个会话 / 5 万条消息）…",
            cache_path.display()
        );

        let Some(bg) = self.bg_db() else {
            self.cache_syncing = false;
            self.state.error = Some("请先打开数据库".into());
            cx.notify();
            return;
        };
        let options = CacheBuildOptions {
            max_messages: Some(50_000),
            max_sessions: Some(20),
            page_size: 512,
        };
        let open_seq = self.open_seq;
        let cache_path_for_task = cache_path.clone();
        let task = cx.background_spawn(async move {
            let db = bg.open()?;
            let mut cache = SearchCache::open(&cache_path_for_task)?;
            let stats = cache.sync_db(&db, &options)?;
            // 同步后的缓存连接直接交给 UI 状态，不在主线程重新打开
            Ok::<_, CoreError>((stats, cache))
        });

        cx.spawn(async move |this, cx| {
            let result: CoreResult<(CacheBuildStats, SearchCache)> = task.await;
            let _ = this.update(cx, |view, cx| {
                if view.open_seq != open_seq {
                    // 同步期间已切换到其他数据库：结果属于旧库，丢弃
                    return;
                }
                view.cache_syncing = false;
                match result {
                    Ok((stats, cache)) => {
                        view.state.set_search_cache(cache);
                        view.cache_available = true;
                        {
                            let suffix = if stats.truncated {
                                "（已截断，可再次点击继续增量同步）"
                            } else {
                                ""
                            };
                            view.state.status = format!(
                                "搜索缓存同步：处理 {} 个会话，新增 {} 条消息，损坏会话 {}{}",
                                stats.sessions_processed,
                                stats.messages_added,
                                stats.damaged_sessions,
                                suffix
                            );
                            view.state.error = stats
                                .last_error
                                .as_ref()
                                .map(|e| format!("部分会话读取失败（下次同步重试）: {e}"));
                        }
                    }
                    Err(e) => {
                        view.state.error = Some(e.to_string());
                        view.state.status = "搜索缓存同步失败".into();
                    }
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    fn on_export_html(&mut self, _: &ClickEvent, _window: &mut Window, cx: &mut Context<Self>) {
        self.export_impl(false, cx);
        cx.notify();
    }

    fn on_export_mhtml(&mut self, _: &ClickEvent, _window: &mut Window, cx: &mut Context<Self>) {
        self.export_impl(true, cx);
        cx.notify();
    }

    fn export_impl(&mut self, mhtml: bool, cx: &mut Context<Self>) {
        let Some(session) = self.state.selected.clone() else {
            self.state.error = Some("请先选择会话".into());
            return;
        };
        if self.state.messages.is_empty() {
            self.state.error = Some("当前会话没有可导出的消息".into());
            return;
        }
        let ext = if mhtml { "mhtml" } else { "html" };
        let default_name = format!(
            "{}_{}.{}",
            session
                .title
                .replace(['/', '\\', ':', '*', '?', '"', '<', '>', '|'], "_"),
            session.id.chat_id,
            ext
        );
        if self.exporting {
            self.state.error = Some("已有导出任务在进行中".into());
            return;
        }
        // 先取快照（对应用户点击时看到的内容），再弹出异步保存对话框，不阻塞事件循环
        let (session, messages) = match self.state.export_snapshot() {
            Ok(v) => v,
            Err(e) => {
                self.state.error = Some(e.to_string());
                return;
            }
        };
        let dialog = rfd::AsyncFileDialog::new()
            .set_title(if mhtml {
                "导出 MHTML（含内嵌图片）"
            } else {
                "导出 HTML"
            })
            .set_file_name(&default_name)
            .save_file();
        cx.spawn(async move |this, cx| {
            let Some(handle) = dialog.await else { return };
            let path = handle.path().to_path_buf();
            let _ = this.update(cx, |view, cx| {
                view.start_export(path, session, messages, mhtml, cx);
                cx.notify();
            });
        })
        .detach();
    }

    fn start_export(
        &mut self,
        path: PathBuf,
        session: Session,
        messages: Vec<Message>,
        mhtml: bool,
        cx: &mut Context<Self>,
    ) {
        if self.exporting {
            self.state.error = Some("已有导出任务在进行中".into());
            return;
        }
        let count = messages.len();
        self.exporting = true;
        self.state.error = None;
        self.state.status = format!("正在导出 {} 条消息…", count);
        // 导出（尤其 MHTML 读取并编码所有图片）放到后台线程，避免界面卡死
        let path_for_task = path.clone();
        let task = cx.background_spawn(async move {
            crate::state::export_to_file(&path_for_task, &session, &messages, mhtml)
        });
        cx.spawn(async move |this, cx| {
            let result: CoreResult<()> = task.await;
            let _ = this.update(cx, |view, cx| {
                view.exporting = false;
                match result {
                    Ok(()) => {
                        view.state.error = None;
                        view.state.status = format!("已导出 {} 条消息到 {}", count, path.display());
                    }
                    Err(e) => {
                        view.state.error = Some(e.to_string());
                        view.state.status = "导出失败".into();
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn on_dropped_paths(
        &mut self,
        paths: &ExternalPaths,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let list = paths.paths();
        if list.is_empty() {
            return;
        }
        for p in list {
            if p.is_dir() {
                self.start_media_dir(p.clone(), cx);
                cx.notify();
                return;
            }
        }
        // 未拖入目录：取第一个路径按数据库打开（文件检查与 nt_data 推断在后台完成）
        if let Some(p) = list.first() {
            let nt_data = self.current_nt_data.clone();
            let infer = nt_data.is_none();
            self.open_database(
                OpenRequest {
                    path: p.clone(),
                    key_text: None,
                    key_file: None,
                    nt_data,
                    infer_nt_data: infer,
                },
                window,
                cx,
            );
            cx.notify();
        }
    }

    fn select_session_index(&mut self, ix: usize, cx: &mut Context<Self>) {
        let Some(session) = self.state.sessions.get(ix).cloned() else {
            self.state.error = Some(format!("会话索引越界: {}", ix));
            cx.notify();
            return;
        };
        self.search_seq = self.search_seq.wrapping_add(1);
        self.searching = false;
        self.detail_overlay = None;
        self.highlight_msg_id = None;
        self.state.clear_search();
        self.state.clear_cache_results();
        self.show_search_results = false;
        let Some(bg) = self.bg_db() else {
            self.state.error = Some("未打开数据库".into());
            cx.notify();
            return;
        };
        let limit = self.state.page_size;
        let seq = self.next_nav_seq();
        let session_for_task = session;
        let task = cx.background_spawn(async move {
            let db = bg.open()?;
            let page = db.latest(&session_for_task, limit)?;
            Ok::<_, CoreError>((session_for_task, page))
        });
        cx.spawn(async move |this, cx| {
            let result = task.await;
            let _ = this.update(cx, |view, cx| {
                if view.nav_seq != seq {
                    return;
                }
                match result {
                    Ok((session, page)) => {
                        view.state.error = None;
                        view.state.apply_selected_page(session, page);
                        view.message_scroll.scroll_to_bottom();
                    }
                    Err(e) => view.state.error = Some(e.to_string()),
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    fn jump_to_message_result(&mut self, msg_id: i64, timestamp: i64, cx: &mut Context<Self>) {
        let Some(session) = self.state.selected.clone() else {
            self.state.error = Some("请先选择会话".into());
            cx.notify();
            return;
        };
        let Some(bg) = self.bg_db() else {
            self.state.error = Some("未打开数据库".into());
            cx.notify();
            return;
        };
        let limit = self.state.page_size;
        let seq = self.next_nav_seq();
        let target_session = session.clone();
        let task = cx.background_spawn(async move {
            let db = bg.open()?;
            UiState::fetch_jump_page(&db, &session, msg_id, timestamp, limit)
        });
        cx.spawn(async move |this, cx| {
            let result = task.await;
            let _ = this.update(cx, |view, cx| {
                if view.nav_seq != seq {
                    return;
                }
                match result {
                    Ok(target) => {
                        let Some(ix) =
                            view.state
                                .apply_jump_for(&target_session, msg_id, timestamp, target)
                        else {
                            return;
                        };
                        view.highlight_msg_id = view.state.messages.get(ix).map(|m| m.msg_id);
                        view.message_scroll
                            .scroll_to_item(ix, ScrollStrategy::Center);
                    }
                    Err(e) => view.state.error = Some(e.to_string()),
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    fn jump_to_cached_result(
        &mut self,
        table: String,
        chat_id: i64,
        msg_id: i64,
        timestamp: i64,
        cx: &mut Context<Self>,
    ) {
        let target = self
            .state
            .all_sessions
            .iter()
            .find(|s| s.id.table == table && s.id.chat_id == chat_id)
            .cloned();
        let Some(session) = target else {
            let msg = format!("未找到缓存结果对应的会话 {table}:{chat_id}");
            self.state.error = Some(msg);
            cx.notify();
            return;
        };
        let Some(bg) = self.bg_db() else {
            self.state.error = Some("未打开数据库".into());
            cx.notify();
            return;
        };
        let limit = self.state.page_size;
        let seq = self.next_nav_seq();
        let session_for_task = session.clone();
        let task = cx.background_spawn(async move {
            let db = bg.open()?;
            let target =
                UiState::fetch_jump_page(&db, &session_for_task, msg_id, timestamp, limit)?;
            Ok::<_, CoreError>((session_for_task, target))
        });
        cx.spawn(async move |this, cx| {
            let result = task.await;
            let _ = this.update(cx, |view, cx| {
                if view.nav_seq != seq {
                    return;
                }
                match result {
                    Ok((session, target)) => {
                        let ix = view
                            .state
                            .apply_open_at_message(session, msg_id, timestamp, target);
                        view.highlight_msg_id = view.state.messages.get(ix).map(|m| m.msg_id);
                        view.message_scroll
                            .scroll_to_item(ix, ScrollStrategy::Center);
                    }
                    Err(e) => view.state.error = Some(e.to_string()),
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    fn copy_text(&mut self, text: String, cx: &mut Context<Self>) {
        cx.write_to_clipboard(ClipboardItem::new_string(text));
        self.state.status = "已复制到剪贴板".into();
        self.state.error = None;
        cx.notify();
    }

    fn copy_image_to_clipboard(&mut self, path: &Path, cx: &mut Context<Self>) {
        // 文件读取放到后台，写剪贴板回到 UI 线程
        let path = path.to_path_buf();
        let path_for_task = path.clone();
        let task = cx.background_spawn(async move { std::fs::read(&path_for_task) });
        cx.spawn(async move |this, cx| {
            let result = task.await;
            let _ = this.update(cx, |view, cx| {
                match result {
                    Ok(bytes) => match detect_image_format(&bytes) {
                        Some(format) => {
                            let image = Image::from_bytes(format, bytes);
                            cx.write_to_clipboard(ClipboardItem::new_image(&image));
                            view.state.status = "已复制图片到剪贴板".into();
                            view.state.error = None;
                        }
                        None => {
                            view.state.error =
                                Some("无法识别该图片格式，已改为复制文件路径".into());
                            cx.write_to_clipboard(ClipboardItem::new_string(
                                path.display().to_string(),
                            ));
                        }
                    },
                    Err(e) => {
                        view.state.error = Some(format!("读取图片失败: {e}"));
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn reveal_path(&mut self, path: &Path, cx: &mut Context<Self>) {
        match reveal_in_file_manager(path) {
            Ok(()) => {
                self.state.status = format!("已在文件管理器中定位: {}", path.display());
                self.state.error = None;
            }
            Err(e) => {
                self.state.error = Some(format!("打开文件管理器失败: {e}"));
            }
        }
        cx.notify();
    }

    fn play_audio(&mut self, path: &Path, cx: &mut Context<Self>) {
        match open_with_default_app(path) {
            Ok(()) => {
                self.state.status = format!("已用系统播放器打开: {}", path.display());
                self.state.error = None;
            }
            Err(e) => {
                self.state.error = Some(format!("打开语音文件失败: {e}"));
            }
        }
        cx.notify();
    }

    fn render_top_bar(&mut self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let db_label = self
            .current_db_path
            .as_ref()
            .map(|p| {
                p.file_name()
                    .map(|s| s.to_string_lossy().to_string())
                    .unwrap_or_else(|| p.display().to_string())
            })
            .unwrap_or_else(|| "未打开数据库".into());
        let media_label = self
            .current_nt_data
            .as_ref()
            .and_then(|p| p.file_name().map(|s| s.to_string_lossy().to_string()))
            .unwrap_or_else(|| "未选择媒体目录".into());

        let mut row = div()
            .w_full()
            .h(px(54.))
            .flex_none()
            .flex()
            .flex_row()
            .items_center()
            .gap_2()
            .px_3()
            .bg(rgb(theme::TOPBAR))
            .border_b_1()
            .border_color(rgb(theme::BORDER));

        row = row
            .child(
                div()
                    .text_base()
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(rgb(theme::TEXT))
                    .child("QQ 聊天记录"),
            )
            .child(
                div()
                    .max_w(px(190.))
                    .truncate()
                    .text_xs()
                    .text_color(rgb(theme::MUTED))
                    .child(format!("库: {}", db_label)),
            )
            .child(
                div()
                    .max_w(px(140.))
                    .truncate()
                    .text_xs()
                    .text_color(rgb(theme::MUTED))
                    .child(format!("媒体: {}", media_label)),
            )
            .child(
                Button::new("open-db")
                    .small()
                    .primary()
                    .label("打开数据库")
                    .on_click(cx.listener(Self::on_open_db)),
            )
            .child(
                Button::new("media-dir")
                    .small()
                    .label("媒体目录")
                    .on_click(cx.listener(Self::on_media_dir)),
            )
            .child(
                Button::new("toggle-media")
                    .small()
                    .label(if self.state.show_media {
                        "隐藏媒体"
                    } else {
                        "显示媒体"
                    })
                    .on_click(cx.listener(Self::on_toggle_media)),
            )
            .child(
                Button::new("sync-cache")
                    .small()
                    .label(if self.cache_syncing {
                        "同步中…"
                    } else {
                        "同步缓存"
                    })
                    .disabled(self.cache_syncing || self.current_db_path.is_none())
                    .on_click(cx.listener(Self::on_sync_cache)),
            )
            .child(
                Button::new("export-html")
                    .small()
                    .label("导出 HTML")
                    .disabled(self.state.selected.is_none())
                    .on_click(cx.listener(Self::on_export_html)),
            )
            .child(
                Button::new("export-mhtml")
                    .small()
                    .label("导出 MHTML")
                    .disabled(self.state.selected.is_none())
                    .on_click(cx.listener(Self::on_export_mhtml)),
            );

        if let Some(text) = self.loading_text.clone() {
            row = row.child(
                div()
                    .ml_auto()
                    .text_xs()
                    .text_color(rgb(theme::ACCENT))
                    .child(text),
            );
        } else {
            let status_text = self.state.error.clone().or_else(|| {
                if self.state.status.is_empty() {
                    None
                } else {
                    Some(self.state.status.clone())
                }
            });
            if let Some(text) = status_text {
                let color = if self.state.error.is_some() {
                    theme::DANGER
                } else {
                    theme::MUTED
                };
                row = row.child(
                    div()
                        .ml_auto()
                        .max_w(px(360.))
                        .truncate()
                        .text_xs()
                        .text_color(rgb(color))
                        .child(text),
                );
            }
        }
        let _ = window;
        row.into_any_element()
    }

    fn render_sidebar(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let kind_filter = self.state.kind_filter;
        let mut header = div().flex().flex_row().items_center().gap_1();
        for (id, label, value) in [
            ("kind-all", "全部", None),
            ("kind-c2c", "私聊", Some(SessionKind::C2c)),
            ("kind-group", "群聊", Some(SessionKind::Group)),
            ("kind-data", "数据线", Some(SessionKind::Dataline)),
        ] {
            let active = kind_filter == value;
            let mut b = Button::new(id).small().label(label);
            b = if active { b.primary() } else { b.ghost() };
            let value_for_click = value;
            header = header.child(b.on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                this.state.set_kind_filter(value_for_click);
                cx.notify();
            })));
        }

        let filter_input = Input::new(&self.session_filter_input).small();
        let count = self.state.sessions.len();
        let selected_index = self.state.selected.as_ref().and_then(|sel| {
            self.state
                .sessions
                .iter()
                .position(|s| UiState::session_key(s) == UiState::session_key(sel))
        });
        let kind_badge = format!("{} 个会话", count);

        let list = uniform_list(
            "session-list",
            count,
            cx.processor(move |this: &mut Self, range, _window, cx| {
                let mut items = Vec::new();
                for ix in range {
                    let Some(session) = this.state.sessions.get(ix).cloned() else {
                        continue;
                    };
                    let selected = selected_index == Some(ix) || {
                        this.state
                            .selected
                            .as_ref()
                            .map(|s| UiState::session_key(s) == UiState::session_key(&session))
                            .unwrap_or(false)
                    };
                    let title = session.title.clone();
                    let time = fmt_time_short(session.last_msg_time);
                    let meta = format!(
                        "{} · {} 条{}",
                        kind_label(session.kind),
                        session.msg_count,
                        if session.damaged {
                            " · 有损坏页"
                        } else {
                            ""
                        }
                    );
                    let row = div()
                        .id(("session-row", ix))
                        .w_full()
                        .h(px(68.))
                        .px_3()
                        .py_2()
                        .flex()
                        .flex_col()
                        .justify_center()
                        .gap_1()
                        .border_b_1()
                        .border_color(rgb(theme::BORDER))
                        .bg(if selected {
                            rgb(theme::SELECTED)
                        } else {
                            rgb(theme::SURFACE)
                        })
                        .hover(|this| this.bg(rgb(theme::HOVER)))
                        .cursor_pointer()
                        .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                            this.select_session_index(ix, cx);
                        }))
                        .child(
                            div()
                                .w_full()
                                .flex()
                                .flex_row()
                                .items_center()
                                .justify_between()
                                .gap_2()
                                .child(
                                    div()
                                        .flex_1()
                                        .truncate()
                                        .text_sm()
                                        .font_weight(FontWeight::MEDIUM)
                                        .text_color(rgb(theme::TEXT))
                                        .child(title),
                                )
                                .child(
                                    div()
                                        .flex_none()
                                        .text_xs()
                                        .text_color(rgb(theme::SUBTLE))
                                        .child(time),
                                ),
                        )
                        .child(
                            div()
                                .w_full()
                                .truncate()
                                .text_xs()
                                .text_color(rgb(theme::MUTED))
                                .child(meta),
                        );
                    items.push(row);
                }
                items
            }),
        )
        .h_full();

        div()
            .w(px(290.))
            .h_full()
            .flex_none()
            .flex()
            .flex_col()
            .bg(rgb(theme::SURFACE))
            .border_r_1()
            .border_color(rgb(theme::BORDER))
            .child(
                div()
                    .p_3()
                    .flex()
                    .flex_col()
                    .gap_2()
                    .border_b_1()
                    .border_color(rgb(theme::BORDER))
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .child(
                                div()
                                    .text_sm()
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .child("会话列表"),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(rgb(theme::MUTED))
                                    .child(kind_badge),
                            ),
                    )
                    .child(header)
                    .child(filter_input),
            )
            .child(div().flex_1().min_h(px(0.)))
            .child(list)
            .into_any_element()
    }

    fn render_message_row(&mut self, ix: usize, cx: &mut Context<Self>) -> AnyElement {
        // 借用而非克隆整条消息（含全部 segments），避免每帧复制
        let Some(msg) = self.state.messages.get(ix) else {
            return div().into_any_element();
        };
        let day_change = ix == 0
            || self
                .state
                .messages
                .get(ix.saturating_sub(1))
                .map(|prev| prev.date_bucket != msg.date_bucket)
                .unwrap_or(true);
        let show_media = self.state.show_media;
        let height = estimate_message_height(msg, show_media, day_change);
        let is_system = msg.sender_uid.is_empty() && !msg.is_self;
        let who = if msg.is_self {
            "我".to_string()
        } else if !msg.sender_card.is_empty() {
            msg.sender_card.clone()
        } else if !msg.sender_name.is_empty() {
            msg.sender_name.clone()
        } else if msg.sender_qq != 0 {
            msg.sender_qq.to_string()
        } else if !msg.sender_uid.is_empty() {
            msg.sender_uid.clone()
        } else {
            "系统".to_string()
        };
        let time = fmt_timestamp(msg.time);

        let mut row = div()
            .id(format!("msg-row-{}", msg.msg_id))
            .w_full()
            .h(height)
            .overflow_hidden()
            .px_4()
            .pt(px(4.))
            .flex()
            .flex_col();

        if day_change {
            row = row.child(
                div()
                    .w_full()
                    .h(px(24.))
                    .flex()
                    .justify_center()
                    .items_center()
                    .child(
                        div()
                            .px_2()
                            .py_1()
                            .rounded_md()
                            .bg(rgb(theme::CARD))
                            .text_xs()
                            .text_color(rgb(theme::MUTED))
                            .child(fmt_date_bucket(msg.date_bucket)),
                    ),
            );
        }

        let mut bubble = div()
            .flex()
            .flex_col()
            .gap_1()
            .rounded_lg()
            .border_1()
            .p_3()
            .max_w(px(720.))
            .text_color(rgb(theme::TEXT));

        if is_system {
            bubble = bubble
                .bg(rgb(theme::CARD))
                .border_color(rgb(theme::BORDER))
                .text_sm();
        } else if msg.is_self {
            bubble = bubble
                .bg(rgb(theme::SELF_BUBBLE))
                .border_color(rgb(0xbfdbfe));
        } else {
            bubble = bubble
                .bg(rgb(theme::OTHER_BUBBLE))
                .border_color(rgb(theme::BORDER));
        }
        if self.highlight_msg_id == Some(msg.msg_id) {
            bubble = bubble.border_2().border_color(rgb(theme::ACCENT));
        }

        if !is_system {
            bubble = bubble.child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_2()
                    .child(
                        div()
                            .text_xs()
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(rgb(theme::ACCENT))
                            .child(who),
                    )
                    .child(div().text_xs().text_color(rgb(theme::SUBTLE)).child(time)),
            );
        }

        let mut segs: Vec<AnyElement> = Vec::new();
        if msg.segments.is_empty() {
            segs.push(
                div()
                    .text_sm()
                    .text_color(rgb(theme::MUTED))
                    .child("[空消息 / 系统占位]")
                    .into_any_element(),
            );
        } else {
            for (si, seg) in msg.segments.iter().enumerate() {
                segs.push(Self::render_segment(seg, msg.msg_id, si, show_media, cx));
            }
        }
        bubble = bubble.children(segs);

        let aligned = if is_system {
            div().w_full().flex().justify_center()
        } else if msg.is_self {
            div().w_full().flex().justify_end()
        } else {
            div().w_full().flex().justify_start()
        };
        row = row.child(aligned.child(bubble));
        row.into_any_element()
    }

    fn render_segment(
        seg: &Segment,
        msg_id: i64,
        si: usize,
        show_media: bool,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        match seg {
            Segment::Text { text, .. } => div()
                .whitespace_normal()
                .child(selectable_text(
                    format!("msg-text-{}-{}", msg_id, si),
                    text.clone(),
                    theme::TEXT,
                    14.0,
                    20.0,
                ))
                .into_any_element(),
            Segment::RichText { text } => div()
                .whitespace_normal()
                .child(selectable_text(
                    format!("msg-richtext-{}-{}", msg_id, si),
                    text.clone(),
                    theme::TEXT,
                    14.0,
                    20.0,
                ))
                .into_any_element(),
            Segment::Image {
                md5,
                file_name,
                local_path,
                width,
                height,
                ..
            } => {
                let path = local_path.as_deref().map(PathBuf::from);
                if show_media {
                    if let Some(path) = path {
                        let path_for_click = path.clone();
                        return img(path)
                            .id(format!("msg-image-{}-{}", msg_id, si))
                            .w(px(180.))
                            .h(px(130.))
                            .rounded_md()
                            .border_1()
                            .border_color(rgb(theme::BORDER))
                            .object_fit(ObjectFit::Contain)
                            .cursor_pointer()
                            .with_fallback(|| {
                                div()
                                    .w(px(180.))
                                    .h(px(130.))
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .rounded_md()
                                    .bg(rgb(theme::CARD))
                                    .text_xs()
                                    .text_color(rgb(theme::MUTED))
                                    .child("[图片加载失败]")
                                    .into_any_element()
                            })
                            .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                                this.preview_image = Some(path_for_click.clone());
                                cx.notify();
                            }))
                            .into_any_element();
                    }
                }
                div()
                    .px_2()
                    .py_1()
                    .rounded_md()
                    .bg(rgb(theme::CARD))
                    .border_1()
                    .border_color(rgb(theme::BORDER))
                    .text_xs()
                    .text_color(rgb(theme::MUTED))
                    .whitespace_normal()
                    .child(format!(
                        "[图片] {} · {}x{} · md5={}",
                        if file_name.is_empty() {
                            "(未命名)"
                        } else {
                            file_name.as_str()
                        },
                        width,
                        height,
                        md5
                    ))
                    .into_any_element()
            }
            Segment::Reply {
                target_msg_id,
                target_time,
                summary,
                sender_name,
                inner,
                ..
            } => {
                let target_id = *target_msg_id;
                let target_time = *target_time;
                let mut card = div()
                    .id(format!("reply-card-{}-{}", msg_id, si))
                    .flex()
                    .flex_col()
                    .gap_1()
                    .p_2()
                    .rounded_md()
                    .bg(rgb(theme::CARD))
                    .border_l_2()
                    .border_color(rgb(theme::ACCENT))
                    .cursor_pointer()
                    .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                        this.jump_to_message_result(target_id, target_time, cx);
                        cx.stop_propagation();
                    }));
                card = card.child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .gap_2()
                        .child(
                            div()
                                .text_xs()
                                .text_color(rgb(theme::SUBTLE))
                                .child(format!(
                                    "引用 #{} · {} · {}",
                                    target_msg_id,
                                    fmt_timestamp(target_time),
                                    sender_name
                                )),
                        )
                        .child(
                            div()
                                .flex_none()
                                .text_xs()
                                .text_color(rgb(theme::ACCENT))
                                .child("点击定位"),
                        ),
                );
                if !summary.is_empty() {
                    card = card.child(div().whitespace_normal().child(selectable_text(
                        format!("reply-summary-{}-{}", msg_id, si),
                        summary.clone(),
                        theme::MUTED,
                        12.0,
                        17.0,
                    )));
                } else {
                    let mut inner_children: Vec<AnyElement> = Vec::new();
                    for (idx, inner_seg) in inner.iter().take(4).enumerate() {
                        inner_children.push(Self::render_segment(
                            inner_seg,
                            msg_id,
                            si + 1000 + idx,
                            show_media,
                            cx,
                        ));
                    }
                    card = card.children(inner_children);
                }
                card.into_any_element()
            }
            Segment::GrayTip { text } => div()
                .w_full()
                .flex()
                .justify_center()
                .text_xs()
                .text_color(rgb(theme::MUTED))
                .child(format!("— {} —", text))
                .into_any_element(),
            Segment::File {
                name,
                md5,
                size,
                local_path,
                ..
            } => {
                let title = format!(
                    "[文件] {}",
                    if name.is_empty() {
                        "(未命名)"
                    } else {
                        name.as_str()
                    }
                );
                let meta = format!("{} · md5={}", human_size(*size), md5);
                let existing = local_path.as_ref().map(PathBuf::from);
                let mut card = div()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .p_2()
                    .rounded_md()
                    .bg(rgb(theme::CARD))
                    .border_1()
                    .border_color(rgb(theme::BORDER))
                    .child(div().text_sm().font_weight(FontWeight::MEDIUM).child(title))
                    .child(
                        div()
                            .text_xs()
                            .text_color(rgb(theme::MUTED))
                            .whitespace_normal()
                            .child(meta),
                    );
                if let Some(p) = local_path.as_ref() {
                    card = card.child(div().w_full().whitespace_normal().child(selectable_text(
                        format!("file-path-{}-{}", msg_id, si),
                        p.clone(),
                        theme::SUBTLE,
                        12.0,
                        17.0,
                    )));
                }
                if let Some(path) = existing {
                    let reveal_path = path.clone();
                    let copy_path = path.display().to_string();
                    card = card.child(
                        div()
                            .flex()
                            .flex_row()
                            .flex_wrap()
                            .items_center()
                            .gap_1()
                            .child(
                                Button::new(format!("file-reveal-{}-{}", msg_id, si))
                                    .small()
                                    .label("在文件夹中显示")
                                    .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                                        this.reveal_path(&reveal_path, cx);
                                        cx.stop_propagation();
                                    })),
                            )
                            .child(
                                Button::new(format!("file-copy-{}-{}", msg_id, si))
                                    .small()
                                    .ghost()
                                    .label("复制路径")
                                    .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                                        this.copy_text(copy_path.clone(), cx);
                                        cx.stop_propagation();
                                    })),
                            ),
                    );
                }
                card.into_any_element()
            }
            Segment::Voice {
                md5,
                file_name,
                duration_ms,
                local_path,
            } => {
                let title = format!(
                    "[语音] {} {}",
                    if file_name.is_empty() {
                        "(未命名)"
                    } else {
                        file_name.as_str()
                    },
                    duration_ms
                        .map(|d| format!("{:.1}s", d as f64 / 1000.0))
                        .unwrap_or_default()
                );
                let meta = format!(
                    "md5={}{}",
                    md5,
                    local_path
                        .as_ref()
                        .map(|p| format!(" · {}", p))
                        .unwrap_or_default()
                );
                let existing = local_path.as_ref().map(PathBuf::from);
                let mut card = div()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .p_2()
                    .rounded_md()
                    .bg(rgb(theme::CARD))
                    .border_1()
                    .border_color(rgb(theme::BORDER))
                    .child(div().text_sm().font_weight(FontWeight::MEDIUM).child(title))
                    .child(div().w_full().whitespace_normal().child(selectable_text(
                        format!("voice-meta-{}-{}", msg_id, si),
                        meta,
                        theme::MUTED,
                        12.0,
                        17.0,
                    )));
                if let Some(path) = existing {
                    let play_path = path.clone();
                    let reveal_path = path.clone();
                    let copy_path = path.display().to_string();
                    card = card.child(
                        div()
                            .flex()
                            .flex_row()
                            .flex_wrap()
                            .items_center()
                            .gap_1()
                            .child(
                                Button::new(format!("voice-play-{}-{}", msg_id, si))
                                    .small()
                                    .primary()
                                    .label("播放")
                                    .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                                        this.play_audio(&play_path, cx);
                                        cx.stop_propagation();
                                    })),
                            )
                            .child(
                                Button::new(format!("voice-reveal-{}-{}", msg_id, si))
                                    .small()
                                    .label("在文件夹中显示")
                                    .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                                        this.reveal_path(&reveal_path, cx);
                                        cx.stop_propagation();
                                    })),
                            )
                            .child(
                                Button::new(format!("voice-copy-{}-{}", msg_id, si))
                                    .small()
                                    .ghost()
                                    .label("复制路径")
                                    .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                                        this.copy_text(copy_path.clone(), cx);
                                        cx.stop_propagation();
                                    })),
                            ),
                    );
                } else if local_path.is_some() {
                    card = card.child(
                        div()
                            .text_xs()
                            .text_color(rgb(theme::MUTED))
                            .child("未找到本地语音文件，可能尚未下载或媒体目录未选对"),
                    );
                }
                card.into_any_element()
            }
            Segment::Video {
                file_name,
                md5,
                width,
                height,
                duration,
                local_path,
                ..
            } => div()
                .flex()
                .flex_col()
                .gap_1()
                .p_2()
                .rounded_md()
                .bg(rgb(theme::CARD))
                .border_1()
                .border_color(rgb(theme::BORDER))
                .child(format!(
                    "[视频] {} · {}x{} · {}s",
                    if file_name.is_empty() {
                        "(未命名)"
                    } else {
                        file_name.as_str()
                    },
                    width,
                    height,
                    duration.unwrap_or(0)
                ))
                .child(div().text_xs().text_color(rgb(theme::MUTED)).child(format!(
                            "md5={}{}",
                            md5,
                            local_path
                                .as_ref()
                                .map(|p| format!(" · {}", p))
                                .unwrap_or_default()
                        )))
                .into_any_element(),
            Segment::Face { id, text } => div()
                .px_2()
                .py_1()
                .rounded_md()
                .bg(rgb(theme::CARD))
                .text_sm()
                .child(if text.is_empty() {
                    format!("[QQ 表情 {}]", id)
                } else {
                    format!("[QQ 表情 {}] {}", id, text)
                })
                .into_any_element(),
            Segment::MarketFace { pack_id, name, .. } => div()
                .px_2()
                .py_1()
                .rounded_md()
                .bg(rgb(theme::CARD))
                .text_sm()
                .child(format!(
                    "[商城表情] {} (pack={})",
                    if name.is_empty() {
                        "(未命名)"
                    } else {
                        name.as_str()
                    },
                    pack_id
                ))
                .into_any_element(),
            Segment::Forward { json } => {
                let preview: String = json.chars().take(120).collect();
                // 美化（JSON 解析）仅在点击展开时进行，避免每帧解析
                let raw_for_click = json.clone();
                div()
                    .id(format!("forward-card-{}-{}", msg_id, si))
                    .px_2()
                    .py_1()
                    .rounded_md()
                    .bg(rgb(theme::CARD))
                    .border_1()
                    .border_color(rgb(theme::BORDER))
                    .text_xs()
                    .text_color(rgb(theme::MUTED))
                    .whitespace_normal()
                    .cursor_pointer()
                    .hover(|this| this.bg(rgb(theme::HOVER)))
                    .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                        this.detail_overlay = Some(DetailOverlay {
                            title: "合并转发 / 卡片消息".into(),
                            content: pretty_detail_content(&raw_for_click),
                        });
                        cx.notify();
                        cx.stop_propagation();
                    }))
                    .child(format!("[合并转发/卡片] {preview}  · 点击展开查看"))
                    .into_any_element()
            }
            Segment::Ark { xml, name } => {
                let brief = xml
                    .find("brief=\"")
                    .and_then(|pos| {
                        let rest = &xml[pos + 7..];
                        rest.find('"').map(|end| rest[..end].to_string())
                    })
                    .unwrap_or_else(|| xml.chars().take(100).collect());
                // 美化（JSON 解析）仅在点击展开时进行，避免每帧解析
                let raw_for_click = xml.clone();
                let title = format!("卡片消息：{}", name);
                div()
                    .id(format!("ark-card-{}-{}", msg_id, si))
                    .px_2()
                    .py_1()
                    .rounded_md()
                    .bg(rgb(theme::CARD))
                    .border_1()
                    .border_color(rgb(theme::BORDER))
                    .text_xs()
                    .whitespace_normal()
                    .cursor_pointer()
                    .hover(|this| this.bg(rgb(theme::HOVER)))
                    .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                        this.detail_overlay = Some(DetailOverlay {
                            title: title.clone(),
                            content: pretty_detail_content(&raw_for_click),
                        });
                        cx.notify();
                        cx.stop_propagation();
                    }))
                    .child(format!("[卡片 {}] {}  · 点击展开查看", name, brief))
                    .into_any_element()
            }
            Segment::RedBag { summary } => div()
                .px_2()
                .py_1()
                .rounded_md()
                .bg(rgb(theme::CARD))
                .text_sm()
                .child(format!(
                    "[红包] {}",
                    if summary.is_empty() {
                        "(无摘要)"
                    } else {
                        summary.as_str()
                    }
                ))
                .into_any_element(),
            Segment::Call {
                call_type,
                duration,
                summary,
            } => div()
                .px_2()
                .py_1()
                .rounded_md()
                .bg(rgb(theme::CARD))
                .text_sm()
                .child(format!(
                    "[通话] type={} {}s {}",
                    call_type, duration, summary
                ))
                .into_any_element(),
            Segment::Unknown {
                content_type,
                raw_len,
            } => div()
                .px_2()
                .py_1()
                .rounded_md()
                .bg(rgb(theme::CARD))
                .text_xs()
                .text_color(rgb(theme::MUTED))
                .child(format!(
                    "[未知消息段 type={} {} bytes]",
                    content_type, raw_len
                ))
                .into_any_element(),
            Segment::Corrupted { msg_id } => div()
                .px_2()
                .py_1()
                .rounded_md()
                .bg(rgb(theme::CARD))
                .text_xs()
                .text_color(rgb(theme::DANGER))
                .child(format!("[消息内容损坏 #{}]", msg_id))
                .into_any_element(),
        }
    }

    fn render_search_panel(&mut self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let msg_results = self.state.search_results.clone();
        let cache_results = self.state.cache_results.clone();
        let total = msg_results.len() + cache_results.len();
        let mut rows: Vec<AnyElement> = Vec::new();
        for (idx, msg) in msg_results.iter().take(100).enumerate() {
            let time = msg.time;
            let msg_id = msg.msg_id;
            let sender = if msg.is_self {
                "我".to_string()
            } else if !msg.sender_card.is_empty() {
                msg.sender_card.clone()
            } else if !msg.sender_name.is_empty() {
                msg.sender_name.clone()
            } else {
                format!("QQ {}", msg.sender_qq)
            };
            let text = message_plain_text(msg);
            rows.push(
                div()
                    .id(("search-msg", idx))
                    .w_full()
                    .px_3()
                    .py_1()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_2()
                    .border_b_1()
                    .border_color(rgb(theme::BORDER))
                    .hover(|this| this.bg(rgb(theme::HOVER)))
                    .cursor_pointer()
                    .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                        this.jump_to_message_result(msg_id, time, cx);
                    }))
                    .child(
                        div()
                            .flex_none()
                            .text_xs()
                            .text_color(rgb(theme::SUBTLE))
                            .child(fmt_timestamp(time)),
                    )
                    .child(
                        div()
                            .flex_none()
                            .max_w(px(80.))
                            .truncate()
                            .text_xs()
                            .text_color(rgb(theme::ACCENT))
                            .child(sender),
                    )
                    .child(
                        div()
                            .flex_1()
                            .truncate()
                            .text_xs()
                            .text_color(rgb(theme::TEXT))
                            .child(text),
                    )
                    .into_any_element(),
            );
        }
        for (idx, item) in cache_results.iter().take(100).enumerate() {
            let time = item.time;
            let msg_id = item.msg_id;
            let table = item.table_name.clone();
            let chat_id = item.chat_id;
            let sender = if item.is_self {
                "我".to_string()
            } else if !item.sender_card.is_empty() {
                item.sender_card.clone()
            } else if !item.sender_name.is_empty() {
                item.sender_name.clone()
            } else {
                format!("QQ {}", item.sender_qq)
            };
            rows.push(
                div()
                    .id(("search-cache", idx))
                    .w_full()
                    .px_3()
                    .py_1()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_2()
                    .border_b_1()
                    .border_color(rgb(theme::BORDER))
                    .hover(|this| this.bg(rgb(theme::HOVER)))
                    .cursor_pointer()
                    .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                        this.jump_to_cached_result(table.clone(), chat_id, msg_id, time, cx);
                    }))
                    .child(
                        div()
                            .flex_none()
                            .text_xs()
                            .text_color(rgb(theme::SUBTLE))
                            .child(fmt_timestamp(time)),
                    )
                    .child(
                        div()
                            .flex_none()
                            .max_w(px(80.))
                            .truncate()
                            .text_xs()
                            .text_color(rgb(theme::ACCENT))
                            .child(sender),
                    )
                    .child(
                        div()
                            .flex_1()
                            .truncate()
                            .text_xs()
                            .text_color(rgb(theme::TEXT))
                            .child(item.text.clone()),
                    )
                    .into_any_element(),
            );
        }

        if rows.is_empty() {
            rows.push(
                div()
                    .px_3()
                    .py_3()
                    .text_xs()
                    .text_color(rgb(theme::MUTED))
                    .child(if self.searching {
                        "正在后台搜索，请稍候…"
                    } else {
                        "没有匹配结果"
                    })
                    .into_any_element(),
            );
        }

        Some(
            div()
                .w_full()
                .max_h(px(190.))
                .flex()
                .flex_col()
                .bg(rgb(theme::SURFACE))
                .border_b_1()
                .border_color(rgb(theme::BORDER))
                .child(
                    div()
                        .px_3()
                        .py_2()
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .child(
                            div()
                                .text_xs()
                                .font_weight(FontWeight::SEMIBOLD)
                                .child(format!("搜索结果（{} 条，显示前 100 条）", total)),
                        )
                        .child(
                            Button::new("hide-search")
                                .small()
                                .ghost()
                                .label("关闭")
                                .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                                    this.show_search_results = false;
                                    cx.notify();
                                    cx.stop_propagation();
                                })),
                        ),
                )
                .child(
                    div()
                        .id("search-result-rows")
                        .flex_1()
                        .min_h(px(0.))
                        .overflow_scroll()
                        .children(rows),
                )
                .into_any_element(),
        )
    }

    fn render_main(&mut self, cx: &mut Context<Self>) -> AnyElement {
        if self.state.db.is_none() && self.loading_text.is_none() {
            return self.render_welcome(cx);
        }
        let selected = self.state.selected.clone();
        let mut main = div()
            .flex_1()
            .min_w(px(0.))
            .h_full()
            .flex()
            .flex_col()
            .bg(rgb(theme::BG));

        // 标题与诊断信息
        let mut title_row = div()
            .w_full()
            .px_4()
            .py_3()
            .flex()
            .flex_row()
            .items_center()
            .justify_between()
            .gap_3()
            .bg(rgb(theme::SURFACE))
            .border_b_1()
            .border_color(rgb(theme::BORDER));
        let title = selected
            .as_ref()
            .map(|s| {
                format!(
                    "{} · {}（{} 条消息）",
                    s.title,
                    kind_label(s.kind),
                    s.msg_count
                )
            })
            .unwrap_or_else(|| "未选择会话".into());
        // 汇总统计在打开数据库时计算并缓存，避免每帧遍历全部会话
        let SessionStats {
            total_msgs,
            damaged,
        } = self.session_stats;
        let (aux_profiles, aux_groups, aux_warnings) = self
            .state
            .db
            .as_ref()
            .map(|db| {
                (
                    db.aux.profiles.len(),
                    db.aux.groups.len(),
                    db.aux.warnings.len(),
                )
            })
            .unwrap_or((0, 0, 0));
        let diag = format!(
            "{} 会话 · {} 条消息 · 损坏会话 {} · 辅助资料 {}/{} 人/群{}",
            self.state.all_sessions.len(),
            total_msgs,
            damaged,
            aux_profiles,
            aux_groups,
            if aux_warnings > 0 {
                format!(" · {} 条警告", aux_warnings)
            } else {
                String::new()
            }
        );
        title_row = title_row.child(
            div()
                .flex()
                .flex_col()
                .gap_1()
                .min_w(px(0.))
                .child(
                    div()
                        .text_lg()
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(rgb(theme::TEXT))
                        .truncate()
                        .child(title),
                )
                .child(
                    div()
                        .text_xs()
                        .text_color(rgb(theme::MUTED))
                        .truncate()
                        .child(diag),
                ),
        );
        if let Some(text) = self.loading_text.clone() {
            title_row = title_row.child(
                div()
                    .flex_none()
                    .text_xs()
                    .text_color(rgb(theme::ACCENT))
                    .child(text),
            );
        }
        main = main.child(title_row);

        // 搜索栏 + 时间跳转
        let search_row = div()
            .w_full()
            .px_4()
            .py_2()
            .flex()
            .flex_col()
            .gap_2()
            .bg(rgb(theme::SURFACE))
            .border_b_1()
            .border_color(rgb(theme::BORDER))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_2()
                    .child(Input::new(&self.search_input).small().w(px(230.)))
                    .child(Input::new(&self.sender_input).small().w(px(150.)))
                    .child(
                        Button::new("search-current")
                            .small()
                            .primary()
                            .label(if self.searching {
                                "搜索中…"
                            } else {
                                "本会话搜索"
                            })
                            .disabled(self.state.selected.is_none() || self.searching)
                            .on_click(cx.listener(Self::on_search_current)),
                    )
                    .child(
                        Button::new("search-cache")
                            .small()
                            .label("缓存搜索")
                            .disabled(self.searching)
                            .on_click(cx.listener(Self::on_search_cache)),
                    )
                    .child(
                        Button::new("clear-search")
                            .small()
                            .ghost()
                            .label("清除")
                            .on_click(cx.listener(Self::on_clear_search)),
                    ),
            )
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_2()
                    .child(
                        DatePicker::new(&self.date_picker)
                            .small()
                            .w(px(170.))
                            .placeholder("选择跳转日期")
                            .disabled(self.state.selected.is_none()),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(rgb(theme::MUTED))
                            .child("选择日期后自动定位当天最近消息"),
                    )
                    .child(
                        Button::new("load-older")
                            .small()
                            .label("加载更早")
                            .disabled(!self.state.has_more_older)
                            .on_click(cx.listener(Self::on_load_older)),
                    )
                    .child(
                        Button::new("load-newer")
                            .small()
                            .label("加载更新")
                            .disabled(!self.state.has_more_newer)
                            .on_click(cx.listener(Self::on_load_newer)),
                    )
                    .when(self.state.damaged, |this| {
                        this.child(
                            div()
                                .text_xs()
                                .text_color(rgb(theme::DANGER))
                                .child("当前分页遇到损坏页，已跳过坏批"),
                        )
                    }),
            );
        main = main.child(search_row);

        if self.show_search_results {
            if let Some(panel) = self.render_search_panel(cx) {
                main = main.child(panel);
            }
        }

        if selected.is_none() {
            main = main.child(
                div()
                    .flex_1()
                    .flex()
                    .items_center()
                    .justify_center()
                    .text_sm()
                    .text_color(rgb(theme::MUTED))
                    .child("从左侧选择会话开始查看"),
            );
            return main.into_any_element();
        }

        if self.state.messages.is_empty() {
            main = main.child(
                div()
                    .flex_1()
                    .flex()
                    .items_center()
                    .justify_center()
                    .text_sm()
                    .text_color(rgb(theme::MUTED))
                    .child("该会话没有可读取的消息"),
            );
            return main.into_any_element();
        }

        let show_media = self.state.show_media;
        let key = SizeCacheKey {
            session_hash: self
                .state
                .selected
                .as_ref()
                .map(|sel| stable_text_hash(&UiState::session_key(sel)))
                .unwrap_or(0),
            len: self.state.messages.len(),
            first_id: self.state.messages.first().map(|m| m.msg_id).unwrap_or(0),
            last_id: self.state.messages.last().map(|m| m.msg_id).unwrap_or(0),
            show_media,
            media_rev: self.state.media_rev,
        };
        let sizes = match self.size_cache.as_ref() {
            Some((k, sizes)) if *k == key => sizes.clone(),
            _ => {
                let mut sizes: Vec<Size<Pixels>> = Vec::with_capacity(self.state.messages.len());
                for (ix, msg) in self.state.messages.iter().enumerate() {
                    let day_change = ix == 0
                        || self
                            .state
                            .messages
                            .get(ix.saturating_sub(1))
                            .map(|prev| prev.date_bucket != msg.date_bucket)
                            .unwrap_or(true);
                    let h = estimate_message_height(msg, show_media, day_change);
                    sizes.push(size(px(0.), h));
                }
                let sizes = Rc::new(sizes);
                self.size_cache = Some((key, sizes.clone()));
                sizes
            }
        };
        let view = cx.entity();
        let scroll = self.message_scroll.clone();
        let list = v_virtual_list(view, "message-list", sizes, |this, range, _window, cx| {
            let mut rows = Vec::with_capacity(range.len());
            for ix in range {
                rows.push(this.render_message_row(ix, cx));
            }
            rows
        })
        .track_scroll(&scroll)
        .size_full();
        main = main.child(div().flex_1().min_h(px(0.)).child(list));
        main.into_any_element()
    }

    fn render_welcome(&mut self, cx: &mut Context<Self>) -> AnyElement {
        div()
            .flex_1()
            .h_full()
            .flex()
            .flex_col()
            .items_center()
            .justify_center()
            .gap_4()
            .bg(rgb(theme::BG))
            .child(
                div()
                    .text_2xl()
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(rgb(theme::TEXT))
                    .child("QQ 聊天记录查看器"),
            )
            .child(
                div()
                    .max_w(px(560.))
                    .text_sm()
                    .text_color(rgb(theme::MUTED))
                    .child(
                        "只读打开 QQNT 的 nt_msg.db（支持加密原始库与明文库）。也可把 .db 文件或 nt_data 目录拖入窗口。",
                    ),
            )
            .child(
                div()
                    .flex()
                    .flex_row()
                    .gap_3()
                    .child(
                        Button::new("welcome-open")
                            .primary()
                            .label("打开数据库")
                            .on_click(cx.listener(Self::on_open_db)),
                    )
                    .child(
                        Button::new("welcome-media")
                            .label("选择 nt_data 目录")
                            .on_click(cx.listener(Self::on_media_dir)),
                    ),
            )
            .when_some(self.state.error.clone(), |this, err| {
                this.child(
                    div()
                        .max_w(px(560.))
                        .p_3()
                        .rounded_md()
                        .bg(rgb(0xfef2f2))
                        .border_1()
                        .border_color(rgb(0xfecaca))
                        .text_xs()
                        .text_color(rgb(theme::DANGER))
                        .child(err),
                )
            })
            .into_any_element()
    }

    fn render_preview(&self, path: &Path, cx: &mut Context<Self>) -> AnyElement {
        let copy_img_path = path.to_path_buf();
        let copy_path_text = path.display().to_string();
        let reveal_path = path.to_path_buf();
        div()
            .id("preview-overlay")
            .absolute()
            .top(px(0.))
            .left(px(0.))
            .w_full()
            .h_full()
            .bg(rgb(0x000000).opacity(0.78))
            .flex()
            .flex_col()
            .items_center()
            .justify_center()
            .gap_3()
            .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                this.preview_image = None;
                cx.notify();
            }))
            .child(
                img(path.to_path_buf())
                    .max_w(px(920.))
                    .max_h(px(620.))
                    .rounded_md()
                    .object_fit(ObjectFit::Contain),
            )
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_2()
                    .child(
                        Button::new("preview-copy-image")
                            .small()
                            .primary()
                            .label("复制图片")
                            .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                                this.copy_image_to_clipboard(&copy_img_path, cx);
                                cx.stop_propagation();
                            })),
                    )
                    .child(
                        Button::new("preview-copy-path")
                            .small()
                            .label("复制路径")
                            .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                                this.copy_text(copy_path_text.clone(), cx);
                                cx.stop_propagation();
                            })),
                    )
                    .child(
                        Button::new("preview-reveal")
                            .small()
                            .label("在文件夹中显示")
                            .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                                this.reveal_path(&reveal_path, cx);
                                cx.stop_propagation();
                            })),
                    )
                    .child(
                        Button::new("preview-close")
                            .small()
                            .ghost()
                            .label("关闭")
                            .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                                this.preview_image = None;
                                cx.notify();
                                cx.stop_propagation();
                            })),
                    ),
            )
            .child(
                div()
                    .text_xs()
                    .text_color(rgb(0xffffff))
                    .child(path.display().to_string()),
            )
            .into_any_element()
    }

    fn render_detail_overlay(&self, detail: &DetailOverlay, cx: &mut Context<Self>) -> AnyElement {
        let content_for_copy = detail.content.clone();
        div()
            .id("detail-overlay")
            .absolute()
            .top(px(0.))
            .left(px(0.))
            .w_full()
            .h_full()
            .bg(rgb(0x000000).opacity(0.55))
            .flex()
            .items_center()
            .justify_center()
            .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                this.detail_overlay = None;
                cx.notify();
            }))
            .child(
                div()
                    .id("detail-dialog")
                    .w(px(860.))
                    .max_w(px(920.))
                    .max_h(px(640.))
                    .flex()
                    .flex_col()
                    .gap_3()
                    .p_4()
                    .rounded_lg()
                    .bg(rgb(theme::SURFACE))
                    .border_1()
                    .border_color(rgb(theme::BORDER))
                    .on_click(cx.listener(|_, _: &ClickEvent, _, cx| {
                        cx.stop_propagation();
                    }))
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .gap_3()
                            .child(
                                div()
                                    .text_lg()
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .child(detail.title.clone()),
                            )
                            .child(
                                div()
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .gap_2()
                                    .child(
                                        Button::new("detail-copy")
                                            .small()
                                            .label("复制内容")
                                            .on_click(cx.listener(
                                                move |this, _: &ClickEvent, _, cx| {
                                                    this.copy_text(content_for_copy.clone(), cx);
                                                    cx.stop_propagation();
                                                },
                                            )),
                                    )
                                    .child(
                                        Button::new("detail-close")
                                            .small()
                                            .ghost()
                                            .label("关闭")
                                            .on_click(cx.listener(
                                                |this, _: &ClickEvent, _, cx| {
                                                    this.detail_overlay = None;
                                                    cx.notify();
                                                    cx.stop_propagation();
                                                },
                                            )),
                                    ),
                            ),
                    )
                    .child(
                        div()
                            .id("detail-scroll")
                            .flex_1()
                            .min_h(px(0.))
                            .overflow_scroll()
                            .p_3()
                            .rounded_md()
                            .bg(rgb(theme::CARD))
                            .border_1()
                            .border_color(rgb(theme::BORDER))
                            .child(selectable_text(
                                format!(
                                    "detail-content-{}-{}",
                                    stable_text_hash(&detail.title),
                                    stable_text_hash(&detail.content)
                                ),
                                detail.content.clone(),
                                theme::TEXT,
                                12.0,
                                18.0,
                            )),
                    ),
            )
            .into_any_element()
    }

    fn render_hot_wal_dialog(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let pending = self
            .current_db_path
            .as_ref()
            .map(|p| p.display().to_string())
            .unwrap_or_default();
        div()
            .id("hot-wal-overlay")
            .absolute()
            .top(px(0.))
            .left(px(0.))
            .w_full()
            .h_full()
            .bg(rgb(0x000000).opacity(0.45))
            .flex()
            .items_center()
            .justify_center()
            .child(
                div()
                    .w(px(620.))
                    .flex()
                    .flex_col()
                    .gap_3()
                    .p_5()
                    .rounded_lg()
                    .bg(rgb(theme::SURFACE))
                    .border_1()
                    .border_color(rgb(theme::BORDER))
                    .child(
                        div()
                            .text_lg()
                            .font_weight(FontWeight::SEMIBOLD)
                            .child("检测到未合并的 WAL 文件"),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(rgb(theme::MUTED))
                            .child(format!(
                                "{} 存在非空 -wal 文件，最新已提交事务可能只保存在 WAL 中。当前只读解密 VFS 不处理 WAL；忽略 WAL 仅读取主库最后一次 checkpoint 的快照，可能缺少最近消息，但主库本身仍可读取。建议关闭 QQ 让其完成 checkpoint 后再打开。",
                                pending
                            )),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .justify_end()
                            .gap_2()
                            .child(
                                Button::new("hot-wal-cancel")
                                    .small()
                                    .ghost()
                                    .label("取消")
                                    .on_click(cx.listener(Self::on_hot_wal_cancel)),
                            )
                            .child(
                                Button::new("hot-wal-ignore")
                                    .small()
                                    .primary()
                                    .label("忽略 WAL，仅读取主库")
                                    .on_click(cx.listener(Self::on_hot_wal_ignore)),
                            ),
                    ),
            )
            .into_any_element()
    }

    fn render_key_dialog(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let pending = self
            .pending_key_path
            .as_ref()
            .map(|p| p.display().to_string())
            .unwrap_or_default();
        let mut left_actions = div().flex().flex_row().items_center().gap_2();
        if key_store::is_supported() {
            left_actions = left_actions.child(
                Checkbox::new("remember-key")
                    .small()
                    .checked(self.remember_key)
                    .label("记住密钥（DPAPI 加密保存）")
                    .on_change(cx.listener(|this, checked: &bool, _window, cx| {
                        this.remember_key = *checked;
                        this.remember_key_touched = true;
                        cx.notify();
                    })),
            );
        }
        let mut right_actions = div().flex().flex_row().items_center().gap_2();
        if memory_key::is_supported() {
            right_actions = right_actions.child(
                Button::new("key-extract")
                    .small()
                    .label(if self.extracting_key {
                        "扫描 QQ 进程…"
                    } else {
                        "从 QQ 进程提取"
                    })
                    .disabled(self.extracting_key)
                    .on_click(cx.listener(Self::on_extract_key)),
            );
        }
        right_actions = right_actions
            .child(
                Button::new("key-file")
                    .small()
                    .label("读取 .ntqq_key")
                    .disabled(self.extracting_key)
                    .on_click(cx.listener(Self::on_key_file_pick)),
            )
            .child(
                Button::new("key-cancel")
                    .small()
                    .ghost()
                    .label("取消")
                    .on_click(cx.listener(Self::on_key_cancel)),
            )
            .child(
                Button::new("key-confirm")
                    .small()
                    .primary()
                    .label("解锁")
                    .disabled(self.extracting_key)
                    .on_click(cx.listener(Self::on_key_confirm)),
            );

        let mut dialog = div()
            .w(px(620.))
            .flex()
            .flex_col()
            .gap_3()
            .p_5()
            .rounded_lg()
            .bg(rgb(theme::SURFACE))
            .border_1()
            .border_color(rgb(theme::BORDER))
            .child(
                div()
                    .text_lg()
                    .font_weight(FontWeight::SEMIBOLD)
                    .child("需要数据库密钥"),
            )
            .child(
                div()
                    .text_xs()
                    .text_color(rgb(theme::MUTED))
                    .child(format!(
                        "{} 是加密库。输入 32 位十六进制密钥或文本密钥。密钥默认仅保存在内存；Windows 可选 DPAPI 加密保存，登录 QQ 后可显式点击“从 QQ 进程提取”（只读扫描、不注入、不修改 QQ）。",
                        pending
                    )),
            )
            .child(Input::new(&self.key_input));

        if self.extracting_key {
            dialog = dialog.child(
                div()
                    .text_xs()
                    .text_color(rgb(theme::ACCENT))
                    .child("正在只读扫描 QQ 进程内存并校验候选密钥，可能需要数秒…"),
            );
        }
        if let Some(err) = self.key_dialog_error.clone() {
            dialog = dialog.child(div().text_xs().text_color(rgb(theme::DANGER)).child(err));
        }
        dialog = dialog.child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .gap_3()
                .child(left_actions)
                .child(right_actions),
        );
        dialog.into_any_element()
    }
}

impl Render for ViewerApp {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let mut root = div()
            .relative()
            .size_full()
            .flex()
            .flex_col()
            .bg(rgb(theme::BG))
            .text_color(rgb(theme::TEXT))
            .font_family(ui_font());

        root = root.on_drop::<ExternalPaths>(cx.listener(Self::on_dropped_paths));
        root = root.child(self.render_top_bar(_window, cx));
        root = root.child(
            div()
                .flex_1()
                .min_h(px(0.))
                .flex()
                .flex_row()
                .overflow_hidden()
                .child(self.render_sidebar(cx))
                .child(self.render_main(cx)),
        );

        if let Some(path) = self.preview_image.clone() {
            root = root.child(self.render_preview(&path, cx));
        }
        if let Some(detail) = self.detail_overlay.clone() {
            root = root.child(self.render_detail_overlay(&detail, cx));
        }
        if self.show_key_dialog {
            root = root.child(self.render_key_dialog(cx));
        }
        if self.show_hot_wal_dialog {
            root = root.child(self.render_hot_wal_dialog(cx));
        }

        root
    }
}
