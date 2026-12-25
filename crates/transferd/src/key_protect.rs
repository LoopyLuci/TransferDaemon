//! Layered protection for the identity secret at rest.
//!
//! This is the `TDK2` key-file format the 2.3 daemons (October 2026, `feat/key-sealing`) wrote for
//! `user_data.phrase` and `overlay/node.key`. It lives in this crate, not in `transferd-crypto`, because
//! that crate is a core file kept byte-identical with Transferd.
//!
//! A [`KeyProtector`] seals a secret into an opaque blob and opens it again, and reports honestly what protects
//! it ([`ProtectionLevel`]). What each platform gets:
//!
//! | Platform | Default protector | Level |
//! |---|---|---|
//! | Windows | TPM 2.0 (NCrypt "Microsoft Platform Crypto Provider", non-exportable RSA key wraps the secret), else DPAPI | `HardwareTpm` / `OsBound` |
//! | Linux, other Unix | passphrase (Argon2id + XChaCha20-Poly1305) when one is given, else nothing | `Passphrase` / `None` |
//! | macOS | same as Linux for now; Keychain / Secure Enclave is not implemented | `Passphrase` / `None` |
//!
//! The on-disk file ([`write_sealed`], [`read_sealed`]) starts with a header naming the format version and the
//! protector, so a reader always knows what it is opening. A sealed file is never rewritten with a weaker
//! protector ([`ProtectError::Downgrade`]); the formats that came before the header (a bare secret, or the
//! `TDP1` DPAPI blob) are still read and are migrated to the sealed format on the next write.

use std::path::Path;

use chacha20poly1305::aead::{Aead, KeyInit, Payload};
use chacha20poly1305::{XChaCha20Poly1305, XNonce};
use rand::RngCore;
use zeroize::Zeroizing;

/// What actually protects a key at rest. Ordered weakest to strongest.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ProtectionLevel {
    /// Stored as is (file permissions only).
    None,
    /// Encrypted under a key derived from a passphrase.
    Passphrase,
    /// Encrypted by the operating system for the signed-in user (DPAPI).
    OsBound,
    /// Wrapped by a non-exportable key inside the TPM.
    HardwareTpm,
}

impl ProtectionLevel {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Passphrase => "passphrase",
            Self::OsBound => "os-bound",
            Self::HardwareTpm => "hardware-tpm",
        }
    }
}

/// The protector recorded in a sealed file's header.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProtectorId {
    None = 0,
    Passphrase = 1,
    Dpapi = 2,
    Tpm = 3,
}

impl ProtectorId {
    fn from_byte(b: u8) -> Option<Self> {
        Some(match b {
            0 => Self::None,
            1 => Self::Passphrase,
            2 => Self::Dpapi,
            3 => Self::Tpm,
            _ => return None,
        })
    }
}

