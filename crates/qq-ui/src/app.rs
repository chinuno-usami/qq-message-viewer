//! GPUI 桌面界面（Linux/Windows 共用）。
//!
//! 状态层在 `UiState`，视图层只负责渲染与把用户操作转发给状态层。
//! 重型操作（打开数据库、构建媒体索引、同步搜索缓存）在后台线程执行，
//! 主线程只更新界面状态。

use std::collections::{HashMap, HashSet};
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::{Arc, Mutex};

use chrono::{Local, TimeZone};
use gpui::prelude::{FluentBuilder as _, *};
use gpui::{
    div, img, point, px, rgb, size, uniform_list, AnyElement, App, Bounds, ClickEvent,
    ClipboardItem, Context, Entity, ExternalPaths, FontWeight, Image, ImageFormat, IntoElement,
    ObjectFit, Pixels, Render, ScrollStrategy, Size, Subscription, TextStyleRefinement, WhiteSpace,
    Window, WindowBounds, WindowOptions,
};
use gpui_base::SelectableText;
use gpui_component::button::{Button, ButtonVariants as _};
use gpui_component::checkbox::Checkbox;
use gpui_component::date_picker::{DatePicker, DatePickerEvent, DatePickerState};
use gpui_component::input::{Input, InputEvent, InputState};
use gpui_component::scroll::{Scrollbar, ScrollbarMode};
use gpui_component::text::TextView;
use gpui_component::{
    v_virtual_list, Disableable as _, Root, Sizable as _, VirtualListScrollHandle,
};
use qq_core::aux_db::AuxData;
use qq_core::error::{CoreError, CoreResult};
use qq_core::key_provider::Passphrase;
use qq_core::media::MediaIndex;
use qq_core::model::{
    message_plain_text, segment_preview, CachedMessage, Message, Segment, Session, SessionKind,
};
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

fn md5_and_path(md5: &str, path: Option<&str>) -> String {
    let md5 = md5.trim();
    let path = path.filter(|p| !p.is_empty());
    match (md5.is_empty(), path) {
        (true, None) => String::new(),
        (false, None) => format!("md5={md5}"),
        (true, Some(path)) => path.to_string(),
        (false, Some(path)) => format!("md5={md5} · {path}"),
    }
}

fn file_meta(size: i64, md5: &str) -> String {
    let size = human_size(size);
    let md5 = md5.trim();
    if md5.is_empty() {
        size
    } else {
        format!("{size} · md5={md5}")
    }
}

fn image_placeholder_label(file_name: &str, width: i64, height: i64, md5: &str) -> String {
    let name = if file_name.is_empty() {
        "(未命名)"
    } else {
        file_name
    };
    let md5 = md5.trim();
    if md5.is_empty() {
        format!("[图片] {name} · {width}x{height}")
    } else {
        format!("[图片] {name} · {width}x{height} · md5={md5}")
    }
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
    Open {
        key: Option<Passphrase>,
        notice: Option<String>,
    },
    NeedKey {
        error: Option<String>,
        saved_matches_path: bool,
    },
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

/// 校验候选密钥能否真正解开数据库（只读查询 sqlite_master，不扫描消息表）。
fn validate_database_key(path: &Path, key: &Passphrase) -> CoreResult<()> {
    let _conn = qq_core::nt_sqlcipher::open_database_connection(path, Some(key))?;
    Ok(())
}

/// 在自动密钥来源（已保存密钥、.ntqq_key）中选出能解开当前数据库的密钥。
///
/// 不能拿到第一个候选就直接打开：例如存在陈旧的 `.ntqq_key` 时，
/// 它会掩盖可用的已保存密钥，导致明明记住了密钥仍反复弹窗。
fn choose_auto_key(
    saved: CoreResult<Option<Passphrase>>,
    candidate_text: Option<String>,
    mut validate: impl FnMut(&Passphrase) -> CoreResult<()>,
) -> (Option<Passphrase>, Option<String>) {
    let mut errors = Vec::new();
    let mut keys = Vec::new();
    match saved {
        Ok(Some(k)) => keys.push(k),
        Ok(None) => {}
        Err(e) => errors.push(format!("读取已保存密钥失败: {e}")),
    }
    if let Some(mut text) = candidate_text {
        let parsed = Passphrase::from_input(text.trim());
        zeroize::Zeroize::zeroize(&mut text);
        match parsed {
            Ok(k) => keys.push(k),
            Err(e) => errors.push(e.to_string()),
        }
    }
    for key in &keys {
        match validate(key) {
            Ok(()) => return (Some(key.clone()), None),
            Err(e) if e.is_wrong_key() => errors.push(e.to_string()),
            // 非密钥错误（如数据库损坏）交给真正的打开流程报告，避免误报成密钥错误
            Err(_) => return (Some(key.clone()), None),
        }
    }
    (
        None,
        if errors.is_empty() {
            None
        } else {
            Some(errors.join("；"))
        },
    )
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

/// 分页加载前记录的消息视图锚点：保持当前正在查看的消息不跳动。
#[derive(Clone, Copy)]
struct MessageScrollAnchor {
    msg_id: i64,
    intra: f32,
}

/// 计算锚点恢复后的滚动像素偏移。
///
/// 找不到原消息时按加载方向选择最近的一端，避免用旧 index 随机落到别的消息。
/// `missing_to_top=false` 返回最后一行起点，真正贴底依赖 VirtualList 对越界偏移的 clamp。
fn message_scroll_anchor_offset(
    anchor: MessageScrollAnchor,
    msg_ids: &[i64],
    row_heights: &[f32],
    missing_to_top: bool,
) -> Option<f32> {
    if msg_ids.is_empty() {
        return None;
    }
    let (ix, intra) = match msg_ids.iter().position(|id| *id == anchor.msg_id) {
        Some(ix) => (ix, anchor.intra.max(0.0)),
        None if missing_to_top => (0, 0.0),
        None => (msg_ids.len() - 1, 0.0),
    };
    let mut y = 0.0f32;
    for height in row_heights.iter().take(ix.min(row_heights.len())) {
        y += height.max(1.0);
    }
    if ix < msg_ids.len() && msg_ids[ix] == anchor.msg_id {
        y += intra;
    }
    Some(y)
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
    card_view_rev: u64,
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

fn reveal_in_file_manager(input_path: &Path) -> std::io::Result<()> {
    // 入参是媒体索引解析出的真实文件系统路径；保留原始 OsStr，避免非 UTF-8 文件名损坏或误 trim 合法空格。
    let path = input_path;
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::ffi::OsStrExt;
        use std::os::windows::process::CommandExt;
        use windows_sys::Win32::System::Com::{
            CoInitializeEx, CoUninitialize, COINIT_APARTMENTTHREADED, COINIT_DISABLE_OLE1DDE,
        };
        use windows_sys::Win32::UI::Shell::{
            ILCreateFromPathW, ILFree, SHOpenFolderAndSelectItems,
        };

        let mut target = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
        let text = target.to_string_lossy().to_string();
        if let Some(stripped) = text.strip_prefix(r"\\?\UNC\") {
            // canonicalize 会把 UNC 路径变成 \\?\UNC\server\share，explorer 需要 \\server\share
            target = PathBuf::from(format!(r"\\{}", stripped));
        } else if let Some(stripped) = text.strip_prefix(r"\\?\") {
            target = PathBuf::from(stripped);
        }
        if target.is_file() {
            // 优先使用 Shell API 在原有资源管理器中选中文件；首次定位也能可靠选中。
            let wide: Vec<u16> = target
                .as_os_str()
                .encode_wide()
                .chain(std::iter::once(0))
                .collect();
            let com_init = unsafe {
                CoInitializeEx(
                    std::ptr::null(),
                    (COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE) as u32,
                )
            };
            let mut selected = false;
            unsafe {
                let pidl = ILCreateFromPathW(wide.as_ptr());
                if !pidl.is_null() {
                    let hr = SHOpenFolderAndSelectItems(pidl, 0, std::ptr::null(), 0);
                    ILFree(pidl);
                    selected = hr >= 0;
                }
            }
            if com_init >= 0 {
                unsafe { CoUninitialize() };
            }
            if selected {
                return Ok(());
            }
            // 回退：使用原始命令行参数一次性传入 "/select,\"完整路径\""。
            let mut cmd = std::process::Command::new("explorer.exe");
            cmd.raw_arg(format!("/select,\"{}\"", target.display()));
            cmd.spawn().map(|_| ())
        } else if target.is_dir() {
            std::process::Command::new("explorer.exe")
                .arg(&target)
                .spawn()
                .map(|_| ())
        } else if let Some(parent) = target.parent().filter(|p| p.is_dir()) {
            std::process::Command::new("explorer.exe")
                .arg(parent)
                .spawn()
                .map(|_| ())
        } else {
            Err(std::io::Error::new(
                std::io::ErrorKind::NotFound,
                format!("路径不存在: {}", target.display()),
            ))
        }
    }
    #[cfg(target_os = "macos")]
    {
        if !path.exists() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::NotFound,
                format!("路径不存在: {}", path.display()),
            ));
        }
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
        } else if path.is_file() {
            path.parent().unwrap_or(path)
        } else if let Some(parent) = path.parent().filter(|p| p.is_dir()) {
            parent
        } else {
            return Err(std::io::Error::new(
                std::io::ErrorKind::NotFound,
                format!("路径不存在: {}", path.display()),
            ));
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

/// 上次成功加载的数据库与媒体目录，保存在用户配置目录中。
#[derive(Clone, Default)]
struct LastSession {
    db: Option<PathBuf>,
    nt_data: Option<PathBuf>,
}

fn app_config_root() -> Option<PathBuf> {
    let non_empty = |k: &str| {
        std::env::var_os(k)
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
    };
    if cfg!(target_os = "windows") {
        non_empty("APPDATA")
            .or_else(|| non_empty("LOCALAPPDATA"))
            .or_else(|| non_empty("HOME"))
            .map(|p| p.join("qq-message-viewer"))
    } else if cfg!(target_os = "macos") {
        non_empty("HOME").map(|p| {
            p.join("Library")
                .join("Application Support")
                .join("qq-message-viewer")
        })
    } else {
        non_empty("XDG_CONFIG_HOME")
            .filter(|p| p.is_absolute())
            .or_else(|| non_empty("HOME").map(|h| h.join(".config")))
            .map(|p| p.join("qq-message-viewer"))
    }
}

fn load_last_session() -> LastSession {
    let Some(path) = app_config_root().map(|d| d.join("last_session.json")) else {
        return LastSession::default();
    };
    let Ok(text) = std::fs::read_to_string(&path) else {
        return LastSession::default();
    };
    let Ok(value) = serde_json::from_str::<serde_json::Value>(&text) else {
        return LastSession::default();
    };
    let read_path = |key: &str| {
        value
            .get(key)
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(PathBuf::from)
    };
    LastSession {
        db: read_path("db"),
        nt_data: read_path("nt_data"),
    }
}

fn save_last_session(db: Option<&Path>, nt_data: Option<&Path>) {
    let Some(root) = app_config_root() else {
        return;
    };
    if std::fs::create_dir_all(&root).is_err() {
        return;
    }
    let value = serde_json::json!({
        "db": db.map(|p| p.to_string_lossy().to_string()),
        "nt_data": nt_data.map(|p| p.to_string_lossy().to_string()),
    });
    if let Ok(text) = serde_json::to_string_pretty(&value) {
        let _ = std::fs::write(root.join("last_session.json"), text);
    }
}

fn image_format_to_image_crate(format: ImageFormat) -> Option<image::ImageFormat> {
    match format {
        ImageFormat::Png => Some(image::ImageFormat::Png),
        ImageFormat::Jpeg => Some(image::ImageFormat::Jpeg),
        ImageFormat::Gif => Some(image::ImageFormat::Gif),
        ImageFormat::Webp => Some(image::ImageFormat::WebP),
        ImageFormat::Bmp => Some(image::ImageFormat::Bmp),
        ImageFormat::Tiff => Some(image::ImageFormat::Tiff),
        ImageFormat::Ico => Some(image::ImageFormat::Ico),
        _ => None,
    }
}

/// 把图片解码后统一编码成标准 PNG；Windows 额外生成 CF_DIB（24 位 BGR、自底向上）。
/// 透明区域在 DIB 中合成到白底，避免旧软件把透明像素显示成黑底；PNG 保留原始 alpha。
fn prepare_clipboard_image(bytes: &[u8], format: ImageFormat) -> Option<(Vec<u8>, Vec<u8>)> {
    let fmt = image_format_to_image_crate(format)?;
    let img = image::load_from_memory_with_format(bytes, fmt).ok()?;
    let mut png = Vec::new();
    img.write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png)
        .ok()?;

    #[cfg(not(target_os = "windows"))]
    let dib = Vec::new();

    #[cfg(target_os = "windows")]
    let dib = {
        let rgba = img.to_rgba8();
        let w = rgba.width() as usize;
        let h = rgba.height() as usize;
        let row_stride = (w * 3 + 3) & !3;
        let mut dib = Vec::with_capacity(40 + row_stride * h);
        dib.extend_from_slice(&40u32.to_le_bytes());
        dib.extend_from_slice(&(w as i32).to_le_bytes());
        dib.extend_from_slice(&(h as i32).to_le_bytes());
        dib.extend_from_slice(&1u16.to_le_bytes());
        dib.extend_from_slice(&24u16.to_le_bytes());
        dib.extend_from_slice(&0u32.to_le_bytes());
        dib.extend_from_slice(&((row_stride * h) as u32).to_le_bytes());
        dib.extend_from_slice(&0u32.to_le_bytes());
        dib.extend_from_slice(&0u32.to_le_bytes());
        dib.extend_from_slice(&0u32.to_le_bytes());
        dib.extend_from_slice(&0u32.to_le_bytes());
        let raw = rgba.as_raw();
        for y in (0..h).rev() {
            let row = &raw[y * w * 4..(y + 1) * w * 4];
            let mut row_len = 0usize;
            for px in row.chunks_exact(4) {
                let a = px[3] as u32;
                let inv = 255 - a;
                let r = (px[0] as u32 * a + 255 * inv) / 255;
                let g = (px[1] as u32 * a + 255 * inv) / 255;
                let b = (px[2] as u32 * a + 255 * inv) / 255;
                dib.extend_from_slice(&[b as u8, g as u8, r as u8]);
                row_len += 3;
            }
            while row_len < row_stride {
                dib.push(0);
                row_len += 1;
            }
        }
        dib
    };
    Some((png, dib))
}

