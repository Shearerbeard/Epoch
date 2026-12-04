//! Core stream surface: versioned event streams (ADRs 0001-0005), the
//! atomic batch (ADR 0006), the event feed (ADR 0010), and the saga
//! runner with its outbox executor (ADR 0010's outbox-saga section).

use std::collections::BTreeMap;
use std::fmt::Debug;
use std::num::NonZeroU64;

use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::decider::Event;

mod batch;
pub mod feed;
#[cfg(feature = "in_memory")]
pub mod in_memory;
mod keys;
pub mod outbox;
#[cfg(feature = "postgres")]
pub mod postgres;
mod retry;
pub mod saga;
pub mod spec;
#[cfg(feature = "sqlite")]
pub mod sqlite;

#[cfg(all(test, feature = "in_memory"))]
mod saga_outbox_golden;

pub use batch::{
    AtomicStreams, Batch, BatchBuilder, BatchConflict, BatchConstraint, BatchSource, BatchWrite,
    ConstraintViolation, DuplicateIntent, DuplicateWrite, StreamConstraint, StreamRef,
    TransactError, WritelessBatch,
};
pub use keys::{EmptySagaId, RenderedIntentKey, SagaId};
pub use retry::{BackoffSchedule, BaseExceedsCap, RetryBudget, RetryPolicy, ZeroBudget};

/// Two-way typed contract between a consumer's stream id types and the
/// stored stream key (ADR 0004). The repository owns namespacing; an id
/// renders only its own identity. Round-tripping (`parse_key` accepts
/// what `stream_key` rendered) is a behavioral law on implementations,
/// pinned by the universal spec suite rather than the types.
pub trait StreamId: Sized + Send + Sync {
    /// Error for keys that do not round-trip into this id type.
    type ParseError: std::error::Error + Send + Sync + 'static;

    /// Render this id to its storage-key form.
    fn stream_key(&self) -> String;

    /// Parse a storage key back into a typed id, so category reads can
    /// return typed ids.
    fn parse_key(key: &str) -> Result<Self, Self::ParseError>;
}

/// A plain string is a valid stream id (ADR 0004).
impl StreamId for String {
    type ParseError = std::convert::Infallible;

    fn stream_key(&self) -> String {
        self.clone()
    }

    fn parse_key(key: &str) -> Result<Self, Self::ParseError> {
        Ok(key.to_owned())
    }
}

/// A stream position under the 1-based sequence semantics every backend
/// shares (ADR 0003): a stream's version after N events is sequence N.
/// Zero is unrepresentable, so the 0-based empty/one-event ambiguity
/// that let two racers both win at `Exact(0)` cannot be written.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct StreamSequence(NonZeroU64);

impl StreamSequence {
    /// Parse a raw backend position; zero is not a position.
    pub fn new(raw: u64) -> Result<Self, ZeroSequence> {
        NonZeroU64::new(raw).map(Self).ok_or(ZeroSequence)
    }

    /// The raw 1-based sequence number.
    pub fn get(self) -> u64 {
        self.0.get()
    }
}

/// Zero arrived where a 1-based stream position was required.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
#[error("zero is not a 1-based stream position")]
pub struct ZeroSequence;

/// What a writer asserts about a stream's state on append (ADR 0003).
/// Write-side vocabulary only: a load can never report `Any` or
/// `StreamExists`, so those states are unrepresentable in
/// [`StreamVersion`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExpectedVersion {
    /// No assertion; append regardless of stream state.
    Any,
    /// Assert the stream does not exist yet.
    NoStream,
    /// Assert the stream exists, at any version.
    StreamExists,
    /// Assert the stream is exactly at this position.
    Exact(StreamSequence),
}

/// What the store reports about a stream's position (ADR 0003).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StreamVersion {
    /// The stream has no events.
    NoStream,
    /// The stream's last event sits at this position.
    Exact(StreamSequence),
}

/// An observed position is the expectation for the next append.
impl From<StreamVersion> for ExpectedVersion {
    fn from(observed: StreamVersion) -> Self {
        match observed {
            StreamVersion::NoStream => ExpectedVersion::NoStream,
            StreamVersion::Exact(s) => ExpectedVersion::Exact(s),
        }
    }
}

/// An append was requested with no events in it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
#[error("an event batch must contain at least one event")]
pub struct EmptyBatch;

/// The opaque keyed envelope an event carries across the write path
/// and the feed's delivery (ADR 0010). Epoch attaches no meaning to a
/// key; the only interpretation that exists sits at the storage layer
/// (the outbox stream's intent-key uniqueness index).
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct EventMetadata(BTreeMap<String, String>);

