//! The recovery-phrase cache that lets a daemon unlock its encrypted store by itself after a restart.
//!
//! The store (`user_data.enc`) is encrypted with a key derived from the recovery phrase, so a daemon that starts at
//! boot (or is restarted by a launcher, a service manager, or ABP) cannot read its identity and contacts until
//! someone gives it the phrase. The cache keeps the phrase next to the store, protected by the operating system:
//!
//! * **Windows**: sealed by the TPM when one works, else by DPAPI bound to the signed-in user.
//! * **Elsewhere**: sealed under `TRANSFERD_KEY_PASSPHRASE` (Argon2id + XChaCha20-Poly1305) when set, else stored
//!   unprotected (0600) and reported as level `none`.
//!
//! See `crate::key_protect` for the file format. Older caches (bare phrase, or `TDP1` + DPAPI) are still
//! read and are rewritten sealed on first read.
//!
//! `TRANSFERD_AUTO_UNLOCK=off` turns the cache off (the phrase is then needed on every start).

use std::path::Path;

use crate::key_protect::{
    best_protector, migrate_if_legacy, read_sealed, write_sealed, ProtectionLevel,
};

/// Whether the cache is wanted (on unless `TRANSFERD_AUTO_UNLOCK` is `off`/`0`/`false`).
pub fn enabled() -> bool {
    !matches!(
        std::env::var("TRANSFERD_AUTO_UNLOCK").as_deref(),
        Ok("off") | Ok("0") | Ok("false")
    )
}

/// The passphrase that protects the cache where the OS gives nothing better (`TRANSFERD_KEY_PASSPHRASE`).
fn passphrase() -> Option<String> {
    std::env::var("TRANSFERD_KEY_PASSPHRASE")
        .ok()
        .filter(|p| !p.is_empty())
}

static LEVEL: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(0);

fn note_level(l: ProtectionLevel) {
    LEVEL.store(l as u8, std::sync::atomic::Ordering::Relaxed);
}

/// What protects the cache file as last read or written in this process (`none` until one has been).
pub fn protection_level() -> &'static str {
    match LEVEL.load(std::sync::atomic::Ordering::Relaxed) {
        1 => ProtectionLevel::Passphrase,
        2 => ProtectionLevel::OsBound,
        3 => ProtectionLevel::HardwareTpm,
        _ => ProtectionLevel::None,
    }
    .as_str()
}

pub fn write(path: &Path, phrase: &str) -> std::io::Result<()> {
    let sel = best_protector(passphrase().as_deref());
    if let Some(w) = &sel.warning {
        tracing::warn!("transferd: {w}");
    }
    write_sealed(path, phrase.as_bytes(), sel.protector.as_ref())
        .map_err(|e| std::io::Error::other(e.to_string()))?;
    note_level(sel.protector.level());
    Ok(())
}

pub fn read(path: &Path) -> Option<String> {
    let opened = match read_sealed(path, passphrase().as_deref()) {
        Ok(o) => o,
        Err(e) => {
            tracing::error!(
                "transferd: key file {} cannot be opened: {e}",
                path.display()
            );
            return None;
        }
    };
    note_level(opened.level);
    // Move a key file in an older format (bare, or the headerless DPAPI blob) to the sealed format.
    let sel = best_protector(passphrase().as_deref());
    match migrate_if_legacy(path, &opened, sel.protector.as_ref()) {
        Ok(true) => note_level(sel.protector.level()),
        Ok(false) => {}
        Err(e) => {
            tracing::warn!("transferd: could not migrate the key file to the sealed format: {e}")
        }
    }
    let s = String::from_utf8(opened.secret.to_vec()).ok()?;
    let s = s.trim().to_string();
    (!s.is_empty()).then_some(s)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trips_and_migrates_old_plain_caches() {
        let dir = std::env::temp_dir().join(format!("td-phrase-{}", std::process::id()));
        let p = dir.join("user_data.phrase");
        let phrase =
            "abandon ability able about above absent absorb abstract absurd abuse access accident";
        write(&p, phrase).expect("write");
        assert_eq!(read(&p).as_deref(), Some(phrase));
        let raw = std::fs::read(&p).unwrap_or_default();
        assert!(raw.starts_with(b"TDK2"), "sealed format with a header");
        #[cfg(windows)]
        assert!(
            !String::from_utf8_lossy(&raw).contains("abandon"),
            "not readable as text"
        );
        std::fs::write(
            &p,
            "legacy plain phrase
",
        )
        .ok();
        assert_eq!(read(&p).as_deref(), Some("legacy plain phrase"));
        assert!(
            std::fs::read(&p).unwrap().starts_with(b"TDK2"),
            "migrated on read"
        );
        assert_eq!(read(&p).as_deref(), Some("legacy plain phrase"));
        std::fs::remove_dir_all(&dir).ok();
    }

    /// The October 2.3 daemon sealed the cache as `TDK2` + DPAPI with entropy. This build must read it as is,
    /// without rewriting it (it is already in the current format).
    #[cfg(windows)]
    #[test]
    fn reads_the_sealed_cache_the_october_daemon_wrote() {
        use crate::key_protect::{write_sealed, DpapiProtector};
        let dir = std::env::temp_dir().join(format!("td-phrase-tdk2-{}", std::process::id()));
        let p = dir.join("user_data.phrase");
        let phrase = "legal winner thank year wave sausage worth useful legal winner thank yellow";
        write_sealed(&p, phrase.as_bytes(), &DpapiProtector).expect("seal");
        let before = std::fs::read(&p).expect("read raw");
        assert_eq!(&before[..6], b"TDK2\x01\x02", "TDK2, version 1, DPAPI");
        assert_eq!(read(&p).as_deref(), Some(phrase));
        assert_eq!(
            std::fs::read(&p).expect("read raw"),
            before,
            "a sealed file is left alone"
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    /// Caches written by the 2.4.0 line before this change (`TDP1` + entropy-less DPAPI) still open, and are
    /// moved to the sealed format on first read.
    #[cfg(windows)]
    #[test]
    fn reads_and_migrates_the_tdp1_cache() {
        use crate::key_protect::DpapiProtector;
        let dir = std::env::temp_dir().join(format!("td-phrase-tdp1-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("dir");
        let p = dir.join("user_data.phrase");
        let phrase =
            "letter advice cage absurd amount doctor acoustic avoid letter advice cage above";
        let mut raw = b"TDP1".to_vec();
        raw.extend(DpapiProtector::seal_legacy(phrase.as_bytes()).expect("legacy seal"));
        std::fs::write(&p, raw).expect("write");
        assert_eq!(read(&p).as_deref(), Some(phrase));
        let now = std::fs::read(&p).expect("read raw");
        assert!(now.starts_with(b"TDK2"), "migrated to the sealed format");
        assert_eq!(read(&p).as_deref(), Some(phrase));
        std::fs::remove_dir_all(&dir).ok();
    }
}
