//! PostgreSQL [`EventStreams`] backend on the unified 1-based sequence
//! semantics (ADR 0003) and the shared-store `Clone` contract
//! (ADR 0005): clones share one pool and one category, so concurrent
//! writers contend on the same stored streams.
//!
//! Append atomicity, single-writer funnel (ADR 0010 post-pivot).
//! Every event transaction - single append or atomic batch - first
//! takes one global transaction-scoped advisory lock, so exactly one
//! writer is ever in flight. That makes insert order commit order by
//! construction, which is the property the feed's plain-maximum
//! cursor rests on: no event can become visible below an already
//! committed value. The version check runs inside the funnel, so its
//! head observation sees no concurrent writer. The lock is
//! transaction-scoped, so a cancelled future releases it at rollback
//! rather than leaking.
//!
//! The funnel's ordering theorem rests on operating assumptions the
//! schema cannot enforce; every writer of `stream_events` must honor
//! them, forever. Every writer goes through the funnel above - raw
//! SQL, backfills, second services, and pre-funnel binaries from a
//! mixed-version deploy included. The backing sequence keeps its
//! default `CACHE 1`: a larger cache preallocates per session, so two
//! sessions can commit cached values out of draw order even while
//! obeying the lock. Nobody rewinds the sequence (`setval`,
//! `RESTART`): a re-issued value can land below an already-visible
//! one. Transactions run at the default READ COMMITTED: a pool
//! configured for a stronger isolation can stale the head read that
//! backs the version check. A violator's damage is scoped to the
//! categories it writes, and a late out-of-order commit below an
//! advanced feed cursor is silent - no assertion, constraint, or
//! poll invariant can detect it after the fact.
//!
//! Read consistency. Each load is a single statement, which is its own
//! snapshot: a rival append committing mid-read cannot split a read
//! across two views and hand back events that disagree with the
//! position reported with them.

use std::fmt::Debug;
use std::marker::PhantomData;

use bb8::Pool;
use bb8_postgres::PostgresConnectionManager;
use serde::{de::DeserializeOwned, Serialize};
use thiserror::Error;
use tokio_postgres::{NoTls, Row};

use crate::decider::Event;

use super::{
    batch::expectation_satisfied, AppendError, CategoryEvent, EventBatch, EventStreams,
    ExpectedVersion, LoadError, RecordedEvent, StreamId, StreamSequence, StreamSlice, StreamState,
    StreamVersion, VersionConflict,
};

mod batch;
mod feed;
mod migrations;

pub use batch::{EncodedEvent, PgBatch, PgBatchBuilder, PgDatabase, PgWriteError};
pub use feed::PgEventFeed;

/// The connection pool every store in this module runs on.
pub type PgPool = Pool<PostgresConnectionManager<NoTls>>;

/// The single-writer funnel: one advisory lock every event
/// transaction takes before anything else. Distinct from the
/// migration lock and from every two-int stream lock; spells
/// "epwriter".
pub(crate) const WRITER_LOCK: i64 = 0x6570_7772_6974_6572;

/// The default funnel wait bound for both write paths (single append
/// and atomic batch). Long enough that a writer queued behind
/// ordinary work still commits, short enough that a wedged holder
/// surfaces as a retryable timeout rather than a hang.
pub(crate) const DEFAULT_LOCK_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

/// The default idle-in-transaction bound for the write paths: how
/// long an event transaction may sit without an active statement
/// before the server terminates it, evicting a wedged holder.
/// Active SQL, commit, and total client duration remain outside this
/// bound.
pub(crate) const DEFAULT_IDLE_TRANSACTION_TIMEOUT: std::time::Duration =
    std::time::Duration::from_secs(30);

/// A `Duration` as integer milliseconds for a timeout GUC. The value
/// is a count, so there is nothing a caller can inject; `.max(1)`
/// keeps zero unsettable for both writer bounds - the funnel wait
/// ("wait forever") and the idle-in-transaction bound ("no limit").
pub(crate) fn lock_timeout_ms(timeout: std::time::Duration) -> u64 {
    u64::try_from(timeout.as_millis())
        .unwrap_or(u64::MAX)
        .max(1)
}

/// Apply both writer timeout bounds to one event transaction before
/// the funnel acquisition: `SET LOCAL lock_timeout` bounding the
/// funnel wait and `SET LOCAL idle_in_transaction_session_timeout`
/// bounding idle time, in one command. A bound the server rejects as
/// out of range fails loudly rather than saturating.
async fn configure_writer_timeouts(
    tx: &tokio_postgres::Transaction<'_>,
    lock_timeout: std::time::Duration,
    idle_transaction_timeout: std::time::Duration,
) -> Result<(), tokio_postgres::Error> {
    let lock_timeout = lock_timeout_ms(lock_timeout);
    let idle_transaction_timeout = lock_timeout_ms(idle_transaction_timeout);
    tx.batch_execute(&format!(
        "SET LOCAL lock_timeout = '{lock_timeout}ms'; \
         SET LOCAL idle_in_transaction_session_timeout = '{idle_transaction_timeout}ms';"
    ))
    .await
}

/// One category of streams in PostgreSQL, addressed by a typed id.
pub struct PgEventStreams<Id, E> {
    pool: PgPool,
    category: String,
    lock_timeout: std::time::Duration,
    idle_transaction_timeout: std::time::Duration,
    _marker: PhantomData<fn() -> (Id, E)>,
}

