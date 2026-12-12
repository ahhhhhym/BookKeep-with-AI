//! Process-local random keys and signed JSON tokens. Callers own the payload and scope rules.
use crate::envelope::AppError;
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use serde_json::Value;
use sha2::{Digest, Sha256};
use uuid::Uuid;

pub(crate) struct TokenCodec([u8; 32]);

impl Default for TokenCodec {
    fn default() -> Self {
        Self(random_seed())
    }
}

pub(crate) fn random_seed() -> [u8; 32] {
    let mut bytes = [0; 32];
    #[cfg(windows)]
    {
        use windows_sys::Win32::Security::Cryptography::{
            BCryptGenRandom, BCRYPT_USE_SYSTEM_PREFERRED_RNG,
        };
        // Pass a writable 32-byte buffer to the OS RNG using its default provider.
        let status = unsafe {
            BCryptGenRandom(
                std::ptr::null_mut(),
                bytes.as_mut_ptr(),
                32,
                BCRYPT_USE_SYSTEM_PREFERRED_RNG,
            )
        };
        if status >= 0 {
            return bytes;
        }
    }
    bytes[..16].copy_from_slice(Uuid::new_v4().as_bytes());
    bytes[16..].copy_from_slice(Uuid::new_v4().as_bytes());
    bytes
}

impl TokenCodec {
    fn signature(&self, body: &str) -> String {
        let mut ipad = [0x36; 64];
        let mut opad = [0x5c; 64];
        for (i, byte) in self.0.iter().enumerate() {
            ipad[i] ^= byte;
            opad[i] ^= byte;
        }
        let inner = Sha256::new()
            .chain_update(ipad)
            .chain_update(body)
            .finalize();
        URL_SAFE_NO_PAD.encode(
            Sha256::new()
                .chain_update(opad)
                .chain_update(inner)
                .finalize(),
        )
    }

    pub(crate) fn sign(&self, payload: &Value) -> String {
        let body = URL_SAFE_NO_PAD.encode(payload.to_string());
        format!("{body}.{}", self.signature(&body))
    }

    pub(crate) fn verify(&self, token: &str, max: usize, now: i64) -> Result<Value, AppError> {
        let invalid = || AppError::new("PAYLOAD_INVALID");
        let (body, signature) = token
            .split_once('.')
            .filter(|(b, s)| token.len() <= max && !b.is_empty() && s.len() == 43)
            .ok_or_else(invalid)?;
        let expected = self.signature(body);
        let difference = expected
            .bytes()
            .zip(signature.bytes())
            .fold(0, |d, (a, b)| d | (a ^ b));
        if difference != 0 {
            return Err(invalid());
        }
        let data: Value =
            serde_json::from_slice(&URL_SAFE_NO_PAD.decode(body).map_err(|_| invalid())?)
                .map_err(|_| invalid())?;
        if data["v"] != 1 {
            return Err(invalid());
        }
        if data["x"]
            .as_f64()
            .is_none_or(|expiry| (now as f64) > expiry)
        {
            return Err(AppError::new("TOKEN_EXPIRED"));
        }
        Ok(data)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn hmac_matches_independent_fixture_and_rejects_tampering() {
        let codec = TokenCodec([0x0b; 32]);
        assert_eq!(
            codec.signature("Hi There"),
            "GYpgfrRL-8aZA6Dxzyu9xboKo_PZrjwcejsWlqC2jPc"
        );
        let token = codec.sign(&json!({"v":1,"x":100}));
        assert!(codec.verify(&token, 2048, 100).is_ok());
        assert_eq!(
            codec.verify(&token, 2048, 101).unwrap_err().code(),
            "TOKEN_EXPIRED"
        );
        assert_eq!(
            codec
                .verify(&format!("z{token}"), 2048, 100)
                .unwrap_err()
                .code(),
            "PAYLOAD_INVALID"
        );
    }
}
