//! Portable OCC guarantees of the versioned repository surface, exercised
//! through the public API against every implementation.
//!
//! The cases are deliberately the ones every backend claims to implement:
//!
//! - a stale exact expectation conflicts and writes nothing;
//! - two writers sharing one head cannot both commit, even when each
//!   append is a multi-event batch;
//! - writing another logical lane does not invalidate an expectation
//!   loaded from the lane under test.
//!
//! These tests cover exact-version OCC. They do not establish full parity
//! for `Any`, `NoStream`, `StreamExists`, or empty appends.
//!
//! Run the Redis backend with:
//!
//! ```text
//! cargo test --no-default-features --features redis --test repository_occ_contract
//! ```

#![cfg(any(
    feature = "in_memory",
    feature = "sqlite",
    feature = "postgres",
    feature = "esdb",
    feature = "redis"
))]

use std::{
    fmt::Debug,
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    },
    time::{SystemTime, UNIX_EPOCH},
};

use tokio::sync::Barrier;

use serde::{Deserialize, Serialize};

use epoch::decider::Event;
use epoch::repository::{
    event::VersionedEventRepositoryWithStreams, RepositoryVersion, VersionedRepositoryError,
};

/// The lean event every backend stores. Redis maps it through the DTO
/// below; the other backends serialize it directly.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Entry {
    lane: String,
    value: u32,
}

impl Event for Entry {
    type EntityId = String;

    fn event_type(&self) -> String {
        "Entry".to_owned()
    }

    fn get_id(&self) -> Self::EntityId {
        self.lane.clone()
    }
}

fn entry(lane: &str, value: u32) -> Entry {
    Entry {
        lane: lane.to_owned(),
        value,
    }
}

/// A lane name no earlier run of this binary used. The Redis backend
/// keeps one physical stream for the whole database, so lanes must be
/// unique across runs as well as within one.
fn unique_lane(prefix: &str) -> String {
    static NEXT: AtomicUsize = AtomicUsize::new(0);

    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("clock after epoch")
        .as_nanos();
    let counter = NEXT.fetch_add(1, Ordering::Relaxed);
    format!("{prefix}-{nanos}-{}-{counter}", std::process::id())
}

async fn load_lane<'a, R, Err, V>(repository: &R, lane: &str) -> (Vec<Entry>, RepositoryVersion<V>)
where
    R: VersionedEventRepositoryWithStreams<'a, Entry, Err, StreamId = String, Version = V>,
    Err: Debug + Send + Sync,
    V: Send + Sync + Clone + Eq + Ord + Debug,
    Entry: 'a,
{
    repository
        .load(Some(&lane.to_owned()))
        .await
        .expect("the lane loads")
}

/// The three portable cases. The concurrent case seeds before cloning so
/// each task's handle shares the stored lane while remaining a distinct
/// writer.
async fn portable_occ_contract<R, Err, V>(repository: R)
where
    R: VersionedEventRepositoryWithStreams<'static, Entry, Err, StreamId = String, Version = V>
        + Clone
        + Send
        + Sync
        + 'static,
    Err: Debug + Send + Sync + 'static,
    V: Send + Sync + Clone + Eq + Ord + Debug + 'static,
{
    stale_exact_conflicts_without_writing(repository.clone()).await;
    concurrent_same_head_has_one_winner(repository.clone()).await;
    another_lane_does_not_invalidate_head(repository).await;
}

