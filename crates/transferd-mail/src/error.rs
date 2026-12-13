//! What can go wrong, split by what the caller should do about it.

/// An error from the mail service.
#[derive(Debug, thiserror::Error)]
pub enum MailError {
    /// Not set up: mail is off, or there is no server, node or token yet. Say what is missing.
    #[error("{0}")]
    NotConfigured(String),
    /// The server could not be reached or did not answer in time. A send is kept in the offline queue and retried.
    #[error("the mail server is not reachable: {0}")]
    Offline(String),
    /// The server answered and refused. Retrying the same request would be refused again.
    #[error("{message}")]
    Remote {
        status: u16,
        code: String,
        message: String,
    },
    /// The request is wrong (an unknown operation, a bad argument).
    #[error("{0}")]
    Invalid(String),
    /// A file could not be read or written.
    #[error("{0}")]
    Io(String),
}

impl MailError {
    /// A short stable code, for the control hub.
    pub fn code(&self) -> &'static str {
        match self {
            MailError::NotConfigured(_) => "not_configured",
            MailError::Offline(_) => "offline",
            MailError::Remote { .. } => "remote",
            MailError::Invalid(_) => "invalid",
            MailError::Io(_) => "io",
        }
    }
}

impl From<std::io::Error> for MailError {
    fn from(e: std::io::Error) -> Self {
        MailError::Io(e.to_string())
    }
}

pub type Result<T> = std::result::Result<T, MailError>;