impl EventMetadata {
    /// The empty envelope a bare event carries.
    pub fn new() -> Self {
        Self::default()
    }

    /// Set one key, returning the value it replaced.
    pub fn insert(&mut self, key: impl Into<String>, value: impl Into<String>) -> Option<String> {
        self.0.insert(key.into(), value.into())
    }

    /// Read one key.
    pub fn get(&self, key: &str) -> Option<&str> {
        self.0.get(key).map(String::as_str)
    }

    /// Whether no key rides this envelope.
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

/// One event plus the envelope riding it through the write path. A
/// bare event lifts into a record with an empty envelope; a keyed
/// record carries metadata minted at append time, because the envelope
/// is written by the framework, not the domain event.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecordedEvent<E> {
    event: E,
    metadata: EventMetadata,
}

impl<E> RecordedEvent<E> {
    /// A bare record: the event with an empty envelope.
    pub fn new(event: E) -> Self {
        Self {
            event,
            metadata: EventMetadata::new(),
        }
    }

    /// A keyed record: the event with the envelope a writer minted.
    pub fn keyed(event: E, metadata: EventMetadata) -> Self {
        Self { event, metadata }
    }

    /// The domain event.
    pub fn event(&self) -> &E {
        &self.event
    }

    /// The envelope riding it.
    pub fn metadata(&self) -> &EventMetadata {
        &self.metadata
    }

    /// Consume the record into its parts.
    pub fn into_parts(self) -> (E, EventMetadata) {
        (self.event, self.metadata)
    }
}

/// One or more events to append, each carrying its envelope. An empty
/// append is meaningless, so it is rejected at construction rather
/// than reaching a backend.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EventBatch<E>(Vec<RecordedEvent<E>>);

impl<E> EventBatch<E> {
    /// Reject an empty batch at the boundary. Bare events: every
    /// record carries the empty envelope.
    pub fn new(events: Vec<E>) -> Result<Self, EmptyBatch> {
        Self::from_records(events.into_iter().map(RecordedEvent::new).collect())
    }

    /// Build from records already carrying their envelopes.
    pub fn from_records(records: Vec<RecordedEvent<E>>) -> Result<Self, EmptyBatch> {
        if records.is_empty() {
            Err(EmptyBatch)
        } else {
            Ok(Self(records))
        }
    }

    /// The batched records, oldest first.
    pub fn records(&self) -> &[RecordedEvent<E>] {
        &self.0
    }

    /// Consume the batch into its records.
    pub fn into_records(self) -> Vec<RecordedEvent<E>> {
        self.0
    }
}

/// An event's stream-local position and recorded payload.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StreamEntry<E> {
    position: StreamSequence,
    record: RecordedEvent<E>,
}

impl<E> StreamEntry<E> {
    pub fn new(position: StreamSequence, record: RecordedEvent<E>) -> Self {
        Self { position, record }
    }

    pub fn position(&self) -> StreamSequence {
        self.position
    }

    pub fn record(&self) -> &RecordedEvent<E> {
        &self.record
    }

    pub fn into_parts(self) -> (StreamSequence, RecordedEvent<E>) {
        (self.position, self.record)
    }
}

/// A nonempty stream history.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StreamHistory<E>(Vec<StreamEntry<E>>);

impl<E> StreamHistory<E> {
    #[expect(unused_variables, reason = "todo!() body; filled by E45")]
    pub fn new(entries: Vec<StreamEntry<E>>) -> Result<Self, EmptyHistory> {
        todo!()
    }

    pub fn entries(&self) -> &[StreamEntry<E>] {
        &self.0
    }

    pub fn into_entries(self) -> Vec<StreamEntry<E>> {
        self.0
    }
}

/// A stream history without entries.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
#[error("a stream history must contain at least one entry")]
pub struct EmptyHistory;

/// A full stream load: either the stream does not exist, or it has at
/// least one event. Under ADR 0003's semantics a full load's version
/// IS its event count, so `Present` carries no separate position: the
/// one-event-at-sequence-99 state is structurally unrepresentable.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StreamState<E> {
    /// The stream has no events; loads answer this, never an error
    /// (ADR 0003).
    Missing,
    /// The stream exists: its full history, oldest first.
    Present(EventBatch<E>),
}