async fn stale_exact_conflicts_without_writing<'a, R, Err, V>(mut repository: R)
where
    R: VersionedEventRepositoryWithStreams<'a, Entry, Err, StreamId = String, Version = V>
        + Send
        + Sync,
    Err: Debug + Send + Sync,
    V: Send + Sync + Clone + Eq + Ord + Debug,
    Entry: 'a,
{
    let lane = unique_lane("stale");
    let seed = entry(&lane, 1);
    let accepted = entry(&lane, 2);

    let (written, first_head) = repository
        .append(&RepositoryVersion::NoStream, &lane, &vec![seed.clone()])
        .await
        .expect("NoStream seeds a fresh lane");
    assert_eq!(written, vec![seed.clone()]);

    let (written, second_head) = repository
        .append(&first_head, &lane, &vec![accepted.clone()])
        .await
        .expect("the current exact head commits");
    assert_eq!(written, vec![accepted.clone()]);
    assert_ne!(first_head, second_head, "the head advanced");

    let stale_batch = vec![entry(&lane, 3), entry(&lane, 4)];
    let outcome = repository.append(&first_head, &lane, &stale_batch).await;

    match outcome {
        Err(VersionedRepositoryError::VersionConflict(diff)) => {
            assert_eq!(
                diff.expected(),
                first_head,
                "the stale expectation is reported"
            );
            assert_eq!(
                diff.actual(),
                second_head,
                "the head it lost to is reported"
            );
        }
        other => panic!("stale exact expectation must conflict, got {other:?}"),
    }

    let (events, head) = load_lane(&repository, &lane).await;
    assert_eq!(
        events,
        vec![seed, accepted],
        "the rejected batch wrote nothing"
    );
    assert_eq!(
        head, second_head,
        "the rejected batch did not move the head"
    );
}

async fn concurrent_same_head_has_one_winner<R, Err, V>(mut repository: R)
where
    R: VersionedEventRepositoryWithStreams<'static, Entry, Err, StreamId = String, Version = V>
        + Clone
        + Send
        + Sync
        + 'static,
    Err: Debug + Send + Sync + 'static,
    V: Send + Sync + Clone + Eq + Ord + Debug + 'static,
{
    let lane = unique_lane("race");
    let seed = entry(&lane, 1);

    // Seed through the handle that is cloned below. The in-memory store
    // only shares a lane once that handle has seen it.
    repository
        .append(&RepositoryVersion::NoStream, &lane, &vec![seed.clone()])
        .await
        .expect("NoStream seeds the racing lane");
    let (_, head) = load_lane(&repository, &lane).await;

    // Both writers own the head read before either attempt and a
    // predeclared multi-event batch. Two spawned tasks on the test's
    // multi-thread runtime meet at the barrier before appending; this
    // synchronizes the attempts but does not force the scheduler to
    // interleave every internal step.
    let batch_a = vec![entry(&lane, 10), entry(&lane, 11)];
    let batch_b = vec![entry(&lane, 20), entry(&lane, 21)];
    let mut writer_a = repository.clone();
    let mut writer_b = repository.clone();

    let barrier = Arc::new(Barrier::new(2));

    let barrier_a = Arc::clone(&barrier);
    let head_a = head.clone();
    let lane_a = lane.clone();
    let batch_a_task = batch_a.clone();
    let task_a = tokio::spawn(async move {
        barrier_a.wait().await;
        writer_a.append(&head_a, &lane_a, &batch_a_task).await
    });

    let barrier_b = Arc::clone(&barrier);
    let head_b = head.clone();
    let lane_b = lane.clone();
    let batch_b_task = batch_b.clone();
    let task_b = tokio::spawn(async move {
        barrier_b.wait().await;
        writer_b.append(&head_b, &lane_b, &batch_b_task).await
    });

    let (result_a, result_b) = tokio::join!(task_a, task_b);
    let result_a = result_a.expect("writer A task joins");
    let result_b = result_b.expect("writer B task joins");

    let (winner_batch, winner_result, loser_result) = match (&result_a, &result_b) {
        (Ok(_), Err(_)) => (&batch_a, &result_a, &result_b),
        (Err(_), Ok(_)) => (&batch_b, &result_b, &result_a),
        _ => panic!("exactly one same-head writer must win: {result_a:?} / {result_b:?}"),
    };

    let (winner_events, winner_head) = match winner_result {
        Ok(result) => result,
        Err(_) => unreachable!("the winner was classified as Ok"),
    };
    assert_eq!(
        winner_events, winner_batch,
        "the winner returned the predeclared batch"
    );

    let loser_actual = match loser_result {
        Err(VersionedRepositoryError::VersionConflict(diff)) => {
            assert_eq!(
                diff.expected(),
                head,
                "the loser competed for the shared head"
            );
            diff.actual()
        }
        other => panic!("the losing writer must conflict, got {other:?}"),
    };

    let (events, persisted_head) = load_lane(&repository, &lane).await;
    assert_eq!(
        events.first(),
        Some(&seed),
        "the seed is still the exact first event"
    );
    assert_eq!(
        &events[1..],
        winner_batch.as_slice(),
        "the whole predeclared winning batch landed"
    );
    assert_eq!(
        winner_head, &persisted_head,
        "the winner-returned head matches the independent persisted read"
    );
    assert_eq!(
        &loser_actual, &persisted_head,
        "the loser's actual head matches the independent persisted read"
    );
    assert!(
        matches!(&persisted_head, RepositoryVersion::Exact(_)),
        "the persisted head is exact"
    );
    assert_ne!(
        persisted_head, head,
        "the winning batch advanced the head past the pre-read head"
    );

    let (tail, tail_head) = repository
        .load_from_version(&persisted_head, Some(&lane))
        .await
        .expect("the persisted head is a valid inclusive cursor");
    assert_eq!(
        tail,
        vec![winner_batch
            .last()
            .expect("the winning batch is nonempty")
            .clone()],
        "the inclusive load from the persisted head returns only the winner's last event"
    );
    assert_eq!(
        tail_head, persisted_head,
        "the inclusive load reports the same head"
    );
}

