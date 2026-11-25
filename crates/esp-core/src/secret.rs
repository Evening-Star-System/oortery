//! Credential storage in the OS keyring, with a graceful fallback.
//!
//! Backup repository passwords are the one secret Oortery must keep: lose it and the snapshots are
//! unreadable forever. We store it in the OS keyring (the freedesktop Secret Service on Linux via a
//! pure-Rust backend; Keychain on macOS and Credential Manager on Windows once those land) so it is
//! not a plaintext file on disk. Where no keyring is available (a headless box, a minimal distro
//! with no secret-service provider), the caller falls back to a 0600 file so backups still work.
//!
//! Keyed by a stable service id plus the backup job id.

const SERVICE: &str = "app.eveningstar.Oortery";

/// Generate a strong, writable recovery key for a new backup: 30 characters of unambiguous
/// Crockford base32 (no 0/O, 1/I/L mix-ups), grouped in fives, for ~150 bits of entropy. Strong
/// enough for a zero-knowledge repo, and legible enough to copy onto a recovery sheet by hand. The
/// 32-char alphabet divides 256 evenly, so the byte-to-char mapping is unbiased.
pub fn generate_recovery_key() -> String {
    const ALPHABET: &[u8] = b"0123456789ABCDEFGHJKMNPQRSTVWXYZ";
    let mut buf = [0u8; 30];
    getrandom::getrandom(&mut buf).expect("getrandom for a backup recovery key");
    let chars: Vec<u8> = buf
        .iter()
        .map(|b| ALPHABET[(*b as usize) % ALPHABET.len()])
        .collect();
    chars
        .chunks(5)
        .map(|c| String::from_utf8_lossy(c).into_owned())
        .collect::<Vec<_>>()
        .join("-")
}

fn entry(id: &str) -> Option<keyring::Entry> {
    keyring::Entry::new(SERVICE, id).ok()
}

/// Store `password` for `id` in the OS keyring. Returns true if the keyring accepted it; false when
/// no keyring is available (the caller should then fall back to a file).
pub fn keyring_set(id: &str, password: &str) -> bool {
    entry(id)
        .map(|e| e.set_password(password).is_ok())
        .unwrap_or(false)
}

/// The password for `id` from the keyring, if present and a keyring is available.
pub fn keyring_get(id: &str) -> Option<String> {
    entry(id)?.get_password().ok()
}

/// Remove `id`'s password from the keyring (best effort; absent or no-keyring is fine).
pub fn keyring_delete(id: &str) {
    if let Some(e) = entry(id) {
        let _ = e.delete_credential();
    }
}

/// Whether a working keyring is reachable right now. Probes with a round-trip on a sentinel so a
/// missing secret-service provider is detected, not assumed. Cheap; safe to call before migrating.
pub fn keyring_available() -> bool {
    // set+delete a sentinel: this exercises the real backend the way keyring_set does, so it only
    // reports available when a write would actually succeed.
    let probe = "__oortery_probe__";
    if keyring_set(probe, "x") {
        keyring_delete(probe);
        true
    } else {
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recovery_key_is_strong_grouped_and_unambiguous() {
        let k = generate_recovery_key();
        // 30 chars in 6 groups of 5, dash-separated.
        assert_eq!(k.len(), 30 + 5, "{k}");
        assert_eq!(k.split('-').count(), 6, "{k}");
        // Only the unambiguous alphabet + dashes (no 0/O or 1/I/L confusion).
        assert!(
            k.chars()
                .all(|c| c == '-' || b"0123456789ABCDEFGHJKMNPQRSTVWXYZ".contains(&(c as u8))),
            "{k}"
        );
        // Practically never repeats.
        assert_ne!(generate_recovery_key(), generate_recovery_key());
    }
}
