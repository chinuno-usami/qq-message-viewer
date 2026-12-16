//! 可选的本地密钥保存。
//!
//! Windows 使用 DPAPI（`CryptProtectData` / `CryptUnprotectData`）按当前用户加密，
//! 文件位于 `%LOCALAPPDATA%\qq-message-viewer\ntqq_key.dpapi`；明文密钥不落盘、不进日志。
//! 当前文件只有一种路径绑定格式（不兼容旧版无路径记录），密钥与数据库规范化路径绑定；
//! 数据库移动、重命名或盘符变化后，原路径的保存密钥会被忽略，需要重新输入。
//! 其他平台当前只保留内存密钥，不提供持久化（返回不支持）。

use std::path::{Path, PathBuf};

use crate::error::{CoreError, CoreResult};
use crate::key_provider::Passphrase;

#[cfg(any(windows, test))]
const FILE_MAGIC: &[u8; 8] = b"QQKEYV2\0";
#[cfg(windows)]
const FILE_NAME: &str = "ntqq_key.dpapi";
#[cfg(windows)]
const APP_DIR: &str = "qq-message-viewer";

/// 读取保存密钥的结果：密钥只在保存记录绑定到当前数据库路径时解密返回。
pub struct SavedKeyLookup {
    pub key: Option<Passphrase>,
    pub matches_path: bool,
}

/// 当前平台是否支持持久化保存密钥。
pub fn is_supported() -> bool {
    cfg!(windows)
}

/// 默认密钥文件路径（仅 Windows 有值）。
pub fn default_key_path() -> Option<PathBuf> {
    #[cfg(windows)]
    {
        let base = std::env::var_os("LOCALAPPDATA")
            .or_else(|| std::env::var_os("APPDATA"))
            .or_else(|| std::env::var_os("USERPROFILE"))?;
        Some(PathBuf::from(base).join(APP_DIR).join(FILE_NAME))
    }
    #[cfg(not(windows))]
    {
        None
    }
}

/// 已保存密钥是否明确绑定到当前数据库路径（不尝试 DPAPI 解密）。
pub fn has_saved_key_for(db_path: &Path) -> bool {
    #[cfg(windows)]
    {
        let key = path_key(db_path);
        matches!(
            read_stored(),
            Ok(Some(stored)) if stored.db_path_key == key
        )
    }
    #[cfg(not(windows))]
    {
        let _ = db_path;
        false
    }
}

/// 保存密钥并绑定到数据库路径，避免打开其他库时误覆盖或不恰当复用。
pub fn save_key_for(db_path: &Path, key: &Passphrase) -> CoreResult<PathBuf> {
    #[cfg(windows)]
    {
        let db_key = path_key(db_path);
        write_stored(&db_key, key)
    }
    #[cfg(not(windows))]
    {
        let _ = (db_path, key);
        Err(CoreError::KeyStore(
            "当前平台未启用密钥持久化（Windows 使用 DPAPI）".into(),
        ))
    }
}

/// 读取为指定数据库保存的密钥，同时返回保存记录是否绑定到当前路径。
///
/// 保存记录属于其他数据库路径时不解密也不返回密钥；数据库路径变化后需重新输入。
pub fn load_saved_key_for(db_path: &Path) -> CoreResult<SavedKeyLookup> {
    #[cfg(windows)]
    {
        let key = path_key(db_path);
        let Some(stored) = read_stored()? else {
            return Ok(SavedKeyLookup {
                key: None,
                matches_path: false,
            });
        };
        if stored.db_path_key != key {
            return Ok(SavedKeyLookup {
                key: None,
                matches_path: false,
            });
        }
        let plain = dpapi::unprotect(&stored.blob)?;
        Ok(SavedKeyLookup {
            key: Some(Passphrase::from_bytes(plain)),
            matches_path: true,
        })
    }
    #[cfg(not(windows))]
    {
        let _ = db_path;
        Ok(SavedKeyLookup {
            key: None,
            matches_path: false,
        })
    }
}

/// 路径绑定格式的文件内容（DPAPI 之外的跨平台纯数据）。
#[cfg(any(windows, test))]
struct SavedKeyFile {
    db_path_key: String,
    blob: Vec<u8>,
}