#[derive(Debug, thiserror::Error)]
pub enum ProtectError {
    #[error("protector unavailable: {0}")]
    Unavailable(String),
    #[error("sealing failed: {0}")]
    Seal(String),
    #[error("cannot open the sealed key (wrong passphrase, another user or machine, or a damaged file): {0}")]
    Unseal(String),
    #[error("a key protected at level {existing} would be rewritten at the weaker level {requested}; refused")]
    Downgrade {
        existing: &'static str,
        requested: &'static str,
    },
    #[error("unrecognised key file: {0}")]
    Format(String),
    #[error("a passphrase is needed to open this key file")]
    PassphraseNeeded,
    #[error("io: {0}")]
    Io(#[from] std::io::Error),
}

/// Seals and opens a secret.
pub trait KeyProtector: Send + Sync {
    fn id(&self) -> ProtectorId;
    /// What protects the secret, as sealed by this protector.
    fn level(&self) -> ProtectionLevel;
    fn seal(&self, secret: &[u8]) -> Result<Vec<u8>, ProtectError>;
    fn unseal(&self, blob: &[u8]) -> Result<Zeroizing<Vec<u8>>, ProtectError>;
}

// ---------------------------------------------------------------------------
// None
// ---------------------------------------------------------------------------

/// Stores the secret as is. The honest "nothing protects this" level.
pub struct NoProtection;

impl KeyProtector for NoProtection {
    fn id(&self) -> ProtectorId {
        ProtectorId::None
    }
    fn level(&self) -> ProtectionLevel {
        ProtectionLevel::None
    }
    fn seal(&self, secret: &[u8]) -> Result<Vec<u8>, ProtectError> {
        Ok(secret.to_vec())
    }
    fn unseal(&self, blob: &[u8]) -> Result<Zeroizing<Vec<u8>>, ProtectError> {
        Ok(Zeroizing::new(blob.to_vec()))
    }
}

// ---------------------------------------------------------------------------
// Passphrase: Argon2id + XChaCha20-Poly1305
// ---------------------------------------------------------------------------

/// Blob: salt (16) | nonce (24) | ciphertext+tag.
pub struct PassphraseProtector {
    passphrase: Zeroizing<String>,
}

const SALT_LEN: usize = 16;
const NONCE_LEN: usize = 24;
const PASS_AAD: &[u8] = b"transferd-key-passphrase-v1";

impl PassphraseProtector {
    pub fn new(passphrase: &str) -> Self {
        Self {
            passphrase: Zeroizing::new(passphrase.to_string()),
        }
    }

    fn derive(&self, salt: &[u8]) -> Result<Zeroizing<[u8; 32]>, ProtectError> {
        let mut key = Zeroizing::new([0u8; 32]);
        argon2::Argon2::default()
            .hash_password_into(self.passphrase.as_bytes(), salt, key.as_mut())
            .map_err(|e| ProtectError::Seal(format!("key derivation: {e}")))?;
        Ok(key)
    }
}

impl KeyProtector for PassphraseProtector {
    fn id(&self) -> ProtectorId {
        ProtectorId::Passphrase
    }
    fn level(&self) -> ProtectionLevel {
        ProtectionLevel::Passphrase
    }
    fn seal(&self, secret: &[u8]) -> Result<Vec<u8>, ProtectError> {
        let mut salt = [0u8; SALT_LEN];
        let mut nonce = [0u8; NONCE_LEN];
        rand::rngs::OsRng.fill_bytes(&mut salt);
        rand::rngs::OsRng.fill_bytes(&mut nonce);
        let key = self.derive(&salt)?;
        let cipher = XChaCha20Poly1305::new(key.as_ref().into());
        let ct = cipher
            .encrypt(
                XNonce::from_slice(&nonce),
                Payload {
                    msg: secret,
                    aad: PASS_AAD,
                },
            )
            .map_err(|e| ProtectError::Seal(e.to_string()))?;
        let mut out = Vec::with_capacity(SALT_LEN + NONCE_LEN + ct.len());
        out.extend_from_slice(&salt);
        out.extend_from_slice(&nonce);
        out.extend_from_slice(&ct);
        Ok(out)
    }
    fn unseal(&self, blob: &[u8]) -> Result<Zeroizing<Vec<u8>>, ProtectError> {
        if blob.len() < SALT_LEN + NONCE_LEN + 16 {
            return Err(ProtectError::Unseal("blob too short".into()));
        }
        let (salt, rest) = blob.split_at(SALT_LEN);
        let (nonce, ct) = rest.split_at(NONCE_LEN);
        let key = self
            .derive(salt)
            .map_err(|e| ProtectError::Unseal(e.to_string()))?;
        let cipher = XChaCha20Poly1305::new(key.as_ref().into());
        cipher
            .decrypt(
                XNonce::from_slice(nonce),
                Payload {
                    msg: ct,
                    aad: PASS_AAD,
                },
            )
            .map(Zeroizing::new)
            .map_err(|_| ProtectError::Unseal("authentication failed".into()))
    }
}

// ---------------------------------------------------------------------------
// Windows: DPAPI and TPM
// ---------------------------------------------------------------------------

#[cfg(windows)]
pub use win::{DpapiProtector, TpmProtector};

#[cfg(windows)]
mod win {
    use super::*;
    use std::ptr::{null, null_mut};
    use windows_sys::Win32::Foundation::LocalFree;
    use windows_sys::Win32::Security::Cryptography::*;

