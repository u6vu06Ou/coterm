use thiserror::Error;

pub const PAIRING_REVOKED_MESSAGE: &str = "pairing revoked — re-add the machine";

#[derive(Debug, Error)]
pub enum RemoteError {
    #[error("{0}")]
    InvalidInput(String),
    #[error("{0}")]
    Unavailable(String),
    #[error("{PAIRING_REVOKED_MESSAGE}")]
    PairingRevoked,
    #[error("Remote machine I/O failed: {0}")]
    Io(#[from] std::io::Error),
    #[error("Remote machine data is invalid: {0}")]
    Json(#[from] serde_json::Error),
    #[error("Remote credential storage failed: {0}")]
    SecretStore(String),
    #[error("Remote daemon returned HTTP {status}: {message}")]
    Http { status: u16, message: String },
}

impl RemoteError {
    pub fn status(&self) -> Option<u16> {
        match self {
            Self::Http { status, .. } => Some(*status),
            Self::PairingRevoked => Some(401),
            _ => None,
        }
    }

    pub fn is_pairing_revoked(&self) -> bool {
        matches!(self, Self::PairingRevoked) || matches!(self, Self::Http { status: 401, .. })
    }
}
