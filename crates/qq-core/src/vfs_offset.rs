//! 只读 SQLite VFS：跳过原始库前 1024 字节，并按需解密 SQLCipher 4 页。
//! 不支持写入（xWrite/xTruncate 返回 SQLITE_READONLY），不创建 -wal/-shm/-journal。

use std::collections::HashMap;
use std::ffi::{CStr, CString};
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::os::raw::{c_char, c_int, c_void};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use rusqlite::ffi;

use crate::error::{CoreError, CoreResult};
use crate::nt_sqlcipher::{PageDecryptor, CIPHER_PAGE_SIZE, NT_HEADER_LEN};

#[derive(Debug, Clone)]
pub enum VfsError {
    HmacFail(u32),
    Io(String),
    BadFile(String),
}

impl std::fmt::Display for VfsError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            VfsError::HmacFail(p) => write!(f, "第 {} 页 HMAC 校验失败", p),
            VfsError::Io(m) => write!(f, "读取错误: {}", m),
            VfsError::BadFile(m) => write!(f, "文件异常: {}", m),
        }
    }
}

/// VFS 错误旁路通道：记录**最近一次**错误与自上次 take 以来的错误次数。
/// 记录最近错误（而非首个）可避免早先已被容错跳过的坏页错误残留，
/// 导致后续失败被误报为旧页号。
#[derive(Default)]
pub struct VfsState {
    last: Mutex<Option<VfsError>>,
    count: AtomicU64,
}

impl VfsState {
    pub fn set(&self, e: VfsError) {
        self.count.fetch_add(1, Ordering::Relaxed);
        if let Ok(mut g) = self.last.lock() {
            *g = Some(e);
        }
    }
    pub fn take_last(&self) -> Option<VfsError> {
        self.count.store(0, Ordering::Relaxed);
        self.last.lock().ok().and_then(|mut g| g.take())
    }
    /// 取出最近错误及累计次数（并清空）。
    pub fn take_with_count(&self) -> Option<(VfsError, u64)> {
        let n = self.count.swap(0, Ordering::Relaxed);
        self.last
            .lock()
            .ok()
            .and_then(|mut g| g.take())
            .map(|e| (e, n.max(1)))
    }
    pub fn clear(&self) {
        self.count.store(0, Ordering::Relaxed);
        if let Ok(mut g) = self.last.lock() {
            *g = None;
        }
    }
}

struct VfsConfig {
    decryptor: Arc<PageDecryptor>,
    state: Arc<VfsState>,
}

pub struct OffsetVfs {
    ptr: *mut ffi::sqlite3_vfs,
    config_ptr: *const VfsConfig,
    name: String,
    _cname: CString,
    _config: Arc<VfsConfig>,
    _state: Arc<VfsState>,
}

unsafe impl Send for OffsetVfs {}

static NEXT_VFS_ID: AtomicU64 = AtomicU64::new(1);