#[cfg(target_os = "windows")]
fn copy_image_win32(png: &[u8], dib: &[u8]) -> bool {
    use windows_sys::Win32::Foundation::{GlobalFree, HANDLE};
    use windows_sys::Win32::System::DataExchange::{
        CloseClipboard, EmptyClipboard, OpenClipboard, RegisterClipboardFormatW, SetClipboardData,
    };
    use windows_sys::Win32::System::Memory::{
        GlobalAlloc, GlobalLock, GlobalUnlock, GMEM_MOVEABLE,
    };
    use windows_sys::Win32::System::Ole::CF_DIB;

    unsafe fn set_bytes(data: &[u8], format: u32) -> bool {
        unsafe {
            let handle = GlobalAlloc(GMEM_MOVEABLE, data.len());
            if handle.is_null() {
                return false;
            }
            let ptr = GlobalLock(handle);
            if ptr.is_null() {
                let _ = GlobalFree(handle);
                return false;
            }
            std::ptr::copy_nonoverlapping(data.as_ptr(), ptr as *mut u8, data.len());
            let _ = GlobalUnlock(handle);
            let ok = !SetClipboardData(format, handle as HANDLE).is_null();
            if !ok {
                let _ = GlobalFree(handle);
            }
            ok
        }
    }

    let format_name: Vec<u16> = "PNG".encode_utf16().chain(Some(0)).collect();
    unsafe {
        let mut opened = false;
        for _ in 0..5 {
            if OpenClipboard(std::ptr::null_mut()) != 0 {
                opened = true;
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        if !opened {
            return false;
        }
        let _ = EmptyClipboard();
        let png_format = RegisterClipboardFormatW(format_name.as_ptr());
        let mut ok = set_bytes(dib, CF_DIB as u32);
        if png_format != 0 {
            ok |= set_bytes(png, png_format);
        }
        let _ = CloseClipboard();
        ok
    }
}

#[cfg(all(unix, not(target_os = "macos")))]
fn try_external_clipboard_png(png: &[u8]) -> bool {
    use std::io::Write as _;
    use std::process::{Command, Stdio};
    let wayland = std::env::var_os("WAYLAND_DISPLAY")
        .map(|v| !v.is_empty())
        .unwrap_or(false);
    let x11 = std::env::var_os("DISPLAY")
        .map(|v| !v.is_empty())
        .unwrap_or(false);
    let mut attempts: Vec<(&str, Vec<&str>)> = Vec::new();
    if wayland {
        attempts.push(("wl-copy", vec!["--type", "image/png"]));
    }
    if x11 {
        attempts.push((
            "xclip",
            vec!["-selection", "clipboard", "-t", "image/png", "-i"],
        ));
    }
    for (prog, args) in attempts {
        let Ok(mut child) = Command::new(prog)
            .args(&args)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
        else {
            continue;
        };
        let wrote = if let Some(mut stdin) = child.stdin.take() {
            let w = stdin.write_all(png).is_ok() && stdin.flush().is_ok();
            drop(stdin);
            w
        } else {
            false
        };
        let ok = wrote && child.wait().map(|s| s.success()).unwrap_or(false);
        if ok {
            return true;
        }
        let _ = child.kill();
        let _ = child.wait();
    }
    false
}

fn is_silk_bytes(bytes: &[u8]) -> bool {
    const HEADER: &[u8] = b"#!SILK_V3";
    bytes.starts_with(HEADER)
        || (bytes.len() > 1 && bytes[0] == 0x02 && bytes[1..].starts_with(HEADER))
}

fn write_wav_file(path: &Path, pcm: &[u8], sample_rate: u32) -> std::io::Result<()> {
    use std::io::Write as _;
    let data_len = pcm.len() as u32;
    let mut out = std::fs::File::create(path)?;
    out.write_all(b"RIFF")?;
    out.write_all(&(36u32.saturating_add(data_len)).to_le_bytes())?;
    out.write_all(b"WAVEfmt ")?;
    out.write_all(&16u32.to_le_bytes())?;
    out.write_all(&1u16.to_le_bytes())?;
    out.write_all(&1u16.to_le_bytes())?;
    out.write_all(&sample_rate.to_le_bytes())?;
    out.write_all(&(sample_rate * 2).to_le_bytes())?;
    out.write_all(&2u16.to_le_bytes())?;
    out.write_all(&16u16.to_le_bytes())?;
    out.write_all(b"data")?;
    out.write_all(&data_len.to_le_bytes())?;
    out.write_all(pcm)?;
    out.flush()
}

fn cleanup_stale_voice_cache(dir: &Path) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let cutoff =
        std::time::SystemTime::now().checked_sub(std::time::Duration::from_secs(7 * 24 * 3600));
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("wav") {
            continue;
        }
        let Some(modified) = entry.metadata().ok().and_then(|m| m.modified().ok()) else {
            continue;
        };
        if cutoff.is_some_and(|cutoff| modified < cutoff) {
            let _ = std::fs::remove_file(path);
        }
    }
}

#[cfg(target_os = "windows")]
fn wav_duration_ms(path: &Path) -> Option<u64> {
    use std::io::Read as _;
    let mut file = std::fs::File::open(path).ok()?;
    let mut header = [0u8; 4096];
    let n = file.read(&mut header).ok()?;
    let bytes = &header[..n];
    if bytes.len() < 12 || &bytes[0..4] != b"RIFF" || &bytes[8..12] != b"WAVE" {
        return None;
    }
    let mut pos = 12usize;
    let mut byte_rate = 0u32;
    let mut data_len: Option<u64> = None;
    while pos + 8 <= bytes.len() {
        let id = &bytes[pos..pos + 4];
        let size = u32::from_le_bytes(bytes[pos + 4..pos + 8].try_into().ok()?) as usize;
        let body = &bytes[pos + 8..];
        if id == b"fmt " && body.len() >= 12 {
            byte_rate = u32::from_le_bytes(body[8..12].try_into().ok()?);
        } else if id == b"data" {
            let total = std::fs::metadata(path).ok().map(|m| m.len()).unwrap_or(0);
            let remaining = total.saturating_sub((pos + 8) as u64);
            data_len = Some(if size == 0 || size == u32::MAX as usize {
                remaining
            } else {
                (size as u64).min(remaining)
            });
            break;
        }
        let next = pos
            .checked_add(8)?
            .checked_add(size)?
            .checked_add(size & 1)?;
        if next <= pos || next > bytes.len() {
            break;
        }
        pos = next;
    }
    if byte_rate == 0 {
        return None;
    }
    let len = data_len?;
    Some(((len as u128 * 1000) / byte_rate as u128) as u64)
}

fn decode_voice_to_wav(path: &Path) -> Result<PathBuf, String> {
    let bytes = std::fs::read(path).map_err(|e| format!("读取语音失败: {e}"))?;
    if is_silk_bytes(&bytes) {
        let pcm = silk_codec::decode_silk(bytes.as_slice(), 24000)
            .map_err(|e| format!("SILK 语音解码失败: {e}"))?;
        let dir = std::env::temp_dir().join("qq-message-viewer-voice");
        std::fs::create_dir_all(&dir).map_err(|e| format!("创建语音缓存目录失败: {e}"))?;
        cleanup_stale_voice_cache(&dir);
        // 缓存文件名按源文件内容的 SHA-256 生成：路径不变但文件内容变化时会自动换缓存，
        // 也不会因路径哈希碰撞而串用不同语音。
        let hash = {
            use sha2::{Digest, Sha256};
            let digest = Sha256::digest(&bytes);
            let mut text = String::with_capacity(32);
            for b in digest.iter().take(16) {
                use std::fmt::Write as _;
                let _ = write!(&mut text, "{b:02x}");
            }
            text
        };
        let wav = dir.join(format!("{hash}.wav"));
        let stale = wav
            .metadata()
            .map(|m| m.len() < 44 || (m.len() - 44) != pcm.len() as u64)
            .unwrap_or(true);
        if stale {
            write_wav_file(&wav, &pcm, 24000).map_err(|e| format!("写入临时 WAV 失败: {e}"))?;
        }
        Ok(wav)
    } else if bytes.starts_with(b"RIFF") {
        Ok(path.to_path_buf())
    } else {
        // 其他格式（真实 AMR/MP3 等）仍交回系统默认播放器处理
        Ok(path.to_path_buf())
    }
}

#[cfg(target_os = "windows")]
fn play_windows_wav(path: &Path) -> bool {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Media::Audio::{PlaySoundW, SND_ASYNC, SND_FILENAME, SND_NODEFAULT};
    let wide: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
    unsafe {
        PlaySoundW(
            wide.as_ptr(),
            std::ptr::null_mut(),
            SND_ASYNC | SND_FILENAME | SND_NODEFAULT,
        ) != 0
    }
}

#[cfg(target_os = "windows")]
fn stop_windows_wav() {
    use windows_sys::Win32::Media::Audio::PlaySoundW;
    unsafe {
        PlaySoundW(std::ptr::null(), std::ptr::null_mut(), 0);
    }
}

fn xml_unescape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(pos) = rest.find('&') {
        out.push_str(&rest[..pos]);
        let after = &rest[pos..];
        let Some(end) = after.find(';') else {
            out.push_str(after);
            return out;
        };
        let entity = &after[1..end];
        let decoded = match entity {
            "amp" => Some('&'),
            "lt" => Some('<'),
            "gt" => Some('>'),
            "quot" => Some('"'),
            "apos" => Some('\''),
            _ if entity.starts_with("#x") || entity.starts_with("#X") => {
                u32::from_str_radix(&entity[2..], 16)
                    .ok()
                    .and_then(char::from_u32)
            }
            _ if entity.starts_with('#') => {
                entity[1..].parse::<u32>().ok().and_then(char::from_u32)
            }
            _ => None,
        };
        if let Some(c) = decoded {
            out.push(c);
        } else {
            out.push_str(&after[..=end]);
        }
        rest = &after[end + 1..];
    }
    out.push_str(rest);
    out
}

fn xml_attr(xml: &str, name: &str) -> String {
    for quote in ['"', '\''] {
        let pat = format!("{name}={quote}");
        let mut search_from = 0usize;
        while let Some(rel) = xml[search_from..].find(&pat) {
            let pos = search_from + rel;
            let boundary_ok = xml[..pos]
                .chars()
                .next_back()
                .map(|c| c.is_whitespace() || c == '<')
                .unwrap_or(true);
            if boundary_ok {
                let rest = &xml[pos + pat.len()..];
                if let Some(end) = rest.find(quote) {
                    return xml_unescape(&rest[..end]).trim().to_string();
                }
            }
            search_from = pos + pat.len();
        }
    }
    String::new()
}

fn xml_tag_texts(xml: &str, tag: &str) -> Vec<String> {
    let open_pat = format!("<{tag}");
    let close_pat = format!("</{tag}>");
    let mut out = Vec::new();
    let mut rest = xml;
    while let Some(start) = rest.find(&open_pat) {
        let after_open = &rest[start + open_pat.len()..];
        let boundary_ok = after_open
            .chars()
            .next()
            .map(|c| c == '>' || c == '/' || c.is_whitespace())
            .unwrap_or(false);
        if !boundary_ok {
            rest = after_open;
            continue;
        }
        let Some(gt) = after_open.find('>') else {
            break;
        };
        // 自闭合标签没有正文，直接跳过，避免把后面的其他标签文本吞进来
        if after_open[..gt].trim_end().ends_with('/') {
            rest = &after_open[gt + 1..];
            continue;
        }
        let body = &after_open[gt + 1..];
        let Some(end) = body.find(&close_pat) else {
            break;
        };
        let text = xml_unescape(body[..end].trim());
        if !text.is_empty() {
            out.push(text);
        }
        rest = &body[end + close_pat.len()..];
    }
    out
}

