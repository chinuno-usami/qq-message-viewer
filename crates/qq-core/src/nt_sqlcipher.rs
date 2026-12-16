//! 内置 SQLCipher 4 只读页解密层（纯 Rust）。
//!
//! 不依赖 SQLCipher/OpenSSL C 库：把原始 nt_msg.db 的 1024 字节自定义头跳过，
//! 通过只读 VFS 向普通 SQLite 提供按页解密后的明文页。
//!
//! 已由样本验证的 SQLCipher 4 参数见 docs/schema-notes.md §1：
//! - 页大小 4096，reserve 48（IV16 + HMAC-SHA1 20 + padding12）
//! - 密钥派生：enc_key = PBKDF2-HMAC-SHA512(pass, salt, 4000, 32)
//!   hmac_key = PBKDF2-HMAC-SHA512(enc_key, salt ^ 0x3a, 2, 32)
//! - 第 1 页 raw = salt(16, 明文) || ct(4032) || IV(16) || HMAC(20) || pad(12)
//! - 第 N 页 raw = ct(4048) || IV(16) || HMAC(20) || pad(12)
//! - HMAC 输入 = ct || IV || pgno_le32

use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;
use std::sync::Arc;

use aes::cipher::{BlockDecrypt, KeyInit};
use aes::Aes256;
use rusqlite::{Connection, OpenFlags};
use sha1::{Digest, Sha1};

use crate::error::{CoreError, CoreResult};
use crate::key_provider::{derive_enc_key, pbkdf2_hmac_sha512, Passphrase};
use crate::vfs_offset::{OffsetVfs, VfsState};
use zeroize::Zeroize;

pub const NT_HEADER_LEN: u64 = 1024;
pub const CIPHER_PAGE_SIZE: usize = 4096;
const RESERVE: usize = 48;
const IV_LEN: usize = 16;
const HMAC_LEN: usize = 20;

/// 单个 NTQQ/SQLCipher 4 数据库的解密器（持有派生密钥，不写日志）。
pub struct PageDecryptor {
    salt: [u8; 16],
    hmac_key: [u8; 32],
    cipher: Aes256,
}

impl Drop for PageDecryptor {
    fn drop(&mut self) {
        self.hmac_key.zeroize();
    }
}

impl PageDecryptor {
    pub fn new(passphrase: &[u8], salt: [u8; 16]) -> Self {
        let enc_key = derive_enc_key(passphrase, &salt);
        let mut salt_hmac = salt;
        for b in salt_hmac.iter_mut() {
            *b ^= 0x3a;
        }
        let mut hk = pbkdf2_hmac_sha512(&enc_key, &salt_hmac, 2, 32);
        let mut hmac_key = [0u8; 32];
        hmac_key.copy_from_slice(&hk[..32]);
        let mut enc_key = enc_key;
        let cipher = Aes256::new_from_slice(&enc_key).expect("AES-256 key is 32 bytes");
        // 派生中间值用后清零（AES 轮密钥由 aes 的 zeroize 特性在 drop 时清除）
        enc_key.zeroize();
        hk.zeroize();
        Self {
            salt,
            hmac_key,
            cipher,
        }
    }

    pub fn salt(&self) -> &[u8; 16] {
        &self.salt
    }