impl<Id, E> PgEventStreams<Id, E> {
    /// `category` is this repository's namespace; ids render only their
    /// own identity into it (ADR 0004).
    pub fn new(pool: PgPool, category: &str) -> Self {
        Self {
            pool,
            category: category.to_owned(),
            lock_timeout: DEFAULT_LOCK_TIMEOUT,
            idle_transaction_timeout: DEFAULT_IDLE_TRANSACTION_TIMEOUT,
            _marker: PhantomData,
        }
    }

    /// Set the funnel wait bound. A wedged writer surfaces as the
    /// retryable [`AppendError::LockTimeout`] when the lock wait
    /// expires, never a version conflict (ADR 0010).
    pub fn with_lock_timeout(self, lock_timeout: std::time::Duration) -> Self {
        Self {
            lock_timeout,
            ..self
        }
    }

    /// Set the idle-in-transaction bound: how long an event
    /// transaction may sit without an active statement before the
    /// server terminates it, evicting a wedged writer.
    pub fn with_idle_transaction_timeout(
        self,
        idle_transaction_timeout: std::time::Duration,
    ) -> Self {
        Self {
            idle_transaction_timeout,
            ..self
        }
    }

    /// Apply pending schema migrations in order. Idempotent and safe
    /// under concurrent callers: the whole run is one transaction
    /// behind a transaction-scoped advisory lock, and later callers
    /// find nothing pending.
    pub async fn migrate(&self) -> Result<(), PgStreamsError> {
        let mut conn = self.pool.get().await?;
        migrations::apply(&mut conn).await
    }

    async fn category_rows(&self) -> Result<Vec<Row>, PgStreamsError> {
        let conn = self.pool.get().await?;
        Ok(conn
            .query(
                "SELECT stream_key, sequence, event_data, event_metadata FROM stream_events \
                 WHERE category = $1 \
                 ORDER BY global_sequence ASC",
                &[&self.category],
            )
            .await?)
    }
}

/// Shares the store (ADR 0005); never forks it. Hand-written so the
/// derive's spurious `Id: Clone, E: Clone` bounds are not required of
/// callers.
impl<Id, E> Clone for PgEventStreams<Id, E> {
    fn clone(&self) -> Self {
        Self {
            pool: self.pool.clone(),
            category: self.category.clone(),
            lock_timeout: self.lock_timeout,
            idle_transaction_timeout: self.idle_transaction_timeout,
            _marker: PhantomData,
        }
    }
}

/// Build a pool from an already-parsed postgres configuration.
pub async fn pool_from_config(config: tokio_postgres::Config) -> Result<PgPool, PgStreamsError> {
    Ok(Pool::builder()
        .build(PostgresConnectionManager::new(config, NoTls))
        .await?)
}

/// Build a pool from a postgres connection string, e.g.
/// `postgres://user:pass@host:5432/dbname`. Delegates to
/// [`pool_from_config`] after parsing.
pub async fn pool_from_conn_str(conn_str: &str) -> Result<PgPool, PgStreamsError> {
    let config: tokio_postgres::Config = conn_str.parse().map_err(PgStreamsError::Config)?;
    pool_from_config(config).await
}

