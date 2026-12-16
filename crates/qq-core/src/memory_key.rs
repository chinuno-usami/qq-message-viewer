//! 可选：从运行中的 NTQQ 进程内存读取密钥（默认关闭，仅在用户显式点击时执行）。
//!
//! 实现原则：
//! - 只读打开进程（`OpenProcess(PROCESS_VM_READ | PROCESS_QUERY_INFORMATION)`）+ `ReadProcessMemory`
//! - 不注入、不 hook、不修改目标进程
//! - 以 NTQQ/SQLCipher 内存中的 `\x09HMAC_SHA1` 锚点为基准，仅检查锚点附近
//!   16 字节对齐的候选窗口（原生客户端密钥紧邻该锚点），再用当前库第 1 页
//!   SQLCipher HMAC 校验，避免对整块内存做海量 PBKDF2 尝试
//! - 仅 Windows 提供实现；其他平台返回明确错误

#![cfg_attr(not(windows), allow(dead_code))]

use std::path::Path;

#[cfg(not(windows))]
use crate::error::CoreError;
use crate::error::CoreResult;
use crate::key_provider::Passphrase;

/// 是否支持进程内存提取（当前仅 Windows）。
pub fn is_supported() -> bool {
    cfg!(windows)
}

const ANCHOR: &[u8] = b"\x09HMAC_SHA1";
const ALIGN: usize = 16;
const KEY_LEN: usize = 16;
const RADIUS: usize = 0x200;
/// 同一编解码上下文锚点间距上限（与 x_key_scanner 的聚类策略一致）。
const CLUSTER_GAP: usize = 0x4000;
/// 从锚点密集区中心向外搜索的最大距离。
const CLUSTER_MAX_OUT: usize = 0x20000;
const MIN_CLUSTER_ANCHORS: usize = 4;
const CLUSTER_KEYS_PER: usize = 256;

fn is_non_space_printable(b: u8) -> bool {
    (0x21..0x7f).contains(&b)
}

/// 密钥候选：16 字节可打印、非空白，且不全是字母数字（排除普通字符串）。
fn key_ok(win: &[u8]) -> bool {
    win.len() == KEY_LEN
        && win.iter().all(|&b| is_non_space_printable(b))
        && !win.iter().all(|b| b.is_ascii_alphanumeric())
}

/// 查找 `\x09HMAC_SHA1` 锚点，返回与其对应的 16 字节对齐槽位偏移。
/// 原生 NTQQ 把 16 字节 raw key 放在该槽位附近。
fn find_anchors(data: &[u8]) -> Vec<usize> {
    let mut out = Vec::new();
    let mut pos = 0usize;
    while pos + ANCHOR.len() <= data.len() {
        let Some(rel) = data[pos..].iter().position(|&b| b == 0x09) else {
            break;
        };
        let p = pos + rel;
        if p + ANCHOR.len() <= data.len() && &data[p..p + ANCHOR.len()] == ANCHOR {
            if let Some(slot) = p.checked_sub(1) {
                if slot % ALIGN == 0 {
                    out.push(slot);
                }
            }
            pos = p + ANCHOR.len();
        } else {
            pos = p + 1;
        }
    }
    out
}

/// 从锚点槽位向两侧按 16 字节步进，寻找最近的可疑密钥窗口。
fn nearest_key(data: &[u8], anchor: usize) -> Option<[u8; KEY_LEN]> {
    let n = data.len();
    let a16 = (anchor / ALIGN) * ALIGN;
    let mut step = 0usize;
    while step <= RADIUS {
        let left = a16.checked_sub(step);
        let right = if step == 0 {
            None
        } else {
            a16.checked_add(step)
        };
        for cand in [left, right].into_iter().flatten() {
            if cand + KEY_LEN <= n && key_ok(&data[cand..cand + KEY_LEN]) {
                let mut w = [0u8; KEY_LEN];
                w.copy_from_slice(&data[cand..cand + KEY_LEN]);
                return Some(w);
            }
        }
        step += ALIGN;
    }
    None
}

