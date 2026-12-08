//! Account rules shared by the dashboard and the CLI: usernames, password
//! hashing (Argon2id) and one-time link tokens.

use anyhow::{Result, anyhow, bail};
use argon2::Argon2;
use argon2::password_hash::{PasswordHash, PasswordHasher, PasswordVerifier, SaltString};

pub const MIN_PASSWORD_LEN: usize = 12;
pub const MAX_PASSWORD_LEN: usize = 200;

/// Lower-case letters, digits, `.`, `_` and `-`; 2 to 32 characters,
/// starting with a letter or digit.
pub fn check_username(name: &str) -> Result<()> {
    let ok_len = (2..=32).contains(&name.len());
    let ok_chars = name
        .bytes()
        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'.' | b'_' | b'-'));
    let ok_start = name
        .bytes()
        .next()
        .is_some_and(|b| b.is_ascii_lowercase() || b.is_ascii_digit());
    if !(ok_len && ok_chars && ok_start) {
        bail!(
            "usernames are 2 to 32 lower-case letters, digits, '.', '_' or '-', starting with a letter or digit"
        );
    }
    Ok(())
}

pub fn check_password(password: &str) -> Result<()> {
    let n = password.chars().count();
    if n < MIN_PASSWORD_LEN {
        bail!("passwords need at least {MIN_PASSWORD_LEN} characters");
    }
    if n > MAX_PASSWORD_LEN {
        bail!("passwords can have at most {MAX_PASSWORD_LEN} characters");
    }
    Ok(())
}

/// An Argon2id PHC string. Slow on purpose: call it off the async runtime
/// (`spawn_blocking`) in servers.
pub fn hash_password(password: &str) -> Result<String> {
    check_password(password)?;
    let mut salt = [0u8; 16];
    getrandom::fill(&mut salt).map_err(|e| anyhow!("no randomness: {e}"))?;
    let salt = SaltString::encode_b64(&salt).map_err(|e| anyhow!("salt: {e}"))?;
    Ok(Argon2::default()
        .hash_password(password.as_bytes(), &salt)
        .map_err(|e| anyhow!("hashing the password: {e}"))?
        .to_string())
}

pub fn verify_password(password: &str, phc: &str) -> bool {
    PasswordHash::new(phc).is_ok_and(|h| {
        Argon2::default()
            .verify_password(password.as_bytes(), &h)
            .is_ok()
    })
}

/// A random 256-bit token as hex (sessions, links, API tokens).
pub fn random_token() -> Result<String> {
    let mut bytes = [0u8; 32];
    getrandom::fill(&mut bytes).map_err(|e| anyhow!("no randomness: {e}"))?;
    Ok(bytes.iter().map(|b| format!("{b:02x}")).collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn usernames() {
        for ok in ["william", "a1", "mary-jane", "j.doe_2"] {
            check_username(ok).unwrap();
        }
        for bad in ["", "a", "William", "-x", "x y", "ü1", &"a".repeat(33)] {
            assert!(check_username(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn passwords_hash_and_verify() {
        assert!(hash_password("short").is_err());
        let h = hash_password("correct horse battery").unwrap();
        assert!(h.starts_with("$argon2id$"));
        assert!(verify_password("correct horse battery", &h));
        assert!(!verify_password("correct horse batter", &h));
        assert!(!verify_password("x", "not a hash"));
        assert_ne!(h, hash_password("correct horse battery").unwrap(), "salted");
    }
}