impl OffsetVfs {
    pub fn register(
        decryptor: Arc<PageDecryptor>,
        _path: &Path,
    ) -> CoreResult<(Self, Arc<VfsState>)> {
        unsafe {
            ffi::sqlite3_initialize();
        }
        let id = NEXT_VFS_ID.fetch_add(1, Ordering::Relaxed);
        let name = format!("ntdec-{}-{}", std::process::id(), id);
        let cname = CString::new(name.clone())
            .map_err(|_| CoreError::NotNtDatabase("VFS 名称无效".into()))?;
        let state = Arc::new(VfsState::default());
        let config = Arc::new(VfsConfig {
            decryptor,
            state: state.clone(),
        });
        let config_ptr = Arc::as_ptr(&config);
        // 临时文件委托给默认 VFS：szOsFile 需容纳二者中较大的文件结构
        let dflt_sz = unsafe {
            let d = ffi::sqlite3_vfs_find(std::ptr::null());
            if d.is_null() {
                0
            } else {
                (*d).szOsFile
            }
        };
        let sz_os_file = (std::mem::size_of::<OffsetFile>() as c_int).max(dflt_sz);
        let vfs = Box::new(ffi::sqlite3_vfs {
            iVersion: 2,
            szOsFile: sz_os_file,
            mxPathname: 4096,
            pNext: std::ptr::null_mut(),
            zName: cname.as_ptr(),
            pAppData: config_ptr as *mut c_void,
            xOpen: Some(vfs_x_open),
            xDelete: Some(vfs_x_delete),
            xAccess: Some(vfs_x_access),
            xFullPathname: Some(vfs_x_fullpathname),
            xDlOpen: None,
            xDlError: None,
            xDlSym: None,
            xDlClose: None,
            xRandomness: Some(vfs_x_randomness),
            xSleep: Some(vfs_x_sleep),
            xCurrentTime: Some(vfs_x_current_time),
            xGetLastError: Some(vfs_x_get_last_error),
            xCurrentTimeInt64: Some(vfs_x_current_time_int64),
            xSetSystemCall: None,
            xGetSystemCall: None,
            xNextSystemCall: None,
        });
        let ptr = Box::into_raw(vfs);
        let rc = unsafe { ffi::sqlite3_vfs_register(ptr, 0) };
        if rc != ffi::SQLITE_OK {
            unsafe {
                drop(Box::from_raw(ptr));
            }
            return Err(CoreError::Sqlite(rusqlite::Error::SqliteFailure(
                rusqlite::ffi::Error::new(rc),
                Some("注册解密 VFS 失败".into()),
            )));
        }
        Ok((
            Self {
                ptr,
                config_ptr,
                name,
                _cname: cname,
                _config: config,
                _state: state.clone(),
            },
            state,
        ))
    }

    pub fn name(&self) -> &str {
        &self.name
    }
}

impl Drop for OffsetVfs {
    fn drop(&mut self) {
        unsafe {
            ffi::sqlite3_vfs_unregister(self.ptr);
            drop(Box::from_raw(self.ptr));
        }
        let _ = self.config_ptr;
    }
}

struct PageCache {
    map: HashMap<u32, Arc<[u8; CIPHER_PAGE_SIZE]>>,
    order: Vec<u32>,
}

impl PageCache {
    fn new() -> Self {
        Self {
            map: HashMap::new(),
            order: Vec::new(),
        }
    }
    fn get(&self, pgno: u32) -> Option<Arc<[u8; CIPHER_PAGE_SIZE]>> {
        self.map.get(&pgno).cloned()
    }
    fn insert(&mut self, pgno: u32, page: Arc<[u8; CIPHER_PAGE_SIZE]>) {
        if !self.map.contains_key(&pgno) {
            self.order.push(pgno);
            if self.order.len() > 64 {
                let old = self.order.remove(0);
                self.map.remove(&old);
            }
        }
        self.map.insert(pgno, page);
    }
}

#[repr(C)]
struct OffsetFile {
    base: ffi::sqlite3_file,
    file: Option<File>,
    config: Option<Arc<VfsConfig>>,
    db_len: u64,
    cache: Mutex<PageCache>,
}

static OFFSET_IO_METHODS: ffi::sqlite3_io_methods = ffi::sqlite3_io_methods {
    iVersion: 1,
    xClose: Some(io_close),
    xRead: Some(io_read),
    xWrite: Some(io_write),
    xTruncate: Some(io_truncate),
    xSync: Some(io_sync),
    xFileSize: Some(io_file_size),
    xLock: Some(io_lock),
    xUnlock: Some(io_unlock),
    xCheckReservedLock: Some(io_check_reserved_lock),
    xFileControl: Some(io_file_control),
    xSectorSize: Some(io_sector_size),
    xDeviceCharacteristics: Some(io_device_characteristics),
    xShmMap: Some(io_shm_map),
    xShmLock: Some(io_shm_lock),
    xShmBarrier: Some(io_shm_barrier),
    xShmUnmap: Some(io_shm_unmap),
    xFetch: None,
    xUnfetch: None,
};

