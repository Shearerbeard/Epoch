use std::num::NonZeroI64;

/// Per-stream sequence number backing optimistic concurrency for the
/// SQLite repository. Starts at 1 for a stream's first event.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct SqliteVersion {
    sequence: NonZeroI64,
}

impl SqliteVersion {
    pub fn sequence(&self) -> i64 {
        self.sequence.get()
    }
}

/// The raw value was not a strictly positive SQLite sequence.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("SQLite sequence must be positive, got {sequence}")]
pub struct SqliteVersionError {
    sequence: i64,
}

impl TryFrom<i64> for SqliteVersion {
    type Error = SqliteVersionError;

    fn try_from(sequence: i64) -> Result<Self, Self::Error> {
        match NonZeroI64::new(sequence) {
            Some(sequence) if sequence.get() > 0 => Ok(Self { sequence }),
            _ => Err(SqliteVersionError { sequence }),
        }
    }
}
