use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use redis_om::redis::{RedisWrite, Value};
use redis_om::{FromRedisValue, RedisResult, StreamModel, ToRedisArgs};
use serde::{Deserialize, Serialize};

use super::*;
use crate::test_helpers::deciders::user::UserId;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct OccEvent {
    lane: UserId,
    label: String,
    valid: bool,
}

impl Event for OccEvent {
    type EntityId = UserId;

    fn event_type(&self) -> String {
        "OccEvent".to_owned()
    }

    fn get_id(&self) -> Self::EntityId {
        self.lane
    }
}

#[derive(Debug, Clone, thiserror::Error)]
#[error("occ test DTO error")]
struct OccDTOErr;

#[derive(StreamModel, Debug, Clone)]
#[redis(key = "epoch-issue50-occ-v2")]
pub struct OccTestDTO {
    lane: String,
    label: String,
}

impl WithFineGrainedStreamId for OccTestDTO {
    fn to_fine_grained_id(&self) -> String {
        self.lane.clone()
    }
}

impl StreamModelDTO<OccTestDTOManager, OccDTOErr> for OccEvent {
    fn into_dto(self) -> OccTestDTO {
        OccTestDTO {
            lane: self.lane.to_string(),
            label: self.label,
        }
    }

    fn try_from_dto(model: OccTestDTO) -> Result<Self, OccDTOErr> {
        Ok(OccEvent {
            lane: model.lane.parse().map_err(|_| OccDTOErr)?,
            label: model.label,
            valid: true,
        })
    }
}

#[derive(Debug, Clone)]
struct MalformedOccDTO {
    inner: OccTestDTO,
    dangling: bool,
}

impl ToRedisArgs for MalformedOccDTO {
    fn write_redis_args<W>(&self, out: &mut W)
    where
        W: ?Sized + RedisWrite,
    {
        self.inner.write_redis_args(out);
        if self.dangling {
            out.write_arg(b"dangling");
        }
    }
}

impl FromRedisValue for MalformedOccDTO {
    fn from_redis_value(value: &Value) -> RedisResult<Self> {
        Ok(Self {
            inner: OccTestDTO::from_redis_value(value)?,
            dangling: false,
        })
    }
}

struct MalformedOccDTOManager;

impl StreamModel for MalformedOccDTOManager {
    type Data = MalformedOccDTO;

    fn stream_key() -> &'static str {
        "epoch-issue50-malformed-v2"
    }

    fn group_name(&self) -> &str {
        "occ-test"
    }

    fn consumer_name(&self) -> &str {
        "occ-test"
    }
}

impl WithFineGrainedStreamId for MalformedOccDTO {
    fn to_fine_grained_id(&self) -> String {
        self.inner.to_fine_grained_id()
    }
}

impl StreamModelDTO<MalformedOccDTOManager, OccDTOErr> for OccEvent {
    fn into_dto(self) -> MalformedOccDTO {
        MalformedOccDTO {
            inner: OccTestDTO {
                lane: self.lane.to_string(),
                label: self.label,
            },
            dangling: !self.valid,
        }
    }

    fn try_from_dto(model: MalformedOccDTO) -> Result<Self, OccDTOErr> {
        Ok(OccEvent {
            lane: model.inner.lane.parse().map_err(|_| OccDTOErr)?,
            label: model.inner.label,
            valid: true,
        })
    }
}

type OccRepository = RedisStreamsEventRepository<OccTestDTOManager, OccTestDTO>;
type OccError = RedisRepositoryError<OccDTOErr>;
type OccAppendResult = Result<
    (Vec<OccEvent>, RepositoryVersion<RedisVersion>),
    VersionedRepositoryError<OccError, RedisVersion>,
>;
type MalformedRepository = RedisStreamsEventRepository<MalformedOccDTOManager, MalformedOccDTO>;

struct Lane {
    id: UserId,
    key: String,
}

impl Lane {
    fn new() -> Self {
        let id = unique_user_id();
        Self {
            id,
            key: id.to_string(),
        }
    }

    fn event(&self, label: &str) -> OccEvent {
        OccEvent {
            lane: self.id,
            label: label.to_owned(),
            valid: true,
        }
    }
}

fn unique_user_id() -> UserId {
    static NEXT: AtomicUsize = AtomicUsize::new(0);

    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("clock after epoch")
        .as_nanos() as usize;
    (nanos ^ ((std::process::id() as usize) << 32))
        .wrapping_add(NEXT.fetch_add(1, Ordering::Relaxed))
}

async fn occ_client_from_environment() -> Client {
    let _ = dotenvy::dotenv().ok();

    let settings: String = dotenvy::var("REDIS_CONNECTION_STRING")
        .expect("Redis to be set in env")
        .parse()
        .expect("Redis connection string to parse");

    Client::open(settings).expect("Redis Client")
}