/// 用默认 VFS 打开临时文件。默认 VFS 的 xOpen 会把自身的 pMethods 写入 `file`，
/// 之后 SQLite 直接通过该方法表读写/关闭，不再经过本 VFS 的 io 方法。
unsafe fn open_temp_with_default(
    vfs: *mut ffi::sqlite3_vfs,
    z_name: *const c_char,
    file: *mut ffi::sqlite3_file,
    flags: c_int,
    p_out_flags: *mut c_int,
) -> c_int {
    let dflt = ffi::sqlite3_vfs_find(std::ptr::null());
    // 默认 VFS 不能是自身，且其文件结构须能放进本 VFS 预留的空间
    if dflt.is_null() || dflt == vfs || (*dflt).szOsFile > (*vfs).szOsFile {
        return ffi::SQLITE_CANTOPEN;
    }
    match (*dflt).xOpen {
        Some(open) => open(dflt, z_name, file, flags, p_out_flags),
        None => ffi::SQLITE_CANTOPEN,
    }
}

unsafe extern "C" fn vfs_x_open(
    vfs: *mut ffi::sqlite3_vfs,
    z_name: *const c_char,
    file: *mut ffi::sqlite3_file,
    flags: c_int,
    p_out_flags: *mut c_int,
) -> c_int {
    if file.is_null() || vfs.is_null() {
        return ffi::SQLITE_CANTOPEN;
    }
    let is_main = flags & ffi::SQLITE_OPEN_MAIN_DB != 0;
    if !is_main {
        // 临时库/临时日志/子日志（排序溢出、大 IN 临时表等）委托默认 VFS；
        // 它们与主库无关，不涉及解密。其余 sidecar（-wal/-journal 等）仍拒绝。
        const TEMP_MASK: c_int = ffi::SQLITE_OPEN_TEMP_DB
            | ffi::SQLITE_OPEN_TEMP_JOURNAL
            | ffi::SQLITE_OPEN_TRANSIENT_DB
            | ffi::SQLITE_OPEN_SUBJOURNAL;
        if flags & TEMP_MASK != 0 {
            return open_temp_with_default(vfs, z_name, file, flags, p_out_flags);
        }
        return ffi::SQLITE_CANTOPEN;
    }
    if z_name.is_null() {
        return ffi::SQLITE_CANTOPEN;
    }
    let name = CStr::from_ptr(z_name).to_string_lossy().to_string();
    // 传递进来的可能是 URI（file:...?immutable=1）或普通路径
    let path_str = strip_uri(&name);
    let path = PathBuf::from(&path_str);
    let file_handle = match File::open(&path) {
        Ok(f) => f,
        Err(_) => return ffi::SQLITE_CANTOPEN,
    };
    let meta = match file_handle.metadata() {
        Ok(m) => m,
        Err(_) => return ffi::SQLITE_IOERR_FSTAT,
    };
    let len = meta.len();
    if len < NT_HEADER_LEN + CIPHER_PAGE_SIZE as u64 {
        return ffi::SQLITE_NOTADB;
    }
    let db_len = len - NT_HEADER_LEN;
    let cfg_ptr = (*vfs).pAppData as *const VfsConfig;
    if cfg_ptr.is_null() {
        return ffi::SQLITE_CANTOPEN;
    }
    let config = {
        Arc::increment_strong_count(cfg_ptr);
        Arc::from_raw(cfg_ptr)
    };
    let f = &mut *(file as *mut OffsetFile);
    std::ptr::write(
        f,
        OffsetFile {
            base: ffi::sqlite3_file {
                pMethods: &OFFSET_IO_METHODS,
            },
            file: Some(file_handle),
            config: Some(config),
            db_len,
            cache: Mutex::new(PageCache::new()),
        },
    );
    if !p_out_flags.is_null() {
        *p_out_flags = flags | ffi::SQLITE_OPEN_READONLY;
    }
    ffi::SQLITE_OK
}