fn split_sender_line(line: &str) -> (String, String) {
    let ascii = line.find(':');
    let cjk = line.find('：');
    let pos = match (ascii, cjk) {
        (Some(a), Some(c)) => Some(a.min(c)),
        (Some(a), None) => Some(a),
        (None, Some(c)) => Some(c),
        (None, None) => None,
    };
    if let Some(pos) = pos {
        let sender = line[..pos].trim();
        let content = line[pos
            + line[pos..]
                .chars()
                .next()
                .map(|c| c.len_utf8())
                .unwrap_or(1)..]
            .trim();
        if !sender.is_empty() && sender.chars().count() <= 40 && !content.is_empty() {
            return (sender.to_string(), content.to_string());
        }
    }
    (String::new(), line.trim().to_string())
}

fn json_find_string(value: &serde_json::Value, key: &str, depth: usize) -> Option<String> {
    if depth > 5 {
        return None;
    }
    match value {
        serde_json::Value::Object(map) => {
            if let Some(s) = map.get(key).and_then(|v| v.as_str()) {
                let s = s.trim();
                if !s.is_empty() {
                    return Some(s.to_string());
                }
            }
            for v in map.values() {
                if let Some(found) = json_find_string(v, key, depth + 1) {
                    return Some(found);
                }
            }
            None
        }
        serde_json::Value::Array(items) => {
            for v in items {
                if let Some(found) = json_find_string(v, key, depth + 1) {
                    return Some(found);
                }
            }
            None
        }
        _ => None,
    }
}

#[derive(Clone, Default)]
struct ParsedCard {
    title: String,
    entries: Vec<(String, String)>,
    footer: String,
    is_chat_record: bool,
}

fn parse_ark_card(xml: &str) -> ParsedCard {
    let brief = xml_attr(xml, "brief");
    let action = xml_attr(xml, "action");
    let service = xml_attr(xml, "serviceID");
    let is_chat_record = action == "viewMultiMsg" || service == "35" || brief.contains("聊天记录");
    let titles = xml_tag_texts(xml, "title");
    let summary = xml_tag_texts(xml, "summary")
        .into_iter()
        .next()
        .unwrap_or_default();
    let total = xml_attr(xml, "tSum").parse::<usize>().unwrap_or(0);
    let title = titles
        .first()
        .cloned()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| {
            if !brief.is_empty() {
                brief.clone()
            } else {
                "卡片消息".into()
            }
        });
    let entries: Vec<(String, String)> = if is_chat_record {
        titles
            .iter()
            .skip(1)
            .map(|line| split_sender_line(line))
            .collect()
    } else {
        let mut rows: Vec<(String, String)> = titles
            .iter()
            .skip(1)
            .map(|line| (String::new(), line.clone()))
            .collect();
        for tag in ["desc", "summary"] {
            for text in xml_tag_texts(xml, tag) {
                if !rows.iter().any(|(_, v)| v == &text) {
                    rows.push((String::new(), text));
                }
            }
        }
        if rows.is_empty() && !brief.is_empty() {
            rows.push((String::new(), brief.clone()));
        }
        rows
    };
    let footer = if is_chat_record && total > entries.len() && !entries.is_empty() {
        format!(
            "{} · 本地仅保存转发摘要（{}/{} 条）",
            if summary.is_empty() {
                "聊天记录".into()
            } else {
                summary
            },
            entries.len(),
            total
        )
    } else {
        summary
    };
    ParsedCard {
        title,
        entries,
        footer,
        is_chat_record,
    }
}

fn parse_forward_card(json: &str) -> ParsedCard {
    let Ok(value) = serde_json::from_str::<serde_json::Value>(json) else {
        let preview: String = json.chars().take(100).collect();
        return ParsedCard {
            title: "卡片消息".into(),
            entries: vec![(String::new(), preview)],
            footer: String::new(),
            is_chat_record: false,
        };
    };
    let prompt = value
        .get("prompt")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim()
        .to_string();
    let desc = value
        .get("desc")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim()
        .to_string();
    let mut rows: Vec<(String, String)> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    let fields: [(&str, &str); 13] = [
        ("title", "标题"),
        ("subTitle", "副标题"),
        ("desc", "描述"),
        ("content", "内容"),
        ("forwardMessage", "内容"),
        ("tagName", "来源"),
        ("tag", "来源"),
        ("name", "名称"),
        ("address", "地址"),
        ("detailDesc", "说明"),
        ("mailUrl", "链接"),
        ("jumpUrl", "链接"),
        ("qqdocurl", "链接"),
    ];
    if let Some(meta) = value.get("meta") {
        for (key, label) in fields {
            if let Some(found) = json_find_string(meta, key, 0) {
                let mut text = found;
                if text.chars().count() > 600 {
                    text = text.chars().take(600).collect::<String>() + "…";
                }
                if seen.insert(text.clone()) {
                    rows.push((label.to_string(), text));
                }
            }
        }
    }
    if rows.is_empty() {
        if !desc.is_empty() {
            rows.push(("描述".into(), desc));
        } else if !prompt.is_empty() {
            rows.push((String::new(), prompt.clone()));
        }
    }
    ParsedCard {
        title: if !prompt.is_empty() {
            prompt
        } else {
            "卡片消息".into()
        },
        entries: rows,
        footer: String::new(),
        is_chat_record: false,
    }
}

fn normalize_markdown_for_compare(s: &str) -> String {
    let mut out = String::new();
    for line in s.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if trimmed
            .chars()
            .all(|c| matches!(c, '-' | '_' | '*' | '=' | ' '))
        {
            continue;
        }
        let mut t = trimmed;
        while let Some(rest) = t.strip_prefix('>') {
            t = rest.trim_start();
        }
        if let Some(rest) = t.strip_prefix("- ") {
            t = rest;
        } else if let Some(rest) = t.strip_prefix("* ") {
            t = rest;
        } else if let Some(rest) = t.strip_prefix("+ ") {
            t = rest;
        }
        for ch in t.chars() {
            if ch.is_whitespace() {
                continue;
            }
            if matches!(ch, '*' | '_' | '`' | '#' | '>') {
                continue;
            }
            out.push(ch);
        }
    }
    out
}

fn normalize_plain_for_compare(s: &str) -> String {
    s.chars().filter(|c| !c.is_whitespace()).collect()
}