async fn another_lane_does_not_invalidate_head<'a, R, Err, V>(mut repository: R)
where
    R: VersionedEventRepositoryWithStreams<'a, Entry, Err, StreamId = String, Version = V>
        + Send
        + Sync,
    Err: Debug + Send + Sync,
    V: Send + Sync + Clone + Eq + Ord + Debug,
    Entry: 'a,
{
    let lane = unique_lane("watched");
    let other = unique_lane("bystander");
    let seed = entry(&lane, 1);
    let accepted = vec![entry(&lane, 2), entry(&lane, 3)];
    let bystander = vec![entry(&other, 100), entry(&other, 101)];

    let (_, head) = repository
        .append(&RepositoryVersion::NoStream, &lane, &vec![seed.clone()])
        .await
        .expect("NoStream seeds the watched lane");
    let (_, loaded_head) = load_lane(&repository, &lane).await;
    assert_eq!(head, loaded_head);

    // A different logical lane commits between the head load and the
    // next append. On Redis this changes the shared physical stream key.
    repository
        .append(&RepositoryVersion::NoStream, &other, &bystander)
        .await
        .expect("the bystander lane commits");

    let (written, _) = repository
        .append(&loaded_head, &lane, &accepted)
        .await
        .expect("the watched lane's head is still current");
    assert_eq!(written, accepted);

    let (lane_events, _) = load_lane(&repository, &lane).await;
    let expected: Vec<Entry> = std::iter::once(seed).chain(accepted).collect();
    assert_eq!(lane_events, expected, "the lane keeps its own history");

    let (other_events, _) = load_lane(&repository, &other).await;
    assert_eq!(
        other_events, bystander,
        "the other lane keeps its own history"
    );
}

#[cfg(feature = "in_memory")]
#[tokio::test(flavor = "multi_thread")]
async fn in_memory_occ_contract() {
    use epoch::repository::in_memory::versioned_with_streams::InMemoryEventRepository;

    let repository = InMemoryEventRepository::<Entry>::new(&unique_lane("in-memory-store"));
    portable_occ_contract(repository).await;
}

