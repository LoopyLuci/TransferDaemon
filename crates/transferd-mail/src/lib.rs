//! Email and SMS in TransferDaemon.
//!
//! A [Mailstack](docs/EMAIL-SMS.md) server runs on a paired node and is exposed as an overlay service. This crate is
//! the app's side: it reaches that service through the overlay (no open port, no VPN), pairs with a one-use code,
//! sends and reads mail and texts, keeps an offline queue for sends that cannot be delivered yet, syncs, and turns what
//! is new into notices for the window.
//!
//! * [`service::MailService`] does the work and holds the state.
//! * [`ops`] puts it on the control hub as `mail.*` operations (the names and arguments match the server's own, so other Mailstack clients and scripts drive both alike).
//! * [`settings`] are the user's switches; each has a control in the window.

pub mod error;
mod fsutil;
pub mod http;
pub mod ops;
pub mod outbox;
pub mod secret;
pub mod service;
pub mod settings;
pub mod sms;
pub mod text;

pub use error::{MailError, Result};
pub use secret::{MemorySecret, SecretStore};
pub use service::{MailService, Notice};
pub use settings::MailSettings;

/// Seconds since the Unix epoch.
pub fn now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}