/// 归一化用于绑定数据库的 Windows 路径文本：统一分隔符、去掉扩展前缀、小写。
#[cfg(any(windows, test))]
fn normalize_path_key_text(raw: &str) -> String {
    let s = raw.replace('\\', "/");
    let s = if let Some(rest) = s.strip_prefix("//?/UNC/") {
        format!("//{rest}")
    } else if let Some(rest) = s.strip_prefix("//?/") {
        rest.to_string()
    } else {
        s
    };
    s.to_lowercase()
}

#[cfg(any(windows, test))]
fn encode_key_file(db_path_key: &str, blob: &[u8]) -> CoreResult<Vec<u8>> {
    if db_path_key.is_empty() {
        return Err(CoreError::KeyStore("数据库路径为空".into()));
    }
    if blob.is_empty() {
        return Err(CoreError::KeyStore("DPAPI 密文为空".into()));
    }
    let len = u32::try_from(db_path_key.len())
        .map_err(|_| CoreError::KeyStore("数据库路径过长".into()))?;
    let mut data = Vec::with_capacity(FILE_MAGIC.len() + 4 + db_path_key.len() + blob.len());
    data.extend_from_slice(FILE_MAGIC);
    data.extend_from_slice(&len.to_le_bytes());
    data.extend_from_slice(db_path_key.as_bytes());
    data.extend_from_slice(blob);
    Ok(data)
}

#[cfg(any(windows, test))]
fn decode_key_file(data: &[u8]) -> CoreResult<SavedKeyFile> {
    let invalid = || CoreError::KeyStore("密钥文件格式无效或已损坏".into());
    if data.len() <= FILE_MAGIC.len() || !data.starts_with(FILE_MAGIC) {
        return Err(invalid());
    }
    let rest = &data[FILE_MAGIC.len()..];
    if rest.len() <= 4 {
        return Err(invalid());
    }
    let key_len = u32::from_le_bytes([rest[0], rest[1], rest[2], rest[3]]) as usize;
    if key_len == 0 || key_len > rest.len() - 4 {
        return Err(invalid());
    }
    let key_bytes = &rest[4..4 + key_len];
    let db_path_key = std::str::from_utf8(key_bytes)
        .map_err(|_| invalid())?
        .to_string();
    let blob = rest[4 + key_len..].to_vec();
    if blob.is_empty() {
        return Err(invalid());
    }
    Ok(SavedKeyFile { db_path_key, blob })
}

#[cfg(windows)]
fn path_key(path: &Path) -> String {
    let abs = std::fs::canonicalize(path)
        .or_else(|_| std::path::absolute(path))
        .unwrap_or_else(|_| path.to_path_buf());
    normalize_path_key_text(&abs.to_string_lossy())
}

#[cfg(windows)]
fn read_stored() -> CoreResult<Option<SavedKeyFile>> {
    let Some(path) = default_key_path() else {
        return Ok(None);
    };
    let data = match std::fs::read(&path) {
        Ok(d) => d,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => {
            return Err(CoreError::KeyStore(format!(
                "读取 {} 失败: {e}",
                path.display()
            )))
        }
    };
    decode_key_file(&data)
        .map(Some)
        .map_err(|_| CoreError::KeyStore(format!("{} 格式无效或已损坏", path.display())))
}

#[cfg(windows)]
fn write_stored(db_path_key: &str, key: &Passphrase) -> CoreResult<PathBuf> {
    let path = default_key_path()
        .ok_or_else(|| CoreError::KeyStore("找不到 LOCALAPPDATA / APPDATA 目录".into()))?;
    let blob = dpapi::protect(key.as_slice())?;
    let data = encode_key_file(db_path_key, &blob)?;
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(|e| {
            CoreError::KeyStore(format!("创建配置目录 {} 失败: {e}", dir.display()))
        })?;
    }
    // 原子写入：先写同目录临时文件并落盘，再 rename 覆盖，避免中断留下损坏文件
    let tmp = path.with_extension("tmp");
    let write_tmp = || -> std::io::Result<()> {
        use std::io::Write;
        let mut f = std::fs::File::create(&tmp)?;
        f.write_all(&data)?;
        f.sync_all()
    };
    if let Err(e) = write_tmp().and_then(|_| std::fs::rename(&tmp, &path)) {
        let _ = std::fs::remove_file(&tmp);
        return Err(CoreError::KeyStore(format!(
            "写入 {} 失败: {e}",
            path.display()
        )));
    }
    Ok(path)
}

