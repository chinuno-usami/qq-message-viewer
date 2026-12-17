//! `nt_data` 媒体索引与附件定位（只读，不联网）。
//! 文件附件匹配优先级：精确原始路径 → 唯一文件名 → MD5；
//! 媒体资源按缓存目录优先级（Ori/普通 > Pic 等缓存 > Thumb/Temp），名称统一小写归一。

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use crate::model::{Message, Segment};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Priority {
    Ori = 0,
    Other = 1,
    Thumb = 2,
    Temp = 3,
}

/// 媒体类别：同一 md5 可能同时存在图片（如视频缩略图）与视频文件，按类别分开索引。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum MediaKind {
    Image,
    Video,
    Voice,
    Other,
}

const ALL_KINDS: [MediaKind; 4] = [
    MediaKind::Other,
    MediaKind::Image,
    MediaKind::Video,
    MediaKind::Voice,
];

fn media_kind(lower_name: &str) -> MediaKind {
    let ext = Path::new(lower_name)
        .extension()
        .and_then(|s| s.to_str())
        .unwrap_or("");
    match ext {
        "jpg" | "jpeg" | "png" | "gif" | "bmp" | "webp" | "heic" | "tif" | "tiff" | "ico" => {
            MediaKind::Image
        }
        "mp4" | "mov" | "avi" | "mkv" | "wmv" | "flv" | "webm" | "m4v" | "3gp" => MediaKind::Video,
        "amr" | "silk" | "slk" | "mp3" | "wav" | "ogg" | "m4a" | "aac" | "opus" => MediaKind::Voice,
        _ => MediaKind::Other,
    }
}

/// 只对 root 之后的相对路径（小写、'/' 分隔）判断优先级，
/// 避免 root 本身位于 %TEMP% 等含 "temp"/"thumb" 的目录时全部被降级。
fn path_priority(root: Option<&Path>, path: &Path) -> Priority {
    let rel = root.and_then(|r| path.strip_prefix(r).ok()).unwrap_or(path);
    let s = format!(
        "/{}",
        rel.to_string_lossy().to_lowercase().replace('\\', "/")
    );
    if s.contains("/orient") {
        return Priority::Temp;
    }
    if s.contains("/ori/") || s.ends_with("/ori") {
        return Priority::Ori;
    }
    if s.contains("thumb") || s.contains("temp") {
        return Priority::Thumb;
    }
    Priority::Other
}

#[derive(Debug, Clone, Default)]
pub struct MediaIndex {
    root: Option<PathBuf>,
    /// root 的规范化路径（用于包含性校验，防止消息内路径逃逸到 nt_data 之外）。
    canonical_root: Option<PathBuf>,
    /// 小写文件名 (含扩展名) → 最佳路径
    by_name: HashMap<String, (Priority, PathBuf)>,
    /// (媒体类别, 小写 stem (去扩展名，及 '_' 前缀 md5)) → 最佳路径
    by_stem: HashMap<(MediaKind, String), (Priority, PathBuf)>,
    /// 小写 stem → 最佳 GIF 路径；图片消息优先选真实 GIF，避免命中同 stem 的静态预览图
    gif_by_stem: HashMap<String, (Priority, PathBuf)>,
    /// 文件消息可用的附件路径（优先原目录，Pic/Ori 等仅作兜底）
    file_by_name: HashMap<String, (Priority, PathBuf)>,
    file_by_stem: HashMap<(MediaKind, String), (Priority, PathBuf)>,
    /// 文件索引中出现多个不同路径的同名文件，按文件名匹配时必须放弃
    file_name_conflicts: HashSet<String>,
}

/// 去掉 QQ 路径里的 `::NTOSFull::` 前缀（用于真实文件系统路径）。
///
/// 不 trim 首尾空白：真实文件名可能合法地包含空格。
pub fn clean_qq_path(raw: &str) -> String {
    raw.strip_prefix("::NTOSFull::").unwrap_or(raw).to_string()
}

/// 清理消息内容里携带的不可信路径：去 `::NTOSFull::` 前缀并去掉首尾空白。
///
/// 与真实路径清理分开，避免对真实文件名错误 trim。
pub fn clean_message_path(raw: &str) -> String {
    let trimmed_start = raw.trim_start();
    clean_qq_path(trimmed_start).trim().to_string()
}

