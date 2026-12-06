use thiserror::Error;
use tokio_rusqlite::rusqlite;

use super::version::SqliteVersionError;

#[derive(Debug, Error)]
pub enum SqliteRepositoryError {
    #[error("Connection handle error: {0}")]
    Handle(#[from] tokio_rusqlite::Error),

    #[error("Connection error: {0}")]
    Connection(#[from] rusqlite::Error),

    #[error("Serialization error: {0}")]
    Serialization(#[from] serde_json::Error),

    #[error(transparent)]
    InvalidVersion(#[from] SqliteVersionError),

    #[error("SQL sequence exceeds i64::MAX")]
    SequenceExhausted,
}