fn key_at(data: &[u8], off: usize) -> Option<[u8; KEY_LEN]> {
    if off + KEY_LEN <= data.len() && key_ok(&data[off..off + KEY_LEN]) {
        let mut w = [0u8; KEY_LEN];
        w.copy_from_slice(&data[off..off + KEY_LEN]);
        Some(w)
    } else {
        None
    }
}

/// 把目标区域重新按聚类中心读取一小段，收集密集锚点中心附近的候选。
/// 原生客户端通常不需要这一步，但 Electron/漂移版本可借此兜底。
fn cluster_center(anchors: &[usize]) -> Option<usize> {
    if anchors.len() < MIN_CLUSTER_ANCHORS {
        return None;
    }
    let mut best: Option<(usize, usize, usize)> = None; // start, end, count
    let mut start = 0usize;
    for i in 1..=anchors.len() {
        let split = i == anchors.len() || anchors[i] - anchors[i - 1] > CLUSTER_GAP;
        if split {
            let count = i - start;
            if count >= MIN_CLUSTER_ANCHORS && best.map(|(_, _, c)| count > c).unwrap_or(true) {
                best = Some((anchors[start], anchors[i - 1], count));
            }
            start = i;
        }
    }
    best.map(|(s, e, _)| (s + e) / 2)
}

/// 从运行中的 QQ 进程内存扫描并校验当前数据库的密钥。
///
/// 需要与 QQ 以同一用户身份运行；失败时上层应回退到手动输入密钥。
pub fn extract_key_from_qq_process(db_path: &Path) -> CoreResult<Passphrase> {
    #[cfg(windows)]
    {
        win::extract(db_path)
    }
    #[cfg(not(windows))]
    {
        let _ = db_path;
        Err(CoreError::MemoryScan(
            "仅 Windows 支持从 QQ 进程内存提取密钥，请手动输入或使用 .ntqq_key".into(),
        ))
    }
}

#[cfg(windows)]
mod win {
    use std::collections::HashSet;
    use std::ffi::c_void;
    use std::io::{Read, Seek, SeekFrom};
    use std::mem::{size_of, zeroed, MaybeUninit};
    use std::path::Path;

    use super::{
        cluster_center, find_anchors, key_at, nearest_key, ALIGN, CLUSTER_KEYS_PER,
        CLUSTER_MAX_OUT, KEY_LEN, MIN_CLUSTER_ANCHORS,
    };
    use crate::error::{CoreError, CoreResult};
    use crate::key_provider::Passphrase;
    use crate::nt_sqlcipher::{
        read_salt, validate_nt_file, PageDecryptor, CIPHER_PAGE_SIZE, NT_HEADER_LEN,
    };

    type Handle = *mut c_void;
    type Bool = i32;

    const TH32CS_SNAPPROCESS: u32 = 0x0000_0002;
    const TH32CS_SNAPMODULE: u32 = 0x0000_0008;
    const TH32CS_SNAPMODULE32: u32 = 0x0000_0010;
    const PROCESS_QUERY_INFORMATION: u32 = 0x0400;
    const PROCESS_VM_READ: u32 = 0x0010;
    const MEM_COMMIT: u32 = 0x1000;
    const MEM_PRIVATE: u32 = 0x20000;
    const MEM_MAPPED: u32 = 0x40000;
    const PAGE_NOACCESS: u32 = 0x01;
    const PAGE_READONLY: u32 = 0x02;
    const PAGE_READWRITE: u32 = 0x04;
    const PAGE_WRITECOPY: u32 = 0x08;
    const PAGE_EXECUTE_READ: u32 = 0x20;
    const PAGE_EXECUTE_READWRITE: u32 = 0x40;
    const PAGE_EXECUTE_WRITECOPY: u32 = 0x80;
    const PAGE_GUARD: u32 = 0x100;

