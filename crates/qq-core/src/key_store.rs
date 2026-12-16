//! 可选的本地密钥保存。
//!
//! Windows 使用 DPAPI（`CryptProtectData` / `CryptUnprotectData`）按当前用户加密，
//! 文件位于 `%LOCALAPPDATA%\qq-message-viewer\ntqq_key.dpapi`；明文密钥不落盘、不进日志。
//! 其他平台当前只保留内存密钥，不提供持久化（返回不支持）。

use std::path::PathBuf;

use crate::error::{CoreError, CoreResult};
use crate::key_provider::Passphrase;

#[cfg(windows)]
const FILE_MAGIC: &[u8; 8] = b"QQKEYV1\0";
#[cfg(windows)]
const FILE_NAME: &str = "ntqq_key.dpapi";
#[cfg(windows)]
const APP_DIR: &str = "qq-message-viewer";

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

/// 使用当前平台机制保存密钥。非 Windows 返回 `CoreError::KeyStore`。
pub fn save_key(key: &Passphrase) -> CoreResult<PathBuf> {
    #[cfg(windows)]
    {
        let path = default_key_path()
            .ok_or_else(|| CoreError::KeyStore("找不到 LOCALAPPDATA / APPDATA 目录".into()))?;
        let blob = dpapi::protect(key.as_slice())?;
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir).map_err(|e| {
                CoreError::KeyStore(format!("创建配置目录 {} 失败: {e}", dir.display()))
            })?;
        }
        let mut data = Vec::with_capacity(FILE_MAGIC.len() + blob.len());
        data.extend_from_slice(FILE_MAGIC);
        data.extend_from_slice(&blob);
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
    #[cfg(not(windows))]
    {
        let _ = key;
        Err(CoreError::KeyStore(
            "当前平台未启用密钥持久化（Windows 使用 DPAPI）".into(),
        ))
    }
}

/// 读取已保存密钥；不存在返回 `Ok(None)`。文件损坏/DPAPI 解密失败返回错误。
pub fn load_saved_key() -> CoreResult<Option<Passphrase>> {
    #[cfg(windows)]
    {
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
        if data.len() <= FILE_MAGIC.len() || data[..FILE_MAGIC.len()] != FILE_MAGIC[..] {
            return Err(CoreError::KeyStore(format!(
                "{} 格式无效或已损坏",
                path.display()
            )));
        }
        let plain = dpapi::unprotect(&data[FILE_MAGIC.len()..])?;
        Ok(Some(Passphrase::from_bytes(plain)))
    }
    #[cfg(not(windows))]
    {
        Ok(None)
    }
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
        assert!(
            save_key(&Passphrase::from_input("00112233445566778899aabbccddeeff").unwrap()).is_err()
        );
        assert!(load_saved_key().unwrap().is_none());
        clear_saved_key().unwrap();
    }
}