fn occ_repository(client: &Client) -> OccRepository {
    RedisStreamsEventRepository::new(client)
}

fn expect_conflict(result: OccAppendResult) -> VersionDiff<RedisVersion> {
    match result {
        Err(VersionedRepositoryError::VersionConflict(diff)) => diff,
        other => panic!("expected a version conflict, got {other:?}"),
    }
}

async fn load_lane(
    repo: &OccRepository,
    lane: &Lane,
) -> (Vec<OccEvent>, RepositoryVersion<RedisVersion>) {
    repo.load(Some(&lane.key)).await.expect("lane loads")
}

async fn append_any(
    repo: &mut OccRepository,
    lane: &Lane,
    label: &str,
) -> RepositoryVersion<RedisVersion> {
    repo.append(&RepositoryVersion::Any, &lane.key, &vec![lane.event(label)])
        .await
        .expect("unconditional append")
        .1
}

struct ArgsShape(&'static [&'static [u8]]);

impl ToRedisArgs for ArgsShape {
    fn write_redis_args<W>(&self, out: &mut W)
    where
        W: ?Sized + RedisWrite,
    {
        for arg in self.0 {
            out.write_arg(arg);
        }
    }
}

#[test]
fn encoded_args_require_field_value_pairs() {
    assert!(encoded_publish_args(&ArgsShape(&[])).is_err());
    assert!(encoded_publish_args(&ArgsShape(&[b"only"])).is_err());
    assert!(encoded_publish_args(&ArgsShape(&[b"field", b"value"])).is_ok());
}

#[actix_rt::test]
async fn lane_existence_expectations_are_lane_local() {
    let client = occ_client_from_environment().await;
    let mut repo = occ_repository(&client);

    let existing = Lane::new();
    let exact = append_any(&mut repo, &existing, "seed").await;

    let fresh = Lane::new();
    let (written, version) = repo
        .append(
            &RepositoryVersion::NoStream,
            &fresh.key,
            &vec![fresh.event("new")],
        )
        .await
        .expect("NoStream is local to the lane");
    assert_eq!(written, vec![fresh.event("new")]);
    assert!(matches!(version, RepositoryVersion::Exact(_)));

    let diff = expect_conflict(
        repo.append(
            &RepositoryVersion::NoStream,
            &existing.key,
            &vec![existing.event("duplicate")],
        )
        .await,
    );
    assert_eq!(diff.expected(), RepositoryVersion::NoStream);
    assert_eq!(diff.actual(), exact);

    let absent = Lane::new();
    let diff = expect_conflict(
        repo.append(
            &RepositoryVersion::StreamExists,
            &absent.key,
            &vec![absent.event("absent")],
        )
        .await,
    );
    assert_eq!(diff.expected(), RepositoryVersion::StreamExists);
    assert_eq!(diff.actual(), RepositoryVersion::NoStream);

    repo.append(
        &RepositoryVersion::StreamExists,
        &existing.key,
        &vec![existing.event("more")],
    )
    .await
    .expect("the existing lane satisfies StreamExists");

    let (events, _) = load_lane(&repo, &fresh).await;
    assert_eq!(events, vec![fresh.event("new")]);
}

#[actix_rt::test]
async fn same_head_multi_event_batches_have_one_winner() {
    let client = occ_client_from_environment().await;
    let lane = Lane::new();
    let mut seeder = occ_repository(&client);
    append_any(&mut seeder, &lane, "seed").await;
    let (_, head) = load_lane(&seeder, &lane).await;

    let batch_a = vec![lane.event("a1"), lane.event("a2")];
    let batch_b = vec![lane.event("b1"), lane.event("b2")];

    let mut repo_a = occ_repository(&client);
    let second_client = occ_client_from_environment().await;
    let mut repo_b = occ_repository(&second_client);

    let (result_a, result_b) = futures::future::join(
        repo_a.append(&head, &lane.key, &batch_a),
        repo_b.append(&head, &lane.key, &batch_b),
    )
    .await;

    let (winner, loser) = match (&result_a, &result_b) {
        (Ok(_), Err(_)) => (&batch_a, &result_b),
        (Err(_), Ok(_)) => (&batch_b, &result_a),
        _ => panic!("expected exactly one winner: {result_a:?} / {result_b:?}"),
    };
    assert!(matches!(
        loser,
        Err(VersionedRepositoryError::VersionConflict(_))
    ));

    let (events, _) = load_lane(&seeder, &lane).await;
    assert_eq!(events.len(), 3);
    assert_eq!(&events[1..], winner.as_slice());
}