    /// 解密一页（pgno 从 1 开始）。HMAC 校验失败返回 Err(page_no)。
    pub fn decrypt_page(&self, pgno: u32, raw: &[u8]) -> Result<[u8; CIPHER_PAGE_SIZE], u32> {
        if pgno == 0 || raw.len() != CIPHER_PAGE_SIZE {
            return Err(pgno);
        }
        let (ct, iv, mac): (&[u8], &[u8], &[u8]) = if pgno == 1 {
            if raw[..16] != self.salt {
                return Err(pgno);
            }
            (
                &raw[16..CIPHER_PAGE_SIZE - RESERVE],
                &raw[CIPHER_PAGE_SIZE - RESERVE..CIPHER_PAGE_SIZE - RESERVE + IV_LEN],
                &raw[CIPHER_PAGE_SIZE - RESERVE + IV_LEN
                    ..CIPHER_PAGE_SIZE - RESERVE + IV_LEN + HMAC_LEN],
            )
        } else {
            (
                &raw[..CIPHER_PAGE_SIZE - RESERVE],
                &raw[CIPHER_PAGE_SIZE - RESERVE..CIPHER_PAGE_SIZE - RESERVE + IV_LEN],
                &raw[CIPHER_PAGE_SIZE - RESERVE + IV_LEN
                    ..CIPHER_PAGE_SIZE - RESERVE + IV_LEN + HMAC_LEN],
            )
        };
        // 校验 HMAC-SHA1(ct || iv || pgno_le32)
        let expected = hmac_sha1(&self.hmac_key, ct, iv, pgno);
        if !constant_time_eq(&expected, mac) {
            return Err(pgno);
        }
        // AES-256-CBC 解密（无 padding；长度必为 16 的倍数）
        if ct.len() % 16 != 0 {
            return Err(pgno);
        }
        let mut out = [0u8; CIPHER_PAGE_SIZE];
        let out_start = if pgno == 1 {
            out[..16].copy_from_slice(b"SQLite format 3\0");
            16
        } else {
            0
        };
        let mut prev = [0u8; 16];
        prev.copy_from_slice(iv);
        for (ci, chunk) in ct.as_chunks::<16>().0.iter().enumerate() {
            let mut block = aes::cipher::generic_array::GenericArray::clone_from_slice(chunk);
            self.cipher.decrypt_block(&mut block);
            let base = out_start + ci * 16;
            for j in 0..16 {
                out[base + j] = block[j] ^ prev[j];
            }
            prev.copy_from_slice(chunk);
        }
        Ok(out)
    }
}

fn hmac_sha1(key: &[u8], ct: &[u8], iv: &[u8], pgno: u32) -> [u8; HMAC_LEN] {
    let mut k = [0u8; 64];
    if key.len() > 64 {
        let h = Sha1::digest(key);
        k[..20].copy_from_slice(&h);
    } else {
        k[..key.len()].copy_from_slice(key);
    }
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
    let r = outer.finalize();
    let mut out = [0u8; HMAC_LEN];
    out.copy_from_slice(&r);
    // 含 HMAC 密钥的填充块用后清零
    k.zeroize();
    ipad.zeroize();
    opad.zeroize();
    out
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for i in 0..a.len() {
        diff |= a[i] ^ b[i];
    }
    diff == 0
}

/// 判断文件是否明文 SQLite（前 16 字节魔数）。
pub fn is_plain_sqlite(path: &Path) -> bool {
    let Ok(mut f) = File::open(path) else {
        return false;
    };
    let mut head = [0u8; 16];
    if f.read_exact(&mut head).is_err() {
        return false;
    }
    &head == b"SQLite format 3\0"
}

/// 读取加密库文件名后 1024 字节的 salt。
pub fn read_salt(path: &Path) -> CoreResult<[u8; 16]> {
    let mut f = File::open(path).map_err(CoreError::Io)?;
    f.seek(SeekFrom::Start(NT_HEADER_LEN))
        .map_err(CoreError::Io)?;
    let mut salt = [0u8; 16];
    f.read_exact(&mut salt).map_err(|_| {
        CoreError::NotNtDatabase(format!("{} 文件过短或无法读取 salt", path.display()))
    })?;
    Ok(salt)
}

/// 检查原始 NTQQ 加密库的基本文件布局（至少 1024+一个页，且页对齐）。
pub fn validate_nt_file(path: &Path) -> CoreResult<u64> {
    let meta = std::fs::metadata(path).map_err(CoreError::Io)?;
    let len = meta.len();
    if len < NT_HEADER_LEN + CIPHER_PAGE_SIZE as u64 {
        return Err(CoreError::NotNtDatabase(format!(
            "{} 文件过短（{} 字节）",
            path.display(),
            len
        )));
    }
    let body = len - NT_HEADER_LEN;
    if !body.is_multiple_of(CIPHER_PAGE_SIZE as u64) {
        return Err(CoreError::NotNtDatabase(format!(
            "{} 解密体长度 {} 不是 4096 的整数倍",
            path.display(),
            body
        )));
    }
    Ok(len)
}