/// 返回去掉 root 前缀（以及 root 位于 nt_data 父目录时多出的 `nt_data` 顶层）后的相对路径。
fn relative_under_nt_data(root: Option<&Path>, path: &Path) -> String {
    let rel = root
        .and_then(|r| path.strip_prefix(r).ok())
        .unwrap_or(path)
        .to_string_lossy()
        .replace('\\', "/")
        .to_lowercase();
    let parts: Vec<&str> = rel.split('/').filter(|p| !p.is_empty()).collect();
    let start = parts
        .iter()
        .rposition(|p| *p == "nt_data")
        .map(|i| i + 1)
        .unwrap_or(0);
    parts[start..].join("/")
}

/// 文件消息附件索引优先级：Thumb/Temp 不收录；普通目录（如 FileRecv）优先于
/// Pic/Video 等媒体缓存目录，避免只下载了缩略图时抢走原文件的位置。
fn file_attachment_priority(root: Option<&Path>, path: &Path) -> Option<Priority> {
    match path_priority(root, path) {
        Priority::Thumb | Priority::Temp => return None,
        Priority::Ori | Priority::Other => {}
    }
    let rel = relative_under_nt_data(root, path);
    let first = rel.split('/').next().unwrap_or("");
    if matches!(first, "thumb" | "temp") {
        return None;
    }
    // 复用 Priority 的数值排序：数值越小越优先，因此缓存目录映射为 Other，普通目录映射为 Ori。
    let cache_dir = matches!(first, "pic" | "video" | "ptt" | "emoji" | "offpic");
    Some(if cache_dir {
        Priority::Other
    } else {
        Priority::Ori
    })
}

impl MediaIndex {
    /// 递归扫描 nt_data 目录建立索引；目录不存在则返回空索引。
    pub fn build(root: &Path) -> Self {
        let mut idx = Self {
            root: Some(root.to_path_buf()),
            canonical_root: root.canonicalize().ok(),
            ..Default::default()
        };
        if root.is_dir() {
            idx.walk(root, 0);
        }
        idx
    }

    fn walk(&mut self, dir: &Path, depth: usize) {
        if depth > 8 {
            return;
        }
        let Ok(rd) = std::fs::read_dir(dir) else {
            return;
        };
        for entry in rd.flatten() {
            let path = entry.path();
            let Ok(meta) = entry.metadata() else {
                continue;
            };
            if meta.is_dir() {
                self.walk(&path, depth + 1);
            } else if meta.is_file() {
                self.insert_path(path);
            }
        }
    }

    fn insert_path(&mut self, path: PathBuf) {
        let prio = path_priority(self.root.as_deref(), &path);
        let Some(name) = path.file_name().and_then(|s| s.to_str()) else {
            return;
        };
        let lower_name = name.to_lowercase();
        let kind = media_kind(&lower_name);
        insert_best(&mut self.by_name, lower_name.clone(), prio, &path);
        let file_prio = file_attachment_priority(self.root.as_deref(), &path);
        if let Some(file_prio) = file_prio {
            if self
                .file_by_name
                .get(&lower_name)
                .is_some_and(|(_, existing)| existing != &path)
            {
                self.file_name_conflicts.insert(lower_name.clone());
            }
            insert_best(&mut self.file_by_name, lower_name.clone(), file_prio, &path);
        }
        if let Some(stem) = Path::new(&lower_name).file_stem().and_then(|s| s.to_str()) {
            insert_best(&mut self.by_stem, (kind, stem.to_string()), prio, &path);
            let gif_allowed =
                lower_name.ends_with(".gif") && (prio as u8) < (Priority::Thumb as u8);
            if gif_allowed {
                insert_best(&mut self.gif_by_stem, stem.to_string(), prio, &path);
            }
            if let Some(file_prio) = file_prio {
                insert_best(
                    &mut self.file_by_stem,
                    (kind, stem.to_string()),
                    file_prio,
                    &path,
                );
            }
            // 商城表情 md5_thu.png → 也登记 md5
            if let Some((head, _)) = stem.split_once('_') {
                if head.len() == 32 && head.chars().all(|c| c.is_ascii_hexdigit()) {
                    insert_best(&mut self.by_stem, (kind, head.to_string()), prio, &path);
                    if gif_allowed {
                        insert_best(&mut self.gif_by_stem, head.to_string(), prio, &path);
                    }
                    if let Some(file_prio) = file_prio {
                        insert_best(
                            &mut self.file_by_stem,
                            (kind, head.to_string()),
                            file_prio,
                            &path,
                        );
                    }
                }
            }
        }
    }

    pub fn root(&self) -> Option<&Path> {
        self.root.as_deref()
    }
    pub fn is_empty(&self) -> bool {
        self.by_name.is_empty()
    }