fn strip_uri(name: &str) -> String {
    // 普通路径直接原样返回：SQLite 已对 file: URI 做过百分号解码，
    // 这里再解码会破坏文件名中字面的 %xx（例如目录名 `a%20b`）。
    if let Some(rest) = name.strip_prefix("file:") {
        let rest = match rest.find('?') {
            Some(q) => &rest[..q],
            None => rest,
        };
        let rest = rest.strip_prefix("//").unwrap_or(rest);
        return percent_decode(rest);
    }
    name.to_string()
}

fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let h = (bytes[i + 1] as char).to_digit(16);
            let l = (bytes[i + 2] as char).to_digit(16);
            if let (Some(h), Some(l)) = (h, l) {
                out.push(((h << 4) | l) as u8);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).to_string()
}

unsafe extern "C" fn vfs_x_delete(
    _vfs: *mut ffi::sqlite3_vfs,
    _name: *const c_char,
    _sync: c_int,
) -> c_int {
    ffi::SQLITE_READONLY
}

unsafe extern "C" fn vfs_x_access(
    _vfs: *mut ffi::sqlite3_vfs,
    name: *const c_char,
    flags: c_int,
    out: *mut c_int,
) -> c_int {
    if name.is_null() || out.is_null() {
        return ffi::SQLITE_IOERR_ACCESS;
    }
    let s = CStr::from_ptr(name).to_string_lossy().to_string();
    let p = PathBuf::from(strip_uri(&s));
    let exists = p.exists();
    let ok = if flags == ffi::SQLITE_ACCESS_EXISTS {
        exists
    } else if exists {
        File::open(&p).is_ok()
    } else {
        false
    };
    *out = if ok { 1 } else { 0 };
    ffi::SQLITE_OK
}

unsafe extern "C" fn vfs_x_fullpathname(
    _vfs: *mut ffi::sqlite3_vfs,
    name: *const c_char,
    n_out: c_int,
    z_out: *mut c_char,
) -> c_int {
    if name.is_null() || z_out.is_null() || n_out <= 0 {
        return ffi::SQLITE_CANTOPEN;
    }
    let s = CStr::from_ptr(name).to_string_lossy().to_string();
    let abs = if s.starts_with("file:") {
        // 保留 URI，供 xOpen 解析
        s
    } else {
        let p = Path::new(&s);
        let ap = if p.is_absolute() {
            p.to_path_buf()
        } else {
            std::env::current_dir().unwrap_or_default().join(p)
        };
        ap.to_string_lossy().to_string()
    };
    let bytes = abs.as_bytes();
    if bytes.len() + 1 > n_out as usize {
        return ffi::SQLITE_CANTOPEN;
    }
    std::ptr::copy_nonoverlapping(bytes.as_ptr() as *const c_char, z_out, bytes.len());
    *z_out.add(bytes.len()) = 0;
    ffi::SQLITE_OK
}

unsafe extern "C" fn vfs_x_randomness(
    _vfs: *mut ffi::sqlite3_vfs,
    n: c_int,
    out: *mut c_char,
) -> c_int {
    if out.is_null() || n <= 0 {
        return 0;
    }
    let mut seed = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0x9e3779b97f4a7c15)
        ^ (&n as *const _ as usize as u64)
        ^ NEXT_VFS_ID.load(Ordering::Relaxed);
    for i in 0..n as usize {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        *out.add(i) = (seed & 0xff) as c_char;
    }
    n
}

unsafe extern "C" fn vfs_x_sleep(_vfs: *mut ffi::sqlite3_vfs, us: c_int) -> c_int {
    if us > 0 {
        std::thread::sleep(std::time::Duration::from_micros(us as u64));
    }
    0
}

unsafe extern "C" fn vfs_x_current_time(_vfs: *mut ffi::sqlite3_vfs, out: *mut f64) -> c_int {
    if out.is_null() {
        return ffi::SQLITE_OK;
    }
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0);
    *out = 2440587.5 + secs / 86400.0;
    ffi::SQLITE_OK
}

