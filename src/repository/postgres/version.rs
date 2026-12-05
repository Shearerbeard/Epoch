use std::num::NonZeroI64;

use serde::{Deserialize, Deserializer, Serialize};

/// Per-stream sequence number backing optimistic concurrency for the
/// PostgreSQL repository. Starts at 1 for a stream's first event.
///
/// Serializes as the object `{"sequence": N}`. Deserialization routes
/// through checked construction, so a non-positive wire value is
/// rejected rather than stored.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
pub struct PgVersion {
    sequence: NonZeroI64,
}

impl PgVersion {
    pub fn sequence(&self) -> i64 {
        self.sequence.get()
    }
}

/// The raw value was not a strictly positive PostgreSQL sequence.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("PostgreSQL sequence must be positive, got {sequence}")]
pub struct PgVersionError {
    sequence: i64,
}

impl TryFrom<i64> for PgVersion {
    type Error = PgVersionError;

    fn try_from(sequence: i64) -> Result<Self, Self::Error> {
        let positive = NonZeroI64::new(sequence)
            .filter(|_| sequence > 0)
            .ok_or(PgVersionError { sequence })?;
        Ok(Self { sequence: positive })
    }
}

#[derive(Deserialize)]
#[serde(rename = "PgVersion")]
struct PgVersionWire {
    sequence: i64,
}

impl<'de> Deserialize<'de> for PgVersion {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let wire = PgVersionWire::deserialize(deserializer)?;
        PgVersion::try_from(wire.sequence).map_err(serde::de::Error::custom)
    }
}
