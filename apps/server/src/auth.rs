use std::time::{SystemTime, UNIX_EPOCH};

use argon2::password_hash::rand_core::OsRng;
use argon2::password_hash::{PasswordHash, PasswordHasher, PasswordVerifier, SaltString};
use argon2::{Algorithm, Argon2, Params, Version};
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use rand::RngCore;
use sha2::{Digest, Sha256};

/// Username limits counted in Unicode scalar values (characters).
pub const MIN_USERNAME_CHARS: usize = 1;
pub const MAX_USERNAME_CHARS: usize = 64;
/// Minimum password length counted in Unicode scalar values (characters).
pub const MIN_PASSWORD_CHARS: usize = 8;
/// Maximum password size in UTF-8 bytes to bound hashing work.
pub const MAX_PASSWORD_BYTES: usize = 1024;

/// Username rule shared by local initialization and HTTP login lookup.
pub fn is_valid_username(username: &str) -> bool {
    let chars = username.chars().count();
    (MIN_USERNAME_CHARS..=MAX_USERNAME_CHARS).contains(&chars)
        && !username
            .chars()
            .any(|ch| ch.is_control() || ch.is_whitespace())
}

fn argon2() -> Argon2<'static> {
    // OWASP-recommended Argon2id parameters: 19 MiB memory, 2 iterations, 1 lane.
    let params = Params::new(19 * 1024, 2, 1, None).expect("valid argon2 parameters");
    Argon2::new(Algorithm::Argon2id, Version::V0x13, params)
}

/// Hash a password with Argon2id and a fresh OS random salt.
pub fn hash_password(password: &str) -> Result<String, String> {
    let salt = SaltString::generate(&mut OsRng);
    argon2()
        .hash_password(password.as_bytes(), &salt)
        .map(|hash| hash.to_string())
        .map_err(|err| format!("无法生成密码哈希：{err}"))
}

/// Verify a password against a stored Argon2id PHC string.
pub fn verify_password(password: &str, hash: &str) -> bool {
    let Ok(parsed) = PasswordHash::new(hash) else {
        return false;
    };
    argon2()
        .verify_password(password.as_bytes(), &parsed)
        .is_ok()
}

/// Generate a fresh 256-bit token from the OS CSPRNG, base64url encoded.
pub fn generate_token() -> String {
    let mut bytes = [0u8; 32];
    OsRng.fill_bytes(&mut bytes);
    URL_SAFE_NO_PAD.encode(bytes)
}

/// Hash a bearer token for storage so database leaks do not expose live logins.
pub fn hash_token(token: &str) -> [u8; 32] {
    let digest = Sha256::digest(token.as_bytes());
    let mut bytes = [0u8; 32];
    bytes.copy_from_slice(&digest);
    bytes
}

/// Constant-time comparison for short secrets of equal expected type.
pub fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (left, right) in a.iter().zip(b.iter()) {
        diff |= left ^ right;
    }
    diff == 0
}

pub fn now_unix_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs() as i64)
        .unwrap_or(0)
}