unsafe extern "C" fn vfs_x_current_time_int64(
    _vfs: *mut ffi::sqlite3_vfs,
    out: *mut ffi::sqlite3_int64,
) -> c_int {
    if out.is_null() {
        return ffi::SQLITE_OK;
    }
    let ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0);
    *out = 210866760000000i64.saturating_add(ms);
    ffi::SQLITE_OK
}

unsafe extern "C" fn vfs_x_get_last_error(
    _vfs: *mut ffi::sqlite3_vfs,
    _n: c_int,
    _buf: *mut c_char,
) -> c_int {
    0
}

unsafe extern "C" fn io_close(file: *mut ffi::sqlite3_file) -> c_int {
    if !file.is_null() {
        let f = file as *mut OffsetFile;
        std::ptr::drop_in_place(f);
    }
    ffi::SQLITE_OK
}

fn read_decrypted_page(f: &mut OffsetFile, pgno: u32) -> Result<Arc<[u8; CIPHER_PAGE_SIZE]>, i32> {
    {
        let cache = match f.cache.lock() {
            Ok(g) => g,
            Err(_) => return Err(ffi::SQLITE_IOERR_READ),
        };
        if let Some(p) = cache.get(pgno) {
            return Ok(p);
        }
    }
    let config = match f.config.as_ref() {
        Some(c) => c.clone(),
        None => return Err(ffi::SQLITE_IOERR_READ),
    };
    let file_opt = match f.file.as_mut() {
        Some(file) => file,
        None => return Err(ffi::SQLITE_IOERR_READ),
    };
    let offset = NT_HEADER_LEN + (pgno as u64 - 1) * CIPHER_PAGE_SIZE as u64;
    if offset + CIPHER_PAGE_SIZE as u64 > NT_HEADER_LEN + f.db_len {
        config
            .state
            .set(VfsError::BadFile(format!("页 {} 超出文件范围", pgno)));
        return Err(ffi::SQLITE_IOERR_READ);
    }
    let mut raw = [0u8; CIPHER_PAGE_SIZE];
    if let Err(e) = file_opt
        .seek(SeekFrom::Start(offset))
        .and_then(|_| file_opt.read_exact(&mut raw))
    {
        config.state.set(VfsError::Io(e.to_string()));
        return Err(ffi::SQLITE_IOERR_READ);
    }
    match config.decryptor.decrypt_page(pgno, &raw) {
        Ok(page) => {
            let arc: Arc<[u8; CIPHER_PAGE_SIZE]> = Arc::new(page);
            if let Ok(mut cache) = f.cache.lock() {
                cache.insert(pgno, arc.clone());
            }
            Ok(arc)
        }
        Err(pg) => {
            config.state.set(VfsError::HmacFail(pg));
            Err(ffi::SQLITE_IOERR_READ)
        }
    }
}

unsafe extern "C" fn io_read(
    file: *mut ffi::sqlite3_file,
    buf: *mut c_void,
    amt: c_int,
    ofst: ffi::sqlite3_int64,
) -> c_int {
    if file.is_null() || buf.is_null() || amt < 0 || ofst < 0 {
        return ffi::SQLITE_IOERR_READ;
    }
    let f = &mut *(file as *mut OffsetFile);
    let db_len = f.db_len;
    let mut remaining = amt as usize;
    let mut dst = buf as *mut u8;
    let mut pos = ofst as u64;
    let mut short = false;
    if pos >= db_len {
        std::ptr::write_bytes(dst, 0, remaining);
        return ffi::SQLITE_IOERR_SHORT_READ;
    }
    while remaining > 0 {
        if pos >= db_len {
            std::ptr::write_bytes(dst, 0, remaining);
            short = true;
            break;
        }
        let pgno = (pos / CIPHER_PAGE_SIZE as u64) as u32 + 1;
        let in_page = (pos % CIPHER_PAGE_SIZE as u64) as usize;
        let page = match read_decrypted_page(f, pgno) {
            Ok(p) => p,
            Err(code) => return code,
        };
        let avail_page = CIPHER_PAGE_SIZE - in_page;
        let avail_file = (db_len - pos) as usize;
        let n = remaining.min(avail_page).min(avail_file);
        std::ptr::copy_nonoverlapping(page.as_ptr().add(in_page), dst, n);
        dst = dst.add(n);
        pos += n as u64;
        remaining -= n;
        if n < avail_page && remaining > 0 && avail_file == n {
            // 文件尾不足一页，余下填零
            std::ptr::write_bytes(dst, 0, remaining);
            short = true;
            break;
        }
    }
    if short {
        ffi::SQLITE_IOERR_SHORT_READ
    } else {
        ffi::SQLITE_OK
    }
}