    /// 每次读 4 MiB，并在两侧各多读 1 KiB，确保锚点和附近 key 不跨块丢失。
    const CHUNK_SIZE: usize = 4 * 1024 * 1024;
    const OVERLAP: usize = 1024;
    const MAX_REGION_SCAN: usize = 512 * 1024 * 1024; // 每区域最多扫描 512 MiB
    const MAX_TOTAL_SCAN: u64 = 8 * 1024 * 1024 * 1024; // 总计最多 8 GiB

    #[repr(C)]
    struct ProcessEntry32W {
        dw_size: u32,
        cnt_usage: u32,
        th32_process_id: u32,
        th32_default_heap_id: usize,
        th32_module_id: u32,
        cnt_threads: u32,
        th32_parent_process_id: u32,
        pc_pri_class_base: i32,
        dw_flags: u32,
        sz_exe_file: [u16; 260],
    }

    #[repr(C)]
    struct ModuleEntry32W {
        dw_size: u32,
        th32_module_id: u32,
        th32_process_id: u32,
        glblcnt_usage: u32,
        proccnt_usage: u32,
        mod_base_addr: *mut u8,
        mod_base_size: u32,
        h_module: Handle,
        sz_module: [u16; 256],
        sz_exe_path: [u16; 260],
    }

    #[repr(C)]
    struct MemoryBasicInformation {
        base_address: *mut c_void,
        allocation_base: *mut c_void,
        allocation_protect: u32,
        region_size: usize,
        state: u32,
        protect: u32,
        type_: u32,
    }

    #[link(name = "kernel32")]
    extern "system" {
        fn CreateToolhelp32Snapshot(dw_flags: u32, th32_process_id: u32) -> Handle;
        fn Process32FirstW(h_snapshot: Handle, lppe: *mut ProcessEntry32W) -> Bool;
        fn Process32NextW(h_snapshot: Handle, lppe: *mut ProcessEntry32W) -> Bool;
        fn Module32FirstW(h_snapshot: Handle, lpme: *mut ModuleEntry32W) -> Bool;
        fn Module32NextW(h_snapshot: Handle, lpme: *mut ModuleEntry32W) -> Bool;
        fn OpenProcess(
            dw_desired_access: u32,
            b_inherit_handle: Bool,
            dw_process_id: u32,
        ) -> Handle;
        fn CloseHandle(h_object: Handle) -> Bool;
        fn ReadProcessMemory(
            h_process: Handle,
            lp_base_address: *const c_void,
            lp_buffer: *mut c_void,
            n_size: usize,
            lp_number_of_bytes_read: *mut usize,
        ) -> Bool;
        fn VirtualQueryEx(
            h_process: Handle,
            lp_address: *const c_void,
            lp_buffer: *mut MemoryBasicInformation,
            dw_length: usize,
        ) -> usize;
    }

    struct OwnedHandle(Handle);
    impl Drop for OwnedHandle {
        fn drop(&mut self) {
            if !self.0.is_null() && !invalid_handle(self.0) {
                unsafe {
                    CloseHandle(self.0);
                }
            }
        }
    }

    fn invalid_handle(h: Handle) -> bool {
        (h as isize) == -1
    }

    fn is_qq_process_name(name: &str) -> bool {
        let lower = name.to_ascii_lowercase();
        lower == "qq.exe" || lower == "qqnt.exe"
    }

    fn wide_name_to_string(buf: &[u16]) -> String {
        let len = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
        String::from_utf16_lossy(&buf[..len])
    }

    fn is_readable_protect(protect: u32) -> bool {
        if protect & (PAGE_GUARD | PAGE_NOACCESS) != 0 {
            return false;
        }
        matches!(
            protect & 0xff,
            PAGE_READONLY
                | PAGE_READWRITE
                | PAGE_WRITECOPY
                | PAGE_EXECUTE_READ
                | PAGE_EXECUTE_READWRITE
                | PAGE_EXECUTE_WRITECOPY
        )
    }

