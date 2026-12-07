use super::*;

fn tmp(name: &str) -> std::path::PathBuf {
    let d = std::env::temp_dir().join(format!("td-protect-{}-{name}", std::process::id()));
    std::fs::create_dir_all(&d).unwrap();
    d.join("key")
}

#[test]
fn passphrase_round_trip_and_wrong_passphrase() {
    let p = tmp("pass");
    write_sealed(&p, b"seed-bytes", &PassphraseProtector::new("hunter2")).unwrap();
    let o = read_sealed(&p, Some("hunter2")).unwrap();
    assert_eq!(o.secret.as_slice(), b"seed-bytes");
    assert_eq!(o.level, ProtectionLevel::Passphrase);
    assert!(read_sealed(&p, Some("nope")).is_err());
    assert!(matches!(
        read_sealed(&p, None),
        Err(ProtectError::PassphraseNeeded)
    ));
    let raw = std::fs::read(&p).unwrap();
    assert!(!raw.windows(10).any(|w| w == b"seed-bytes"));
}

#[test]
fn tamper_is_detected() {
    let p = tmp("tamper");
    write_sealed(&p, b"seed-bytes", &PassphraseProtector::new("pw")).unwrap();
    let mut raw = std::fs::read(&p).unwrap();
    let last = raw.len() - 1;
    raw[last] ^= 1;
    std::fs::write(&p, raw).unwrap();
    assert!(read_sealed(&p, Some("pw")).is_err());
}

#[test]
fn legacy_plain_is_migrated_and_never_downgraded() {
    let p = tmp("mig");
    std::fs::write(&p, b"old-plain-secret").unwrap();
    let o = read_sealed(&p, None).unwrap();
    assert_eq!(o.format, FileFormat::LegacyPlain);
    assert!(migrate_if_legacy(&p, &o, &PassphraseProtector::new("pw")).unwrap());
    assert_eq!(file_level(&p), Some(ProtectionLevel::Passphrase));
    assert_eq!(
        read_sealed(&p, Some("pw")).unwrap().secret.as_slice(),
        b"old-plain-secret"
    );
    // a sealed key is never re-written unsealed
    let before = std::fs::read(&p).unwrap();
    assert!(matches!(
        write_sealed(&p, b"x", &NoProtection),
        Err(ProtectError::Downgrade { .. })
    ));
    assert_eq!(std::fs::read(&p).unwrap(), before);
}

#[test]
fn unknown_version_is_refused() {
    let p = tmp("ver");
    std::fs::write(&p, b"TDK2\x09\x00abc").unwrap();
    assert!(matches!(
        read_sealed(&p, None),
        Err(ProtectError::Format(_))
    ));
}

#[cfg(not(windows))]
#[test]
fn without_a_passphrase_the_level_is_honestly_none() {
    let s = best_protector(None);
    assert_eq!(s.protector.level(), ProtectionLevel::None);
    assert!(s.warning.is_some());
}

#[cfg(windows)]
#[test]
fn dpapi_round_trip_legacy_and_entropy() {
    let p = tmp("dpapi");
    write_sealed(&p, b"seed-bytes", &DpapiProtector).unwrap();
    let o = read_sealed(&p, None).unwrap();
    assert_eq!(o.secret.as_slice(), b"seed-bytes");
    assert_eq!(o.level, ProtectionLevel::OsBound);
    // entropy-less DPAPI (the old TDP1 reader) cannot open an entropy-bound blob
    let blob = DpapiProtector.seal(b"s").unwrap();
    assert!(DpapiProtector::unseal_legacy(&blob).is_err());
    // migrate a legacy TDP1 file: build one with entropy-less DPAPI via a bare protect round trip is not
    // exposed, so check that TDP1 garbage is refused rather than misread
    std::fs::write(&p, b"TDP1garbage").unwrap();
    assert!(read_sealed(&p, None).is_err());
}

#[cfg(windows)]
#[test]
fn tpm_round_trip_or_skip() {
    let Ok(tpm) = TpmProtector::probe() else {
        eprintln!("SKIP: no usable TPM");
        return;
    };
    eprintln!("TPM PRESENT: running TPM round trip");
    let p = tmp("tpm");
    write_sealed(&p, b"seed-bytes", &tpm).unwrap();
    let o = read_sealed(&p, None).unwrap();
    assert_eq!(o.secret.as_slice(), b"seed-bytes");
    assert_eq!(o.level, ProtectionLevel::HardwareTpm);
    let blob = std::fs::read(&p).unwrap()[6..].to_vec();
    // a weaker protector may not overwrite it
    assert!(matches!(
        write_sealed(&p, b"x", &DpapiProtector),
        Err(ProtectError::Downgrade { .. })
    ));
    let mut bad = std::fs::read(&p).unwrap();
    let l = bad.len() - 1;
    bad[l] ^= 1;
    std::fs::write(&p, bad).unwrap();
    assert!(read_sealed(&p, None).is_err());
    tpm.discard(&blob);
}