unsafe extern "C" fn io_write(
    _file: *mut ffi::sqlite3_file,
    _buf: *const c_void,
    _amt: c_int,
    _ofst: ffi::sqlite3_int64,
) -> c_int {
    ffi::SQLITE_READONLY
}
unsafe extern "C" fn io_truncate(
    _file: *mut ffi::sqlite3_file,
    _size: ffi::sqlite3_int64,
) -> c_int {
    ffi::SQLITE_READONLY
}
unsafe extern "C" fn io_sync(_file: *mut ffi::sqlite3_file, _flags: c_int) -> c_int {
    ffi::SQLITE_OK
}
unsafe extern "C" fn io_file_size(
    file: *mut ffi::sqlite3_file,
    out: *mut ffi::sqlite3_int64,
) -> c_int {
    if file.is_null() || out.is_null() {
        return ffi::SQLITE_IOERR_FSTAT;
    }
    let f = &*(file as *mut OffsetFile);
    *out = f.db_len as ffi::sqlite3_int64;
    ffi::SQLITE_OK
}
unsafe extern "C" fn io_lock(_file: *mut ffi::sqlite3_file, _level: c_int) -> c_int {
    ffi::SQLITE_OK
}
unsafe extern "C" fn io_unlock(_file: *mut ffi::sqlite3_file, _level: c_int) -> c_int {
    ffi::SQLITE_OK
}
unsafe extern "C" fn io_check_reserved_lock(
    _file: *mut ffi::sqlite3_file,
    out: *mut c_int,
) -> c_int {
    if !out.is_null() {
        *out = 0;
    }
    ffi::SQLITE_OK
}
unsafe extern "C" fn io_file_control(
    _file: *mut ffi::sqlite3_file,
    _op: c_int,
    _arg: *mut c_void,
) -> c_int {
    ffi::SQLITE_NOTFOUND
}
unsafe extern "C" fn io_sector_size(_file: *mut ffi::sqlite3_file) -> c_int {
    CIPHER_PAGE_SIZE as c_int
}
unsafe extern "C" fn io_device_characteristics(_file: *mut ffi::sqlite3_file) -> c_int {
    ffi::SQLITE_IOCAP_IMMUTABLE | ffi::SQLITE_IOCAP_ATOMIC4K
}
unsafe extern "C" fn io_shm_map(
    _file: *mut ffi::sqlite3_file,
    _pg: c_int,
    _pgsz: c_int,
    _extend: c_int,
    _out: *mut *mut c_void,
) -> c_int {
    ffi::SQLITE_READONLY
}
unsafe extern "C" fn io_shm_lock(
    _file: *mut ffi::sqlite3_file,
    _off: c_int,
    _n: c_int,
    _flags: c_int,
) -> c_int {
    ffi::SQLITE_READONLY
}
unsafe extern "C" fn io_shm_barrier(_file: *mut ffi::sqlite3_file) {}
unsafe extern "C" fn io_shm_unmap(_file: *mut ffi::sqlite3_file, _delete: c_int) -> c_int {
    ffi::SQLITE_OK
}