    /// 检查目标进程是否加载了 `wrapper.node`（NTQQ 数据库密钥所在的原生模块）。
    fn process_has_wrapper(pid: u32) -> bool {
        let snap =
            unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPMODULE | TH32CS_SNAPMODULE32, pid) };
        if snap.is_null() || invalid_handle(snap) {
            return false;
        }
        let _snap = OwnedHandle(snap);
        let mut entry: ModuleEntry32W = unsafe { zeroed() };
        entry.dw_size = size_of::<ModuleEntry32W>() as u32;
        let mut ok = unsafe { Module32FirstW(snap, &mut entry) };
        while ok != 0 {
            let name = wide_name_to_string(&entry.sz_module);
            if name.eq_ignore_ascii_case("wrapper.node") {
                return true;
            }
            ok = unsafe { Module32NextW(snap, &mut entry) };
        }
        false
    }

    pub fn extract(db_path: &Path) -> CoreResult<Passphrase> {
        validate_nt_file(db_path)?;
        let salt = read_salt(db_path)?;
        let mut page1 = [0u8; CIPHER_PAGE_SIZE];
        {
            let mut f = std::fs::File::open(db_path).map_err(CoreError::Io)?;
            f.seek(SeekFrom::Start(NT_HEADER_LEN))
                .map_err(CoreError::Io)?;
            f.read_exact(&mut page1).map_err(CoreError::Io)?;
        }

        let validator = KeyValidator { salt, page1 };
        let mut found: Option<[u8; KEY_LEN]> = None;
        scan_qq_processes(&validator, &mut found)?;
        match found {
            Some(key) => Ok(Passphrase::from_bytes(key.to_vec())),
            None => Err(CoreError::MemoryScan(
                "已扫描 QQ 进程内存，但未找到能解密当前数据库的密钥（可能 QQ 未登录/版本不支持，请手动输入）".into(),
            )),
        }
    }

    struct KeyValidator {
        salt: [u8; 16],
        page1: [u8; CIPHER_PAGE_SIZE],
    }

    impl KeyValidator {
        fn validate(&self, key: &[u8; KEY_LEN]) -> bool {
            let dec = PageDecryptor::new(key, self.salt);
            dec.decrypt_page(1, &self.page1).is_ok()
        }
    }

    fn scan_qq_processes(
        validator: &KeyValidator,
        found: &mut Option<[u8; KEY_LEN]>,
    ) -> CoreResult<()> {
        let snapshot = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) };
        if snapshot.is_null() || invalid_handle(snapshot) {
            return Err(CoreError::MemoryScan(format!(
                "创建进程快照失败: {}",
                std::io::Error::last_os_error()
            )));
        }
        let _snap = OwnedHandle(snapshot);

        let mut entry: ProcessEntry32W = unsafe { zeroed() };
        entry.dw_size = size_of::<ProcessEntry32W>() as u32;
        let mut ok = unsafe { Process32FirstW(snapshot, &mut entry) };
        if ok == 0 {
            return Err(CoreError::MemoryScan(
                "枚举进程失败（Process32FirstW）".into(),
            ));
        }
        let mut wrapper_pids: Vec<u32> = Vec::new();
        let mut name_pids: Vec<u32> = Vec::new();
        while ok != 0 {
            let pid = entry.th32_process_id;
            if pid != 0 {
                let name = wide_name_to_string(&entry.sz_exe_file);
                if is_qq_process_name(&name) {
                    if process_has_wrapper(pid) {
                        wrapper_pids.push(pid);
                    } else {
                        name_pids.push(pid);
                    }
                }
            }
            ok = unsafe { Process32NextW(snapshot, &mut entry) };
        }
        let mut pids = wrapper_pids;
        pids.extend(name_pids);
        pids.dedup();
        if pids.is_empty() {
            return Err(CoreError::MemoryScan(
                "未找到运行中的 QQ 进程（QQ.exe / QQNT.exe），请先登录 QQ 后重试".into(),
            ));
        }

        let mut opened = 0usize;
        let mut total_scanned: u64 = 0;
        let mut cluster_candidates: Vec<[u8; KEY_LEN]> = Vec::new();
        let mut seen_candidates: HashSet<[u8; KEY_LEN]> = HashSet::new();
        for pid in pids {
            let handle =
                unsafe { OpenProcess(PROCESS_QUERY_INFORMATION | PROCESS_VM_READ, 0, pid) };
            if handle.is_null() {
                continue;
            }
            let _guard = OwnedHandle(handle);
            opened += 1;
            let found_in_proc = scan_one_process(
                handle,
                validator,
                found,
                &mut total_scanned,
                &mut seen_candidates,
                &mut cluster_candidates,
            )?;
            if found_in_proc {
                return Ok(());
            }
            if total_scanned >= MAX_TOTAL_SCAN {
                // 达到总扫描上限：停止扫描其余进程，但仍验证已收集的候选
                break;
            }
        }
        if opened == 0 {
            return Err(CoreError::MemoryScan(
                "找到 QQ 进程但无法打开（请确保查看器与 QQ 以同一用户身份运行，必要时检查安全软件拦截）".into(),
            ));
        }

        // 普通锚点附近没命中时，再验证锚点密集区中心附近收集到的候选。
        for key in cluster_candidates {
            if found.is_some() {
                break;
            }
            if validator.validate(&key) {
                *found = Some(key);
                break;
            }
        }
        Ok(())
    }

    fn scan_one_process(
        process: Handle,
        validator: &KeyValidator,
        found: &mut Option<[u8; KEY_LEN]>,
        total_scanned: &mut u64,
        seen_candidates: &mut HashSet<[u8; KEY_LEN]>,
        cluster_candidates: &mut Vec<[u8; KEY_LEN]>,
    ) -> CoreResult<bool> {
        let mut address: usize = 0;
        loop {
            if *total_scanned >= MAX_TOTAL_SCAN {
                // 达到上限时不直接报错：返回后由调用方验证已收集的密集区候选
                break;
            }
            let mut mbi = MaybeUninit::<MemoryBasicInformation>::zeroed();
            let ret = unsafe {
                VirtualQueryEx(
                    process,
                    address as *const c_void,
                    mbi.as_mut_ptr(),
                    size_of::<MemoryBasicInformation>(),
                )
            };
            if ret == 0 {
                break;
            }
            let mbi = unsafe { mbi.assume_init() };
            let base = mbi.base_address as usize;
            let size = mbi.region_size;
            if size == 0 {
                break;
            }
            let kind = mbi.type_;
            let scan_this = mbi.state == MEM_COMMIT
                && (kind == MEM_PRIVATE || kind == MEM_MAPPED)
                && is_readable_protect(mbi.protect);
            if scan_this {
                let scan_len = size.min(MAX_REGION_SCAN);
                if scan_region(
                    process,
                    base,
                    scan_len,
                    validator,
                    found,
                    total_scanned,
                    seen_candidates,
                    cluster_candidates,
                )? {
                    return Ok(true);
                }
            }
            address = match base.checked_add(size) {
                Some(next) if next > address => next,
                _ => break,
            };
        }
        Ok(false)
    }

    #[allow(clippy::too_many_arguments)]
    fn scan_region(
        process: Handle,
        base: usize,
        len: usize,
        validator: &KeyValidator,
        found: &mut Option<[u8; KEY_LEN]>,
        total_scanned: &mut u64,
        seen_candidates: &mut HashSet<[u8; KEY_LEN]>,
        cluster_candidates: &mut Vec<[u8; KEY_LEN]>,
    ) -> CoreResult<bool> {
        let mut region_anchors: Vec<usize> = Vec::new();
        let mut offset = 0usize;
        while offset < len {
            if *total_scanned >= MAX_TOTAL_SCAN {
                return Ok(false);
            }
            let window_start = offset.saturating_sub(OVERLAP);
            let window_end = offset
                .saturating_add(CHUNK_SIZE)
                .saturating_add(OVERLAP)
                .min(len);
            let want = window_end.saturating_sub(window_start);
            if want == 0 {
                break;
            }
            let mut buf = vec![0u8; want];
            let mut bytes_read: usize = 0;
            let ok = unsafe {
                ReadProcessMemory(
                    process,
                    base.wrapping_add(window_start) as *const c_void,
                    buf.as_mut_ptr() as *mut c_void,
                    want,
                    &mut bytes_read,
                )
            };
            if ok == 0 && bytes_read == 0 {
                offset = offset.saturating_add(CHUNK_SIZE);
                continue;
            }
            if bytes_read == 0 {
                offset = offset.saturating_add(CHUNK_SIZE);
                continue;
            }
            *total_scanned += bytes_read as u64;
            let data = &buf[..bytes_read];

            for local_slot in find_anchors(data) {
                let abs_slot = window_start.saturating_add(local_slot);
                if abs_slot < offset || abs_slot >= offset.saturating_add(CHUNK_SIZE) {
                    continue;
                }
                region_anchors.push(abs_slot);
                if let Some(candidate) = nearest_key(data, local_slot) {
                    if seen_candidates.insert(candidate) && validator.validate(&candidate) {
                        *found = Some(candidate);
                        return Ok(true);
                    }
                }
            }
            offset = offset.saturating_add(CHUNK_SIZE);
        }

        // 再次读取密集锚点中心附近的小窗口，补充 Electron/漂移布局候选。
        if let Some(center) = cluster_center(&region_anchors) {
            if region_anchors.len() >= MIN_CLUSTER_ANCHORS {
                let read_start = center.saturating_sub(CLUSTER_MAX_OUT) / ALIGN * ALIGN;
                let read_end = center
                    .saturating_add(CLUSTER_MAX_OUT)
                    .saturating_add(KEY_LEN)
                    .min(len);
                if read_end > read_start {
                    let want = read_end - read_start;
                    let mut buf = vec![0u8; want];
                    let mut bytes_read: usize = 0;
                    let ok = unsafe {
                        ReadProcessMemory(
                            process,
                            base.wrapping_add(read_start) as *const c_void,
                            buf.as_mut_ptr() as *mut c_void,
                            want,
                            &mut bytes_read,
                        )
                    };
                    if ok != 0 || bytes_read > 0 {
                        let data = &buf[..bytes_read];
                        let center_local = center.saturating_sub(read_start);
                        let c16 = (center_local / ALIGN) * ALIGN;
                        let mut step = 0usize;
                        let mut added = 0usize;
                        while step <= CLUSTER_MAX_OUT && added < CLUSTER_KEYS_PER {
                            let offsets = [
                                c16.checked_sub(step),
                                if step == 0 {
                                    None
                                } else {
                                    c16.checked_add(step)
                                },
                            ];
                            for off in offsets.into_iter().flatten() {
                                if let Some(key) = key_at(data, off) {
                                    if seen_candidates.insert(key) {
                                        cluster_candidates.push(key);
                                        added += 1;
                                    }
                                }
                            }
                            step += ALIGN;
                        }
                    }
                }
            }
        }
        Ok(false)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_key_beside_anchor() {
        let mut buf = vec![0u8; 0x1000];
        let anchor = 0x800usize;
        buf[anchor + 1..anchor + 1 + ANCHOR.len()].copy_from_slice(ANCHOR);
        let key = *b"nativeKEY!@#$%^&";
        buf[anchor + 0x100..anchor + 0x100 + KEY_LEN].copy_from_slice(&key);

        let anchors = find_anchors(&buf);
        assert!(anchors.contains(&anchor));
        assert_eq!(nearest_key(&buf, anchor), Some(key));
    }

    #[test]
    fn rejects_spaces_in_key_candidates() {
        assert!(key_ok(b"Abcdef1234567!@#"));
        assert!(!key_ok(b"Abcdef 123456!@#"));
    }
}
