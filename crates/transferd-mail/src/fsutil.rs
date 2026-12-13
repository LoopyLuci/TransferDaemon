//! Atomic file writes: a crash leaves the old file or the new one, never half of one.
use crate::error::{MailError, Result};
use std::path::Path;

pub fn write_atomic(path: &Path, bytes: &[u8]) -> Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let tmp = path.with_extension("tmp");
    std::fs::write(&tmp, bytes).map_err(MailError::from)?;
    std::fs::rename(&tmp, path).map_err(MailError::from)
}