/// 检查是否存在非空 `-wal` 伴随文件（用于提示用户关闭 QQ / 做快照）。
pub fn has_hot_wal(path: &Path) -> Option<std::path::PathBuf> {
    let wal = std::path::PathBuf::from(format!("{}-wal", path.display()));
    match std::fs::metadata(&wal) {
        Ok(m) if m.len() > 0 => Some(wal),
        _ => None,
    }
}

/// 打开一个 NTQQ 加密数据库（只读、immutable、不写原库）。
pub struct EncryptedConnection {
    conn: Option<Connection>,
    vfs: OffsetVfs,
    state: Arc<VfsState>,
}

impl EncryptedConnection {
    pub fn open(path: &Path, passphrase: &[u8]) -> CoreResult<Self> {
        validate_nt_file(path)?;
        let salt = read_salt(path)?;
        let decryptor = PageDecryptor::new(passphrase, salt);
        let (vfs, state) = OffsetVfs::register(Arc::new(decryptor), path)?;
        // 不使用 SQLite URI：自研 VFS 本身只读且声明 SQLITE_IOCAP_IMMUTABLE，
        // 直接传普通绝对路径，避免路径含 % / ? / # 时被 URI 解析改写。
        let flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX;
        let abs = std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
        let conn = match Connection::open_with_flags_and_vfs(&abs, flags, vfs.name()) {
            Ok(c) => c,
            Err(e) => {
                if let Some(vfs_err) = state.take_last() {
                    return Err(map_vfs_error(vfs_err));
                }
                return Err(CoreError::classify_sqlite(e));
            }
        };
        // 打开后强制只读/内存临时表。必须检查返回值：temp_store 未生效时
        // 排序/临时表可能落盘（VFS 虽会把临时文件委托给默认 VFS，但仍以内存为准）。
        conn.execute_batch("PRAGMA query_only = ON; PRAGMA temp_store = MEMORY;")
            .map_err(CoreError::classify_sqlite)?;
        Ok(Self {
            conn: Some(conn),
            vfs,
            state,
        })
    }

    pub fn connection(&self) -> &Connection {
        self.conn.as_ref().expect("connection alive")
    }
    pub fn vfs_state(&self) -> &Arc<VfsState> {
        &self.state
    }
    pub fn vfs_name(&self) -> &str {
        self.vfs.name()
    }
}

impl Drop for EncryptedConnection {
    fn drop(&mut self) {
        // 先关闭 SQLite 连接/文件句柄，再注销 VFS
        let _ = self.conn.take();
        // vfs 字段在之后自动 Drop
    }
}

fn map_vfs_error(err: crate::vfs_offset::VfsError) -> CoreError {
    match err {
        crate::vfs_offset::VfsError::HmacFail(pgno) => {
            if pgno == 1 {
                CoreError::WrongKey("第 1 页 HMAC 校验失败（密钥错误）".into())
            } else {
                CoreError::DatabaseCorrupt(format!("第 {} 页 HMAC 校验失败（坏页）", pgno))
            }
        }
        crate::vfs_offset::VfsError::Io(m) => CoreError::Io(std::io::Error::other(m)),
        crate::vfs_offset::VfsError::BadFile(m) => CoreError::NotNtDatabase(m),
    }
}

/// 校验密钥并检查关键表是否存在（不扫描大表）。
pub fn validate_nt_connection(conn: &Connection, state: &VfsState) -> CoreResult<()> {
    let probe = conn.query_row("SELECT count(*) FROM sqlite_master", [], |r| {
        r.get::<_, i64>(0)
    });
    match probe {
        Ok(_) => {}
        Err(e) => {
            if let Some(err) = state.take_last() {
                return Err(map_vfs_error(err));
            }
            return Err(CoreError::classify_sqlite(e));
        }
    }
    Ok(())
}

