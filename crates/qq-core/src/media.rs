//! `nt_data` 媒体索引与附件定位（只读，不联网）。
//! 匹配优先级：本地缓存路径 → MD5 → 文件名（统一小写归一）。

use std::collections::HashMap;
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
        if let Some(stem) = Path::new(&lower_name).file_stem().and_then(|s| s.to_str()) {
            insert_best(&mut self.by_stem, (kind, stem.to_string()), prio, &path);
            // 商城表情 md5_thu.png → 也登记 md5
            if let Some((head, _)) = stem.split_once('_') {
                if head.len() == 32 && head.chars().all(|c| c.is_ascii_hexdigit()) {
                    insert_best(&mut self.by_stem, (kind, head.to_string()), prio, &path);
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
        let raw = raw.trim();
        if raw.is_empty() {
            return None;
        }
        let root = self.root.as_ref()?;
        // 去掉 QQ 的 NTOSFull 前缀
        let cleaned = raw.strip_prefix("::NTOSFull::").unwrap_or(raw);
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
        if let Some(p) = self.by_name.get(&filename.to_lowercase()) {
            let candidate = p.1.clone();
            if candidate.starts_with(root) {
                return Some(candidate);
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
        raw.and_then(|r| self.resolve_raw_path(r))
            .or_else(|| self.find_by_md5_kinds(md5, &[MediaKind::Image, MediaKind::Other]))
            .or_else(|| self.find_by_name(file_name))
    }

    pub fn resolve_file(&self, raw: Option<&str>, md5: &str, name: &str) -> Option<PathBuf> {
        raw.and_then(|r| self.resolve_raw_path(r))
            .or_else(|| self.find_by_md5(md5))
            .or_else(|| self.find_by_name(name))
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
            ..
        } => {
            if let Some(p) = idx.resolve_file(raw_local_path.as_deref(), md5, name) {
                *local_path = Some(p.to_string_lossy().to_string());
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