#[actix_rt::test]
async fn empty_batch_checks_expectation_and_preserves_no_stream() {
    let client = occ_client_from_environment().await;
    let mut repo = occ_repository(&client);

    let lane = Lane::new();
    let fresh = Lane::new();
    let empty = Vec::new();
    let current = append_any(&mut repo, &lane, "seed").await;

    let diff = expect_conflict(
        repo.append(&RepositoryVersion::NoStream, &lane.key, &empty)
            .await,
    );
    assert_eq!(diff.actual(), current);

    let (written, version) = repo
        .append(&current, &lane.key, &empty)
        .await
        .expect("matching empty batch succeeds");
    assert!(written.is_empty());
    assert_eq!(version, RepositoryVersion::NoStream);

    let (written, version) = repo
        .append(&RepositoryVersion::NoStream, &fresh.key, &empty)
        .await
        .expect("absent lane satisfies NoStream");
    assert!(written.is_empty());
    assert_eq!(version, RepositoryVersion::NoStream);

    let diff = expect_conflict(
        repo.append(&RepositoryVersion::StreamExists, &fresh.key, &empty)
            .await,
    );
    assert_eq!(diff.actual(), RepositoryVersion::NoStream);

    let (written, version) = repo
        .append(&RepositoryVersion::StreamExists, &lane.key, &empty)
        .await
        .expect("existing lane satisfies StreamExists");
    assert!(written.is_empty());
    assert_eq!(version, RepositoryVersion::NoStream);
}

#[actix_rt::test]
async fn forced_watch_invalidation_is_detected_and_rechecked() {
    let client = occ_client_from_environment().await;
    let mut repo = occ_repository(&client);

    let lane_a = Lane::new();
    let lane_b = Lane::new();
    append_any(&mut repo, &lane_a, "a0").await;
    let (_, lane_a_head) = load_lane(&repo, &lane_a).await;

    let dto =
        <OccEvent as StreamModelDTO<OccTestDTOManager, OccDTOErr>>::into_dto(lane_a.event("a1"));
    let prepared =
        vec![prepare_publish::<OccTestDTOManager>(&dto).expect("valid DTO encodes field pairs")];

    // WATCH first, then write another lane on a different connection. The
    // watched EXEC must abort even though lane A's head is unchanged.
    let mut watched = client
        .get_async_connection()
        .await
        .expect("dedicated watching connection");
    cmd("WATCH")
        .arg(OccTestDTOManager::stream_key())
        .query_async::<_, String>(&mut watched)
        .await
        .expect("watch physical stream key");

    append_any(&mut repo, &lane_b, "b0").await;

    let attempt = append_watched::<OccTestDTOManager, OccTestDTO, OccDTOErr>(
        &mut watched,
        &lane_a_head,
        &lane_a.key,
        &prepared,
    )
    .await
    .expect("aborted EXEC is not an I/O error");

    assert!(matches!(attempt, AppendAttempt::WatchInvalidated));
    let (events, head) = load_lane(&repo, &lane_a).await;
    assert_eq!(events, vec![lane_a.event("a0")]);
    assert_eq!(head, lane_a_head);

    // The next iteration re-watches and reads the lane again.
    cmd("WATCH")
        .arg(OccTestDTOManager::stream_key())
        .query_async::<_, String>(&mut watched)
        .await
        .expect("re-watch physical stream key");
    append_any(&mut repo, &lane_a, "a1").await;

    let attempt = append_watched::<OccTestDTOManager, OccTestDTO, OccDTOErr>(
        &mut watched,
        &lane_a_head,
        &lane_a.key,
        &prepared,
    )
    .await
    .expect("recheck is a version check, not an I/O error");

    assert!(matches!(attempt, AppendAttempt::Conflict(_)));
}

#[actix_rt::test]
async fn malformed_dto_after_valid_dto_writes_nothing() {
    let client = occ_client_from_environment().await;
    let mut repo: MalformedRepository = RedisStreamsEventRepository::new(&client);
    let lane = Lane::new();

    let mut connection = client
        .get_async_connection()
        .await
        .expect("malformed fixture connection");
    let _deleted: usize = cmd("DEL")
        .arg(MalformedOccDTOManager::stream_key())
        .query_async(&mut connection)
        .await
        .expect("clear malformed stream");

    let batch = vec![
        lane.event("valid"),
        OccEvent {
            valid: false,
            ..lane.event("malformed")
        },
    ];
    let result = repo
        .append(&RepositoryVersion::Any, &lane.key, &batch)
        .await;

    assert!(
        matches!(
            result,
            Err(VersionedRepositoryError::RepoErr(
                RedisRepositoryError::SaveError(_)
            ))
        ),
        "invalid field pairs must fail before the write: {result:?}"
    );

    let len: usize = cmd("XLEN")
        .arg(MalformedOccDTOManager::stream_key())
        .query_async(&mut connection)
        .await
        .expect("malformed stream length");
    assert_eq!(len, 0, "prevalidation must run before the first XADD");
}
