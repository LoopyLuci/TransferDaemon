//! Where the server token is kept. The daemon plugs in its own sealed store (DPAPI or the TPM on Windows, an
//! owner-only file elsewhere), the same one that holds its other secrets.

use parking_lot::Mutex;

pub trait SecretStore: Send + Sync {
    fn get(&self) -> Option<String>;
    fn set(&self, value: &str) -> std::io::Result<()>;
    fn clear(&self) -> std::io::Result<()>;
}

/// A store that keeps the token in memory only (tests, and a daemon with no sealed store).
#[derive(Default)]
pub struct MemorySecret(Mutex<Option<String>>);

impl SecretStore for MemorySecret {
    fn get(&self) -> Option<String> {
        self.0.lock().clone()
    }
    fn set(&self, value: &str) -> std::io::Result<()> {
        *self.0.lock() = Some(value.to_string());
        Ok(())
    }
    fn clear(&self) -> std::io::Result<()> {
        *self.0.lock() = None;
        Ok(())
    }
}