#[cfg(feature = "sqlite")]
#[tokio::test(flavor = "multi_thread")]
async fn sqlite_occ_contract() {
    use epoch::repository::sqlite::SqliteEventRepository;

    let repository = SqliteEventRepository::<Entry>::open_in_memory(&unique_lane("sqlite-store"))
        .await
        .expect("a private in-memory database");
    repository.migrate().await.expect("the schema migrates");
    portable_occ_contract(repository).await;
}

#[cfg(feature = "postgres")]
#[tokio::test(flavor = "multi_thread")]
async fn postgres_occ_contract() {
    use epoch::repository::postgres::PgEventRepository;

    let _ = dotenvy::dotenv();
    let conn_str = std::env::var("EPOCH_PG_TEST_URL").expect(
        "EPOCH_PG_TEST_URL must be set (see .env.example; \
         `cp .env.example .env && docker compose up -d`)",
    );
    let pool = PgEventRepository::<Entry>::pool_from_conn_str(&conn_str)
        .await
        .expect("a pool from EPOCH_PG_TEST_URL");
    let repository = PgEventRepository::<Entry>::new(pool, &unique_lane("postgres-store"));
    repository.migrate().await.expect("the schema migrates");
    portable_occ_contract(repository).await;
}

#[cfg(feature = "esdb")]
#[tokio::test(flavor = "multi_thread")]
async fn esdb_occ_contract() {
    use epoch::repository::esdb::ESDBEventRepository;

    let _ = dotenvy::dotenv();
    let settings = dotenvy::var("ESDB_CONNECTION_STRING")
        .expect("ESDB_CONNECTION_STRING must be set")
        .parse()
        .expect("the connection string parses");
    let client = eventstore::Client::new(settings).expect("an EventStoreDB client");
    let repository = ESDBEventRepository::<Entry>::new(&client, &unique_lane("esdb-store"));
    portable_occ_contract(repository).await;
}

#[cfg(feature = "redis")]
mod redis_adapter {
    use super::Entry;

    use epoch::repository::{redis::versioned_event::StreamModelDTO, WithFineGrainedStreamId};
    use redis_om::StreamModel;

    /// Redis stores one field/value DTO per entry. The identity mapping
    /// keeps the shared event type free of a second full DTO copy.
    #[derive(Debug, Clone, StreamModel)]
    #[redis(key = "epoch-repository-occ-contract-v1")]
    pub struct EntryDTO {
        pub lane: String,
        pub value: u32,
    }

    impl WithFineGrainedStreamId for EntryDTO {
        fn to_fine_grained_id(&self) -> String {
            self.lane.clone()
        }
    }

    #[derive(Debug, Clone, thiserror::Error)]
    #[error("repository OCC contract DTO error")]
    pub struct EntryDTOErr;

    impl StreamModelDTO<EntryDTOManager, EntryDTOErr> for Entry {
        fn into_dto(self) -> EntryDTO {
            EntryDTO {
                lane: self.lane,
                value: self.value,
            }
        }

        fn try_from_dto(model: EntryDTO) -> Result<Self, EntryDTOErr> {
            Ok(Entry {
                lane: model.lane,
                value: model.value,
            })
        }
    }
}

#[cfg(feature = "redis")]
#[tokio::test(flavor = "multi_thread")]
async fn redis_occ_contract() {
    use epoch::repository::redis::versioned_event::RedisStreamsEventRepository;
    use redis_adapter::{EntryDTO, EntryDTOManager};

    let _ = dotenvy::dotenv();
    let settings: String = dotenvy::var("REDIS_CONNECTION_STRING")
        .expect("REDIS_CONNECTION_STRING must be set")
        .parse()
        .expect("the connection string parses");
    let client = redis_om::Client::open(settings).expect("a Redis client");
    let repository = RedisStreamsEventRepository::<EntryDTOManager, EntryDTO>::new(&client);
    portable_occ_contract(repository).await;
}