impl<E> StreamState<E> {
    /// The stream's position: `NoStream` when missing, otherwise the
    /// 1-based count of its history.
    pub fn version(&self) -> StreamVersion {
        match self {
            StreamState::Missing => StreamVersion::NoStream,
            StreamState::Present(batch) => {
                // EventBatch::new rejects empty batches, so a present
                // stream always holds at least one event and its count
                // is a valid 1-based sequence; the Err arm is unreachable.
                match StreamSequence::new(batch.0.len() as u64) {
                    Ok(seq) => StreamVersion::Exact(seq),
                    Err(ZeroSequence) => StreamVersion::NoStream,
                }
            }
        }
    }
}

/// An incremental read: the records at or after the requested position
/// (inclusive, matching the existing PostgreSQL and ESDB contract) and
/// the stream's observed position, each record carrying the envelope
/// its append stored. Empty `records` with an `Exact` position is
/// valid (a cursor past the tail reads nothing); nonempty records on a
/// `NoStream` observation is rejected at construction.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StreamSlice<E> {
    records: Vec<RecordedEvent<E>>,
    at: StreamVersion,
}

impl<E> StreamSlice<E> {
    /// Assemble a slice; rejects records claimed from a stream the
    /// observation says does not exist.
    pub fn new(records: Vec<RecordedEvent<E>>, at: StreamVersion) -> Result<Self, MisshapenSlice> {
        if matches!(at, StreamVersion::NoStream) && !records.is_empty() {
            Err(MisshapenSlice)
        } else {
            Ok(Self { records, at })
        }
    }

    /// The records in the requested range, oldest first.
    pub fn records(&self) -> &[RecordedEvent<E>] {
        &self.records
    }

    /// The stream position observed by the read.
    pub fn at(&self) -> StreamVersion {
        self.at
    }

    /// Consume the slice.
    pub fn into_parts(self) -> (Vec<RecordedEvent<E>>, StreamVersion) {
        (self.records, self.at)
    }
}

/// Events were claimed from a stream whose observation says it does
/// not exist.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
#[error("a slice cannot carry events from a stream observed as NoStream")]
pub struct MisshapenSlice;

/// One event of a category read, carrying the typed id of the stream
/// it belongs to (ADR 0004: category reads return typed ids). The
/// bounds are on the type so an unaddressable record cannot be built.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CategoryEvent<Id, E>
where
    Id: StreamId,
    E: Event,
{
    pub id: Id,
    pub event: E,
}

/// A failed optimistic version check: the writer's assertion against
/// the stream's observed position, in the shapes that can actually
/// conflict. Construction validates the pair, so impossible conflicts
/// (`Any` as the expectation, or an expectation the observation
/// satisfies) are rejected rather than represented.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VersionConflict {
    expected: ExpectedVersion,
    actual: StreamVersion,
}

impl VersionConflict {
    /// Build a conflict from a failed check; rejects pairs that are
    /// not conflicts.
    pub fn new(expected: ExpectedVersion, actual: StreamVersion) -> Result<Self, NotAConflict> {
        let satisfied = match (expected, actual) {
            (ExpectedVersion::Any, _) => true,
            (ExpectedVersion::NoStream, StreamVersion::NoStream) => true,
            (ExpectedVersion::StreamExists, StreamVersion::Exact(_)) => true,
            (ExpectedVersion::Exact(a), StreamVersion::Exact(b)) => a == b,
            _ => false,
        };
        if satisfied {
            Err(NotAConflict)
        } else {
            Ok(Self { expected, actual })
        }
    }

    /// The writer's failed assertion.
    pub fn expected(self) -> ExpectedVersion {
        self.expected
    }

    /// The stream position the store observed.
    pub fn actual(self) -> StreamVersion {
        self.actual
    }
}

/// The expectation/observation pair satisfies the check; there is no
/// conflict to represent.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
#[error("the expectation is satisfied by the observed position; not a conflict")]
pub struct NotAConflict;