    /// 把消息里的 Windows 路径映射到当前 nt_data 根目录。
    ///
    /// 安全：`raw` 来自消息内容（不可信）。只返回规范化后位于 nt_data 根目录内的文件；
    /// 未配置根目录时不解析任何原始路径，避免导出时嵌入任意本地文件。
    pub fn resolve_raw_path(&self, raw: &str) -> Option<PathBuf> {
        self.resolve_raw_path_with_name_fallback(raw, true)
    }

    fn resolve_raw_path_with_name_fallback(
        &self,
        raw: &str,
        allow_name_fallback: bool,
    ) -> Option<PathBuf> {
        let cleaned = clean_message_path(raw);
        if cleaned.is_empty() {
            return None;
        }
        let root = self.root.as_ref()?;
        let cleaned = cleaned.as_str();
        // 本机直接可用的绝对路径（同机查看）：必须落在 nt_data 根目录内
        if let Some(p) = self.contained_file(Path::new(cleaned)) {
            return Some(p);
        }
        let normalized = cleaned.replace('\\', "/");
        // ASCII 小写保持字节长度不变，偏移可安全用于切片 normalized
        let lower = normalized.to_ascii_lowercase();
        let filename = normalized.rsplit('/').next().unwrap_or(&normalized);
        // 直接尝试 nt_data 之后的相对路径
        if let Some(pos) = lower.find("nt_data/") {
            let rel = &normalized[pos + "nt_data/".len()..];
            if let Some(rel) = sanitize_relative(rel) {
                if let Some(p) = self.contained_file(&root.join(rel)) {
                    return Some(p);
                }
            }
        }
        if allow_name_fallback {
            if let Some(p) = self.by_name.get(&filename.to_lowercase()) {
                let candidate = p.1.clone();
                if candidate.starts_with(root) {
                    return Some(candidate);
                }
            }
        }
        None
    }

    /// 若 `p` 是位于 nt_data 根目录内的普通文件，返回原始路径。
    fn contained_file(&self, p: &Path) -> Option<PathBuf> {
        let croot = self.canonical_root.as_ref()?;
        let canon = p.canonicalize().ok()?;
        if canon.starts_with(croot) && canon.is_file() {
            Some(p.to_path_buf())
        } else {
            None
        }
    }

    /// 按 md5 查找任意类别（文件段使用），多类别命中时取优先级最高者。
    pub fn find_by_md5(&self, md5: &str) -> Option<PathBuf> {
        self.find_by_md5_in(md5, &ALL_KINDS)
    }

    /// 按 md5 在给定类别中查找；类别按顺序尝试（首个命中即返回）。
    fn find_by_md5_kinds(&self, md5: &str, kinds: &[MediaKind]) -> Option<PathBuf> {
        for kind in kinds {
            if let Some(p) = self.find_by_md5_in(md5, std::slice::from_ref(kind)) {
                return Some(p);
            }
        }
        None
    }

    fn find_by_md5_in(&self, md5: &str, kinds: &[MediaKind]) -> Option<PathBuf> {
        let k = md5.trim().to_lowercase();
        if k.is_empty() {
            return None;
        }
        let best = kinds
            .iter()
            .filter_map(|kind| self.by_stem.get(&(*kind, k.clone())))
            .min_by_key(|(prio, _)| *prio as u8);
        if let Some((_, p)) = best {
            return Some(p.clone());
        }
        // 无扩展名文件（by_name 键即 md5）归为 Other
        if !kinds.contains(&MediaKind::Other) {
            return None;
        }
        if let Some((_, p)) = self.by_name.get(&k) {
            return Some(p.clone());
        }
        None
    }

    pub fn find_by_name(&self, name: &str) -> Option<PathBuf> {
        let k = name.trim().to_lowercase();
        if k.is_empty() {
            return None;
        }
        if let Some((_, p)) = self.by_name.get(&k) {
            return Some(p.clone());
        }
        // 可能是完整路径
        let base = k.rsplit('/').next().unwrap_or(&k).to_string();
        if let Some((_, p)) = self.by_name.get(&base) {
            return Some(p.clone());
        }
        None
    }

    pub fn resolve_image(&self, raw: Option<&str>, md5: &str, file_name: &str) -> Option<PathBuf> {
        let raw_path = raw.and_then(|r| self.resolve_raw_path(r));
        if raw_path.as_deref().is_some_and(|p| {
            p.extension()
                .and_then(|s| s.to_str())
                .is_some_and(|e| e.eq_ignore_ascii_case("gif"))
        }) {
            return raw_path;
        }
        // QQ 常为 GIF 同时缓存 `<md5>.gif` 原图和 `<md5>.jpg/.png` 静态预览，
        // 且预览图可能位于更高优先级目录（如 Pic/Ori），需要优先选中 GIF 才有动画。
        if let Some(gif) = self.find_gif_by_stem(md5) {
            return Some(gif);
        }
        raw_path
            .or_else(|| self.find_by_md5_kinds(md5, &[MediaKind::Image, MediaKind::Other]))
            .or_else(|| self.find_by_name(file_name))
    }