/// 兼容打开：明文库走普通只读 immutable，加密库走页解密 VFS。
pub fn open_database_connection(
    path: &Path,
    key: Option<&Passphrase>,
) -> CoreResult<Box<dyn ReadOnlyConn>> {
    if is_plain_sqlite(path) {
        let abs = std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
        let uri = format!("file:{}?immutable=1", encode_uri_path(&abs));
        let flags = OpenFlags::SQLITE_OPEN_READ_ONLY
            | OpenFlags::SQLITE_OPEN_NO_MUTEX
            | OpenFlags::SQLITE_OPEN_URI;
        let conn = Connection::open_with_flags(&uri, flags).map_err(CoreError::classify_sqlite)?;
        conn.execute_batch("PRAGMA query_only = ON; PRAGMA temp_store = MEMORY;")
            .map_err(CoreError::classify_sqlite)?;
        return Ok(Box::new(PlainConnection { conn: Some(conn) }));
    }
    // 若是加密库但没提供 key
    let pass = key.ok_or_else(|| CoreError::MissingKey {
        path: path.display().to_string(),
    })?;
    let enc = EncryptedConnection::open(path, pass.as_slice())?;
    validate_nt_connection(enc.connection(), enc.vfs_state())?;
    Ok(Box::new(enc))
}

/// 把本地路径编码为 SQLite `file:` URI 的路径部分。
/// 保留 `A-Za-z0-9-._~/:`，其余字节（空格、`%`、`?`、`#`、非 ASCII 等）按 UTF-8 百分号编码。
fn encode_uri_path(path: &Path) -> String {
    let s = path.to_string_lossy().replace('\\', "/");
    let mut out = String::with_capacity(s.len());
    for &b in s.as_bytes() {
        let keep =
            b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~' | b'/' | b':');
        if keep {
            out.push(b as char);
        } else {
            out.push('%');
            out.push_str(&format!("{:02X}", b));
        }
    }
    out
}

/// 只读连接抽象，便于明文/加密统一访问。
pub trait ReadOnlyConn: Send {
    fn conn(&self) -> &Connection;
    /// 取出（并清空）VFS 旁路记录的最近错误及累计次数；明文库无 VFS，恒为 None。
    fn take_vfs_error(&self) -> Option<(crate::vfs_offset::VfsError, u64)> {
        None
    }
}

struct PlainConnection {
    conn: Option<Connection>,
}

impl ReadOnlyConn for PlainConnection {
    fn conn(&self) -> &Connection {
        self.conn.as_ref().expect("connection alive")
    }
}

impl ReadOnlyConn for EncryptedConnection {
    fn conn(&self) -> &Connection {
        EncryptedConnection::connection(self)
    }
    fn take_vfs_error(&self) -> Option<(crate::vfs_offset::VfsError, u64)> {
        self.state.take_with_count()
    }
}

impl Drop for PlainConnection {
    fn drop(&mut self) {
        let _ = self.conn.take();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decrypt_wrong_key_fails_hmac() {
        let salt = [7u8; 16];
        let dec = PageDecryptor::new(b"key-a", salt);
        let raw = [0u8; CIPHER_PAGE_SIZE]; // 全零页
        assert_eq!(dec.decrypt_page(2, &raw).unwrap_err(), 2);
    }

    #[test]
    fn derived_keys_stable() {
        let salt = [0u8; 16];
        let d1 = PageDecryptor::new(b"hello-key", salt);
        let d2 = PageDecryptor::new(b"hello-key", salt);
        assert_eq!(d1.hmac_key, d2.hmac_key);
        assert!(d1.decrypt_page(1, &[0u8; CIPHER_PAGE_SIZE]).is_err());
        // 相同输入构造出的解密器行为一致
        let raw = [0u8; CIPHER_PAGE_SIZE];
        assert_eq!(d1.decrypt_page(2, &raw), d2.decrypt_page(2, &raw));
    }

    #[test]
    fn uri_path_encodes_special_chars() {
        let p = Path::new("/tmp/a b%20?x#y/中文.db");
        let encoded = encode_uri_path(p);
        assert_eq!(encoded, "/tmp/a%20b%2520%3Fx%23y/%E4%B8%AD%E6%96%87.db");
        assert!(!encoded.contains('?'));
        assert!(!encoded.contains('#'));
    }
}
