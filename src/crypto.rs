//! 登录接口的字段加密：AES-128-CFB（128 位反馈、无填充），与网页端 CryptoJS / node crypto 的
//! `aes-128-cfb` 行为一致。key 固定为 `senseraccoon2023`，每个字段独立随机 16 字节 IV，
//! 输出 `base64(IV || 密文)`。

use aes::cipher::{KeyIvInit};
use base64::Engine;
use rand::RngCore;

type Aes128Cfb = cfb_mode::BufEncryptor<aes::Aes128>;

const KEY: &[u8; 16] = b"senseraccoon2023";

/// CFB128 加密：输出与输入等长。
fn cfb_encrypt(plain: &[u8], iv: &[u8; 16]) -> Vec<u8> {
    let mut out = plain.to_vec();
    let mut cipher = Aes128Cfb::new(KEY.into(), iv.into());
    cipher.encrypt(&mut out);
    out
}

/// 加密一个登录字段 → `base64(IV || 密文)`，IV 每次随机。
pub fn encrypt_field(plain: &str) -> String {
    let mut iv = [0u8; 16];
    rand::thread_rng().fill_bytes(&mut iv);
    let mut data = iv.to_vec();
    data.extend_from_slice(&cfb_encrypt(plain.as_bytes(), &iv));
    base64::engine::general_purpose::STANDARD.encode(data)
}

/// 用给定 IV 加密（测试向量用）。
#[cfg(test)]
fn encrypt_field_with_iv(plain: &str, iv: &[u8; 16]) -> String {
    let mut data = iv.to_vec();
    data.extend_from_slice(&cfb_encrypt(plain.as_bytes(), iv));
    base64::engine::general_purpose::STANDARD.encode(data)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 对照 Python 参考实现（renew_login.py 的 encrypt_field）：
    /// 明文 `xhx2api-rs vector 123`（20 字节，含不足一块的尾巴），IV = 00 01 … 0f。
    #[test]
    fn matches_python_reference_vector() {
        let iv: [u8; 16] = core::array::from_fn(|i| i as u8);
        assert_eq!(
            encrypt_field_with_iv("xhx2api-rs vector 123", &iv),
            "AAECAwQFBgcICQoLDA0ODzeNb6gbiO1gVIelr5AbmwvIkOQDyA=="
        );
    }

    #[test]
    fn random_iv_keeps_shape() {
        let a = encrypt_field("hello");
        let b = encrypt_field("hello");
        // 同一明文两次加密 IV 不同 → 密文不同
        assert_ne!(a, b);
        let raw = base64::engine::general_purpose::STANDARD.decode(a).unwrap();
        assert_eq!(raw.len(), 16 + 5);
    }
}