/// 删除已保存密钥（不存在视为成功）。
pub fn clear_saved_key() -> CoreResult<()> {
    #[cfg(windows)]
    {
        let Some(path) = default_key_path() else {
            return Ok(());
        };
        match std::fs::remove_file(&path) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(CoreError::KeyStore(format!(
                "删除 {} 失败: {e}",
                path.display()
            ))),
        }
    }
    #[cfg(not(windows))]
    {
        Ok(())
    }
}

#[cfg(windows)]
mod dpapi {
    use std::ffi::c_void;
    use std::ptr;

    use crate::error::{CoreError, CoreResult};

    const CRYPTPROTECT_UI_FORBIDDEN: u32 = 0x1;

    #[repr(C)]
    struct DataBlob {
        cb_data: u32,
        pb_data: *mut u8,
    }

    #[link(name = "crypt32")]
    extern "system" {
        fn CryptProtectData(
            p_data_in: *mut DataBlob,
            sz_data_descr: *const u16,
            p_optional_entropy: *mut DataBlob,
            pv_reserved: *mut c_void,
            p_prompt_struct: *mut c_void,
            dw_flags: u32,
            p_data_out: *mut DataBlob,
        ) -> i32;
        fn CryptUnprotectData(
            p_data_in: *mut DataBlob,
            ppsz_data_descr: *mut *mut u16,
            p_optional_entropy: *mut DataBlob,
            pv_reserved: *mut c_void,
            p_prompt_struct: *mut c_void,
            dw_flags: u32,
            p_data_out: *mut DataBlob,
        ) -> i32;
    }

    #[link(name = "kernel32")]
    extern "system" {
        fn LocalFree(h_mem: *mut c_void) -> *mut c_void;
    }

    fn last_err(action: &str) -> CoreError {
        CoreError::KeyStore(format!(
            "{action} 失败: {}",
            std::io::Error::last_os_error()
        ))
    }

    pub fn protect(plain: &[u8]) -> CoreResult<Vec<u8>> {
        if plain.is_empty() {
            return Err(CoreError::KeyStore("密钥为空，拒绝保存".into()));
        }
        let mut input = DataBlob {
            cb_data: plain.len() as u32,
            pb_data: plain.as_ptr() as *mut u8,
        };
        let mut output = DataBlob {
            cb_data: 0,
            pb_data: ptr::null_mut(),
        };
        let ok = unsafe {
            CryptProtectData(
                &mut input,
                ptr::null(),
                ptr::null_mut(),
                ptr::null_mut(),
                ptr::null_mut(),
                CRYPTPROTECT_UI_FORBIDDEN,
                &mut output,
            )
        };
        if ok == 0 {
            return Err(last_err("DPAPI 加密"));
        }
        let blob = unsafe {
            if output.pb_data.is_null() || output.cb_data == 0 {
                Vec::new()
            } else {
                std::slice::from_raw_parts(output.pb_data, output.cb_data as usize).to_vec()
            }
        };
        if !output.pb_data.is_null() {
            unsafe {
                LocalFree(output.pb_data as *mut c_void);
            }
        }
        if blob.is_empty() {
            return Err(CoreError::KeyStore("DPAPI 返回空密文".into()));
        }
        Ok(blob)
    }