    fn find_gif_by_stem(&self, md5: &str) -> Option<PathBuf> {
        let k = md5.trim().to_lowercase();
        if k.is_empty() {
            return None;
        }
        self.gif_by_stem.get(&k).map(|(_, p)| p.clone())
    }

    pub fn resolve_file(&self, raw: Option<&str>, md5: &str, name: &str) -> Option<PathBuf> {
        // 原始路径只接受真实存在的精确路径，不走全局同名兜底（否则可能落到缩略图）
        raw.and_then(|r| self.resolve_raw_path_with_name_fallback(r, false))
            .or_else(|| self.find_file_by_name(name))
            .or_else(|| self.find_file_by_md5(md5, name))
    }

    /// 文件消息缩略图：QQ 通常以原文件 MD5 命名图片预览缓存（如 Pic/.../Ori/<md5>.jpg）。
    pub fn resolve_file_thumbnail(&self, md5: &str) -> Option<PathBuf> {
        self.find_by_md5_in(md5, &[MediaKind::Image])
    }

    fn find_file_by_name(&self, name: &str) -> Option<PathBuf> {
        let k = name.trim().to_lowercase();
        if k.is_empty() {
            return None;
        }
        if !self.file_name_conflicts.contains(&k) {
            if let Some((_, p)) = self.file_by_name.get(&k) {
                return Some(p.clone());
            }
        }
        let base = k.rsplit('/').next().unwrap_or(&k);
        if base.is_empty() || self.file_name_conflicts.contains(base) {
            return None;
        }
        self.file_by_name.get(base).map(|(_, p)| p.clone())
    }

    fn find_file_by_md5(&self, md5: &str, name: &str) -> Option<PathBuf> {
        let k = md5.trim().to_lowercase();
        if k.is_empty() {
            return None;
        }
        let lower_name = name.trim().to_lowercase();
        let expected = if lower_name.is_empty() {
            MediaKind::Other
        } else {
            media_kind(&lower_name)
        };
        if lower_name.is_empty() {
            let best = ALL_KINDS
                .iter()
                .filter_map(|kind| self.file_by_stem.get(&(*kind, k.clone())))
                .min_by_key(|(prio, _)| *prio as u8);
            if let Some((_, p)) = best {
                return Some(p.clone());
            }
        } else {
            // 文件内容 MD5 相同但缓存里可能同时存在同 MD5 的缩略图（图片类别）。
            // 只有类别与消息文件名扩展名一致时才接受，避免 report.pdf 命中 md5.jpg。
            if let Some((_, p)) = self.file_by_stem.get(&(expected, k.clone())) {
                return Some(p.clone());
            }
        }
        // 无扩展名且以 MD5 命名的文件：by_name 键即 md5。
        // 仅在没有明确媒体扩展名（Other）时兜底，避免 photo.jpg 命中无扩展名文件表。
        if expected == MediaKind::Other && !self.file_name_conflicts.contains(&k) {
            if let Some((_, p)) = self.file_by_name.get(&k) {
                return Some(p.clone());
            }
        }
        None
    }
}

/// 校验并规范化来自消息的相对路径：拒绝绝对路径、盘符、`..` 等逃逸成分。
fn sanitize_relative(rel: &str) -> Option<PathBuf> {
    let mut out = PathBuf::new();
    for part in rel.split('/') {
        match part {
            "" | "." => continue,
            ".." => return None,
            p if p.contains(':') => return None, // 盘符 / ADS
            p => out.push(p),
        }
    }
    if out.as_os_str().is_empty() {
        None
    } else {
        Some(out)
    }
}

fn insert_best<K: std::hash::Hash + Eq>(
    map: &mut HashMap<K, (Priority, PathBuf)>,
    key: K,
    prio: Priority,
    path: &Path,
) {
    match map.get(&key) {
        Some((old, _)) if (*old as u8) <= (prio as u8) => {}
        _ => {
            map.insert(key, (prio, path.to_path_buf()));
        }
    }
}

/// 用媒体索引填充消息段中的 `local_path`（递归处理引用内嵌段）。
pub fn apply_media_index(msg: &mut Message, idx: &MediaIndex) {
    for seg in msg.segments.iter_mut() {
        apply_segment(seg, idx);
    }
}

