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

fn path_priority(path: &Path) -> Priority {
    let s = path.to_string_lossy().to_lowercase();
    if s.contains("/orient") || s.contains("\\orient") {
        return Priority::Temp;
    }
    if s.contains("/ori/") || s.contains("\\ori\\") || s.ends_with("/ori") || s.ends_with("\\ori") {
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
    /// 小写文件名 (含扩展名) → 最佳路径
    by_name: HashMap<String, (Priority, PathBuf)>,
    /// 小写 stem (去扩展名，及 '_' 前缀 md5) → 最佳路径
    by_stem: HashMap<String, (Priority, PathBuf)>,
}

impl MediaIndex {
    /// 递归扫描 nt_data 目录建立索引；目录不存在则返回空索引。
    pub fn build(root: &Path) -> Self {
        let mut idx = Self {
            root: Some(root.to_path_buf()),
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
        let prio = path_priority(&path);
        let Some(name) = path.file_name().and_then(|s| s.to_str()) else {
            return;
        };
        let lower_name = name.to_lowercase();
        insert_best(&mut self.by_name, lower_name.clone(), prio, &path);
        if let Some(stem) = Path::new(&lower_name).file_stem().and_then(|s| s.to_str()) {
            insert_best(&mut self.by_stem, stem.to_string(), prio, &path);
            // 商城表情 md5_thu.png → 也登记 md5
            if let Some((head, _)) = stem.split_once('_') {
                if head.len() == 32 && head.chars().all(|c| c.is_ascii_hexdigit()) {
                    insert_best(&mut self.by_stem, head.to_string(), prio, &path);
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
    pub fn resolve_raw_path(&self, raw: &str) -> Option<PathBuf> {
        let raw = raw.trim();
        if raw.is_empty() {
            return None;
        }
        // 去掉 QQ 的 NTOSFull 前缀
        let cleaned = raw.strip_prefix("::NTOSFull::").unwrap_or(raw);
        let direct = PathBuf::from(cleaned);
        if direct.is_file() {
            return Some(direct);
        }
        let normalized = cleaned.replace('\\', "/");
        let lower = normalized.to_lowercase();
        let filename = normalized.rsplit('/').next().unwrap_or(&normalized);
        // 直接尝试 nt_data 之后的相对路径
        if let Some(pos) = lower.find("nt_data/") {
            let rel = &normalized[pos + "nt_data/".len()..];
            if let Some(root) = &self.root {
                let p = root.join(rel);
                if p.is_file() {
                    return Some(p);
                }
                // 逐段大小写不敏感匹配（简化：用索引按文件名找）
            }
        }
        if let Some(root) = &self.root {
            if let Some(p) = self.by_name.get(&filename.to_lowercase()) {
                let candidate = p.1.clone();
                if candidate.starts_with(root) {
                    return Some(candidate);
                }
            }
        }
        None
    }

    pub fn find_by_md5(&self, md5: &str) -> Option<PathBuf> {
        let k = md5.trim().to_lowercase();
        if k.is_empty() {
            return None;
        }
        if let Some((_, p)) = self.by_stem.get(&k) {
            return Some(p.clone());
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
            .or_else(|| self.find_by_md5(md5))
            .or_else(|| self.find_by_name(file_name))
    }

    pub fn resolve_file(&self, raw: Option<&str>, md5: &str, name: &str) -> Option<PathBuf> {
        raw.and_then(|r| self.resolve_raw_path(r))
            .or_else(|| self.find_by_md5(md5))
            .or_else(|| self.find_by_name(name))
    }
}

fn insert_best(
    map: &mut HashMap<String, (Priority, PathBuf)>,
    key: String,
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
            if let Some(p) = idx.find_by_md5(md5).or_else(|| idx.find_by_name(file_name)) {
                *local_path = Some(p.to_string_lossy().to_string());
            }
        }
        Segment::Video {
            md5,
            file_name,
            local_path,
            raw_local_path,
            ..
        } => {
            if let Some(p) = idx
                .resolve_raw_path(raw_local_path.as_deref().unwrap_or(""))
                .or_else(|| idx.find_by_md5(md5))
                .or_else(|| idx.find_by_name(file_name))
            {
                *local_path = Some(p.to_string_lossy().to_string());
            }
        }
        Segment::Reply { inner, .. } => {
            for s in inner.iter_mut() {
                apply_segment(s, idx);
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
}