    /// App-specific entropy: another program running as the same user cannot open our blobs by calling DPAPI
    /// with default parameters.
    const ENTROPY: &[u8] = b"transferd/identity-key/v1";

    fn blob_of(data: &[u8]) -> CRYPT_INTEGER_BLOB {
        CRYPT_INTEGER_BLOB {
            cbData: data.len() as u32,
            pbData: data.as_ptr() as *mut u8,
        }
    }

    fn dpapi(data: &[u8], encrypt: bool, entropy: Option<&[u8]>) -> std::io::Result<Vec<u8>> {
        let input = blob_of(data);
        let ent = entropy.map(blob_of);
        let ent_ptr = ent
            .as_ref()
            .map_or(null(), |e| e as *const CRYPT_INTEGER_BLOB);
        let mut output = CRYPT_INTEGER_BLOB {
            cbData: 0,
            pbData: null_mut(),
        };
        // SAFETY: input/entropy point at live slices for the call; DPAPI allocates `output` with LocalAlloc, which
        // is copied out and freed below.
        let ok = unsafe {
            if encrypt {
                CryptProtectData(
                    &input,
                    null(),
                    ent_ptr,
                    null(),
                    null(),
                    CRYPTPROTECT_UI_FORBIDDEN,
                    &mut output,
                )
            } else {
                CryptUnprotectData(
                    &input,
                    null_mut(),
                    ent_ptr,
                    null(),
                    null(),
                    CRYPTPROTECT_UI_FORBIDDEN,
                    &mut output,
                )
            }
        };
        if ok == 0 || output.pbData.is_null() {
            return Err(std::io::Error::last_os_error());
        }
        // SAFETY: DPAPI returned cbData valid bytes at pbData.
        let out =
            unsafe { std::slice::from_raw_parts(output.pbData, output.cbData as usize).to_vec() };
        unsafe {
            // Scrub the plaintext DPAPI left behind when decrypting, then free it.
            if !encrypt {
                std::ptr::write_bytes(output.pbData, 0, output.cbData as usize);
            }
            LocalFree(output.pbData as _);
        }
        Ok(out)
    }

    /// DPAPI, user scope, with app-specific entropy.
    pub struct DpapiProtector;

    impl DpapiProtector {
        /// Open a blob written before the header existed (`TDP1`: DPAPI without entropy).
        pub fn unseal_legacy(blob: &[u8]) -> Result<Zeroizing<Vec<u8>>, ProtectError> {
            dpapi(blob, false, None)
                .map(Zeroizing::new)
                .map_err(|e| ProtectError::Unseal(e.to_string()))
        }

        /// Write a blob the way the pre-header (`TDP1`) cache did: DPAPI without entropy. For tests.
        #[cfg(test)]
        pub fn seal_legacy(secret: &[u8]) -> Result<Vec<u8>, ProtectError> {
            dpapi(secret, true, None).map_err(|e| ProtectError::Seal(e.to_string()))
        }
    }

    impl KeyProtector for DpapiProtector {
        fn id(&self) -> ProtectorId {
            ProtectorId::Dpapi
        }
        fn level(&self) -> ProtectionLevel {
            ProtectionLevel::OsBound
        }
        fn seal(&self, secret: &[u8]) -> Result<Vec<u8>, ProtectError> {
            dpapi(secret, true, Some(ENTROPY)).map_err(|e| ProtectError::Seal(e.to_string()))
        }
        fn unseal(&self, blob: &[u8]) -> Result<Zeroizing<Vec<u8>>, ProtectError> {
            dpapi(blob, false, Some(ENTROPY))
                .map(Zeroizing::new)
                .map_err(|e| ProtectError::Unseal(e.to_string()))
        }
    }

    fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    fn check(status: i32, what: &str) -> Result<(), String> {
        if status == 0 {
            Ok(())
        } else {
            Err(format!("{what}: 0x{:08X}", status as u32))
        }
    }

    /// Closes an NCrypt handle on drop.
    struct Handle(usize);
    impl Drop for Handle {
        fn drop(&mut self) {
            if self.0 != 0 {
                // SAFETY: the handle came from NCrypt and is freed once.
                unsafe { NCryptFreeObject(self.0) };
            }
        }
    }

    fn open_provider() -> Result<Handle, String> {
        let mut h: usize = 0;
        // SAFETY: out-pointer is a live usize; the provider name is a static NUL-terminated wide string.
        check(
            unsafe { NCryptOpenStorageProvider(&mut h, MS_PLATFORM_CRYPTO_PROVIDER, 0) },
            "open TPM provider",
        )?;
        Ok(Handle(h))
    }

    /// Wraps the secret with a non-exportable RSA-2048 key that lives in the TPM (RSA-OAEP, SHA-256). The key is
    /// created per sealed secret; its name travels in the blob: `name_len (1) | name | ciphertext`.
    pub struct TpmProtector {
        provider: Handle,
    }

    impl TpmProtector {
        /// A protector if the TPM provider opens and a throwaway key makes a full seal/unseal round trip.
        pub fn probe() -> Result<Self, ProtectError> {
            let p = Self::open_only()?;
            let blob = p
                .seal(b"probe")
                .map_err(|e| ProtectError::Unavailable(e.to_string()))?;
            let ok = p
                .unseal(&blob)
                .map(|v| v.as_slice() == b"probe")
                .unwrap_or(false);
            p.discard(&blob);
            if ok {
                Ok(p)
            } else {
                Err(ProtectError::Unavailable("TPM round trip failed".into()))
            }
        }

        /// A protector for opening existing TPM blobs (no throwaway key round trip).
        pub fn open_only() -> Result<Self, ProtectError> {
            Ok(Self {
                provider: open_provider().map_err(ProtectError::Unavailable)?,
            })
        }

        /// Delete the TPM key a blob refers to (after the secret is gone for good).
        pub fn discard(&self, blob: &[u8]) {
            if let Ok((name, _)) = split_blob(blob) {
                if let Ok(key) = self.open_key(&name) {
                    let h = key.0;
                    std::mem::forget(key); // NCryptDeleteKey frees the handle on success
                                           // SAFETY: valid key handle; freed by the delete, or by us if the delete fails.
                    if unsafe { NCryptDeleteKey(h, 0) } != 0 {
                        unsafe { NCryptFreeObject(h) };
                    }
                }
            }
        }

        fn open_key(&self, name: &str) -> Result<Handle, String> {
            let mut h: usize = 0;
            let w = wide(name);
            // SAFETY: live out-pointer and NUL-terminated name.
            check(
                unsafe { NCryptOpenKey(self.provider.0, &mut h, w.as_ptr(), 0, 0) },
                "open TPM key",
            )?;
            Ok(Handle(h))
        }

        fn oaep() -> BCRYPT_OAEP_PADDING_INFO {
            BCRYPT_OAEP_PADDING_INFO {
                pszAlgId: BCRYPT_SHA256_ALGORITHM,
                pbLabel: null_mut(),
                cbLabel: 0,
            }
        }
    }