fn apply_segment(seg: &mut Segment, idx: &MediaIndex) {
    match seg {
        Segment::Image {
            md5,
            file_name,
            local_path,
            raw_local_path,
            ..
        } => {
            if let Some(p) = idx.resolve_image(raw_local_path.as_deref(), md5, file_name) {
                *local_path = Some(p.to_string_lossy().to_string());
            }
        }
        Segment::File {
            name,
            md5,
            local_path,
            raw_local_path,
            thumb_path,
            ..
        } => {
            if let Some(p) = idx.resolve_file(raw_local_path.as_deref(), md5, name) {
                *local_path = Some(p.to_string_lossy().to_string());
            }
            if let Some(p) = idx.resolve_file_thumbnail(md5) {
                *thumb_path = Some(p.to_string_lossy().to_string());
            }
        }
        Segment::Voice {
            md5,
            file_name,
            local_path,
            ..
        } => {
            if let Some(p) = idx
                .find_by_md5_kinds(md5, &[MediaKind::Voice, MediaKind::Other])
                .or_else(|| idx.find_by_name(file_name))
            {
                *local_path = Some(p.to_string_lossy().to_string());
            }
        }
        Segment::Video {
            md5,
            thumb_md5,
            file_name,
            local_path,
            thumb_path,
            raw_local_path,
            ..
        } => {
            if let Some(p) = idx
                .resolve_raw_path(raw_local_path.as_deref().unwrap_or(""))
                .or_else(|| idx.find_by_md5_kinds(md5, &[MediaKind::Video, MediaKind::Other]))
                .or_else(|| idx.find_by_name(file_name))
            {
                *local_path = Some(p.to_string_lossy().to_string());
            }
            let thumb = idx
                .find_by_md5_kinds(thumb_md5, &[MediaKind::Image])
                .or_else(|| idx.find_by_md5_kinds(md5, &[MediaKind::Image]));
            if let Some(p) = thumb {
                *thumb_path = Some(p.to_string_lossy().to_string());
            }
        }
        Segment::Reply { inner, .. } => {
            for s in inner.iter_mut() {
                apply_segment(s, idx);
            }
        }
        Segment::Ark { cached, .. } | Segment::Forward { cached, .. } => {
            for msg in cached.iter_mut() {
                for s in msg.segments.iter_mut() {
                    apply_segment(s, idx);
                }
            }
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clean_qq_path_preserves_real_path_whitespace() {
        assert_eq!(
            clean_qq_path("::NTOSFull::C:\\a b\\file "),
            "C:\\a b\\file "
        );
        assert_eq!(clean_qq_path(" /tmp/a "), " /tmp/a ");
    }

    #[test]
    fn clean_message_path_trims_untrusted_whitespace() {
        assert_eq!(
            clean_message_path("::NTOSFull:: C:\\a b\\file "),
            "C:\\a b\\file"
        );
        assert_eq!(clean_message_path(" /tmp/a "), "/tmp/a");
        assert_eq!(clean_message_path("  ::NTOSFull::C:\\x  "), "C:\\x");
    }

    #[test]
    fn resolves_case_insensitive_md5_and_name() {
        let dir = std::env::temp_dir().join(format!("qq-media-test-{}", std::process::id()));
        let sub = dir.join("Pic/2026-12/Ori");
        let _ = std::fs::create_dir_all(&sub);
        let file = sub.join("ABCDEF.jpg");
        let _ = std::fs::write(&file, b"x");
        let idx = MediaIndex::build(&dir);
        assert_eq!(idx.find_by_md5("abcdef"), Some(file.clone()));
        assert_eq!(idx.find_by_name("abcdef.JPG"), Some(file.clone()));
        let raw = r"::NTOSFull::C:\Users\x\nt_qq\nt_data\Pic\2026-12\Ori\abcdef.jpg";
        let resolved = idx.resolve_raw_path(raw).expect("raw path should resolve");
        // Windows 大小写不敏感且允许混合分隔符，直接比较规范化后的路径。
        assert_eq!(resolved.canonicalize().ok(), file.canonicalize().ok());
        let raw_with_space =
            "  ::NTOSFull:: C:\\Users\\x\\nt_qq\\nt_data\\Pic\\2026-12\\Ori\\abcdef.jpg  ";
        let resolved = idx
            .resolve_raw_path(raw_with_space)
            .expect("message path whitespace should be trimmed");
        assert_eq!(resolved.canonicalize().ok(), file.canonicalize().ok());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn rejects_paths_outside_root() {
        let base = std::env::temp_dir().join(format!("qq-media-escape-{}", std::process::id()));
        let root = base.join("nt_data");
        let _ = std::fs::create_dir_all(root.join("Pic"));
        let inside = root.join("Pic/ok.png");
        let outside = base.join("secret.png");
        let _ = std::fs::write(&inside, b"x");
        let _ = std::fs::write(&outside, b"x");
        let idx = MediaIndex::build(&root);

        // 根目录外的绝对路径
        assert_eq!(idx.resolve_raw_path(&outside.to_string_lossy()), None);
        // nt_data/../ 逃逸
        assert_eq!(idx.resolve_raw_path(r"C:\x\nt_data\..\secret.png"), None);
        // nt_data// 拼出绝对路径
        let abs_rel = format!("C:/x/nt_data/{}", outside.to_string_lossy());
        assert_eq!(idx.resolve_raw_path(&abs_rel), None);
        // 根目录内的绝对路径仍可用
        assert!(idx.resolve_raw_path(&inside.to_string_lossy()).is_some());
        // 非 ASCII 大小写变化字符不 panic
        assert_eq!(idx.resolve_raw_path("İİİ/NT_DATA/İİ/x.png"), None);
        // 未配置根目录时不解析任何原始路径
        assert_eq!(
            MediaIndex::default().resolve_raw_path(&inside.to_string_lossy()),
            None
        );
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn priority_ignores_root_components() {
        // root 自身含 temp/thumb 时不应全部降级
        let root = std::env::temp_dir()
            .join("Temp")
            .join("thumbs")
            .join("nt_data");
        let under = |parts: &[&str]| parts.iter().fold(root.clone(), |p, c| p.join(c));
        assert_eq!(
            path_priority(Some(&root), &under(&["Pic", "2026-01", "x.jpg"])),
            Priority::Other
        );
        assert_eq!(
            path_priority(Some(&root), &under(&["Pic", "2026-01", "Ori", "x.jpg"])),
            Priority::Ori
        );
        assert_eq!(
            path_priority(Some(&root), &under(&["Pic", "2026-01", "Thumb", "x.jpg"])),
            Priority::Thumb
        );
        assert_eq!(
            path_priority(Some(&root), &under(&["Pic", "Orient", "x.jpg"])),
            Priority::Temp
        );
    }

    #[test]
    fn same_md5_image_and_video_are_separated() {
        let dir = std::env::temp_dir().join(format!("qq-media-kind-{}", std::process::id()));
        let md5 = "0123456789abcdef0123456789abcdef";
        // 逐段 join（不要用含 '/' 的字符串）：Windows 上与目录遍历得到的路径字符串一致
        let vdir = dir.join("Video").join("2026-01").join("Ori");
        let tdir = dir.join("Video").join("2026-01").join("Thumb");
        let _ = std::fs::create_dir_all(&vdir);
        let _ = std::fs::create_dir_all(&tdir);
        let video = vdir.join(format!("{}.mp4", md5));
        // 缩略图放在 Ori 下以确保优先级不低于视频，验证按类别而非优先级区分
        let thumb = vdir.join(format!("{}.jpg", md5));
        let _ = std::fs::write(&video, b"v");
        let _ = std::fs::write(&thumb, b"t");
        let idx = MediaIndex::build(&dir);

        let mut v = Segment::Video {
            md5: md5.into(),
            thumb_md5: md5.into(),
            file_name: String::new(),
            local_path: None,
            thumb_path: None,
            raw_local_path: None,
            size: 0,
            width: 0,
            height: 0,
            duration: None,
        };
        apply_segment(&mut v, &idx);
        let Segment::Video {
            local_path,
            thumb_path,
            ..
        } = &v
        else {
            unreachable!()
        };
        assert_eq!(
            local_path.as_deref(),
            Some(video.to_string_lossy().as_ref())
        );
        assert_eq!(
            thumb_path.as_deref(),
            Some(thumb.to_string_lossy().as_ref())
        );

        assert_eq!(
            idx.resolve_image(None, md5, ""),
            Some(thumb.clone()),
            "图片段不应解析到视频"
        );
        // 仅有视频时图片段不应解析到 mp4，视频缩略图也不能回退到非图片文件
        let _ = std::fs::remove_file(&thumb);
        let idx = MediaIndex::build(&dir);
        assert_eq!(idx.resolve_image(None, md5, ""), None);
        let mut v2 = Segment::Video {
            md5: md5.into(),
            thumb_md5: md5.into(),
            file_name: String::new(),
            local_path: None,
            thumb_path: None,
            raw_local_path: None,
            size: 0,
            width: 0,
            height: 0,
            duration: None,
        };
        apply_segment(&mut v2, &idx);
        let Segment::Video { thumb_path, .. } = &v2 else {
            unreachable!()
        };
        assert_eq!(thumb_path.as_deref(), None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn file_message_prefers_original_attachment_over_thumbnail() {
        let dir = std::env::temp_dir().join(format!("qq-media-file-{}", std::process::id()));
        let md5 = "abcdef0123456789abcdef0123456789";
        let pic = dir.join("Pic").join("2026-01").join("Ori");
        let recv = dir.join("FileRecv");
        let _ = std::fs::create_dir_all(&pic);
        let _ = std::fs::create_dir_all(&recv);
        let thumb = pic.join(format!("{md5}.jpg"));
        let original = recv.join("report.pdf");
        let _ = std::fs::write(&thumb, b"thumb");
        let _ = std::fs::write(&original, b"pdf");
        let idx = MediaIndex::build(&dir);

        let resolved = idx.resolve_file(None, md5, "report.pdf");
        assert_eq!(resolved.as_ref(), Some(&original));

        // 原文件未下载时也不能把预览缩略图当成原文件
        let _ = std::fs::remove_file(&original);
        let idx = MediaIndex::build(&dir);
        assert_eq!(idx.resolve_file(None, md5, "report.pdf"), None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn duplicate_file_names_fall_back_to_md5_instead_of_picking_randomly() {
        let dir = std::env::temp_dir().join(format!("qq-media-conflict-{}", std::process::id()));
        let md5 = "0123456789abcdef0123456789abcdef";
        let a = dir.join("FileRecv").join("A").join("Report.pdf");
        let b = dir.join("FileRecv").join("B").join("Report.pdf");
        let _ = std::fs::create_dir_all(a.parent().unwrap());
        let _ = std::fs::create_dir_all(b.parent().unwrap());
        let _ = std::fs::write(&a, b"pdf-a");
        let _ = std::fs::write(&b, b"pdf-b");
        let idx = MediaIndex::build(&dir);

        // 同名不同路径时不能随机命中，应按 md5 回退；没有 md5 文件则返回 None
        assert_eq!(idx.resolve_file(None, md5, "Report.pdf"), None);

        let by_md5 = dir.join("FileRecv").join(md5);
        let _ = std::fs::write(&by_md5, b"pdf-md5");
        let idx = MediaIndex::build(&dir);
        assert_eq!(
            idx.resolve_file(None, md5, "Report.pdf"),
            Some(by_md5.clone())
        );
        // 有明确图片扩展名时不回退到无扩展名 MD5 文件；空文件名才允许该兜底
        assert_eq!(idx.resolve_file(None, md5, "photo.jpg"), None);
        assert_eq!(idx.resolve_file(None, md5, ""), Some(by_md5));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn file_resolution_handles_nt_data_parent_and_pic_originals() {
        let base = std::env::temp_dir().join(format!("qq-media-parent-{}", std::process::id()));
        let root = base.join("nt_data");
        let recv = root.join("FileRecv");
        let pic = root
            .join("Pic")
            .join("2026-01")
            .join("Ori")
            .join("0123456789abcdef0123456789abcdef.jpg");
        let _ = std::fs::create_dir_all(&recv);
        let _ = std::fs::create_dir_all(pic.parent().unwrap());
        let original = recv.join("report.pdf");
        let _ = std::fs::write(&original, b"pdf");
        let _ = std::fs::write(&pic, b"thumb");
        let md5 = "0123456789abcdef0123456789abcdef";

        // root 选到 nt_data 的父目录时，目录过滤仍需正确识别 nt_data 下的真实顶层目录
        let idx = MediaIndex::build(&base);
        assert_eq!(
            idx.resolve_file(None, md5, "report.pdf"),
            Some(original.clone())
        );
        assert_eq!(idx.resolve_file_thumbnail(md5), Some(pic.clone()));

        let mut file = Segment::File {
            name: "report.pdf".into(),
            md5: md5.into(),
            size: 0,
            local_path: None,
            raw_local_path: None,
            thumb_path: None,
        };
        apply_segment(&mut file, &idx);
        let Segment::File {
            local_path,
            thumb_path,
            ..
        } = &file
        else {
            unreachable!()
        };
        assert_eq!(
            local_path.as_deref(),
            Some(original.to_string_lossy().as_ref())
        );
        assert_eq!(thumb_path.as_deref(), Some(pic.to_string_lossy().as_ref()));

        // 原文件缺失时，report.pdf 不能错用同 MD5 的图片缩略图；图片文件则可回退到 Pic/Ori
        let _ = std::fs::remove_file(&original);
        let idx = MediaIndex::build(&base);
        assert_eq!(idx.resolve_file(None, md5, "report.pdf"), None);
        assert_eq!(idx.resolve_file(None, md5, "photo.jpg"), Some(pic.clone()));
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn image_resolution_prefers_gif_over_static_preview_with_same_stem() {
        let dir = std::env::temp_dir().join(format!("qq-media-gif-{}", std::process::id()));
        let md5 = "0123456789abcdef0123456789abcdef";
        let preview = dir
            .join("Pic")
            .join("2026-01")
            .join("Ori")
            .join(format!("{md5}.jpg"));
        let gif = dir
            .join("Emoji")
            .join("emoji-related")
            .join("pack")
            .join(format!("{md5}.gif"));
        let _ = std::fs::create_dir_all(preview.parent().unwrap());
        let _ = std::fs::create_dir_all(gif.parent().unwrap());
        let _ = std::fs::write(&preview, b"static-preview");
        let _ = std::fs::write(&gif, b"animated-gif");
        let idx = MediaIndex::build(&dir);

        assert_eq!(
            idx.resolve_image(None, md5, "preview.jpg"),
            Some(gif.clone())
        );
        // 旧消息里的 raw 路径也可能指向 QQ 缓存下来的静态 jpg 预览，仍需优先 GIF
        let raw_jpg = preview.to_string_lossy().to_string();
        assert_eq!(
            idx.resolve_image(Some(&raw_jpg), md5, "preview.jpg"),
            Some(gif.clone())
        );
        // 没有 GIF 时仍正常回退静态图
        let _ = std::fs::remove_file(&gif);
        let idx = MediaIndex::build(&dir);
        assert_eq!(idx.resolve_image(None, md5, "preview.jpg"), Some(preview));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn gif_index_ignores_thumb_temp_and_handles_suffix_alias() {
        let dir = std::env::temp_dir().join(format!("qq-media-gif-index-{}", std::process::id()));
        let md5 = "0123456789abcdef0123456789abcdef";
        let preview = dir
            .join("Pic")
            .join("2026-01")
            .join("Ori")
            .join(format!("{md5}.jpg"));
        let thumb_gif = dir
            .join("Pic")
            .join("2026-01")
            .join("Thumb")
            .join(format!("{md5}.gif"));
        let temp_gif = dir
            .join("Pic")
            .join("2026-01")
            .join("OriTemp")
            .join(format!("{md5}.gif"));
        let alias_gif = dir
            .join("Emoji")
            .join("emoji-related")
            .join("pack")
            .join(format!("{md5}_thu.gif"));
        let _ = std::fs::create_dir_all(preview.parent().unwrap());
        let _ = std::fs::create_dir_all(thumb_gif.parent().unwrap());
        let _ = std::fs::create_dir_all(temp_gif.parent().unwrap());
        let _ = std::fs::create_dir_all(alias_gif.parent().unwrap());
        let _ = std::fs::write(&preview, b"static-original");
        let _ = std::fs::write(&thumb_gif, b"thumb-gif");
        let _ = std::fs::write(&temp_gif, b"temp-gif");
        let idx = MediaIndex::build(&dir);
        // Thumb/Temp 里的 GIF 不应覆盖 Ori 中正常的静态原图
        assert_eq!(
            idx.resolve_image(None, md5, "preview.jpg"),
            Some(preview.clone())
        );

        let _ = std::fs::write(&alias_gif, b"animated-gif-alias");
        let idx = MediaIndex::build(&dir);
        // md5_thu.gif 的 md5 别名也应进入 GIF 索引，并优先于静态预览图
        assert_eq!(idx.resolve_image(None, md5, "preview.jpg"), Some(alias_gif));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn resolves_media_recursively_inside_cached_segments() {
        let dir = std::env::temp_dir().join(format!("qq-media-nested-{}", std::process::id()));
        let sub = dir.join("Pic").join("2026-01").join("Ori");
        let _ = std::fs::create_dir_all(&sub);
        let md5 = "abcdef0123456789abcdef0123456789";
        let img = sub.join(format!("{md5}.jpg"));
        let _ = std::fs::write(&img, b"x");
        let idx = MediaIndex::build(&dir);
        let mut ark = Segment::Ark {
            xml: String::new(),
            name: String::new(),
            cache_truncated: false,
            cached: vec![crate::model::CachedMessage {
                segments: vec![Segment::Image {
                    md5: md5.into(),
                    file_name: String::new(),
                    local_path: None,
                    raw_local_path: None,
                    size: 0,
                    width: 0,
                    height: 0,
                }],
                ..Default::default()
            }],
        };
        apply_segment(&mut ark, &idx);
        let Segment::Ark { cached, .. } = &ark else {
            unreachable!()
        };
        let Segment::Image { local_path, .. } = &cached[0].segments[0] else {
            unreachable!()
        };
        assert_eq!(local_path.as_deref(), Some(img.to_string_lossy().as_ref()));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