/// Backend failure surface wrapped by [`AppendError::Backend`] and
/// [`LoadError::Backend`].
#[derive(Debug, Error)]
pub enum PgStreamsError {
    #[error("connection error: {0}")]
    Connection(#[from] tokio_postgres::Error),

    #[error("connection pool error: {0}")]
    Pool(#[from] bb8::RunError<tokio_postgres::Error>),

    #[error("event payload serialization error: {0}")]
    Serialization(#[from] serde_json::Error),

    /// A server-side lock wait expired: the bounded operation made no
    /// progress and may be retried (the feed-side counterpart of
    /// [`AppendError::LockTimeout`]).
    #[error("lock wait timed out after {0:?}")]
    LockTimeout(std::time::Duration),

    #[error("invalid connection config: {0}")]
    Config(#[source] tokio_postgres::Error),
}

/// Lock-timeout expiry inside an append transaction is a distinct
/// retryable outcome, never a generic backend fault (ADR 0010). Every
/// statement after the funnel acquisition routes its failure through
/// here so an expiry is classified the same wherever it arises - the
/// funnel lock itself, the head read, the inserts, and the commit can
/// all wait on locks.
fn append_statement_error(
    error: tokio_postgres::Error,
    lock_timeout: std::time::Duration,
) -> AppendError<PgStreamsError> {
    if error.code() == Some(&tokio_postgres::error::SqlState::LOCK_NOT_AVAILABLE) {
        // The GUC floors zero/sub-millisecond bounds to 1ms, so the
        // retryable payload names the bound actually in effect.
        AppendError::LockTimeout(std::time::Duration::from_millis(lock_timeout_ms(
            lock_timeout,
        )))
    } else {
        AppendError::Backend(PgStreamsError::Connection(error))
    }
}

/// A stream's highest stored position as the observed version: no rows
/// is `NoStream`, otherwise sequence N.
fn version_of(position: u64) -> StreamVersion {
    match StreamSequence::new(position) {
        Ok(sequence) => StreamVersion::Exact(sequence),
        Err(super::ZeroSequence) => StreamVersion::NoStream,
    }
}

/// Stored positions are written from a 1-based counter, so this is a
/// storage-corruption assertion rather than a runtime branch.
fn stored_position(raw: i64) -> u64 {
    u64::try_from(raw).expect("stored sequences are non-negative")
}

fn decode_entry<E>(row: &Row) -> Result<super::StreamEntry<E>, serde_json::Error>
where
    E: DeserializeOwned,
{
    let position = StreamSequence::new(stored_position(row.get("sequence")))
        .expect("stored positions are nonzero");
    let event = serde_json::from_value(row.get("event_data"))?;
    let metadata = serde_json::from_value(row.get("event_metadata"))?;
    Ok(super::StreamEntry::new(
        position,
        RecordedEvent::keyed(event, metadata),
    ))
}

fn decode_entries<'a, E>(
    rows: impl IntoIterator<Item = &'a Row>,
) -> Result<Vec<super::StreamEntry<E>>, serde_json::Error>
where
    E: DeserializeOwned,
{
    rows.into_iter().map(decode_entry).collect()
}

impl<Id, E> EventStreams<E> for PgEventStreams<Id, E>
where
    Id: StreamId,
    E: Event + Serialize + DeserializeOwned + Send + Sync + Debug,
{
    type Id = Id;
    type Error = PgStreamsError;

    async fn load_stream(&self, id: &Self::Id) -> Result<StreamState<E>, Self::Error> {
        let key = id.stream_key();
        let conn = self.pool.get().await?;
        let rows = conn
            .query(
                "SELECT sequence, event_data, event_metadata FROM stream_events \
                 WHERE category = $1 AND stream_key = $2 \
                 ORDER BY sequence ASC",
                &[&self.category, &key],
            )
            .await?;

        let records = decode_entries(&rows)?;
        if records.is_empty() {
            Ok(StreamState::Missing)
        } else {
            Ok(StreamState::Present(
                super::StreamHistory::new(records).expect("entries were checked nonempty"),
            ))
        }
    }

    async fn load_stream_from(
        &self,
        id: &Self::Id,
        from: Option<StreamSequence>,
    ) -> Result<StreamSlice<E>, Self::Error> {
        let key = id.stream_key();
        // `from` is 1-based and inclusive, and the decisive comparison
        // is in `u64`: a cursor past the tail - any tail, including one
        // beyond what postgres can store - reads nothing.
        let cursor = from.map_or(1, StreamSequence::get);
        let lower_bound = i64::try_from(cursor).unwrap_or(i64::MAX);

        // One statement, so the head and the joined rows derive from one
        // snapshot: a rival append committing mid-read cannot produce a
        // slice whose events disagree with its observation. Only the
        // in-range rows cross the wire; the outer join carries the head
        // on a row with null event columns when nothing is in range.
        let conn = self.pool.get().await?;
        let rows = conn
            .query(
                "SELECT s.head, e.sequence, e.event_data, e.event_metadata \
                  FROM (SELECT COALESCE(MAX(sequence), 0) AS head \
                          FROM stream_events \
                         WHERE category = $1 AND stream_key = $2) s \
                  LEFT JOIN stream_events e \
                    ON e.category = $1 AND e.stream_key = $2 AND e.sequence >= $3 \
                  ORDER BY e.sequence ASC",
                &[&self.category, &key, &lower_bound],
            )
            .await?;

        let head: i64 = rows
            .first()
            .expect("the outer join always reports the head")
            .get("head");
        let in_range = rows.iter().filter(|row| {
            row.get::<_, Option<i64>>("sequence")
                .is_some_and(|sequence| stored_position(sequence) >= cursor)
        });

        // Rows only exist for a stream whose observation is `Exact`.
        Ok(
            StreamSlice::new(decode_entries(in_range)?, version_of(stored_position(head)))
                .expect("in-range rows imply an Exact observation"),
        )
    }

    async fn load_stream_page(
        &self,
        id: &Self::Id,
        range: std::ops::RangeInclusive<StreamSequence>,
        limit: usize,
    ) -> Result<StreamSlice<E>, Self::Error> {
        let key = id.stream_key();
        // The decisive comparison is in `u64` on the range's lower
        // bound: a lower bound past every storable position binds as
        // `i64::MAX` and still selects nothing, while an upper bound
        // past them includes every storable position, so only the
        // lower bound needs the recheck.
        let start = range.start().get();
        let end = range.end().get();
        let lower_bound = i64::try_from(start).unwrap_or(i64::MAX);
        let upper_bound = i64::try_from(end).unwrap_or(i64::MAX);
        // A count too large to bind clamps rather than wrapping
        // negative.
        let page_bound = i64::try_from(limit).unwrap_or(i64::MAX);

        // One statement, so the head and the page derive from one
        // snapshot: a rival append committing mid-read cannot produce
        // a page whose records disagree with its observation. The page
        // is a bounded subquery, so every empty page still reports the
        // head, and only the selected rows cross the wire for decoding.
        let conn = self.pool.get().await?;
        let rows = conn
            .query(
                "SELECT s.head, p.sequence, p.event_data, p.event_metadata \
                   FROM (SELECT COALESCE(MAX(sequence), 0) AS head \
                           FROM stream_events \
                          WHERE category = $1 AND stream_key = $2) s \
                   LEFT JOIN (SELECT sequence, event_data, event_metadata \
                                FROM stream_events \
                               WHERE category = $1 AND stream_key = $2 \
                                 AND sequence BETWEEN $3 AND $4 \
                               ORDER BY sequence ASC \
                               LIMIT $5) p ON TRUE \
                 ORDER BY p.sequence ASC",
                &[
                    &self.category,
                    &key,
                    &lower_bound,
                    &upper_bound,
                    &page_bound,
                ],
            )
            .await?;

        let head: i64 = rows
            .first()
            .expect("the outer join always reports the head")
            .get("head");
        let in_range = rows.iter().filter(|row| {
            row.get::<_, Option<i64>>("sequence")
                .is_some_and(|sequence| stored_position(sequence) >= start)
        });

        // Rows only exist for a stream whose observation is `Exact`.
        Ok(
            StreamSlice::new(decode_entries(in_range)?, version_of(stored_position(head)))
                .expect("in-range rows imply an Exact observation"),
        )
    }

    async fn load_category(
        &self,
    ) -> Result<
        Vec<CategoryEvent<Self::Id, E>>,
        LoadError<Self::Error, <Self::Id as StreamId>::ParseError>,
    > {
        let rows = self.category_rows().await.map_err(LoadError::Backend)?;
        rows.iter()
            .map(|row| {
                let id =
                    Self::Id::parse_key(row.get("stream_key")).map_err(LoadError::InvalidKey)?;
                let entry = decode_entry(row)
                    .map_err(PgStreamsError::Serialization)
                    .map_err(LoadError::Backend)?;
                Ok(CategoryEvent::new(id, entry))
            })
            .collect()
    }

    async fn append(
        &self,
        expected: ExpectedVersion,
        stream: &Self::Id,
        events: &EventBatch<E>,
    ) -> Result<StreamSequence, AppendError<Self::Error>> {
        let key = stream.stream_key();
        let mut conn = self.pool.get().await.map_err(PgStreamsError::Pool)?;
        let tx = conn
            .transaction()
            .await
            .map_err(PgStreamsError::Connection)?;

        configure_writer_timeouts(&tx, self.lock_timeout, self.idle_transaction_timeout)
            .await
            .map_err(PgStreamsError::Connection)?;

        tx.execute("SELECT pg_advisory_xact_lock($1)", &[&WRITER_LOCK])
            .await
            .map_err(|error| append_statement_error(error, self.lock_timeout))?;

        let position: i64 = tx
            .query_one(
                "SELECT COALESCE(MAX(sequence), 0) AS position FROM stream_events \
                 WHERE category = $1 AND stream_key = $2",
                &[&self.category, &key],
            )
            .await
            .map_err(|error| append_statement_error(error, self.lock_timeout))?
            .get("position");
        let observed = version_of(stored_position(position));

        if !expectation_satisfied(expected, observed) {
            return Err(AppendError::Conflict(
                VersionConflict::new(expected, observed)
                    .expect("the expectation just failed against the observation"),
            ));
        }

        let mut next = position;
        for record in events.records() {
            next += 1;
            let event_type = record.event().event_type();
            let event_data =
                serde_json::to_value(record.event()).map_err(PgStreamsError::Serialization)?;
            let event_metadata =
                serde_json::to_value(record.metadata()).map_err(PgStreamsError::Serialization)?;
            tx.execute(
                "INSERT INTO stream_events \
                 (category, stream_key, event_type, sequence, event_data, event_metadata) \
                 VALUES ($1, $2, $3, $4, $5, $6)",
                &[
                    &self.category,
                    &key,
                    &event_type,
                    &next,
                    &event_data,
                    &event_metadata,
                ],
            )
            .await
            .map_err(|error| append_statement_error(error, self.lock_timeout))?;
        }

        tx.commit()
            .await
            .map_err(|error| append_statement_error(error, self.lock_timeout))?;
        Ok(StreamSequence::new(stored_position(next)).expect("a batch holds at least one event"))
    }
}

#[cfg(all(test, feature = "postgres"))]
mod tests {
    use serde::Deserialize;

    use super::*;
    use crate::streams::spec::{
        a_category_read_round_trips_ids_in_append_order,
        a_consumer_pages_a_backlog_to_a_captured_endpoint,
        a_page_read_during_a_rival_append_stays_one_view,
        a_page_reads_exactly_the_requested_bounds,
        a_slice_read_during_a_rival_append_stays_one_view,
        a_slice_reads_from_the_cursor_to_the_head, flash_sale_sells_exactly_the_stock,
        single_event_occ_race_on_empty_stream, single_event_occ_race_on_seeded_stream,
        under_deadline,
    };
    use crate::streams::{EventMetadata, RecordedEvent};

    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
    struct SomethingHappened;

    impl Event for SomethingHappened {
        type EntityId = ();

        fn event_type(&self) -> String {
            "SomethingHappened".to_owned()
        }

        fn get_id(&self) -> Self::EntityId {}
    }

    /// An event carrying a payload, so the shared read-path cases can
    /// tell one stored event from another.
    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
    struct Counted(u32);

    impl Event for Counted {
        type EntityId = ();

        fn event_type(&self) -> String {
            "Counted".to_owned()
        }

        fn get_id(&self) -> Self::EntityId {}
    }

    /// A migrated store over the compose postgres. Spec stream ids carry
    /// ULID nonces, so runs never collide and storage is never cleared.
    async fn store<E>(category: &str) -> PgEventStreams<String, E> {
        // These tests migrate schema and write events into whatever
        // database they are pointed at, so there is no safe default to
        // fall back on: an unset variable must stop the run rather than
        // silently pick a database.
        let _ = dotenvy::dotenv();
        let conn_str = std::env::var("EPOCH_PG_TEST_URL").expect(
            "EPOCH_PG_TEST_URL must be set (see .env.example; \
             `cp .env.example .env && docker compose up -d`)",
        );
        let pool = pool_from_conn_str(&conn_str)
            .await
            .expect("pg pool from EPOCH_PG_TEST_URL");
        let store = PgEventStreams::new(pool, category);
        store.migrate().await.expect("schema migrates");
        store
    }

    /// A writer and a feed over one fresh category, per the feed
    /// suite's fresh-store assumption: count assertions read the
    /// whole category tail.
    async fn writer_and_feed() -> (
        PgEventStreams<String, SomethingHappened>,
        PgEventFeed<SomethingHappened>,
    ) {
        let category = format!("feed-spec-{}", rusty_ulid::generate_ulid_string());
        let _ = dotenvy::dotenv();
        let conn_str = std::env::var("EPOCH_PG_TEST_URL").expect("EPOCH_PG_TEST_URL must be set");
        let pool = pool_from_conn_str(&conn_str)
            .await
            .expect("pg pool from EPOCH_PG_TEST_URL");
        let store = PgEventStreams::new(pool.clone(), &category);
        store.migrate().await.expect("schema migrates");
        (store, PgEventFeed::new(pool, &category))
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn postgres_poll_redelivers_until_acked() {
        let (writer, feed) = writer_and_feed().await;
        crate::streams::feed::spec::poll_redelivers_until_acked(
            writer,
            feed,
            str::to_owned,
            || SomethingHappened,
        )
        .await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn postgres_poll_pages_the_backlog() {
        let (writer, feed) = writer_and_feed().await;
        crate::streams::feed::spec::poll_pages_the_backlog(writer, feed, str::to_owned, || {
            SomethingHappened
        })
        .await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn postgres_ack_is_monotonic() {
        let (writer, feed) = writer_and_feed().await;
        crate::streams::feed::spec::ack_is_monotonic(writer, feed, str::to_owned, || {
            SomethingHappened
        })
        .await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn postgres_ack_rejects_undelivered() {
        let (writer, feed) = writer_and_feed().await;
        crate::streams::feed::spec::ack_rejects_undelivered(writer, feed, str::to_owned, || {
            SomethingHappened
        })
        .await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn postgres_delivery_carries_the_envelope() {
        let (writer, feed) = writer_and_feed().await;
        crate::streams::feed::spec::delivery_carries_the_envelope(
            writer,
            feed,
            str::to_owned,
            || SomethingHappened,
        )
        .await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn postgres_single_event_occ_race_on_empty_stream() {
        let store = store("spec-occ-empty").await;
        under_deadline(single_event_occ_race_on_empty_stream(
            store,
            str::to_owned,
            || SomethingHappened,
        ))
        .await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn postgres_single_event_occ_race_on_seeded_stream() {
        let store = store("spec-occ-seeded").await;
        under_deadline(single_event_occ_race_on_seeded_stream(
            store,
            str::to_owned,
            || SomethingHappened,
        ))
        .await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn postgres_flash_sale_sells_exactly_the_stock() {
        let store = store("spec-flash-sale").await;
        under_deadline(flash_sale_sells_exactly_the_stock(
            store,
            str::to_owned,
            || SomethingHappened,
        ))
        .await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn postgres_a_slice_reads_from_the_cursor_to_the_head() {
        let store = store("spec-slice").await;
        under_deadline(a_slice_reads_from_the_cursor_to_the_head(
            store,
            str::to_owned,
            Counted,
        ))
        .await;
    }

    /// A fresh category per run, per the shared case's whole-category
    /// read: the compose database is never cleared between runs.
    #[tokio::test(flavor = "multi_thread")]
    async fn postgres_a_category_read_round_trips_ids_in_append_order() {
        let category = format!("spec-category-{}", rusty_ulid::generate_ulid_string());
        let store = store(&category).await;
        under_deadline(a_category_read_round_trips_ids_in_append_order(
            store,
            str::to_owned,
            Counted,
        ))
        .await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn postgres_a_slice_read_during_a_rival_append_stays_one_view() {
        let store = store("spec-race").await;
        under_deadline(a_slice_read_during_a_rival_append_stays_one_view(
            store.clone(),
            store,
            str::to_owned,
            Counted,
        ))
        .await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn postgres_a_page_reads_exactly_the_requested_bounds() {
        let store = store("spec-page-bounds").await;
        under_deadline(a_page_reads_exactly_the_requested_bounds(
            store,
            str::to_owned,
            Counted,
        ))
        .await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn postgres_a_consumer_pages_a_backlog_to_a_captured_endpoint() {
        let store = store("spec-page-consumer").await;
        under_deadline(a_consumer_pages_a_backlog_to_a_captured_endpoint(
            store.clone(),
            store,
            str::to_owned,
            Counted,
        ))
        .await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn postgres_a_page_read_during_a_rival_append_stays_one_view() {
        let store = store("spec-page-race").await;
        under_deadline(a_page_read_during_a_rival_append_stays_one_view(
            store.clone(),
            store,
            str::to_owned,
            Counted,
        ))
        .await;
    }

    /// Clamped SQL binds cannot distinguish `i64::MAX` from one past
    /// it. A raw fixture places a valid appended event on that boundary,
    /// so the backend's unsigned recheck must exclude the second page.
    #[tokio::test(flavor = "multi_thread")]
    async fn postgres_a_page_discriminates_the_i64_max_boundary() {
        under_deadline(async {
            let category = format!("spec-page-boundary-{}", rusty_ulid::generate_ulid_string());
            let store = store::<SomethingHappened>(&category).await;
            let key = format!("stream-{}", rusty_ulid::generate_ulid_string());
            let batch = EventBatch::new(vec![SomethingHappened]).expect("one event is nonempty");
            store
                .append(ExpectedVersion::NoStream, &key, &batch)
                .await
                .expect("seed append succeeds");

            let conn = store.pool.get().await.expect("fixture connection");
            let pinned_rows = conn
                .execute(
                    "UPDATE stream_events SET sequence = $1 \
                     WHERE category = $2 AND stream_key = $3",
                    &[&i64::MAX, &category, &key],
                )
                .await
                .expect("pin the seeded row's sequence to the ceiling");
            assert_eq!(pinned_rows, 1, "the one seeded row is the pinned row");

            let ceiling = StreamSequence::new(i64::MAX as u64)
                .expect("the storable ceiling is a 1-based position");
            let one_past = StreamSequence::new(i64::MAX as u64 + 1)
                .expect("one past the ceiling is still a 1-based position");
            let upper = StreamSequence::new(u64::MAX).expect("u64::MAX is a 1-based position");

            let from_ceiling = store
                .load_stream_page(&key, ceiling..=upper, 1)
                .await
                .expect("page load succeeds");
            assert_eq!(
                from_ceiling.entries(),
                [super::super::StreamEntry::new(
                    ceiling,
                    batch.into_records().pop().expect("one event")
                )],
                "a page starting at the ceiling delivers the pinned event"
            );
            assert_eq!(
                from_ceiling.at(),
                StreamVersion::Exact(ceiling),
                "a page starting at the ceiling observes the ceiling as the head"
            );
            let tail = store
                .load_stream_from(&key, Some(ceiling))
                .await
                .expect("tail");
            assert_eq!(tail.entries(), from_ceiling.entries());
            let full = store.load_stream(&key).await.expect("full stream");
            assert_eq!(full.version(), StreamVersion::Exact(ceiling));
            match full {
                StreamState::Present(history) => {
                    assert_eq!(history.entries(), from_ceiling.entries())
                }
                StreamState::Missing => panic!("the stream exists"),
            }
            let category_entries = store.load_category().await.expect("category");
            let stored = category_entries
                .iter()
                .find(|entry| entry.id() == &key)
                .expect("stored stream");
            assert_eq!(stored.entry(), &from_ceiling.entries()[0]);

            let from_one_past = store
                .load_stream_page(&key, one_past..=upper, 1)
                .await
                .expect("page load succeeds");
            assert!(
                from_one_past.entries().is_empty(),
                "a page starting past the ceiling reads nothing"
            );
            assert_eq!(
                from_one_past.at(),
                StreamVersion::Exact(ceiling),
                "an empty page still observes the ceiling as the head"
            );
        })
        .await;
    }

    /// A strict event type pages without decoding what its bounds and
    /// its count exclude, through the shared case over two typed views
    /// of one category: the strict reader and the loose writer.
    #[tokio::test(flavor = "multi_thread")]
    async fn postgres_a_page_selects_before_decoding() {
        #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
        struct NeedsAnObject {
            name: String,
        }

        impl Event for NeedsAnObject {
            type EntityId = ();

            fn event_type(&self) -> String {
                "NeedsAnObject".to_owned()
            }

            fn get_id(&self) -> Self::EntityId {}
        }

        let category = format!("spec-page-decode-{}", rusty_ulid::generate_ulid_string());
        let strict = store::<NeedsAnObject>(&category).await;
        let loose = store::<SomethingHappened>(&category).await;

        under_deadline(crate::streams::spec::a_page_selects_before_decoding(
            strict,
            loose,
            str::to_owned,
            |name| NeedsAnObject {
                name: name.to_owned(),
            },
            || SomethingHappened,
            |error| matches!(error, PgStreamsError::Serialization(_)),
        ))
        .await;
    }

    /// Run `attempt` against a migrated store whose funnel is wedged:
    /// a raw holder on a second connection already holds WRITER_LOCK
    /// in an open transaction, released after the attempt returns. The
    /// store comes back with the outcome so the caller can assert what
    /// the timed-out attempt stored (nothing).
    async fn against_wedged_funnel<F, O>(
        lock_timeout: std::time::Duration,
        attempt: impl FnOnce(PgEventStreams<String, SomethingHappened>) -> F,
    ) -> (PgEventStreams<String, SomethingHappened>, O)
    where
        F: std::future::Future<Output = O>,
    {
        let _ = dotenvy::dotenv();
        let conn_str = std::env::var("EPOCH_PG_TEST_URL").expect("EPOCH_PG_TEST_URL must be set");
        let pool = pool_from_conn_str(&conn_str)
            .await
            .expect("pg pool from EPOCH_PG_TEST_URL");
        let store = PgEventStreams::<String, SomethingHappened>::new(pool.clone(), "spec-funnel")
            .with_lock_timeout(lock_timeout);
        store.migrate().await.expect("schema migrates");

        let mut holder = pool.get().await.expect("a second connection");
        let held = holder.transaction().await.expect("holder transaction");
        held.execute("SELECT pg_advisory_xact_lock($1)", &[&WRITER_LOCK])
            .await
            .expect("the holder takes the funnel lock");

        let outcome = attempt(store.clone()).await;
        held.rollback().await.expect("the holder releases");
        (store, outcome)
    }

    /// A wedged writer holding the funnel is a retryable timeout on
    /// the append path, never a hang and never a conflict.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_wedged_funnel_is_a_retryable_append_timeout() {
        under_deadline(async {
            let bound = std::time::Duration::from_millis(100);
            let key = format!("k-{}", rusty_ulid::generate_ulid_string());
            let (store, outcome) = against_wedged_funnel(bound, |store| {
                let key = key.clone();
                async move {
                    store
                        .append(
                            ExpectedVersion::NoStream,
                            &key,
                            &EventBatch::new(vec![SomethingHappened])
                                .expect("one event is nonempty"),
                        )
                        .await
                }
            })
            .await;
            assert!(
                matches!(outcome, Err(AppendError::LockTimeout(reported)) if reported == bound),
                "expected a retryable funnel timeout, got {outcome:?}"
            );
            assert_eq!(
                store.load_stream(&key).await.expect("load succeeds"),
                StreamState::Missing,
                "a timed-out append stores nothing"
            );
        })
        .await;
    }

    /// A zero configured bound is floored to 1ms server-side, and the
    /// timeout payload reports that effective bound, not the zero the
    /// caller configured - a retry policy sizing its backoff from the
    /// payload must not read a bound that was never in effect.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_zero_funnel_bound_times_out_reporting_the_server_floor() {
        under_deadline(async {
            let key = format!("k-{}", rusty_ulid::generate_ulid_string());
            let (_, outcome) = against_wedged_funnel(std::time::Duration::ZERO, |store| {
                let key = key.clone();
                async move {
                    store
                        .append(
                            ExpectedVersion::NoStream,
                            &key,
                            &EventBatch::new(vec![SomethingHappened])
                                .expect("one event is nonempty"),
                        )
                        .await
                }
            })
            .await;
            assert!(
                matches!(outcome, Err(AppendError::LockTimeout(reported)) if reported == std::time::Duration::from_millis(1)),
                "expected the floored 1ms bound, got {outcome:?}"
            );
        })
        .await;
    }

    /// The funnel's discriminating proof: a holder inside WRITER_LOCK
    /// with an uncommitted insert blocks a rival store append - the
    /// rival is observed waiting on the advisory lock in pg_locks, not
    /// merely unscheduled - and a poll in that window delivers nothing
    /// the holder or the rival wrote; after the holder rolls back, the
    /// rival commits above the holder's burned value and one poll
    /// delivers it. Without the funnel the rival would not wait on the
    /// holder at all, so the observed wait is what proves serialization.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_funnel_holder_blocks_a_rival_append_until_release() {
        use crate::streams::feed::{ConsumerGroup, EventFeed, PollLimit};

        under_deadline(async {
            let _ = dotenvy::dotenv();
            let conn_str =
                std::env::var("EPOCH_PG_TEST_URL").expect("EPOCH_PG_TEST_URL must be set");
            let pool = pool_from_conn_str(&conn_str)
                .await
                .expect("pg pool from EPOCH_PG_TEST_URL");
            let category = format!("feed-funnel-{}", rusty_ulid::generate_ulid_string());
            let store = PgEventStreams::<String, SomethingHappened>::new(pool.clone(), &category);
            store.migrate().await.expect("schema migrates");
            let feed = PgEventFeed::<SomethingHappened>::new(pool.clone(), &category);
            let group = ConsumerGroup::new("funnel-testers").expect("non-empty group");

            let seed_key = format!("seed-{}", rusty_ulid::generate_ulid_string());
            store
                .append(
                    ExpectedVersion::NoStream,
                    &seed_key,
                    &EventBatch::new(vec![SomethingHappened]).expect("one event is nonempty"),
                )
                .await
                .expect("seed append");

            // The holder: the funnel lock plus one uncommitted
            // insert; its drawn sequence value burns at rollback.
            let mut holder_conn = pool.get().await.expect("a second connection");
            let held = holder_conn.transaction().await.expect("holder transaction");
            held.execute("SELECT pg_advisory_xact_lock($1)", &[&WRITER_LOCK])
                .await
                .expect("the holder takes the funnel");
            held.execute(
                "INSERT INTO stream_events \
                 (category, stream_key, event_type, sequence, event_data, event_metadata) \
                 VALUES ($1, $2, 'Held', 1, '\"{}\"'::jsonb, '{}'::jsonb)",
                &[
                    &category,
                    &format!("held-{}", rusty_ulid::generate_ulid_string()),
                ],
            )
            .await
            .expect("the uncommitted insert");
            // The value the holder drew and will burn at rollback,
            // read inside its own session (CURRVAL is session-local).
            let burned: i64 = held
                .query_one(
                    "SELECT CURRVAL('stream_events_global_sequence_seq') AS drawn",
                    &[],
                )
                .await
                .expect("read the holder's drawn value")
                .get("drawn");

            // A rival store append through the funnel must block on
            // the holder. The rival rides its own max_size(1) pool, so
            // its backend's pid - read before the spawn, from the one
            // pooled connection, which the append then leases - is
            // known, and the pg_locks probe below can name that exact
            // waiter instead of any waiter with the funnel key.
            let (rival_pool, rival_pid) = {
                let config: tokio_postgres::Config =
                    conn_str.parse().expect("a valid connection string");
                let pool = PgPool::builder()
                    .max_size(1)
                    .build(PostgresConnectionManager::new(config, NoTls))
                    .await
                    .expect("the rival's single-connection pool builds");
                let conn = pool.get().await.expect("the rival pool's connection");
                let pid: i32 = conn
                    .query_one("SELECT pg_backend_pid() AS pid", &[])
                    .await
                    .expect("the rival backend's pid")
                    .get("pid");
                drop(conn);
                (pool, pid)
            };
            let rival = {
                let store = PgEventStreams::<String, SomethingHappened>::new(rival_pool, &category);
                let key = format!("rival-{}", rusty_ulid::generate_ulid_string());
                tokio::spawn(async move {
                    store
                        .append(
                            ExpectedVersion::NoStream,
                            &key,
                            &EventBatch::new(vec![SomethingHappened])
                                .expect("one event is nonempty"),
                        )
                        .await
                })
            };

            // Establish that the rival actually waits on the funnel:
            // an ungranted advisory-lock row for WRITER_LOCK in
            // pg_locks, bound to the rival's own backend pid so an
            // unrelated session's waiter cannot satisfy the probe. A
            // sleep here could only guess at scheduling; the observed
            // row is the wait itself. Bounded: two seconds, then the
            // test fails.
            // pg_locks stores the halves as oid (unsigned), hence u32.
            let classid = u32::try_from(WRITER_LOCK >> 32).expect("the lock key's high half");
            let objid = u32::try_from(WRITER_LOCK & 0xffff_ffff).expect("the lock key's low half");
            let mut observed_wait = false;
            for _ in 0..40 {
                let waiting: bool = pool
                    .get()
                    .await
                    .expect("a monitor connection")
                    .query_one(
                        "SELECT EXISTS(\
                         SELECT 1 FROM pg_locks \
                         WHERE locktype = 'advisory' AND classid = $1 AND objid = $2 \
                         AND pid = $3 AND NOT granted)",
                        &[&classid, &objid, &rival_pid],
                    )
                    .await
                    .expect("pg_locks probe")
                    .get(0);
                if waiting {
                    observed_wait = true;
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            }
            assert!(
                observed_wait,
                "no writer ever waited on the holder's funnel lock"
            );
            assert!(!rival.is_finished(), "the rival append waits on the funnel");

            // A poll in the window delivers only the seed: the
            // holder's row is uncommitted and invisible, the rival's
            // does not exist yet.
            let windowed = feed
                .poll(&group, PollLimit::new(10).expect("nonzero limit"))
                .await
                .expect("poll inside the holder's window");
            assert_eq!(windowed.len(), 1, "only the seed is visible in the window");
            let tip = windowed.last().expect("the seed entry").position();
            feed.ack(&group, tip).await.expect("ack the seed tip");

            held.rollback().await.expect("the holder releases");
            rival
                .await
                .expect("rival task")
                .expect("the rival commits once the funnel frees");

            // The rival's event delivers above the acked tip, and
            // above the value the holder burned: insert order is
            // commit order, and the burn never appears.
            let settled = feed
                .poll(&group, PollLimit::new(10).expect("nonzero limit"))
                .await
                .expect("poll after the release");
            assert_eq!(
                settled.len(),
                1,
                "the rival's event delivers after the release"
            );
            assert!(
                settled[0].position() > tip,
                "the rival committed above the acked tip"
            );
            let burned = u64::try_from(burned).expect("a sequence value is non-negative");
            assert!(
                settled[0].position().get() > burned,
                "the rival committed above the holder's burned value"
            );
        })
        .await;
    }

    /// The envelope a keyed append carries is the envelope the row
    /// stores; a bare append stores the empty object (ADR 0010's seam).
    #[tokio::test(flavor = "multi_thread")]
    async fn postgres_the_envelope_written_is_the_envelope_stored() {
        let store = store("spec-envelope").await;
        let key = format!("stream-{}", rusty_ulid::generate_ulid_string());

        let mut envelope = EventMetadata::new();
        envelope.insert("intent", "saga-1/order-5/2");
        let batch = EventBatch::from_records(vec![
            RecordedEvent::new(SomethingHappened),
            RecordedEvent::keyed(SomethingHappened, envelope),
        ])
        .expect("two events are nonempty");
        store
            .append(ExpectedVersion::NoStream, &key, &batch)
            .await
            .expect("append succeeds");

        let conn = store.pool.get().await.expect("assertion connection");
        let rows = conn
            .query(
                "SELECT event_metadata FROM stream_events \
                 WHERE category = $1 AND stream_key = $2 ORDER BY sequence",
                &[&"spec-envelope", &key],
            )
            .await
            .expect("envelope read");
        assert_eq!(rows.len(), 2);
        assert_eq!(
            rows[0].get::<_, serde_json::Value>("event_metadata"),
            serde_json::json!({}),
            "a bare event stores the empty envelope"
        );
        assert_eq!(
            rows[1].get::<_, serde_json::Value>("event_metadata"),
            serde_json::json!({"intent": "saga-1/order-5/2"}),
            "a keyed event stores its envelope"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn postgres_a_keyed_append_loads_back_with_its_envelope() {
        let store = store("spec-envelope-load").await;
        crate::streams::spec::under_deadline(
            crate::streams::spec::a_keyed_append_loads_back_with_its_envelope(
                store,
                str::to_owned,
                || SomethingHappened,
            ),
        )
        .await;
    }
}