/// The single error surface for append outcomes (ADR 0003).
#[derive(Debug, Error)]
pub enum AppendError<E>
where
    E: std::error::Error,
{
    /// The optimistic version check failed.
    #[error("version conflict: {0:?}")]
    Conflict(VersionConflict),
    /// The write path's serialization wait exceeded its bound;
    /// retryable, never a conflict (ADR 0010's funnel contract, the
    /// same outcome [`crate::streams::TransactError::LockTimeout`]
    /// pins for batches).
    #[error("lock wait exceeded the bound after {0:?}; retryable")]
    LockTimeout(std::time::Duration),
    /// The backend failed before the version check could decide.
    #[error(transparent)]
    Backend(#[from] E),
}

/// Failure surface for category reads, which parse stored keys back
/// into typed ids and so can fail two distinct ways a caller handles
/// differently: a backend fault (retryable) or a stored key that does
/// not round-trip (data/config defect).
#[derive(Debug, Error)]
pub enum LoadError<B, P>
where
    B: std::error::Error,
    P: std::error::Error,
{
    /// The backend failed.
    #[error(transparent)]
    Backend(B),
    /// A stored key did not parse into the typed id.
    #[error("stored stream key did not parse into the typed id: {0}")]
    InvalidKey(P),
}

/// Versioned event streams over a typed id (ADRs 0002, 0003, 0004,
/// 0005). `append` takes `&self`: the version check, not the receiver,
/// is the concurrency contract.
#[trait_variant::make(Send)]
pub trait EventStreams<E>
where
    E: Event + Send + Sync + Debug,
{
    /// Typed stream id; `String` works via its concrete [`StreamId`]
    /// impl.
    type Id: StreamId;
    /// Backend failure type wrapped by [`AppendError::Backend`] and
    /// [`LoadError::Backend`].
    type Error: std::error::Error + Send + Sync;

    /// Load one stream in full. A missing stream is
    /// [`StreamState::Missing`], never an error.
    async fn load_stream(&self, id: &Self::Id) -> Result<StreamState<E>, Self::Error>;

    /// Load one stream's events at or after `from` (inclusive), with
    /// the stream's observed position. `None` reads from the start.
    async fn load_stream_from(
        &self,
        id: &Self::Id,
        from: Option<StreamSequence>,
    ) -> Result<StreamSlice<E>, Self::Error>;

    /// Load records inside an inclusive position range, oldest first,
    /// at most `limit` of them, with the stream's observed head. The
    /// records and `at()` derive from one snapshot; `at()` is the head
    /// of the whole stream, not the last returned position or a page
    /// checkpoint.
    ///
    /// A zero limit, a reversed range, a range beyond the head, and a
    /// missing stream all read an empty page while still observing the
    /// head. An upper bound above every storable position includes all
    /// of them; a lower bound above them selects none. SQL backends
    /// select the page before returning payloads for decoding; this
    /// does not bound their internal query-plan work.
    async fn load_stream_page(
        &self,
        id: &Self::Id,
        range: std::ops::RangeInclusive<StreamSequence>,
        limit: usize,
    ) -> Result<StreamSlice<E>, Self::Error>;

    /// Load every event in this repository's category, oldest first,
    /// each carrying its typed stream id.
    async fn load_category(
        &self,
    ) -> Result<
        Vec<CategoryEvent<Self::Id, E>>,
        LoadError<Self::Error, <Self::Id as StreamId>::ParseError>,
    >;

    /// Append the batch if `expected` holds, returning the stream's
    /// new position.
    async fn append(
        &self,
        expected: ExpectedVersion,
        stream: &Self::Id,
        events: &EventBatch<E>,
    ) -> Result<StreamSequence, AppendError<Self::Error>>;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bare_events_lift_into_empty_envelopes() {
        let batch = EventBatch::new(vec![7u8, 9]).expect("two events are nonempty");
        let records = batch.records();
        assert_eq!(records.len(), 2);
        assert!(records.iter().all(|record| record.metadata().is_empty()));
        assert_eq!(records[0].event(), &7);
    }

    #[test]
    fn keyed_records_carry_their_envelopes() {
        let mut envelope = EventMetadata::new();
        envelope.insert("intent", "saga-1/order-5/2");
        let batch = EventBatch::from_records(vec![RecordedEvent::keyed(7u8, envelope)])
            .expect("one event is nonempty");
        let record = &batch.records()[0];
        assert_eq!(record.metadata().get("intent"), Some("saga-1/order-5/2"));
        let (event, metadata) = batch.into_records().pop().expect("one record").into_parts();
        assert_eq!(event, 7);
        assert_eq!(metadata.get("intent"), Some("saga-1/order-5/2"));
    }

    #[test]
    fn an_empty_batch_is_rejected_whichever_way_it_is_built() {
        assert_eq!(EventBatch::<u8>::new(Vec::new()).unwrap_err(), EmptyBatch);
        let empty: Vec<RecordedEvent<u8>> = Vec::new();
        assert_eq!(EventBatch::from_records(empty).unwrap_err(), EmptyBatch);
    }

    #[test]
    fn metadata_insert_reads_and_replaces() {
        let mut envelope = EventMetadata::new();
        assert_eq!(envelope.get("k"), None);
        assert_eq!(envelope.insert("k", "first"), None);
        assert_eq!(envelope.get("k"), Some("first"));
        assert_eq!(envelope.insert("k", "second"), Some("first".to_owned()));
        assert_eq!(envelope.get("k"), Some("second"));
    }
}
