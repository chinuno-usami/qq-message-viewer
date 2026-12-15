//! 可选：从运行中的 NTQQ 进程内存读取密钥（默认关闭，仅在用户显式点击时执行）。
//!
//! 实现原则：
//! - 只读打开进程（`OpenProcess(PROCESS_VM_READ | PROCESS_QUERY_INFORMATION)`）+ `ReadProcessMemory`
//! - 不注入、不 hook、不修改目标进程
//! - 扫描明文内存中的 32 位十六进制字符串（ASCII / UTF-16LE 均支持），
//!   使用已读取的 SQLCipher 第 1 页做 HMAC 校验，只返回确实能解密当前库的密钥
//! - 仅 Windows 提供实现；其他平台返回明确错误

use std::collections::HashSet;
use std::path::Path;

#[cfg(not(windows))]
use crate::error::CoreError;
use crate::error::CoreResult;
use crate::key_provider::Passphrase;

/// 是否支持进程内存提取（当前仅 Windows）。
pub fn is_supported() -> bool {
    cfg!(windows)
}

#[cfg(windows)]
const MAX_CANDIDATES: usize = 100_000;

struct CandidateScanner {
    seen: HashSet<String>,
    checked: usize,
    max: usize,
    limit_hit: bool,
}

impl CandidateScanner {
    fn new(max: usize) -> Self {
        Self {
            seen: HashSet::new(),
            checked: 0,
            max,
            limit_hit: false,
        }
    }

    fn add_bytes(&mut self, bytes: &[u8]) -> Option<String> {
        if bytes.len() != 32 || !bytes.iter().all(|b| b.is_ascii_hexdigit()) {
            return None;
        }
        let mut s = String::with_capacity(32);
        for &b in bytes {
            s.push((b as char).to_ascii_lowercase());
        }
        if !self.seen.insert(s.clone()) {
            return None;
        }
        self.checked += 1;
        if self.checked > self.max {
            self.limit_hit = true;
            return None;
        }
        Some(s)
    }
}

fn scan_ascii_run(
    run: &[u8],
    scanner: &mut CandidateScanner,
    validate: &mut impl FnMut(&str) -> bool,
) -> bool {
    if run.len() < 32 {
        return false;
    }
    let windows = run.len() - 31;
    let step = if run.len() <= 512 {
        1
    } else {
        (windows + 127) / 128
    };
    let mut start = 0;
    while start + 32 <= run.len() {
        if let Some(cand) = scanner.add_bytes(&run[start..start + 32]) {
            if validate(&cand) {
                return true;
            }
        }
        if scanner.limit_hit {
            return false;
        }
        start += step;
    }
    false
}

fn scan_chunk(
    data: &[u8],
    scanner: &mut CandidateScanner,
    validate: &mut impl FnMut(&str) -> bool,
) -> bool {
    // ASCII runs
    let mut i = 0usize;
    while i < data.len() {
        if data[i].is_ascii_hexdigit() {
            let start = i;
            while i < data.len() && data[i].is_ascii_hexdigit() {
                i += 1;
            }
            if scan_ascii_run(&data[start..i], scanner, validate) {
                return true;
            }
            if scanner.limit_hit {
                return false;
            }
        } else {
            i += 1;
        }
    }
    // UTF-16LE runs: [hex_ascii, 0x00]
    let mut i = 0usize;
    while i + 1 < data.len() {
        if data[i].is_ascii_hexdigit() && data[i + 1] == 0 {
            let mut chars: Vec<u8> = Vec::new();
            let mut j = i;
            while j + 1 < data.len() && data[j].is_ascii_hexdigit() && data[j + 1] == 0 {
                chars.push(data[j]);
                j += 2;
            }
            if scan_ascii_run(&chars, scanner, validate) {
                return true;
            }
            if scanner.limit_hit {
                return false;
            }
            i = j;
        } else {
            i += 1;
        }
    }
    false
}