    fn split_blob(blob: &[u8]) -> Result<(String, &[u8]), ProtectError> {
        let n = *blob
            .first()
            .ok_or_else(|| ProtectError::Unseal("empty TPM blob".into()))? as usize;
        if blob.len() < 1 + n {
            return Err(ProtectError::Unseal("truncated TPM blob".into()));
        }
        let name = std::str::from_utf8(&blob[1..1 + n])
            .map_err(|_| ProtectError::Unseal("bad key name".into()))?;
        Ok((name.to_string(), &blob[1 + n..]))
    }

    impl KeyProtector for TpmProtector {
        fn id(&self) -> ProtectorId {
            ProtectorId::Tpm
        }
        fn level(&self) -> ProtectionLevel {
            ProtectionLevel::HardwareTpm
        }
        fn seal(&self, secret: &[u8]) -> Result<Vec<u8>, ProtectError> {
            // RSA-2048 OAEP-SHA256 carries at most 190 bytes.
            if secret.len() > 190 {
                return Err(ProtectError::Seal(
                    "secret too long for TPM wrapping".into(),
                ));
            }
            let mut rnd = [0u8; 8];
            rand::rngs::OsRng.fill_bytes(&mut rnd);
            let name = format!("transferd-id-{}", hex::encode(rnd));
            let wname = wide(&name);
            let mut kh: usize = 0;
            let err = |s: String| ProtectError::Seal(s);
            // SAFETY: live out-pointers and NUL-terminated wide strings throughout.
            unsafe {
                check(
                    NCryptCreatePersistedKey(
                        self.provider.0,
                        &mut kh,
                        BCRYPT_RSA_ALGORITHM,
                        wname.as_ptr(),
                        0,
                        0,
                    ),
                    "create TPM key",
                )
                .map_err(err)?;
                let key = Handle(kh);
                let len: u32 = 2048;
                check(
                    NCryptSetProperty(
                        key.0,
                        NCRYPT_LENGTH_PROPERTY,
                        &len as *const u32 as *const u8,
                        4,
                        NCRYPT_PERSIST_FLAG,
                    ),
                    "set key length",
                )
                .map_err(err)?;
                // Non-exportable is the provider default for TPM keys (no NCRYPT_ALLOW_EXPORT_FLAG set).
                check(NCryptFinalizeKey(key.0, 0), "finalize TPM key").map_err(err)?;
                let pad = Self::oaep();
                let mut n: u32 = 0;
                check(
                    NCryptEncrypt(
                        key.0,
                        secret.as_ptr(),
                        secret.len() as u32,
                        &pad as *const _ as *const _,
                        null_mut(),
                        0,
                        &mut n,
                        NCRYPT_PAD_OAEP_FLAG,
                    ),
                    "size TPM ciphertext",
                )
                .map_err(err)?;
                let mut ct = vec![0u8; n as usize];
                check(
                    NCryptEncrypt(
                        key.0,
                        secret.as_ptr(),
                        secret.len() as u32,
                        &pad as *const _ as *const _,
                        ct.as_mut_ptr(),
                        n,
                        &mut n,
                        NCRYPT_PAD_OAEP_FLAG,
                    ),
                    "TPM encrypt",
                )
                .map_err(err)?;
                ct.truncate(n as usize);
                let mut out = vec![name.len() as u8];
                out.extend_from_slice(name.as_bytes());
                out.extend_from_slice(&ct);
                Ok(out)
            }
        }
        fn unseal(&self, blob: &[u8]) -> Result<Zeroizing<Vec<u8>>, ProtectError> {
            let (name, ct) = split_blob(blob)?;
            let key = self.open_key(&name).map_err(ProtectError::Unseal)?;
            let pad = Self::oaep();
            let mut n: u32 = 0;
            let e = |s: String| ProtectError::Unseal(s);
            // SAFETY: live buffers sized as passed.
            unsafe {
                check(
                    NCryptDecrypt(
                        key.0,
                        ct.as_ptr(),
                        ct.len() as u32,
                        &pad as *const _ as *const _,
                        null_mut(),
                        0,
                        &mut n,
                        NCRYPT_PAD_OAEP_FLAG,
                    ),
                    "size TPM plaintext",
                )
                .map_err(e)?;
                let mut pt = Zeroizing::new(vec![0u8; n as usize]);
                check(
                    NCryptDecrypt(
                        key.0,
                        ct.as_ptr(),
                        ct.len() as u32,
                        &pad as *const _ as *const _,
                        pt.as_mut_ptr(),
                        n,
                        &mut n,
                        NCRYPT_PAD_OAEP_FLAG,
                    ),
                    "TPM decrypt",
                )
                .map_err(e)?;
                pt.truncate(n as usize);
                Ok(pt)
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Choosing a protector
// ---------------------------------------------------------------------------

/// The protector picked for this machine, and a warning when it is weaker than it could be.
pub struct Selection {
    pub protector: Box<dyn KeyProtector>,
    pub warning: Option<String>,
}

/// Windows: TPM, else DPAPI. Elsewhere: the passphrase if given, else `None` with a warning. A passphrase does
/// not override TPM/DPAPI. The TPM probe runs once per process.
pub fn best_protector(passphrase: Option<&str>) -> Selection {
    #[cfg(windows)]
    {
        use std::sync::OnceLock;
        static TPM_OK: OnceLock<bool> = OnceLock::new();
        let _ = passphrase;
        if *TPM_OK.get_or_init(|| TpmProtector::probe().is_ok()) {
            if let Ok(p) = TpmProtector::open_only() {
                return Selection {
                    protector: Box::new(p),
                    warning: None,
                };
            }
        }
        Selection {
            protector: Box::new(DpapiProtector),
            warning: Some(
                "no usable TPM; the identity key is protected by DPAPI (OS-bound) only".into(),
            ),
        }
    }
    #[cfg(not(windows))]
    {
        match passphrase.filter(|p| !p.is_empty()) {
            Some(p) => Selection { protector: Box::new(PassphraseProtector::new(p)), warning: None },
            None => Selection {
                protector: Box::new(NoProtection),
                warning: Some(
                    "no key protection on this platform and no passphrase set; the identity key is stored \
                     unprotected (file permissions only)"
                        .into(),
                ),
            },
        }
    }
}

// ---------------------------------------------------------------------------
// File format
// ---------------------------------------------------------------------------

/// `TDK2` | version (1) | protector id (1) | blob.
const MAGIC: &[u8; 4] = b"TDK2";
const VERSION: u8 = 1;
const LEGACY_DPAPI_MAGIC: &[u8; 4] = b"TDP1";

/// Which format a file was in when read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FileFormat {
    Sealed(ProtectorId),
    /// `TDP1` + DPAPI blob (Windows daemons before the header).
    LegacyDpapi,
    /// The bare secret.
    LegacyPlain,
}

pub struct Opened {
    pub secret: Zeroizing<Vec<u8>>,
    pub format: FileFormat,
    pub level: ProtectionLevel,
}

fn level_of(id: ProtectorId) -> ProtectionLevel {
    match id {
        ProtectorId::None => ProtectionLevel::None,
        ProtectorId::Passphrase => ProtectionLevel::Passphrase,
        ProtectorId::Dpapi => ProtectionLevel::OsBound,
        ProtectorId::Tpm => ProtectionLevel::HardwareTpm,
    }
}

/// The level a file is sealed at, from its header alone (nothing is decrypted). `None` if it is absent or in a
/// legacy format.
pub fn file_level(path: &Path) -> Option<ProtectionLevel> {
    let raw = std::fs::read(path).ok()?;
    match parse_header(&raw) {
        Ok(Some((id, _))) => Some(level_of(id)),
        _ => None,
    }
}

fn parse_header(raw: &[u8]) -> Result<Option<(ProtectorId, &[u8])>, ProtectError> {
    if raw.len() < 6 || &raw[..4] != MAGIC {
        return Ok(None);
    }
    if raw[4] != VERSION {
        return Err(ProtectError::Format(format!(
            "unsupported version {}",
            raw[4]
        )));
    }
    let id = ProtectorId::from_byte(raw[5])
        .ok_or_else(|| ProtectError::Format(format!("unknown protector {}", raw[5])))?;
    Ok(Some((id, &raw[6..])))
}

/// Seal `secret` with `protector` and write it atomically. Refuses (and leaves the file alone) when the file is
/// already sealed at a stronger level than `protector` gives.
pub fn write_sealed(
    path: &Path,
    secret: &[u8],
    protector: &dyn KeyProtector,
) -> Result<(), ProtectError> {
    if let Some(existing) = file_level(path) {
        if existing > protector.level() {
            return Err(ProtectError::Downgrade {
                existing: existing.as_str(),
                requested: protector.level().as_str(),
            });
        }
    }
    let blob = protector.seal(secret)?;
    let mut out = Vec::with_capacity(6 + blob.len());
    out.extend_from_slice(MAGIC);
    out.push(VERSION);
    out.push(protector.id() as u8);
    out.extend_from_slice(&blob);
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let tmp = path.with_extension("tmp");
    std::fs::write(&tmp, out)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600))?;
    }
    std::fs::rename(&tmp, path)?;
    Ok(())
}

/// Read a key file in any known format. A sealed file is opened with the protector its header names (a
/// passphrase file needs `passphrase`). Does not rewrite anything; see [`migrate_if_legacy`].
pub fn read_sealed(path: &Path, passphrase: Option<&str>) -> Result<Opened, ProtectError> {
    let raw = std::fs::read(path)?;
    if let Some((id, blob)) = parse_header(&raw)? {
        let secret = match id {
            ProtectorId::None => NoProtection.unseal(blob)?,
            ProtectorId::Passphrase => PassphraseProtector::new(
                passphrase
                    .filter(|p| !p.is_empty())
                    .ok_or(ProtectError::PassphraseNeeded)?,
            )
            .unseal(blob)?,
            #[cfg(windows)]
            ProtectorId::Dpapi => DpapiProtector.unseal(blob)?,
            #[cfg(windows)]
            ProtectorId::Tpm => TpmProtector::open_only()?.unseal(blob)?,
            #[cfg(not(windows))]
            ProtectorId::Dpapi | ProtectorId::Tpm => {
                return Err(ProtectError::Unseal(
                    "this key is bound to a Windows account or TPM".into(),
                ))
            }
        };
        return Ok(Opened {
            secret,
            format: FileFormat::Sealed(id),
            level: level_of(id),
        });
    }
    if let Some(blob) = raw.strip_prefix(LEGACY_DPAPI_MAGIC.as_slice()) {
        #[cfg(windows)]
        {
            let secret = DpapiProtector::unseal_legacy(blob)?;
            return Ok(Opened {
                secret,
                format: FileFormat::LegacyDpapi,
                level: ProtectionLevel::OsBound,
            });
        }
        #[cfg(not(windows))]
        {
            let _ = blob;
            return Err(ProtectError::Unseal(
                "a Windows DPAPI blob cannot be opened here".into(),
            ));
        }
    }
    Ok(Opened {
        secret: Zeroizing::new(raw),
        format: FileFormat::LegacyPlain,
        level: ProtectionLevel::None,
    })
}

/// If `opened` came from a legacy format, rewrite the file sealed with `protector`. Returns whether it did.
pub fn migrate_if_legacy(
    path: &Path,
    opened: &Opened,
    protector: &dyn KeyProtector,
) -> Result<bool, ProtectError> {
    if matches!(opened.format, FileFormat::Sealed(_)) {
        return Ok(false);
    }
    write_sealed(path, &opened.secret, protector)?;
    Ok(true)
}

#[cfg(test)]
mod tests;