fn is_duplicate_plain_text(segments: &[Segment], idx: usize) -> bool {
    let Some(Segment::Text { text, .. }) = segments.get(idx) else {
        return false;
    };
    if text.trim().is_empty() {
        return false;
    }
    let plain_sig = normalize_plain_for_compare(text);
    if plain_sig.is_empty() {
        return false;
    }
    for neighbor in [idx.wrapping_sub(1), idx + 1] {
        if let Some(Segment::RichText { text: md }) = segments.get(neighbor) {
            if normalize_markdown_for_compare(md) == plain_sig {
                return true;
            }
        }
    }
    false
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

fn cached_sender_label(msg: &CachedMessage) -> String {
    if !msg.sender_card.is_empty() {
        msg.sender_card.clone()
    } else if !msg.sender_name.is_empty() {
        msg.sender_name.clone()
    } else if msg.sender_qq != 0 {
        msg.sender_qq.to_string()
    } else if !msg.sender_uid.is_empty() {
        msg.sender_uid.clone()
    } else {
        "未知发送者".into()
    }
}

fn cached_preview_text(msg: &CachedMessage) -> String {
    if msg.segments.is_empty() {
        return "[空消息]".into();
    }
    msg.segments
        .iter()
        .map(segment_preview)
        .collect::<Vec<_>>()
        .join(" ")
}

const CACHED_PAGE_SIZE: usize = 50;
const CACHED_ROW_HEADER_HEIGHT: f32 = 28.0;

fn cached_row_key(parent_key: &str, idx: usize) -> String {
    format!("{parent_key}/{idx}")
}

fn cached_child_id(key: &str) -> i64 {
    (stable_text_hash(key) & 0x7fff_ffff_ffff_ffff) as i64
}

fn cached_visible_count(
    cache_limits: &HashMap<String, usize>,
    parent_key: &str,
    total: usize,
) -> usize {
    if total == 0 {
        return 0;
    }
    let limit = cache_limits
        .get(parent_key)
        .copied()
        .unwrap_or(CACHED_PAGE_SIZE);
    limit.max(CACHED_PAGE_SIZE).min(total)
}

fn cached_list_footer_height(total: usize, visible: usize) -> f32 {
    if visible < total {
        30.0
    } else {
        20.0
    }
}

fn optional_text_height(text: &str, chars_per_line: usize, line_h: f32) -> f32 {
    if text.is_empty() {
        0.0
    } else {
        estimated_text_height(text, chars_per_line, line_h)
    }
}

fn estimate_cached_messages_height(
    cached: &[CachedMessage],
    parent_key: &str,
    show_media: bool,
    raw_views: &HashSet<String>,
    expanded_nodes: &HashSet<String>,
    cache_limits: &HashMap<String, usize>,
    depth: usize,
) -> f32 {
    if depth > 10 {
        return 52.0;
    }
    let visible = cached_visible_count(cache_limits, parent_key, cached.len());
    let mut total = 0.0f32;
    for (idx, msg) in cached.iter().take(visible).enumerate() {
        let key = cached_row_key(parent_key, idx);
        let mut h = CACHED_ROW_HEADER_HEIGHT;
        if expanded_nodes.contains(&key) {
            let child_id = cached_child_id(&key);
            let detail: f32 = msg
                .segments
                .iter()
                .enumerate()
                .map(|(si, seg)| {
                    estimate_cached_segment_height(
                        seg,
                        child_id,
                        si,
                        show_media,
                        raw_views,
                        expanded_nodes,
                        cache_limits,
                        depth + 1,
                    )
                })
                .sum();
            let content_h = if msg.segments.is_empty() {
                18.0
            } else {
                detail + msg.segments.len().saturating_sub(1) as f32 * 4.0
            };
            // 展开区 p_2 上下内边距 + 顶部分隔线
            h += content_h + 17.0;
        }
        total += h + 4.0;
    }
    total
}

#[allow(clippy::too_many_arguments)]
fn estimate_cached_segment_height(
    seg: &Segment,
    msg_id: i64,
    si: usize,
    show_media: bool,
    raw_views: &HashSet<String>,
    expanded_nodes: &HashSet<String>,
    cache_limits: &HashMap<String, usize>,
    depth: usize,
) -> f32 {
    if depth > 10 {
        return 52.0;
    }
    let raw_key = format!("{}:{}", msg_id, si);
    match seg {
        Segment::Text { text, .. } => estimated_text_height(text, 28, 20.0) + 6.0,
        Segment::RichText { text } => estimated_text_height(text, 26, 20.0) + 44.0,
        Segment::Image {
            md5,
            file_name,
            local_path,
            width,
            height,
            ..
        } => {
            if show_media && local_path.is_some() {
                164.0
            } else {
                let label = image_placeholder_label(file_name, *width, *height, md5);
                estimated_text_height(&label, 30, 17.0) + 14.0
            }
        }
        Segment::Reply { summary, inner, .. } => {
            let body_h = if summary.is_empty() {
                inner
                    .iter()
                    .take(4)
                    .enumerate()
                    .map(|(idx, child)| {
                        estimate_cached_segment_height(
                            child,
                            msg_id,
                            si + 1000 + idx,
                            show_media,
                            raw_views,
                            expanded_nodes,
                            cache_limits,
                            depth + 1,
                        )
                    })
                    .sum::<f32>()
                    + 8.0
            } else {
                estimated_text_height(summary, 28, 18.0)
            };
            body_h + 48.0
        }
        Segment::GrayTip { text } => estimated_text_height(text, 38, 17.0) + 8.0,
        Segment::Forward {
            json,
            cached,
            cache_truncated,
        } => {
            if raw_views.contains(&raw_key) {
                let pretty = pretty_detail_content(json);
                estimated_text_height(&pretty, 38, 17.0) + 70.0
            } else {
                let card = parse_forward_card(json);
                let visible = cached_visible_count(cache_limits, &raw_key, cached.len());
                let cached_h = if cached.is_empty() {
                    0.0
                } else {
                    estimate_cached_messages_height(
                        cached,
                        &raw_key,
                        show_media,
                        raw_views,
                        expanded_nodes,
                        cache_limits,
                        depth,
                    )
                };
                let rows_h: f32 = if cached.is_empty() {
                    card.entries
                        .iter()
                        .map(|(label, value)| {
                            estimated_text_height(&format!("{label}：{value}"), 28, 18.0) + 2.0
                        })
                        .sum()
                } else {
                    0.0
                };
                let footer_h = if cached.is_empty() {
                    optional_text_height(&card.footer, 28, 16.0)
                } else {
                    cached_list_footer_height(cached.len(), visible)
                };
                estimated_text_height(&card.title, 28, 19.0)
                    + rows_h
                    + cached_h
                    + footer_h
                    + if *cache_truncated { 20.0 } else { 0.0 }
                    + 62.0
            }
        }
        Segment::Ark {
            xml,
            cached,
            cache_truncated,
            ..
        } => {
            if raw_views.contains(&raw_key) {
                estimated_text_height(xml, 38, 17.0) + 70.0
            } else {
                let card = parse_ark_card(xml);
                let visible = cached_visible_count(cache_limits, &raw_key, cached.len());
                let cached_h = if cached.is_empty() {
                    0.0
                } else {
                    estimate_cached_messages_height(
                        cached,
                        &raw_key,
                        show_media,
                        raw_views,
                        expanded_nodes,
                        cache_limits,
                        depth,
                    )
                };
                let rows_h: f32 = if cached.is_empty() {
                    card.entries
                        .iter()
                        .map(|(sender, content)| {
                            let line = if sender.is_empty() {
                                content.clone()
                            } else {
                                format!("{sender}: {content}")
                            };
                            estimated_text_height(&line, 28, 19.0) + 2.0
                        })
                        .sum()
                } else {
                    0.0
                };
                let footer_h = if cached.is_empty() {
                    optional_text_height(&card.footer, 30, 16.0)
                } else {
                    cached_list_footer_height(cached.len(), visible)
                };
                estimated_text_height(&card.title, 28, 19.0)
                    + rows_h
                    + cached_h
                    + footer_h
                    + if *cache_truncated { 20.0 } else { 0.0 }
                    + 62.0
            }
        }
        Segment::File {
            name,
            md5,
            size,
            local_path,
            raw_local_path,
            thumb_path,
        } => {
            let title = format!(
                "[文件] {}",
                if name.is_empty() {
                    "(未命名)"
                } else {
                    name.as_str()
                }
            );
            let meta = file_meta(*size, md5);
            let mut h = estimated_text_height(&title, 26, 19.0)
                + estimated_text_height(&meta, 30, 17.0)
                + 24.0;
            if show_media && thumb_path.is_some() {
                h += 136.0;
            }
            if let Some(p) = local_path.as_ref().or(raw_local_path.as_ref()) {
                h += estimated_text_height(p, 30, 17.0) + 42.0;
            }
            h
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
            let meta = md5_and_path(md5, local_path.as_deref());
            estimated_text_height(&title, 26, 19.0)
                + estimated_text_height(&meta, 30, 17.0)
                + if local_path.is_some() { 46.0 } else { 8.0 }
        }
        Segment::Video {
            file_name,
            md5,
            width,
            height,
            duration,
            local_path,
            thumb_path,
            raw_local_path,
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
            let meta = md5_and_path(md5, local_path.as_deref());
            let mut h = estimated_text_height(&title, 26, 19.0)
                + estimated_text_height(&meta, 30, 17.0)
                + 24.0;
            if show_media && thumb_path.is_some() {
                h += 150.0;
            }
            if let Some(p) = local_path.as_ref().or(raw_local_path.as_ref()) {
                h += estimated_text_height(p, 30, 17.0) + 42.0;
            }
            h
        }
        Segment::Face { id, text } => {
            let label = if text.is_empty() {
                format!("[QQ 表情 {}]", id)
            } else {
                format!("[QQ 表情 {}] {}", id, text)
            };
            estimated_text_height(&label, 28, 18.0) + 10.0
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
            estimated_text_height(&label, 28, 18.0) + 10.0
        }
        Segment::Unknown {
            content_type,
            raw_len,
        } => {
            let label = format!("[未知消息段 type={} {} bytes]", content_type, raw_len);
            estimated_text_height(&label, 30, 17.0) + 14.0
        }
        Segment::Corrupted { msg_id } => {
            estimated_text_height(&format!("[消息内容损坏 #{}]", msg_id), 30, 17.0) + 14.0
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
            estimated_text_height(&label, 28, 18.0) + 12.0
        }
        Segment::Call {
            call_type,
            duration,
            summary,
        } => {
            let label = format!("[通话] type={} {}s {}", call_type, duration, summary);
            estimated_text_height(&label, 28, 18.0) + 12.0
        }
    }
}

fn estimate_message_height(
    msg: &Message,
    show_media: bool,
    day_change: bool,
    raw_views: &HashSet<String>,
    expanded_nodes: &HashSet<String>,
    cache_limits: &HashMap<String, usize>,
) -> Pixels {
    let mut h = 18.0; // 消息行内边距
    if day_change {
        h += 28.0;
    }
    h += 22.0; // 发送者/时间行
    let mut seg_h = 0.0f32;
    for (si, seg) in msg.segments.iter().enumerate() {
        if is_duplicate_plain_text(&msg.segments, si) {
            continue;
        }
        let raw_key = format!("{}:{}", msg.msg_id, si);
        let part = match seg {
            Segment::Text { text, .. } => estimated_text_height(text, 30, 20.0),
            Segment::RichText { text } => estimated_text_height(text, 28, 20.0) + 34.0,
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
                    let label = image_placeholder_label(file_name, *width, *height, md5);
                    estimated_text_height(&label, 34, 17.0) + 12.0
                }
            }
            Segment::Reply { .. } => estimate_cached_segment_height(
                seg,
                msg.msg_id,
                si,
                show_media,
                raw_views,
                expanded_nodes,
                cache_limits,
                0,
            ),
            Segment::GrayTip { text } => estimated_text_height(text, 40, 17.0) + 8.0,
            Segment::Forward {
                json,
                cached,
                cache_truncated,
            } => {
                if raw_views.contains(&raw_key) {
                    let pretty = pretty_detail_content(json);
                    estimated_text_height(&pretty, 42, 17.0) + 70.0
                } else {
                    let card = parse_forward_card(json);
                    let visible = cached_visible_count(cache_limits, &raw_key, cached.len());
                    let (rows_h, footer_h) = if cached.is_empty() {
                        let rows = card
                            .entries
                            .iter()
                            .map(|(label, value)| {
                                estimated_text_height(&format!("{label}：{value}"), 34, 18.0) + 2.0
                            })
                            .sum();
                        (rows, optional_text_height(&card.footer, 34, 16.0))
                    } else {
                        let cached_h = estimate_cached_messages_height(
                            cached,
                            &raw_key,
                            show_media,
                            raw_views,
                            expanded_nodes,
                            cache_limits,
                            0,
                        );
                        (cached_h, cached_list_footer_height(cached.len(), visible))
                    };
                    estimated_text_height(&card.title, 32, 19.0)
                        + rows_h
                        + footer_h
                        + if *cache_truncated { 20.0 } else { 0.0 }
                        + 58.0
                }
            }
            Segment::Ark {
                xml,
                cached,
                cache_truncated,
                ..
            } => {
                if raw_views.contains(&raw_key) {
                    estimated_text_height(xml, 42, 17.0) + 70.0
                } else {
                    let card = parse_ark_card(xml);
                    let visible = cached_visible_count(cache_limits, &raw_key, cached.len());
                    let (rows_h, footer_h) = if cached.is_empty() {
                        let rows = card
                            .entries
                            .iter()
                            .map(|(sender, content)| {
                                let line = if sender.is_empty() {
                                    content.clone()
                                } else {
                                    format!("{sender}: {content}")
                                };
                                estimated_text_height(&line, 30, 19.0) + 2.0
                            })
                            .sum();
                        (rows, optional_text_height(&card.footer, 34, 16.0))
                    } else {
                        let cached_h = estimate_cached_messages_height(
                            cached,
                            &raw_key,
                            show_media,
                            raw_views,
                            expanded_nodes,
                            cache_limits,
                            0,
                        );
                        (cached_h, cached_list_footer_height(cached.len(), visible))
                    };
                    estimated_text_height(&card.title, 32, 19.0)
                        + rows_h
                        + footer_h
                        + if *cache_truncated { 20.0 } else { 0.0 }
                        + 58.0
                }
            }
            Segment::File {
                name,
                md5,
                size,
                local_path,
                raw_local_path,
                thumb_path,
            } => {
                let title = format!(
                    "[文件] {}",
                    if name.is_empty() {
                        "(未命名)"
                    } else {
                        name.as_str()
                    }
                );
                let meta = file_meta(*size, md5);
                let mut card_h = estimated_text_height(&title, 28, 19.0)
                    + estimated_text_height(&meta, 36, 17.0)
                    + 18.0;
                if show_media && thumb_path.is_some() {
                    card_h += 136.0;
                }
                if let Some(p) = local_path.as_ref().or(raw_local_path.as_ref()) {
                    card_h += estimated_text_height(p, 36, 17.0) + 40.0;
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
                let meta = md5_and_path(md5, local_path.as_deref());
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
                thumb_path,
                raw_local_path,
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
                let path_text = local_path.as_ref().or(raw_local_path.as_ref());
                let meta = md5_and_path(md5, path_text.map(|p| p.as_str()));
                let mut card_h = estimated_text_height(&title, 28, 19.0)
                    + estimated_text_height(&meta, 34, 17.0)
                    + 10.0;
                if show_media && thumb_path.is_some() {
                    card_h += 158.0;
                }
                if let Some(p) = path_text {
                    card_h += estimated_text_height(p, 36, 17.0) + 40.0;
                }
                card_h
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

#[derive(Clone, Copy)]
struct VoiceUiState<'a> {
    playing: Option<&'a str>,
    decoding: Option<&'a str>,
}

enum ClipboardPrep {
    ExternalDone,
    Image { png: Vec<u8>, dib: Vec<u8> },
    Unsupported,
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
    /// 已保存密钥记录是否绑定到本次待打开的数据库（后台读取结果，避免 UI 线程读文件）
    pending_key_saved_matches: bool,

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
    last_session: LastSession,
    /// 缓存上次会话路径的存在性，避免每次渲染都在 UI 线程访问网络盘
    last_db_available: bool,
    last_media_available: bool,
    raw_card_views: HashSet<String>,
    expanded_forward_nodes: HashSet<String>,
    cached_visible_counts: HashMap<String, usize>,
    card_view_rev: u64,
    playing_voice_key: Option<String>,
    decoding_voice_key: Option<String>,
    voice_play_seq: u64,
    voice_decode_seq: u64,
    voice_child: Option<Arc<Mutex<std::process::Child>>>,
    message_scroll: VirtualListScrollHandle,
    /// 分页加载后待恢复的视图锚点（下一次渲染应用，并在下一帧渲染前再次校正以覆盖延迟滚动）
    pending_scroll_anchor: Option<(MessageScrollAnchor, bool)>,
    /// 分页锚点代际：导航/新锚点/清除时递增，next_frame 回调只在代际一致时应用
    scroll_anchor_seq: u64,
    show_search_results: bool,
    ignore_hot_wal: bool,
    searching: bool,
    search_seq: u64,
    nav_seq: u64,
    highlight_msg_id: Option<i64>,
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

        let last_session = load_last_session();
        let last_db_available = last_session.db.as_ref().is_some_and(|p| p.is_file());
        let last_media_available = last_session.nt_data.as_ref().is_some_and(|p| p.is_dir());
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
            pending_key_saved_matches: false,
            show_key_dialog: false,
            show_hot_wal_dialog: false,
            key_dialog_error: None,
            // 打开密钥窗口时按当前数据库路径决定默认值，避免别的库已保存密钥时误覆盖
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
            last_session,
            last_db_available,
            last_media_available,
            raw_card_views: HashSet::new(),
            expanded_forward_nodes: HashSet::new(),
            cached_visible_counts: HashMap::new(),
            card_view_rev: 0,
            playing_voice_key: None,
            decoding_voice_key: None,
            voice_play_seq: 0,
            voice_decode_seq: 0,
            voice_child: None,
            message_scroll: VirtualListScrollHandle::new(),
            pending_scroll_anchor: None,
            scroll_anchor_seq: 0,
            show_search_results: false,
            ignore_hot_wal: false,
            searching: false,
            search_seq: 0,
            nav_seq: 0,
            highlight_msg_id: None,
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
        self.clear_pending_scroll_anchor();
        self.pending_key_saved_matches = false;
        self.show_hot_wal_dialog = false;
        self.save_key_on_success = false;
        self.pending_notice = None;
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
                return Ok((
                    nt_data,
                    OpenPrep::Open {
                        key: None,
                        notice: None,
                    },
                ));
            }
            let mut key_text = req.key_text.clone();
            if key_text.is_none() {
                if let Some(kf) = req.key_file.as_ref() {
                    match std::fs::read_to_string(kf) {
                        Ok(t) => key_text = Some(t),
                        Err(e) => {
                            return Ok((
                                nt_data,
                                OpenPrep::NeedKey {
                                    error: Some(format!("读取密钥文件失败: {e}")),
                                    saved_matches_path: false,
                                },
                            ))
                        }
                    }
                }
            }
            // 显式指定的密钥（启动参数 / 用户选择的密钥文件）保持原有优先级
            if let Some(mut text) = key_text {
                let r = Passphrase::from_input(text.trim());
                zeroize::Zeroize::zeroize(&mut text);
                return Ok(match r {
                    Ok(k) => (
                        nt_data,
                        OpenPrep::Open {
                            key: Some(k),
                            notice: None,
                        },
                    ),
                    Err(e) => (
                        nt_data,
                        OpenPrep::NeedKey {
                            error: Some(e.to_string()),
                            saved_matches_path: false,
                        },
                    ),
                });
            }
            // 自动密钥来源：只尝试绑定到当前库的已保存密钥，并逐个校验，
            // 避免失效的 .ntqq_key 掩盖可用密钥。
            let saved_result = key_store::load_saved_key_for(&req.path);
            let saved_matches_path = matches!(&saved_result, Ok(lookup) if lookup.matches_path);
            let saved_key_result = match saved_result {
                Ok(lookup) => Ok(lookup.key),
                Err(e) => Err(e),
            };
            let saved_for_compare = match &saved_key_result {
                Ok(Some(k)) => Some(k.clone()),
                _ => None,
            };
            let candidate_text = read_key_candidates(&req.path);
            let (key, error) = choose_auto_key(saved_key_result, candidate_text, |k| {
                validate_database_key(&req.path, k)
            });
            let mut notice = None;
            if let (Some(chosen), Some(previous)) = (key.as_ref(), saved_for_compare.as_ref()) {
                if saved_matches_path && previous.as_slice() != chosen.as_slice() {
                    // 当前库的旧保存密钥已失效，且已由其他来源找到了可用密钥，更新为可用密钥
                    if let Err(e) = key_store::save_key_for(&req.path, chosen) {
                        notice = Some(format!("更新已保存密钥失败: {e}"));
                    }
                }
            }
            Ok((
                nt_data,
                match key {
                    Some(k) => OpenPrep::Open {
                        key: Some(k),
                        notice,
                    },
                    None => OpenPrep::NeedKey {
                        error,
                        saved_matches_path,
                    },
                },
            ))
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
                    Ok((nt_data, OpenPrep::Open { key, notice })) => {
                        view.pending_notice = notice;
                        view.start_open(path, key, nt_data, cx);
                    }
                    Ok((
                        nt_data,
                        OpenPrep::NeedKey {
                            error,
                            saved_matches_path,
                        },
                    )) => {
                        if let Some(e) = error.as_ref() {
                            view.state.error = Some(e.clone());
                        }
                        view.open_key_dialog(path, nt_data, error, saved_matches_path, window, cx);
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
        saved_matches_path: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // 只有密钥确实是为当前数据库保存的才默认勾选；其他库密钥不默认覆盖
        self.remember_key = saved_matches_path;
        self.pending_key_saved_matches = saved_matches_path;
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
                        view.highlight_msg_id = None;
                        view.raw_card_views.clear();
                        view.expanded_forward_nodes.clear();
                        view.cached_visible_counts.clear();
                        view.card_view_rev = view.card_view_rev.wrapping_add(1);
                        view.current_db_path = Some(path.clone());
                        view.current_nt_data = nt_data.clone();
                        view.last_session = LastSession {
                            db: Some(path.clone()),
                            nt_data: nt_data.clone(),
                        };
                        view.last_db_available = true;
                        view.last_media_available = nt_data.as_ref().is_some_and(|p| p.is_dir());
                        save_last_session(Some(&path), nt_data.as_deref());
                        view.passphrase = key.clone();
                        view.ignore_hot_wal = ignore_hot_wal;
                        view.pending_open = None;
                        view.cache_available = state.search_cache.is_some();
                        view.cache_path = Some(cache_path);
                        // 密钥窗口对应的待定路径不再需要
                        view.pending_key_path = None;
                        view.pending_key_nt_data = None;
                        view.pending_key_saved_matches = false;
                        view.clear_pending_scroll_anchor();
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
                                if let Err(e) = key_store::save_key_for(&path, key) {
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
                        let pending_notice = view.pending_notice.take();
                        let is_key_error =
                            matches!(&e, CoreError::MissingKey { .. } | CoreError::WrongKey(_));
                        let is_hot_wal = matches!(&e, CoreError::HotWal { .. });
                        view.state.error = Some(match pending_notice.as_ref() {
                            Some(notice) => format!("{e}；{notice}"),
                            None => e.to_string(),
                        });
                        view.state.status = match pending_notice {
                            Some(notice) => format!("打开失败 · {notice}"),
                            None => "打开失败".into(),
                        };
                        if is_hot_wal {
                            // 保留 save_key_on_success：用户忽略 WAL 继续打开成功后仍应保存密钥
                            view.pending_open = Some((path.clone(), key.clone(), nt_data.clone()));
                            view.show_hot_wal_dialog = true;
                        } else {
                            view.save_key_on_success = false;
                            if is_key_error {
                                // 密钥错误总是针对“本次”打开的库，不复用之前的待定路径
                                let saved_matches = view
                                    .pending_key_path
                                    .as_deref()
                                    .is_some_and(|p| p == path.as_path())
                                    && view.pending_key_saved_matches;
                                view.remember_key = saved_matches;
                                view.pending_key_saved_matches = saved_matches;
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
        self.apply_remember_key_choice();
        let nt_data = self.pending_key_nt_data.clone();
        self.start_open(path, Some(key), nt_data, cx);
    }

    /// 应用当前密钥窗口中“记住密钥”的选择。
    /// 只有用户在本窗口主动取消勾选时才删除已保存密钥；
    /// 临时输入其他库的密钥不应清掉已存密钥。
    fn apply_remember_key_choice(&mut self) {
        self.save_key_on_success = self.remember_key && key_store::is_supported();
        if key_store::is_supported() && self.remember_key_touched && !self.remember_key {
            if let Err(e) = key_store::clear_saved_key() {
                self.pending_notice = Some(format!("删除已保存密钥失败: {e}"));
            } else {
                self.pending_key_saved_matches = false;
            }
        }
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
                view.last_session = LastSession {
                    db: view.current_db_path.clone(),
                    nt_data: Some(dir.clone()),
                };
                view.last_media_available = true;
                save_last_session(view.current_db_path.as_deref(), Some(&dir));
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

    fn on_open_last_session(
        &mut self,
        _: &ClickEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(db) = self.last_session.db.clone() else {
            return;
        };
        if !self.last_db_available {
            self.state.error = Some(format!("上次使用的数据库已不存在: {}", db.display()));
            cx.notify();
            return;
        }
        let nt_data = if self.last_media_available {
            self.last_session.nt_data.clone()
        } else {
            None
        };
        let infer = nt_data.is_none();
        self.open_database(
            OpenRequest {
                path: db,
                key_text: None,
                key_file: None,
                nt_data,
                infer_nt_data: infer,
            },
            window,
            cx,
        );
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
        self.save_key_on_success = false;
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
                        view.apply_remember_key_choice();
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
                            view.clear_pending_scroll_anchor();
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
                        let anchor = view.capture_message_scroll_anchor();
                        let added = view.state.apply_older_page_for(&target_session, page);
                        if added.unwrap_or(0) > 0 {
                            if let Some(anchor) = anchor {
                                // 加载更早会从尾部截断，锚点若恰好被截掉则贴近底部
                                view.set_pending_scroll_anchor(anchor, false);
                            }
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
                        let anchor = view.capture_message_scroll_anchor();
                        let added = view.state.apply_newer_page_for(&target_session, page);
                        if added.unwrap_or(0) > 0 {
                            if let Some(anchor) = anchor {
                                // 加载更新会从头部丢弃最旧消息，锚点若被丢弃则落到新列表顶部
                                view.set_pending_scroll_anchor(anchor, true);
                            }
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
                        view.clear_pending_scroll_anchor();
                        view.clear_card_view_state();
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
                        view.clear_pending_scroll_anchor();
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
                        view.clear_card_view_state();
                        let ix = view
                            .state
                            .apply_open_at_message(session, msg_id, timestamp, target);
                        view.clear_pending_scroll_anchor();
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

    fn clear_card_view_state(&mut self) {
        self.raw_card_views.clear();
        self.expanded_forward_nodes.clear();
        self.cached_visible_counts.clear();
        self.card_view_rev = self.card_view_rev.wrapping_add(1);
        self.size_cache = None;
    }

    fn estimated_row_height(&self, ix: usize) -> f32 {
        let Some(msg) = self.state.messages.get(ix) else {
            return 0.0;
        };
        let day_change = ix == 0
            || self
                .state
                .messages
                .get(ix.saturating_sub(1))
                .map(|prev| prev.date_bucket != msg.date_bucket)
                .unwrap_or(true);
        estimate_message_height(
            msg,
            self.state.show_media,
            day_change,
            &self.raw_card_views,
            &self.expanded_forward_nodes,
            &self.cached_visible_counts,
        )
        .as_f32()
    }

    fn capture_message_scroll_anchor(&self) -> Option<MessageScrollAnchor> {
        if self.state.messages.is_empty() {
            return None;
        }
        let offset_y = self.message_scroll.offset().y.as_f32();
        let top = (-offset_y).max(0.0);
        let mut acc = 0.0f32;
        for ix in 0..self.state.messages.len() {
            let h = self.estimated_row_height(ix).max(1.0);
            let is_last = ix + 1 == self.state.messages.len();
            if top < acc + h || is_last {
                return Some(MessageScrollAnchor {
                    msg_id: self.state.messages[ix].msg_id,
                    intra: (top - acc).clamp(0.0, h),
                });
            }
            acc += h;
        }
        None
    }

    fn apply_message_scroll_anchor(&mut self, anchor: MessageScrollAnchor, missing_to_top: bool) {
        let msg_ids: Vec<i64> = self.state.messages.iter().map(|m| m.msg_id).collect();
        let row_heights: Vec<f32> = (0..self.state.messages.len())
            .map(|ix| self.estimated_row_height(ix).max(1.0))
            .collect();
        if let Some(y) =
            message_scroll_anchor_offset(anchor, &msg_ids, &row_heights, missing_to_top)
        {
            self.message_scroll.set_offset(point(px(0.), px(-y)));
        }
    }

    fn clear_pending_scroll_anchor(&mut self) {
        self.scroll_anchor_seq = self.scroll_anchor_seq.wrapping_add(1);
        self.pending_scroll_anchor = None;
    }

    fn set_pending_scroll_anchor(&mut self, anchor: MessageScrollAnchor, missing_to_top: bool) {
        self.scroll_anchor_seq = self.scroll_anchor_seq.wrapping_add(1);
        self.pending_scroll_anchor = Some((anchor, missing_to_top));
    }

    fn toggle_raw_card(&mut self, key: String, cx: &mut Context<Self>) {
        if !self.raw_card_views.remove(&key) {
            self.raw_card_views.insert(key);
        }
        self.card_view_rev = self.card_view_rev.wrapping_add(1);
        self.size_cache = None;
        cx.notify();
    }

    fn toggle_forward_node(&mut self, key: String, cx: &mut Context<Self>) {
        if !self.expanded_forward_nodes.remove(&key) {
            self.expanded_forward_nodes.insert(key);
        }
        self.card_view_rev = self.card_view_rev.wrapping_add(1);
        self.size_cache = None;
        cx.notify();
    }

    fn show_more_cached(&mut self, key: String, total: usize, cx: &mut Context<Self>) {
        let current = cached_visible_count(&self.cached_visible_counts, &key, total);
        let next = (current + CACHED_PAGE_SIZE).min(total);
        self.cached_visible_counts.insert(key, next);
        self.card_view_rev = self.card_view_rev.wrapping_add(1);
        self.size_cache = None;
        cx.notify();
    }

    fn copy_image_to_clipboard(&mut self, path: &Path, cx: &mut Context<Self>) {
        // 读取、统一转 PNG/CF_DIB，以及 Linux 外部剪贴板写入都在后台完成。
        let path = path.to_path_buf();
        let path_for_task = path.clone();
        let task = cx.background_spawn(async move {
            let bytes = std::fs::read(&path_for_task).map_err(|e| format!("读取图片失败: {e}"))?;
            let Some(format) = detect_image_format(&bytes) else {
                return Ok(ClipboardPrep::Unsupported);
            };
            let Some((png, dib)) = prepare_clipboard_image(&bytes, format) else {
                return Ok(ClipboardPrep::Unsupported);
            };
            #[cfg(all(unix, not(target_os = "macos")))]
            {
                if try_external_clipboard_png(&png) {
                    return Ok(ClipboardPrep::ExternalDone);
                }
                let wayland = std::env::var_os("WAYLAND_DISPLAY")
                    .map(|v| !v.is_empty())
                    .unwrap_or(false);
                let x11 = std::env::var_os("DISPLAY")
                    .map(|v| !v.is_empty())
                    .unwrap_or(false);
                if wayland && !x11 {
                    return Err(
                        "未找到 wl-copy（请安装 wl-clipboard）或 xclip，无法写入 Wayland 图片剪贴板"
                            .into(),
                    );
                }
            }
            Ok(ClipboardPrep::Image { png, dib })
        });
        cx.spawn(async move |this, cx| {
            let result = task.await;
            let _ = this.update(cx, |view, cx| {
                match result {
                    Ok(ClipboardPrep::ExternalDone) => {
                        view.state.status = "已复制图片到剪贴板".into();
                        view.state.error = None;
                    }
                    Ok(ClipboardPrep::Image { png, dib }) => {
                        #[cfg(target_os = "windows")]
                        let handled = copy_image_win32(&png, &dib);
                        #[cfg(not(target_os = "windows"))]
                        let handled = {
                            let _ = &dib;
                            false
                        };
                        if handled {
                            view.state.status = "已复制图片到剪贴板".into();
                            view.state.error = None;
                        } else {
                            // 退回 GPUI 剪贴板：传入已转码的标准 PNG，避免把 JPEG 字节标成 image/png。
                            let image = Image::from_bytes(ImageFormat::Png, png);
                            cx.write_to_clipboard(ClipboardItem::new_image(&image));
                            view.state.status = "已复制图片到剪贴板".into();
                            view.state.error = None;
                        }
                    }
                    Ok(ClipboardPrep::Unsupported) => {
                        view.state.error =
                            Some("无法识别或转换该图片格式，已改为复制文件路径".into());
                        cx.write_to_clipboard(ClipboardItem::new_string(
                            path.display().to_string(),
                        ));
                    }
                    Err(e) => {
                        view.state.error = Some(e);
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn reveal_path(&mut self, path: &Path, cx: &mut Context<Self>) {
        let display = path.display().to_string();
        let path_buf = path.to_path_buf();
        self.state.status = format!("正在文件管理器中定位: {display}");
        self.state.error = None;
        cx.notify();
        let task = cx.background_spawn(async move { reveal_in_file_manager(&path_buf) });
        cx.spawn(async move |this, cx| {
            let result = task.await;
            let _ = this.update(cx, |view, cx| {
                match result {
                    Ok(()) => {
                        view.state.status = format!("已在文件管理器中定位: {display}");
                        view.state.error = None;
                    }
                    Err(e) => {
                        view.state.error = Some(format!("打开文件管理器失败: {e}"));
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn open_path(&mut self, path: &Path, cx: &mut Context<Self>) {
        match open_with_default_app(path) {
            Ok(()) => {
                self.state.status = format!("已使用默认程序打开: {}", path.display());
                self.state.error = None;
            }
            Err(e) => {
                self.state.error = Some(format!("打开文件失败: {e}"));
            }
        }
        cx.notify();
    }

    fn play_audio(&mut self, path: &Path, key: String, cx: &mut Context<Self>) {
        // 新请求立即停掉旧播放，并使仍在解码的旧请求失效
        self.stop_voice_playback();
        self.voice_decode_seq = self.voice_decode_seq.wrapping_add(1);
        let decode_seq = self.voice_decode_seq;
        self.decoding_voice_key = Some(key.clone());
        let path_buf = path.to_path_buf();
        let task = cx.background_spawn(async move { decode_voice_to_wav(&path_buf) });
        cx.spawn(async move |this, cx| {
            let result = task.await;
            let _ = this.update(cx, |view, cx| {
                if view.voice_decode_seq != decode_seq {
                    // 已有更新的播放请求或已停止，丢弃过期解码结果
                    return;
                }
                view.decoding_voice_key = None;
                match result {
                    Ok(wav) => match view.start_wav_playback(&wav, key, cx) {
                        Ok(true) => {
                            view.state.status = "正在软件内播放语音…".into();
                            view.state.error = None;
                        }
                        Ok(false) => {
                            view.state.status =
                                format!("已用系统播放器打开语音: {}", wav.display());
                            view.state.error = None;
                        }
                        Err(e) => {
                            view.state.error = Some(format!("播放语音失败: {e}"));
                        }
                    },
                    Err(e) => {
                        view.state.error = Some(e);
                    }
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    fn stop_voice_playback(&mut self) {
        self.voice_play_seq = self.voice_play_seq.wrapping_add(1);
        self.voice_decode_seq = self.voice_decode_seq.wrapping_add(1);
        self.decoding_voice_key = None;
        if let Some(child) = self.voice_child.take() {
            if let Ok(mut child) = child.lock() {
                let _ = child.kill();
                let _ = child.wait();
            }
        }
        #[cfg(target_os = "windows")]
        stop_windows_wav();
        self.playing_voice_key = None;
    }

    #[cfg(unix)]
    fn register_child_voice(
        &mut self,
        child: std::process::Child,
        key: String,
        cx: &mut Context<Self>,
    ) {
        self.voice_play_seq = self.voice_play_seq.wrapping_add(1);
        let seq = self.voice_play_seq;
        let shared = Arc::new(Mutex::new(child));
        self.voice_child = Some(shared.clone());
        self.playing_voice_key = Some(key);
        let executor = cx.background_executor().clone();
        let task = cx.background_spawn(async move {
            loop {
                let finished = match shared.lock() {
                    Ok(mut child) => match child.try_wait() {
                        Ok(Some(_)) => true,
                        Ok(None) => false,
                        Err(_) => true,
                    },
                    Err(_) => true,
                };
                if finished {
                    break;
                }
                executor.timer(std::time::Duration::from_millis(80)).await;
            }
        });
        cx.spawn(async move |this, cx| {
            task.await;
            let _ = this.update(cx, |view, cx| {
                if view.voice_play_seq == seq {
                    view.voice_child = None;
                    view.playing_voice_key = None;
                    if view.state.status.starts_with("正在软件内播放语音") {
                        view.state.status = "语音播放完成".into();
                    }
                    cx.notify();
                }
            });
        })
        .detach();
    }

    #[cfg(target_os = "windows")]
    fn register_windows_voice(&mut self, key: String, duration_ms: u64, cx: &mut Context<Self>) {
        self.voice_play_seq = self.voice_play_seq.wrapping_add(1);
        let seq = self.voice_play_seq;
        self.playing_voice_key = Some(key);
        let delay = std::time::Duration::from_millis(
            duration_ms.clamp(200, 10 * 60 * 1000).saturating_add(100),
        );
        let executor = cx.background_executor().clone();
        let task = cx.background_spawn(async move {
            executor.timer(delay).await;
        });
        cx.spawn(async move |this, cx| {
            task.await;
            let _ = this.update(cx, |view, cx| {
                if view.voice_play_seq == seq {
                    view.playing_voice_key = None;
                    if view.state.status.starts_with("正在软件内播放语音") {
                        view.state.status = "语音播放完成".into();
                    }
                    cx.notify();
                }
            });
        })
        .detach();
    }

    fn start_wav_playback(
        &mut self,
        path: &Path,
        key: String,
        cx: &mut Context<Self>,
    ) -> std::io::Result<bool> {
        self.stop_voice_playback();
        #[cfg(target_os = "windows")]
        {
            if play_windows_wav(path) {
                let duration_ms = wav_duration_ms(path).unwrap_or(3000);
                self.register_windows_voice(key, duration_ms, cx);
                return Ok(true);
            }
            open_with_default_app(path)?;
            return Ok(false);
        }
        #[cfg(target_os = "macos")]
        {
            let child = std::process::Command::new("afplay")
                .arg(path)
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .spawn()?;
            self.register_child_voice(child, key, cx);
            return Ok(true);
        }
        #[cfg(all(unix, not(target_os = "macos")))]
        {
            use std::process::{Command, Stdio};
            let is_wav = path
                .extension()
                .and_then(|e| e.to_str())
                .map(|e| e.eq_ignore_ascii_case("wav"))
                .unwrap_or(false);
            let mut candidates: Vec<(&str, &[&str])> = Vec::new();
            if is_wav {
                candidates.extend([
                    ("paplay", &[][..]),
                    ("pw-play", &[][..]),
                    ("aplay", &["-q"][..]),
                ]);
            }
            candidates.extend([
                (
                    "ffplay",
                    &["-nodisp", "-autoexit", "-loglevel", "quiet"][..],
                ),
                (
                    "mpv",
                    &["--no-video", "--really-quiet", "--no-terminal"][..],
                ),
            ]);
            for (prog, args) in candidates {
                match Command::new(prog)
                    .args(args)
                    .arg(path)
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .spawn()
                {
                    Ok(child) => {
                        self.register_child_voice(child, key, cx);
                        return Ok(true);
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                    Err(e) => return Err(e),
                }
            }
            open_with_default_app(path)?;
            Ok(false)
        }
        #[cfg(not(any(windows, unix)))]
        {
            let _ = (key, cx);
            open_with_default_app(path)?;
            Ok(false)
        }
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
        let show_last_db = self
            .last_db_available
            .then(|| self.last_session.db.clone())
            .flatten()
            .filter(|p| self.current_db_path.as_ref() != Some(p));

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
            );
        if show_last_db.is_some() {
            row = row.child(
                Button::new("open-last-db")
                    .small()
                    .label("上次数据库")
                    .on_click(cx.listener(Self::on_open_last_session)),
            );
        }
        row = row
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
        let height = estimate_message_height(
            msg,
            show_media,
            day_change,
            &self.raw_card_views,
            &self.expanded_forward_nodes,
            &self.cached_visible_counts,
        );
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
            .pl(px(16.))
            // 右侧为常显滚动条预留宽度，避免遮盖右对齐内容并拦截点击
            .pr(px(16.) + Scrollbar::width())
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
                if is_duplicate_plain_text(&msg.segments, si) {
                    continue;
                }
                segs.push(Self::render_segment(
                    seg,
                    msg.msg_id,
                    si,
                    show_media,
                    &self.raw_card_views,
                    &self.expanded_forward_nodes,
                    &self.cached_visible_counts,
                    VoiceUiState {
                        playing: self.playing_voice_key.as_deref(),
                        decoding: self.decoding_voice_key.as_deref(),
                    },
                    cx,
                ));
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

    #[allow(clippy::too_many_arguments)]
    fn render_cached_message(
        msg: &CachedMessage,
        key: String,
        show_media: bool,
        raw_views: &HashSet<String>,
        expanded_nodes: &HashSet<String>,
        cache_limits: &HashMap<String, usize>,
        voice_state: VoiceUiState<'_>,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let expanded = expanded_nodes.contains(&key);
        let toggle_key = key.clone();
        let sender = cached_sender_label(msg);
        let preview = cached_preview_text(msg);
        let header_label = if msg.time > 0 {
            format!("{} · {}", sender, fmt_timestamp(msg.time))
        } else {
            sender
        };
        let mut card = div()
            .id(format!("fwd-node-{}", key))
            .w_full()
            .flex()
            .flex_col()
            .rounded_md()
            .border_1()
            .border_color(rgb(theme::BORDER))
            .bg(rgb(theme::CARD))
            .overflow_hidden();
        let header = div()
            .id(format!("fwd-node-head-{}", key))
            .w_full()
            .flex()
            .flex_row()
            .items_start()
            .gap_2()
            .px_2()
            .py_1()
            .cursor_pointer()
            .hover(|this| this.bg(rgb(theme::HOVER)))
            .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                this.toggle_forward_node(toggle_key.clone(), cx);
                cx.stop_propagation();
            }))
            .child(
                div()
                    .flex_none()
                    .text_xs()
                    .text_color(rgb(theme::ACCENT))
                    .child(if expanded { "▾" } else { "▸" }),
            )
            .child(
                div()
                    .flex_none()
                    .max_w(px(160.))
                    .truncate()
                    .text_xs()
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(rgb(theme::ACCENT))
                    .child(header_label),
            )
            .child(
                div()
                    .flex_1()
                    .min_w(px(0.))
                    .truncate()
                    .text_xs()
                    .text_color(rgb(theme::TEXT))
                    .child(preview),
            )
            .child(
                div()
                    .flex_none()
                    .text_xs()
                    .text_color(rgb(theme::SUBTLE))
                    .child(if expanded { "收起" } else { "展开" }),
            );
        card = card.child(header);
        if expanded {
            let child_id = cached_child_id(&key);
            let mut segs: Vec<AnyElement> = Vec::new();
            for (seg_idx, seg) in msg.segments.iter().enumerate() {
                segs.push(Self::render_segment(
                    seg,
                    child_id,
                    seg_idx,
                    show_media,
                    raw_views,
                    expanded_nodes,
                    cache_limits,
                    voice_state,
                    cx,
                ));
            }
            let mut detail = div()
                .w_full()
                .flex()
                .flex_col()
                .gap_1()
                .p_2()
                .border_t_1()
                .border_color(rgb(theme::BORDER));
            if segs.is_empty() {
                detail = detail.child(
                    div()
                        .text_xs()
                        .text_color(rgb(theme::MUTED))
                        .child("缓存中没有可显示的详细内容"),
                );
            } else {
                detail = detail.children(segs);
            }
            card = card.child(detail);
        }
        card.into_any_element()
    }

    #[allow(clippy::too_many_arguments)]
    fn render_segment(
        seg: &Segment,
        msg_id: i64,
        si: usize,
        show_media: bool,
        raw_views: &HashSet<String>,
        expanded_nodes: &HashSet<String>,
        cache_limits: &HashMap<String, usize>,
        voice_state: VoiceUiState<'_>,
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
            Segment::RichText { text } => {
                let raw_md = text.clone();
                div()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .w_full()
                    .child(
                        div().w_full().child(
                            TextView::markdown(format!("msg-md-{}-{}", msg_id, si), text.clone())
                                .selectable(true)
                                .w_full(),
                        ),
                    )
                    .child(
                        Button::new(format!("md-copy-{}-{}", msg_id, si))
                            .small()
                            .ghost()
                            .label("复制原始 Markdown")
                            .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                                this.copy_text(raw_md.clone(), cx);
                                cx.stop_propagation();
                            })),
                    )
                    .into_any_element()
            }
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
                    .child(image_placeholder_label(file_name, *width, *height, md5))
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
                            raw_views,
                            expanded_nodes,
                            cache_limits,
                            voice_state,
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
                raw_local_path,
                thumb_path,
            } => {
                let title = format!(
                    "[文件] {}",
                    if name.is_empty() {
                        "(未命名)"
                    } else {
                        name.as_str()
                    }
                );
                let meta = file_meta(*size, md5);
                let path_text = local_path.clone().or_else(|| raw_local_path.clone());
                let mut card = div()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .p_2()
                    .rounded_md()
                    .bg(rgb(theme::CARD))
                    .border_1()
                    .border_color(rgb(theme::BORDER));
                if show_media {
                    if let Some(thumb) = thumb_path.as_ref().map(PathBuf::from) {
                        let preview = thumb.clone();
                        card = card.child(
                            img(thumb)
                                .id(format!("file-thumb-{}-{}", msg_id, si))
                                .w(px(180.))
                                .h(px(120.))
                                .rounded_md()
                                .border_1()
                                .border_color(rgb(theme::BORDER))
                                .object_fit(ObjectFit::Contain)
                                .cursor_pointer()
                                .with_fallback(|| {
                                    div()
                                        .w(px(180.))
                                        .h(px(120.))
                                        .flex()
                                        .items_center()
                                        .justify_center()
                                        .rounded_md()
                                        .bg(rgb(theme::SURFACE))
                                        .text_xs()
                                        .text_color(rgb(theme::MUTED))
                                        .child("[缩略图加载失败]")
                                        .into_any_element()
                                })
                                .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                                    this.preview_image = Some(preview.clone());
                                    cx.stop_propagation();
                                    cx.notify();
                                })),
                        );
                    }
                }
                card = card
                    .child(div().text_sm().font_weight(FontWeight::MEDIUM).child(title))
                    .child(
                        div()
                            .text_xs()
                            .text_color(rgb(theme::MUTED))
                            .whitespace_normal()
                            .child(meta),
                    );
                if let Some(p) = path_text.as_ref() {
                    card = card.child(div().w_full().whitespace_normal().child(selectable_text(
                        format!("file-path-{}-{}", msg_id, si),
                        p.clone(),
                        theme::SUBTLE,
                        12.0,
                        17.0,
                    )));
                }
                if let Some(p) = path_text {
                    let reveal_path = PathBuf::from(&p);
                    let copy_path = p.clone();
                    let mut actions = div().flex().flex_row().flex_wrap().items_center().gap_1();
                    actions = actions.child(
                        Button::new(format!("file-reveal-{}-{}", msg_id, si))
                            .small()
                            .label("在文件夹中显示")
                            .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                                this.reveal_path(&reveal_path, cx);
                                cx.stop_propagation();
                            })),
                    );
                    actions = actions.child(
                        Button::new(format!("file-copy-{}-{}", msg_id, si))
                            .small()
                            .ghost()
                            .label("复制路径")
                            .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                                this.copy_text(copy_path.clone(), cx);
                                cx.stop_propagation();
                            })),
                    );
                    card = card.child(actions);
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
                let meta = md5_and_path(md5, local_path.as_deref());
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
                    let voice_key = format!("{}:{}", msg_id, si);
                    let is_playing = voice_state.playing == Some(voice_key.as_str());
                    let is_decoding = voice_state.decoding == Some(voice_key.as_str());
                    let voice_key_for_click = voice_key.clone();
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
                                    .label(if is_decoding {
                                        "加载中…"
                                    } else if is_playing {
                                        "停止"
                                    } else {
                                        "播放"
                                    })
                                    .disabled(is_decoding)
                                    .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                                        if this.playing_voice_key.as_deref()
                                            == Some(voice_key_for_click.as_str())
                                        {
                                            this.stop_voice_playback();
                                            this.state.status = "已停止语音播放".into();
                                            this.state.error = None;
                                            cx.notify();
                                        } else {
                                            this.play_audio(
                                                &play_path,
                                                voice_key_for_click.clone(),
                                                cx,
                                            );
                                        }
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
                thumb_path,
                raw_local_path,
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
                let path_text = local_path.clone().or_else(|| raw_local_path.clone());
                let video_path = path_text.as_ref().map(PathBuf::from);
                let meta = md5_and_path(md5, path_text.as_deref());
                let mut card = div()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .p_2()
                    .rounded_md()
                    .bg(rgb(theme::CARD))
                    .border_1()
                    .border_color(rgb(theme::BORDER));
                if show_media {
                    if let Some(thumb) = thumb_path.as_ref().map(PathBuf::from) {
                        let thumb_img = img(thumb)
                            .id(format!("video-thumb-{}-{}", msg_id, si))
                            .w(px(220.))
                            .h(px(140.))
                            .rounded_md()
                            .border_1()
                            .border_color(rgb(theme::BORDER))
                            .object_fit(ObjectFit::Contain);
                        if let Some(video) = video_path.clone() {
                            card = card.child(thumb_img.cursor_pointer().on_click(cx.listener(
                                move |this, _: &ClickEvent, _, cx| {
                                    this.open_path(&video, cx);
                                    cx.stop_propagation();
                                },
                            )));
                        } else {
                            card = card.child(thumb_img);
                        }
                    }
                }
                card = card
                    .child(div().text_sm().font_weight(FontWeight::MEDIUM).child(title))
                    .child(
                        div()
                            .text_xs()
                            .text_color(rgb(theme::MUTED))
                            .whitespace_normal()
                            .child(meta),
                    );
                if let Some(p) = path_text.as_ref() {
                    card = card.child(div().w_full().whitespace_normal().child(selectable_text(
                        format!("video-path-{}-{}", msg_id, si),
                        p.clone(),
                        theme::SUBTLE,
                        12.0,
                        17.0,
                    )));
                }
                if let Some(p) = path_text {
                    let path = video_path.unwrap_or_else(|| PathBuf::from(&p));
                    let open_path = path.clone();
                    let reveal_path = path.clone();
                    let copy_path = p.clone();
                    let mut actions = div().flex().flex_row().flex_wrap().items_center().gap_1();
                    actions = actions.child(
                        Button::new(format!("video-open-{}-{}", msg_id, si))
                            .small()
                            .label("打开视频")
                            .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                                this.open_path(&open_path, cx);
                                cx.stop_propagation();
                            })),
                    );
                    actions = actions.child(
                        Button::new(format!("video-reveal-{}-{}", msg_id, si))
                            .small()
                            .label("在文件夹中显示")
                            .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                                this.reveal_path(&reveal_path, cx);
                                cx.stop_propagation();
                            })),
                    );
                    actions = actions.child(
                        Button::new(format!("video-copy-{}-{}", msg_id, si))
                            .small()
                            .ghost()
                            .label("复制视频路径")
                            .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                                this.copy_text(copy_path.clone(), cx);
                                cx.stop_propagation();
                            })),
                    );
                    card = card.child(actions);
                }
                card.into_any_element()
            }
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
            Segment::Forward {
                json,
                cached,
                cache_truncated,
            } => {
                let raw_key = format!("{}:{}", msg_id, si);
                let show_raw = raw_views.contains(&raw_key);
                let key_for_toggle = raw_key.clone();
                let raw_for_copy = json.clone();
                let mut card = div()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .p_2()
                    .rounded_md()
                    .bg(rgb(theme::CARD))
                    .border_1()
                    .border_color(rgb(theme::BORDER))
                    .text_sm();
                if show_raw {
                    card = card
                        .child(
                            div()
                                .text_xs()
                                .text_color(rgb(theme::SUBTLE))
                                .child("卡片消息 · 原始 JSON"),
                        )
                        .child(div().w_full().whitespace_normal().child(selectable_text(
                            format!("forward-raw-{}-{}", msg_id, si),
                            pretty_detail_content(json),
                            theme::TEXT,
                            12.0,
                            17.0,
                        )));
                } else {
                    let parsed = parse_forward_card(json);
                    card = card.child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .gap_2()
                            .child(
                                div()
                                    .text_sm()
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .whitespace_normal()
                                    .child(parsed.title.clone()),
                            )
                            .child(
                                div()
                                    .flex_none()
                                    .text_xs()
                                    .text_color(rgb(theme::SUBTLE))
                                    .child("卡片消息"),
                            ),
                    );
                    if cached.is_empty() {
                        for (idx, (label, value)) in parsed.entries.iter().enumerate() {
                            let text = if label.is_empty() {
                                value.clone()
                            } else {
                                format!("{}：{}", label, value)
                            };
                            card = card.child(div().w_full().whitespace_normal().child(
                                selectable_text(
                                    format!("forward-row-{}-{}-{}", msg_id, si, idx),
                                    text,
                                    theme::TEXT,
                                    13.0,
                                    19.0,
                                ),
                            ));
                        }
                        if !parsed.footer.is_empty() {
                            card = card.child(
                                div()
                                    .text_xs()
                                    .text_color(rgb(theme::MUTED))
                                    .whitespace_normal()
                                    .child(parsed.footer.clone()),
                            );
                        }
                    } else {
                        let visible = cached_visible_count(cache_limits, &raw_key, cached.len());
                        let total = cached.len();
                        let remaining = total.saturating_sub(visible);
                        let mut nodes: Vec<AnyElement> = Vec::new();
                        for (idx, cmsg) in cached.iter().take(visible).enumerate() {
                            nodes.push(Self::render_cached_message(
                                cmsg,
                                cached_row_key(&raw_key, idx),
                                show_media,
                                raw_views,
                                expanded_nodes,
                                cache_limits,
                                voice_state,
                                cx,
                            ));
                        }
                        card = card.child(div().w_full().flex().flex_col().gap_1().children(nodes));
                        let summary = format!(
                            "共 {} 条缓存消息 · 已显示 {}/{} · 点击单条展开详情",
                            total, visible, total
                        );
                        if remaining > 0 {
                            let more_key = raw_key.clone();
                            card = card.child(
                                div()
                                    .flex()
                                    .flex_row()
                                    .flex_wrap()
                                    .items_center()
                                    .gap_2()
                                    .child(
                                        div()
                                            .text_xs()
                                            .text_color(rgb(theme::MUTED))
                                            .child(summary),
                                    )
                                    .child(
                                        Button::new(format!("forward-more-{}-{}", msg_id, si))
                                            .small()
                                            .label(format!("显示更多（剩余 {} 条）", remaining))
                                            .on_click(cx.listener(
                                                move |this, _: &ClickEvent, _, cx| {
                                                    this.show_more_cached(
                                                        more_key.clone(),
                                                        total,
                                                        cx,
                                                    );
                                                    cx.stop_propagation();
                                                },
                                            )),
                                    ),
                            );
                        } else {
                            card = card.child(
                                div().text_xs().text_color(rgb(theme::MUTED)).child(summary),
                            );
                        }
                    }
                    if *cache_truncated {
                        card = card.child(
                            div()
                                .text_xs()
                                .text_color(rgb(theme::MUTED))
                                .child("缓存记录过多，仅解析了部分内容"),
                        );
                    }
                }
                card = card.child(
                    div()
                        .flex()
                        .flex_row()
                        .flex_wrap()
                        .items_center()
                        .gap_1()
                        .child(
                            Button::new(format!("forward-toggle-{}-{}", msg_id, si))
                                .small()
                                .label(if show_raw {
                                    "对话视图"
                                } else {
                                    "原始 JSON"
                                })
                                .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                                    this.toggle_raw_card(key_for_toggle.clone(), cx);
                                    cx.stop_propagation();
                                })),
                        )
                        .child(
                            Button::new(format!("forward-copy-{}-{}", msg_id, si))
                                .small()
                                .ghost()
                                .label(if show_raw {
                                    "复制 JSON"
                                } else {
                                    "复制原文"
                                })
                                .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                                    this.copy_text(raw_for_copy.clone(), cx);
                                    cx.stop_propagation();
                                })),
                        ),
                );
                card.into_any_element()
            }
            Segment::Ark {
                xml,
                cached,
                cache_truncated,
                ..
            } => {
                let raw_key = format!("{}:{}", msg_id, si);
                let show_raw = raw_views.contains(&raw_key);
                let key_for_toggle = raw_key.clone();
                let raw_for_copy = xml.clone();
                let mut card = div()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .p_2()
                    .rounded_md()
                    .bg(rgb(theme::CARD))
                    .border_1()
                    .border_color(rgb(theme::BORDER))
                    .text_sm();
                if show_raw {
                    card = card
                        .child(
                            div()
                                .text_xs()
                                .text_color(rgb(theme::SUBTLE))
                                .child("卡片消息 · 原始 XML"),
                        )
                        .child(div().w_full().whitespace_normal().child(selectable_text(
                            format!("ark-raw-{}-{}", msg_id, si),
                            xml.clone(),
                            theme::TEXT,
                            12.0,
                            17.0,
                        )));
                } else {
                    let parsed = parse_ark_card(xml);
                    card = card.child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .gap_2()
                            .child(
                                div()
                                    .text_sm()
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .whitespace_normal()
                                    .child(parsed.title.clone()),
                            )
                            .child(
                                div()
                                    .flex_none()
                                    .text_xs()
                                    .text_color(rgb(theme::SUBTLE))
                                    .child(if parsed.is_chat_record {
                                        "聊天记录"
                                    } else {
                                        "卡片消息"
                                    }),
                            ),
                    );
                    if cached.is_empty() {
                        for (idx, (sender, content)) in parsed.entries.iter().enumerate() {
                            if parsed.is_chat_record && !sender.is_empty() {
                                card = card.child(
                                    div()
                                        .w_full()
                                        .flex()
                                        .flex_row()
                                        .items_start()
                                        .gap_2()
                                        .child(
                                            div()
                                                .w(px(92.))
                                                .flex_none()
                                                .truncate()
                                                .text_xs()
                                                .font_weight(FontWeight::MEDIUM)
                                                .text_color(rgb(theme::ACCENT))
                                                .child(sender.clone()),
                                        )
                                        .child(div().flex_1().min_w(px(0.)).child(
                                            selectable_text(
                                                format!("ark-chat-{}-{}-{}", msg_id, si, idx),
                                                content.clone(),
                                                theme::TEXT,
                                                13.0,
                                                19.0,
                                            ),
                                        )),
                                );
                            } else {
                                let text = if sender.is_empty() {
                                    content.clone()
                                } else {
                                    format!("{}: {}", sender, content)
                                };
                                card = card.child(div().w_full().whitespace_normal().child(
                                    selectable_text(
                                        format!("ark-row-{}-{}-{}", msg_id, si, idx),
                                        text,
                                        theme::TEXT,
                                        13.0,
                                        19.0,
                                    ),
                                ));
                            }
                        }
                        if !parsed.footer.is_empty() {
                            card = card.child(
                                div()
                                    .text_xs()
                                    .text_color(rgb(theme::MUTED))
                                    .whitespace_normal()
                                    .child(parsed.footer.clone()),
                            );
                        }
                    } else {
                        let visible = cached_visible_count(cache_limits, &raw_key, cached.len());
                        let total = cached.len();
                        let remaining = total.saturating_sub(visible);
                        let mut nodes: Vec<AnyElement> = Vec::new();
                        for (idx, cmsg) in cached.iter().take(visible).enumerate() {
                            nodes.push(Self::render_cached_message(
                                cmsg,
                                cached_row_key(&raw_key, idx),
                                show_media,
                                raw_views,
                                expanded_nodes,
                                cache_limits,
                                voice_state,
                                cx,
                            ));
                        }
                        card = card.child(div().w_full().flex().flex_col().gap_1().children(nodes));
                        let summary = format!(
                            "共 {} 条缓存消息 · 已显示 {}/{} · 点击单条展开详情",
                            total, visible, total
                        );
                        if remaining > 0 {
                            let more_key = raw_key.clone();
                            card = card.child(
                                div()
                                    .flex()
                                    .flex_row()
                                    .flex_wrap()
                                    .items_center()
                                    .gap_2()
                                    .child(
                                        div()
                                            .text_xs()
                                            .text_color(rgb(theme::MUTED))
                                            .child(summary),
                                    )
                                    .child(
                                        Button::new(format!("ark-more-{}-{}", msg_id, si))
                                            .small()
                                            .label(format!("显示更多（剩余 {} 条）", remaining))
                                            .on_click(cx.listener(
                                                move |this, _: &ClickEvent, _, cx| {
                                                    this.show_more_cached(
                                                        more_key.clone(),
                                                        total,
                                                        cx,
                                                    );
                                                    cx.stop_propagation();
                                                },
                                            )),
                                    ),
                            );
                        } else {
                            card = card.child(
                                div().text_xs().text_color(rgb(theme::MUTED)).child(summary),
                            );
                        }
                    }
                    if *cache_truncated {
                        card = card.child(
                            div()
                                .text_xs()
                                .text_color(rgb(theme::MUTED))
                                .child("缓存记录过多，仅解析了部分内容"),
                        );
                    }
                }
                card = card.child(
                    div()
                        .flex()
                        .flex_row()
                        .flex_wrap()
                        .items_center()
                        .gap_1()
                        .child(
                            Button::new(format!("ark-toggle-{}-{}", msg_id, si))
                                .small()
                                .label(if show_raw {
                                    "对话视图"
                                } else {
                                    "原始 XML"
                                })
                                .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                                    this.toggle_raw_card(key_for_toggle.clone(), cx);
                                    cx.stop_propagation();
                                })),
                        )
                        .child(
                            Button::new(format!("ark-copy-{}-{}", msg_id, si))
                                .small()
                                .ghost()
                                .label(if show_raw {
                                    "复制 XML"
                                } else {
                                    "复制原文"
                                })
                                .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                                    this.copy_text(raw_for_copy.clone(), cx);
                                    cx.stop_propagation();
                                })),
                        ),
                );
                card.into_any_element()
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

    fn render_main(&mut self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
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
            card_view_rev: self.card_view_rev,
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
                    let h = estimate_message_height(
                        msg,
                        show_media,
                        day_change,
                        &self.raw_card_views,
                        &self.expanded_forward_nodes,
                        &self.cached_visible_counts,
                    );
                    sizes.push(size(px(0.), h));
                }
                let sizes = Rc::new(sizes);
                self.size_cache = Some((key, sizes.clone()));
                sizes
            }
        };
        if let Some((anchor, missing_to_top)) = self.pending_scroll_anchor.take() {
            let anchor_seq = self.scroll_anchor_seq;
            // 先立即定位；gpui 会在下一帧渲染前执行 next_frame 回调，再应用一次以覆盖
            // 可能仍挂起的 deferred_scroll_to_bottom/item。
            self.apply_message_scroll_anchor(anchor, missing_to_top);
            cx.on_next_frame(window, move |view, _window, cx| {
                if view.scroll_anchor_seq != anchor_seq {
                    return;
                }
                view.apply_message_scroll_anchor(anchor, missing_to_top);
                cx.notify();
            });
        }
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
        let scrollbar = Scrollbar::vertical(&scroll)
            .viewport_from_layout()
            .mode(ScrollbarMode::Always)
            .max_fps(60);
        main = main.child(
            div().relative().flex_1().min_h(px(0.)).child(list).child(
                div()
                    .absolute()
                    .top_0()
                    .right_0()
                    .bottom_0()
                    .w(Scrollbar::width())
                    .child(scrollbar),
            ),
        );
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
            .when_some(
                self.last_db_available
                    .then(|| self.last_session.db.clone())
                    .flatten(),
                |this, db| {
                    let name = db
                        .file_name()
                        .map(|s| s.to_string_lossy().to_string())
                        .unwrap_or_else(|| db.display().to_string());
                    let media_note = self
                        .last_session
                        .nt_data
                        .as_ref()
                        .filter(|_| self.last_media_available)
                        .and_then(|p| p.file_name().map(|s| s.to_string_lossy().to_string()))
                        .map(|s| format!("（媒体目录：{}）", s))
                        .unwrap_or_default();
                    this.child(
                        Button::new("welcome-last")
                            .label(format!("加载上次数据库：{}{}", name, media_note))
                            .on_click(cx.listener(Self::on_open_last_session)),
                    )
                },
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
            .occlude()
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
                    .id("preview-image")
                    .max_w(px(920.))
                    .max_h(px(620.))
                    .rounded_md()
                    .object_fit(ObjectFit::Contain)
                    .on_click(cx.listener(|_, _: &ClickEvent, _, cx| {
                        cx.stop_propagation();
                    })),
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
            .occlude()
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

impl Drop for ViewerApp {
    fn drop(&mut self) {
        self.stop_voice_playback();
    }
}

impl Render for ViewerApp {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let mut root = div()
            .relative()
            .size_full()
            .flex()
            .flex_col()
            .bg(rgb(theme::BG))
            .text_color(rgb(theme::TEXT))
            .font_family(ui_font());

        root = root.on_drop::<ExternalPaths>(cx.listener(Self::on_dropped_paths));
        root = root.child(self.render_top_bar(window, cx));
        root = root.child(
            div()
                .flex_1()
                .min_h(px(0.))
                .flex()
                .flex_row()
                .overflow_hidden()
                .child(self.render_sidebar(cx))
                .child(self.render_main(window, cx)),
        );

        if let Some(path) = self.preview_image.clone() {
            root = root.child(self.render_preview(&path, cx));
        }
        if self.show_key_dialog {
            let dialog = self.render_key_dialog(cx);
            root = root.child(
                div()
                    .id("key-overlay")
                    .absolute()
                    .top(px(0.))
                    .left(px(0.))
                    .w_full()
                    .h_full()
                    .occlude()
                    .bg(rgb(0x000000).opacity(0.5))
                    .flex()
                    .items_center()
                    .justify_center()
                    .child(dialog),
            );
        }
        if self.show_hot_wal_dialog {
            root = root.child(self.render_hot_wal_dialog(cx));
        }

        root
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use qq_core::model::SessionId;

    fn cached_text_msg(id: i64) -> CachedMessage {
        CachedMessage {
            msg_id: id,
            seq: id,
            sender_name: "Alice".into(),
            segments: vec![Segment::Text {
                text: "hello".into(),
                at_qq: None,
                at_uid: None,
            }],
            ..Default::default()
        }
    }

    fn message_with_segments(segments: Vec<Segment>) -> Message {
        Message {
            msg_id: 1,
            seq: 1,
            session: SessionId {
                table: "c2c_msg_table".into(),
                chat_id: 10,
                peer_uid: "u_alice".into(),
                peer_qq: 1001,
            },
            time: 1000,
            date_bucket: 0,
            sender_uid: "u_me".into(),
            sender_qq: 1,
            sender_name: "Me".into(),
            sender_card: String::new(),
            is_self: true,
            outer_type: 0,
            chat_type: 1,
            segments,
        }
    }

    #[test]
    fn reply_inner_forward_cache_height_is_not_tiny() {
        let raw = HashSet::new();
        let expanded = HashSet::new();
        let limits = HashMap::new();
        let cached: Vec<CachedMessage> = (0..10).map(cached_text_msg).collect();
        let ark = Segment::Ark {
            xml: String::new(),
            name: String::new(),
            cached,
            cache_truncated: false,
        };
        let reply = Segment::Reply {
            target_msg_id: 2,
            target_seq: 2,
            target_time: 1000,
            summary: String::new(),
            sender_name: "Alice".into(),
            inner: vec![ark],
        };
        let seg_h =
            estimate_cached_segment_height(&reply, 1, 0, false, &raw, &expanded, &limits, 0);
        // 10 条缓存消息至少 10*32px，旧实现只有 44px
        assert!(seg_h > 300.0, "reply inner card height too small: {seg_h}");
        let msg = message_with_segments(vec![reply]);
        let total = estimate_message_height(&msg, false, false, &raw, &expanded, &limits);
        assert!(total > px(300.0));
    }

    #[test]
    fn scroll_anchor_tracks_message_and_falls_back_to_requested_edge() {
        let anchor = MessageScrollAnchor {
            msg_id: 20,
            intra: 5.0,
        };
        let ids = [10, 20, 30];
        let heights = [10.0, 20.0, 30.0];
        assert_eq!(
            message_scroll_anchor_offset(anchor, &ids, &heights, true),
            Some(15.0)
        );
        let missing = MessageScrollAnchor {
            msg_id: 99,
            intra: 5.0,
        };
        assert_eq!(
            message_scroll_anchor_offset(missing, &ids, &heights, true),
            Some(0.0)
        );
        assert_eq!(
            message_scroll_anchor_offset(missing, &ids, &heights, false),
            Some(30.0)
        );
        assert_eq!(message_scroll_anchor_offset(missing, &[], &[], true), None);
    }

    #[test]
    fn auto_key_passes_non_key_errors_to_real_open_flow() {
        let saved = Passphrase::from_input("00112233445566778899aabbccddeeff").unwrap();
        let (key, err) = choose_auto_key(Ok(Some(saved.clone())), None, |_| {
            Err(CoreError::DatabaseCorrupt("damaged page".into()))
        });
        assert!(err.is_none());
        assert_eq!(key.unwrap().as_slice(), saved.as_slice());
    }

    #[test]
    fn auto_key_skips_stale_candidate_and_uses_saved_key() {
        let saved = Passphrase::from_input("00112233445566778899aabbccddeeff").unwrap();
        let (key, err) = choose_auto_key(
            Ok(Some(saved.clone())),
            Some("ffffffffffffffffffffffffffffffff".into()),
            |candidate| {
                if candidate.as_slice() == saved.as_slice() {
                    Ok(())
                } else {
                    Err(CoreError::WrongKey("bad key".into()))
                }
            },
        );
        assert!(err.is_none());
        assert_eq!(key.unwrap().as_slice(), saved.as_slice());
    }

    #[test]
    fn auto_key_falls_back_to_ntqq_key_when_saved_key_is_stale() {
        let stale = Passphrase::from_input("00112233445566778899aabbccddeeff").unwrap();
        let good_text = "ffffffffffffffffffffffffffffffff";
        let good = Passphrase::from_input(good_text).unwrap();
        let (key, err) = choose_auto_key(Ok(Some(stale)), Some(good_text.into()), |candidate| {
            if candidate.as_slice() == good.as_slice() {
                Ok(())
            } else {
                Err(CoreError::WrongKey("bad key".into()))
            }
        });
        assert!(err.is_none());
        assert_eq!(key.unwrap().as_slice(), good.as_slice());
    }

    #[test]
    fn auto_key_reports_error_when_no_candidate_works() {
        let (key, err) = choose_auto_key(
            Ok(Some(
                Passphrase::from_input("00112233445566778899aabbccddeeff").unwrap(),
            )),
            None,
            |_| Err(CoreError::WrongKey("bad key".into())),
        );
        assert!(key.is_none());
        assert!(err.unwrap().contains("bad key"));
    }

    #[test]
    fn cached_rows_are_compact_and_paginated() {
        let raw = HashSet::new();
        let expanded = HashSet::new();
        let cached: Vec<CachedMessage> = (0..120).map(cached_text_msg).collect();
        let limits = HashMap::new();
        // 默认只渲染 50 条，每行 28px 头部 + 4px 间距
        assert_eq!(
            estimate_cached_messages_height(&cached, "k", false, &raw, &expanded, &limits, 0),
            50.0 * 32.0
        );
        let mut limits = HashMap::new();
        limits.insert("k".to_string(), CACHED_PAGE_SIZE * 2);
        assert_eq!(
            estimate_cached_messages_height(&cached, "k", false, &raw, &expanded, &limits, 0),
            100.0 * 32.0
        );
    }
}