/// 纯函数：提取一段内存数据里的 32 位十六进制候选（用于测试/离线分析）。
pub fn find_hex_key_candidates(data: &[u8]) -> Vec<String> {
    let mut scanner = CandidateScanner::new(10_000);
    let mut out = Vec::new();
    {
        let mut collect = |cand: &str| -> bool {
            out.push(cand.to_string());
            false
        };
        let _ = scan_chunk(data, &mut scanner, &mut collect);
    }
    out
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
    use std::ffi::c_void;
    use std::io::{Read, Seek, SeekFrom};
    use std::mem::{size_of, zeroed, MaybeUninit};
    use std::path::Path;

    use super::{scan_chunk, CandidateScanner, MAX_CANDIDATES};
    use crate::error::{CoreError, CoreResult};
    use crate::key_provider::Passphrase;
    use crate::nt_sqlcipher::{
        read_salt, validate_nt_file, PageDecryptor, CIPHER_PAGE_SIZE, NT_HEADER_LEN,
    };

    type Handle = *mut c_void;
    type Bool = i32;

    const TH32CS_SNAPPROCESS: u32 = 0x0000_0002;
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

    const CHUNK_SIZE: usize = 2 * 1024 * 1024;
    const OVERLAP: usize = 128;
    const MAX_REGION_SCAN: usize = 1024 * 1024 * 1024; // 每区域最多扫描 1 GiB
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
            if !self.0.is_null() {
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

        let mut scanner = CandidateScanner::new(MAX_CANDIDATES);
        let mut found: Option<String> = None;
        scan_qq_processes(salt, &page1, &mut scanner, &mut found)?;
        scanner.seen.clear();
        match found {
            Some(hex) => Passphrase::from_input(&hex),
            None => Err(CoreError::MemoryScan(
                "已扫描 QQ 进程内存，但未找到能解密当前数据库的密钥（可能 QQ 未登录/版本不支持，请手动输入）".into(),
            )),
        }
    }

    fn scan_qq_processes(
        salt: [u8; 16],
        page1: &[u8; CIPHER_PAGE_SIZE],
        scanner: &mut CandidateScanner,
        found: &mut Option<String>,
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
        let mut pids: Vec<u32> = Vec::new();
        while ok != 0 {
            let name = wide_name_to_string(&entry.sz_exe_file);
            if is_qq_process_name(&name) && entry.th32_process_id != 0 {
                pids.push(entry.th32_process_id);
            }
            ok = unsafe { Process32NextW(snapshot, &mut entry) };
        }
        if pids.is_empty() {
            return Err(CoreError::MemoryScan(
                "未找到运行中的 QQ 进程（QQ.exe / QQNT.exe），请先登录 QQ 后重试".into(),
            ));
        }

        let mut opened = 0usize;
        let mut total_scanned: u64 = 0;
        for pid in pids {
            let handle =
                unsafe { OpenProcess(PROCESS_QUERY_INFORMATION | PROCESS_VM_READ, 0, pid) };
            if handle.is_null() {
                continue;
            }
            let _guard = OwnedHandle(handle);
            opened += 1;
            let found_in_proc =
                scan_one_process(handle, salt, page1, scanner, found, &mut total_scanned)?;
            if found_in_proc {
                return Ok(());
            }
        }
        if opened == 0 {
            return Err(CoreError::MemoryScan(
                "找到 QQ 进程但无法打开（请确保查看器与 QQ 以同一用户身份运行，必要时检查安全软件拦截）".into(),
            ));
        }
        Ok(())
    }

    fn scan_one_process(
        process: Handle,
        salt: [u8; 16],
        page1: &[u8; CIPHER_PAGE_SIZE],
        scanner: &mut CandidateScanner,
        found: &mut Option<String>,
        total_scanned: &mut u64,
    ) -> CoreResult<bool> {
        let mut address: usize = 0;
        loop {
            if *total_scanned >= MAX_TOTAL_SCAN {
                return Err(CoreError::MemoryScan(
                    "已扫描内存达到上限仍未找到密钥，已中止（请手动输入）".into(),
                ));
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
                    salt,
                    page1,
                    scanner,
                    found,
                    total_scanned,
                )? {
                    return Ok(true);
                }
                if scanner.limit_hit {
                    return Err(CoreError::MemoryScan(
                        "内存中的十六进制候选过多，已中止扫描（请手动输入密钥）".into(),
                    ));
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
        salt: [u8; 16],
        page1: &[u8; CIPHER_PAGE_SIZE],
        scanner: &mut CandidateScanner,
        found: &mut Option<String>,
        total_scanned: &mut u64,
    ) -> CoreResult<bool> {
        let mut offset: usize = 0;
        let mut carry: Vec<u8> = Vec::new();
        while offset < len {
            if *total_scanned >= MAX_TOTAL_SCAN {
                return Ok(false);
            }
            let remaining = len - offset;
            let want = remaining.min(CHUNK_SIZE);
            let mut buf = vec![0u8; want];
            let mut bytes_read: usize = 0;
            let ok = unsafe {
                ReadProcessMemory(
                    process,
                    (base + offset) as *const c_void,
                    buf.as_mut_ptr() as *mut c_void,
                    want,
                    &mut bytes_read,
                )
            };
            if ok != 0 && bytes_read > 0 {
                *total_scanned += bytes_read as u64;
                let mut data = Vec::with_capacity(carry.len() + bytes_read);
                data.extend_from_slice(&carry);
                data.extend_from_slice(&buf[..bytes_read]);
                let hit = {
                    let mut validate = |cand: &str| -> bool {
                        if let Ok(pass) = Passphrase::from_input(cand) {
                            let dec = PageDecryptor::new(pass.as_slice(), salt);
                            if dec.decrypt_page(1, page1).is_ok() {
                                *found = Some(cand.to_ascii_lowercase());
                                return true;
                            }
                        }
                        false
                    };
                    scan_chunk(&data, scanner, &mut validate)
                };
                if hit {
                    return Ok(true);
                }
                if scanner.limit_hit {
                    return Ok(false);
                }
                let keep = data.len().min(OVERLAP);
                carry.clear();
                carry.extend_from_slice(&data[data.len() - keep..]);
                offset += bytes_read;
            } else {
                carry.clear();
                offset += want;
            }
        }
        Ok(false)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn find_ascii_hex_key() {
        let data = b"junk\0abcdef0123456789abcdef0123456789\0tail";
        let got = find_hex_key_candidates(data);
        assert!(got.iter().any(|s| s == "abcdef0123456789abcdef0123456789"));
    }

    #[test]
    fn find_utf16_hex_key() {
        let key = "ABCDEF0123456789ABCDEF0123456789";
        let mut data: Vec<u8> = Vec::new();
        for b in b"before" {
            data.push(*b);
            data.push(0);
        }
        for ch in key.bytes() {
            data.push(ch);
            data.push(0);
        }
        let got = find_hex_key_candidates(&data);
        assert!(got.iter().any(|s| s == "abcdef0123456789abcdef0123456789"));
    }

    #[test]
    fn ignore_short_runs() {
        let data = b"abc123\0 0123456789abcdef";
        assert!(find_hex_key_candidates(data).is_empty());
    }
}