    pub fn unprotect(cipher: &[u8]) -> CoreResult<Vec<u8>> {
        if cipher.is_empty() {
            return Err(CoreError::KeyStore("DPAPI 密文为空".into()));
        }
        let mut input = DataBlob {
            cb_data: cipher.len() as u32,
            pb_data: cipher.as_ptr() as *mut u8,
        };
        let mut output = DataBlob {
            cb_data: 0,
            pb_data: ptr::null_mut(),
        };
        let ok = unsafe {
            CryptUnprotectData(
                &mut input,
                ptr::null_mut(),
                ptr::null_mut(),
                ptr::null_mut(),
                ptr::null_mut(),
                CRYPTPROTECT_UI_FORBIDDEN,
                &mut output,
            )
        };
        if ok == 0 {
            return Err(last_err("DPAPI 解密"));
        }
        let plain = unsafe {
            if output.pb_data.is_null() || output.cb_data == 0 {
                Vec::new()
            } else {
                std::slice::from_raw_parts(output.pb_data, output.cb_data as usize).to_vec()
            }
        };
        if !output.pb_data.is_null() {
            unsafe {
                // 释放前清零 DPAPI 返回的明文缓冲区
                let buf = std::slice::from_raw_parts_mut(output.pb_data, output.cb_data as usize);
                zeroize::Zeroize::zeroize(buf);
                LocalFree(output.pb_data as *mut c_void);
            }
        }
        if plain.is_empty() {
            return Err(CoreError::KeyStore("DPAPI 解密结果为空".into()));
        }
        Ok(plain)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn non_windows_behaviour_is_explicit() {
        if cfg!(windows) {
            return;
        }
        assert!(!is_supported());
        assert!(default_key_path().is_none());
        assert!(!has_saved_key_for(Path::new("x.ntqq")));
        let key = Passphrase::from_input("00112233445566778899aabbccddeeff").unwrap();
        assert!(save_key_for(Path::new("x.ntqq"), &key).is_err());
        let loaded = load_saved_key_for(Path::new("x.ntqq")).unwrap();
        assert!(loaded.key.is_none());
        assert!(!loaded.matches_path);
        clear_saved_key().unwrap();
    }

    #[test]
    fn path_key_text_normalizes_extended_prefix_and_case() {
        assert_eq!(
            normalize_path_key_text(r"\\?\C:\Users\Alice\nt_qq\nt_msg.db"),
            "c:/users/alice/nt_qq/nt_msg.db"
        );
        assert_eq!(
            normalize_path_key_text(r"\\?\UNC\Server\Share\nt_qq\nt_msg.db"),
            "//server/share/nt_qq/nt_msg.db"
        );
        assert_eq!(
            normalize_path_key_text(r"C:\Users\Alice\nt_qq\nt_msg.db"),
            "c:/users/alice/nt_qq/nt_msg.db"
        );
    }

    #[test]
    fn key_file_roundtrip_and_validation() {
        let path_key = "c:/users/alice/nt_qq/nt_msg.db";
        let blob = vec![0x01, 0x02, 0x03, 0x04];
        let encoded = encode_key_file(path_key, &blob).unwrap();
        let decoded = decode_key_file(&encoded).unwrap();
        assert_eq!(decoded.db_path_key, path_key);
        assert_eq!(decoded.blob, blob);

        // 旧版/其他魔数直接拒绝
        let wrong_magic = b"QQKEYV1\0rest";
        assert!(decode_key_file(wrong_magic).is_err());
        // 截断文件
        assert!(decode_key_file(&encoded[..encoded.len() - blob.len() - 1]).is_err());
        // 路径长度为 0
        let mut zero_len = Vec::from(&FILE_MAGIC[..]);
        zero_len.extend_from_slice(&0u32.to_le_bytes());
        zero_len.extend_from_slice(&blob);
        assert!(decode_key_file(&zero_len).is_err());
        // 路径长度越界
        let mut oversize = Vec::from(&FILE_MAGIC[..]);
        oversize.extend_from_slice(&u32::MAX.to_le_bytes());
        oversize.extend_from_slice(&blob);
        assert!(decode_key_file(&oversize).is_err());
        // 非法 UTF-8 路径
        let mut bad_utf8 = Vec::from(&FILE_MAGIC[..]);
        bad_utf8.extend_from_slice(&1u32.to_le_bytes());
        bad_utf8.push(0xff);
        bad_utf8.extend_from_slice(&blob);
        assert!(decode_key_file(&bad_utf8).is_err());
        // 空密文
        assert!(encode_key_file(path_key, &[]).is_err());
        let mut empty_blob = Vec::from(&FILE_MAGIC[..]);
        empty_blob.extend_from_slice(&(path_key.len() as u32).to_le_bytes());
        empty_blob.extend_from_slice(path_key.as_bytes());
        assert!(decode_key_file(&empty_blob).is_err());
    }
}
