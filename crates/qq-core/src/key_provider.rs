use crate::error::{CoreError, CoreResult};
use std::ops::Deref;
use std::path::Path;
use zeroize::Zeroize;

/// 密钥材料。Drop 时清零内存，禁止写入日志。
#[derive(Clone)]
pub struct Passphrase(Vec<u8>);

impl Passphrase {
    pub fn from_input(input: &str) -> CoreResult<Self> {
        Ok(Passphrase(parse_passphrase(input)?))
    }
    pub fn from_file(path: &Path) -> CoreResult<Self> {
        let mut text = std::fs::read_to_string(path).map_err(CoreError::Io)?;
        let r = Self::from_input(text.trim());
        // 读出的明文口令用后清零
        text.zeroize();
        r
    }
    pub fn from_bytes(bytes: Vec<u8>) -> Self {
        Passphrase(bytes)
    }
    pub fn as_slice(&self) -> &[u8] {
        &self.0
    }
    pub fn len(&self) -> usize {
        self.0.len()
    }
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}
impl Deref for Passphrase {
    type Target = [u8];
    fn deref(&self) -> &[u8] {
        &self.0
    }
}
impl Drop for Passphrase {
    fn drop(&mut self) {
        // zeroize 使用 volatile 写，避免被编译器优化掉
        self.0.zeroize();
    }
}
impl std::fmt::Debug for Passphrase {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Passphrase(<redacted>)")
    }
}

/// 密钥输入兼容：
/// - 32 位十六进制 → 16 字节原始密钥（当前样本 .ntqq_key 格式，已验证）
/// - 64 位十六进制 → 32 字节原始密钥
/// - 其他字符串 → 原始字节作为 passphrase
///
/// 注意：恰为 32/64 位十六进制字符的“普通字符串口令”会被当作 hex 解码，
/// 与按原始字节使用存在歧义；当前保持该行为（与 .ntqq_key 格式兼容优先）。
pub fn parse_passphrase(input: &str) -> CoreResult<Vec<u8>> {
    let s = input.trim();
    if s.is_empty() {
        return Err(CoreError::InvalidKey("密钥为空".into()));
    }
    if (s.len() == 32 || s.len() == 64) && s.chars().all(|c| c.is_ascii_hexdigit()) {
        return hex_decode(s).ok_or_else(|| CoreError::InvalidKey("十六进制密钥解码失败".into()));
    }
    Ok(s.as_bytes().to_vec())
}

pub fn hex_decode(s: &str) -> Option<Vec<u8>> {
    if !s.len().is_multiple_of(2) {
        return None;
    }
    let mut out = Vec::with_capacity(s.len() / 2);
    let b = s.as_bytes();
    let mut i = 0;
    while i < b.len() {
        let hi = hex_val(b[i])?;
        let lo = hex_val(b[i + 1])?;
        out.push((hi << 4) | lo);
        i += 2;
    }
    Some(out)
}
fn hex_val(c: u8) -> Option<u8> {
    match c {
        b'0'..=b'9' => Some(c - b'0'),
        b'a'..=b'f' => Some(c - b'a' + 10),
        b'A'..=b'F' => Some(c - b'A' + 10),
        _ => None,
    }
}
pub fn to_hex(bytes: &[u8]) -> String {
    let mut s = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        s.push_str(&format!("{:02x}", b));
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn hex32_decodes_to_16_bytes() {
        let v = parse_passphrase("00112233445566778899aabbccddeeff").unwrap();
        assert_eq!(v.len(), 16);
        assert_eq!(v[0], 0x00);
        assert_eq!(v[15], 0xff);
    }
    #[test]
    fn plain_string_kept() {
        assert_eq!(parse_passphrase("hello-key").unwrap(), b"hello-key");
    }
    #[test]
    fn empty_rejected() {
        assert!(parse_passphrase("  ").is_err());
    }
}

use sha2::{Digest, Sha512};

pub fn derive_enc_key(passphrase: &[u8], salt: &[u8; 16]) -> [u8; 32] {
    let v = pbkdf2_hmac_sha512(passphrase, salt, 4000, 32);
    let mut v = v;
    let mut out = [0u8; 32];
    out.copy_from_slice(&v[..32]);
    v.zeroize();
    out
}

pub fn pbkdf2_hmac_sha512(password: &[u8], salt: &[u8], iter: u32, out_len: usize) -> Vec<u8> {
    let mut out: Vec<u8> = Vec::new();
    let mut block: u32 = 1;
    while out.len() < out_len {
        let mut msg = salt.to_vec();
        msg.extend_from_slice(&block.to_be_bytes());
        let mut u = hmac_sha512(password, &msg);
        msg.zeroize();
        let mut t = u;
        let mut i = 1u32;
        while i < iter {
            u = hmac_sha512(password, &u);
            for j in 0..64 {
                t[j] ^= u[j];
            }
            i += 1;
        }
        out.extend_from_slice(&t);
        // 中间缓冲用后清零
        u.zeroize();
        t.zeroize();
        block += 1;
    }
    // truncate 不会清除尾部字节，先清零多余部分
    if out.len() > out_len {
        out[out_len..].zeroize();
    }
    out.truncate(out_len);
    out
}

fn hmac_sha512(key: &[u8], msg: &[u8]) -> [u8; 64] {
    let mut k = [0u8; 128];
    if key.len() > 128 {
        let h = Sha512::digest(key);
        k[..64].copy_from_slice(&h);
    } else if !key.is_empty() {
        k[..key.len()].copy_from_slice(key);
    }
    let mut ipad = [0u8; 128];
    let mut opad = [0u8; 128];
    for i in 0..128 {
        ipad[i] = k[i] ^ 0x36;
        opad[i] = k[i] ^ 0x5c;
    }
    let mut h1 = Sha512::new();
    h1.update(ipad);
    h1.update(msg);
    let mut inner = h1.finalize();
    let mut h2 = Sha512::new();
    h2.update(opad);
    h2.update(inner);
    let mut r = h2.finalize();
    let mut out = [0u8; 64];
    out.copy_from_slice(&r);
    // 派生过程中的密钥相关缓冲清零
    k.zeroize();
    ipad.zeroize();
    opad.zeroize();
    inner.as_mut_slice().zeroize();
    r.as_mut_slice().zeroize();
    out
}

#[cfg(test)]
mod derive_tests {
    use super::*;
    #[test]
    fn pbkdf2_matches_python_vector() {
        let pw = hex_decode("00112233445566778899aabbccddeeff").unwrap();
        let salt: [u8; 16] = [0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15];
        let got = to_hex(&derive_enc_key(&pw, &salt));
        assert_eq!(
            got,
            "ad061fd699978dae688c9864d855d19a80b093364c3500900fcef61b21e8b62f"
        );
    }
    #[test]
    fn pbkdf2_ascii_matches_python_vector() {
        let salt: [u8; 16] = [0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15];
        let got = to_hex(&derive_enc_key(b"hello-key", &salt));
        assert_eq!(
            got,
            "45aa6ca4a33134a7043c53d859d9847d2155760822f1ca8cd34175a745efceee"
        );
    }
}
