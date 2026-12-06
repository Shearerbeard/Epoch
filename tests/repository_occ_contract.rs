//! Portable OCC guarantees of the versioned repository surface, exercised
//! through the public API against every implementation.
//!
//! The cases cover exact-version OCC. They do not assert full parity for
//! `Any`, `NoStream`, `StreamExists` or empty appends.
//!
//! Run one backend with:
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

use std::{fmt::Debug, sync::Arc};

use tokio::sync::Barrier;

use serde::{Deserialize, Serialize};

use epoch::decider::Event;
use epoch::repository::{
    event::VersionedEventRepositoryWithStreams, RepositoryVersion, VersionedRepositoryError,
};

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

/// The Redis stream key survives test runs, so each case needs its own lane name.
fn unique_lane(prefix: &str) -> String {
    format!("{prefix}-{}", rusty_ulid::generate_ulid_string())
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

async fn portable_occ_contract<R, Err, V>(mut repository: R)
where
    R: VersionedEventRepositoryWithStreams<'static, Entry, Err, StreamId = String, Version = V>
        + Clone
        + Send
        + Sync
        + 'static,
    Err: Debug + Send + Sync + 'static,
    V: Send + Sync + Clone + Eq + Ord + Debug + 'static,
{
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
        let diff = match repository.append(&first_head, &lane, &stale_batch).await {
            Err(VersionedRepositoryError::VersionConflict(diff)) => diff,
            other => panic!("stale exact expectation must conflict, got {other:?}"),
        };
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

    {
        let lane = unique_lane("race");
        let seed = entry(&lane, 1);

        // The in-memory store shares a lane only after the handle has seen it.
        repository
            .append(&RepositoryVersion::NoStream, &lane, &vec![seed.clone()])
            .await
            .expect("NoStream seeds the racing lane");
        let (_, head) = load_lane(&repository, &lane).await;

        // Both writers reuse the same pre-read head. The barrier synchronizes
        // the two spawned attempts without forcing the scheduler to interleave
        // every internal step.
        let batch_a = vec![entry(&lane, 10), entry(&lane, 11)];
        let batch_b = vec![entry(&lane, 20), entry(&lane, 21)];
        let barrier = Arc::new(Barrier::new(2));
        let race = |mut writer: R, batch: Vec<Entry>| {
            let barrier = Arc::clone(&barrier);
            let head = head.clone();
            let lane = lane.clone();
            tokio::spawn(async move {
                barrier.wait().await;
                writer.append(&head, &lane, &batch).await
            })
        };
        let task_a = race(repository.clone(), batch_a.clone());
        let task_b = race(repository.clone(), batch_b.clone());

        let (result_a, result_b) = tokio::join!(task_a, task_b);
        let result_a = result_a.expect("writer A task joins");
        let result_b = result_b.expect("writer B task joins");

        let (winner_batch, (winner_events, winner_head), loser) = match (result_a, result_b) {
            (Ok(won), Err(lost)) => (&batch_a, won, lost),
            (Err(lost), Ok(won)) => (&batch_b, won, lost),
            (state_a, state_b) => {
                panic!("exactly one same-head writer must win: {state_a:?} / {state_b:?}")
            }
        };
        assert_eq!(
            winner_events.as_slice(),
            winner_batch.as_slice(),
            "the winner returned the predeclared batch"
        );

        let loser_actual = match loser {
            VersionedRepositoryError::VersionConflict(diff) => {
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
            winner_head, persisted_head,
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
}

#[cfg(any(feature = "postgres", feature = "esdb", feature = "redis"))]
fn setting(name: &str) -> String {
    let _ = dotenvy::dotenv();
    dotenvy::var(name).unwrap_or_else(|_| panic!("{name} must be set; copy .env.example to .env"))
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

    let pool = PgEventRepository::<Entry>::pool_from_conn_str(&setting("EPOCH_PG_TEST_URL"))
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

    let settings = setting("ESDB_CONNECTION_STRING")
        .parse()
        .expect("the connection string parses");
    let client = eventstore::Client::new(settings).expect("an EventStoreDB client");
    let repository = ESDBEventRepository::<Entry>::new(&client, &unique_lane("esdb-store"));
    portable_occ_contract(repository).await;
}

#[cfg(feature = "redis")]
mod redis_adapter {
    use std::convert::Infallible;

    use epoch::repository::{redis::versioned_event::StreamModelDTO, WithFineGrainedStreamId};
    use redis_om::StreamModel;

    use super::Entry;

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

    impl StreamModelDTO<EntryDTOManager, Infallible> for Entry {
        fn into_dto(self) -> EntryDTO {
            EntryDTO {
                lane: self.lane,
                value: self.value,
            }
        }

        fn try_from_dto(model: EntryDTO) -> Result<Self, Infallible> {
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

    let client =
        redis_om::Client::open(setting("REDIS_CONNECTION_STRING")).expect("a Redis client");
    let repository = RedisStreamsEventRepository::<EntryDTOManager, EntryDTO>::new(&client);
    portable_occ_contract(repository).await;
}
