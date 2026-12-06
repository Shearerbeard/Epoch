use std::error::Error;
use std::fmt::Debug;
use std::marker::PhantomData;

use async_trait::async_trait;
use redis_om::redis::aio::{Connection, MultiplexedConnection};
use redis_om::redis::{cmd, pipe, Cmd, ErrorKind};
use redis_om::RedisError;
use redis_om::{Client, FromRedisValue, StreamModel, ToRedisArgs};
use serde::{de::DeserializeOwned, Serialize};

use crate::decider::Event;

use crate::repository::{event::VersionedEventRepositoryWithStreams, RepositoryVersion};
use crate::repository::{VersionDiff, VersionedRepositoryError, WithFineGrainedStreamId};

use super::{RedisRepositoryError, RedisVersion};

pub trait StreamModelDTO<SM, DTOErr>
where
    SM: StreamModel,
    DTOErr: Error + Debug,
{
    fn into_dto(self) -> SM::Data;
    fn try_from_dto(model: SM::Data) -> Result<Self, DTOErr>
    where
        Self: Sized;
}

#[derive(Debug, Clone)]
pub struct RedisStreamsEventRepository<SM, DTO>
where
    SM: StreamModel<Data = DTO>,
{
    client: Client,
    _sm: PhantomData<SM>,
}

impl<SM, DTO> RedisStreamsEventRepository<SM, DTO>
where
    SM: StreamModel<Data = DTO>,
{
    pub fn new(client: &Client) -> Self {
        Self {
            client: client.to_owned(),
            _sm: PhantomData,
        }
    }

    pub async fn get_connection(&self) -> Result<MultiplexedConnection, RedisError> {
        self.client.get_multiplexed_async_connection().await
    }
}

#[async_trait]
impl<'a, E, SM, DTO, DTOErr>
    VersionedEventRepositoryWithStreams<'a, E, RedisRepositoryError<DTOErr>>
    for RedisStreamsEventRepository<SM, DTO>
where
    E: Event
        + Sync
        + Send
        + Serialize
        + DeserializeOwned
        + Clone
        + Debug
        + StreamModelDTO<SM, DTOErr>,
    SM: StreamModel<Data = DTO> + Send + Sync,
    DTO: WithFineGrainedStreamId + Clone + Send + Sync + redis_om::FromRedisValue,
    DTOErr: Debug + Error + Send + Sync + Clone,
{
    type StreamId = String;
    type Version = RedisVersion;

    async fn load(
        &self,
        id: Option<&Self::StreamId>,
    ) -> Result<
        (Vec<E>, RepositoryVersion<RedisVersion>),
        VersionedRepositoryError<RedisRepositoryError<DTOErr>, RedisVersion>,
    > {
        let mut conn = self
            .get_connection()
            .await
            .map_err(RedisRepositoryError::ConnectionError)
            .map_err(VersionedRepositoryError::RepoErr)?;

        let rv = <SM as StreamModel>::range("-", "+", &mut conn)
            .await
            .map_err(RedisRepositoryError::ReadError)
            .map_err(VersionedRepositoryError::RepoErr)?;

        let mut evts: Vec<E> = vec![];
        let mut redis_version = RepositoryVersion::NoStream;

        for raw_event in rv {
            let dto = raw_event
                .data::<DTO>()
                .map_err(RedisRepositoryError::ParseDTO)
                .map_err(VersionedRepositoryError::RepoErr)?;

            // Filter out events not belonging to sub stream
            // Redis does not currently support filtering streams
            // https://github.com/redis/redis/issues/5827
            if let Some(stream_id) = id {
                if !dto.fine_grained_eq(stream_id) {
                    continue;
                }
            }

            let ev = E::try_from_dto(dto)
                .map_err(RedisRepositoryError::FromDTO)
                .map_err(VersionedRepositoryError::RepoErr)?;

            redis_version =
                RepositoryVersion::Exact(RedisVersion::try_from(raw_event.id.as_ref()).unwrap());

            evts.push(ev);
        }

        Ok((evts, redis_version))
    }

    async fn load_from_version(
        &self,
        version: &RepositoryVersion<RedisVersion>,
        id: Option<&Self::StreamId>,
    ) -> Result<
        (Vec<E>, RepositoryVersion<RedisVersion>),
        VersionedRepositoryError<RedisRepositoryError<DTOErr>, RedisVersion>,
    > {
        let mut conn = self
            .get_connection()
            .await
            .map_err(RedisRepositoryError::ConnectionError)
            .map_err(VersionedRepositoryError::RepoErr)?;

        let start = if let RepositoryVersion::Exact(v) = version {
            v.to_string()
        } else {
            "-".to_string()
        };

        let rv = <SM as StreamModel>::range(start, "+".to_string(), &mut conn)
            .await
            .map_err(RedisRepositoryError::ReadError)
            .map_err(VersionedRepositoryError::RepoErr)?;

        let mut evts: Vec<E> = vec![];
        let mut redis_version = RepositoryVersion::NoStream;

        for raw_event in rv {
            let dto = raw_event
                .data::<DTO>()
                .map_err(RedisRepositoryError::ParseDTO)
                .map_err(VersionedRepositoryError::RepoErr)?;

            // Filter out events not belonging to sub stream
            // Redis does not currently support filtering streams
            // https://github.com/redis/redis/issues/5827
            if let Some(stream_id) = id {
                if !dto.fine_grained_eq(stream_id) {
                    continue;
                }
            }

            let ev = E::try_from_dto(dto)
                .map_err(RedisRepositoryError::FromDTO)
                .map_err(VersionedRepositoryError::RepoErr)?;

            redis_version =
                RepositoryVersion::Exact(RedisVersion::try_from(raw_event.id.as_ref()).unwrap());

            evts.push(ev);
        }

        Ok((evts, redis_version))
    }

    async fn append(
        &mut self,
        version: &RepositoryVersion<RedisVersion>,
        stream: &Self::StreamId,
        events: &Vec<E>,
    ) -> Result<
        (Vec<E>, RepositoryVersion<RedisVersion>),
        VersionedRepositoryError<RedisRepositoryError<DTOErr>, RedisVersion>,
    >
    where
        'a: 'async_trait,
        E: 'async_trait,
    {
        let prepared = events
            .iter()
            .map(|event| {
                prepare_publish::<SM>(&event.clone().into_dto())
                    .map_err(RedisRepositoryError::SaveError)
                    .map_err(VersionedRepositoryError::RepoErr)
            })
            .collect::<Result<Vec<Cmd>, _>>()?;

        // WATCH/MULTI/EXEC is connection state, so this needs a dedicated
        // connection. A multiplexed connection could interleave another
        // caller's commands between WATCH and EXEC.
        let mut connection = self
            .client
            .get_async_connection()
            .await
            .map_err(RedisRepositoryError::ConnectionError)
            .map_err(VersionedRepositoryError::RepoErr)?;

        // `Any` has no condition to check, so it neither watches nor
        // retries. The MULTI/EXEC batch still commits atomically.
        if matches!(version, RepositoryVersion::Any) {
            let version = execute_prepared::<DTOErr>(&mut connection, &prepared)
                .await?
                .expect("EXEC without a watched key cannot abort");
            return Ok((events.to_owned(), version));
        }

        loop {
            // A lane is not a key, so WATCH covers the whole physical stream.
            // The lane head is decoded in Rust from that shared key.
            cmd("WATCH")
                .arg(SM::stream_key())
                .query_async::<_, String>(&mut connection)
                .await
                .map_err(RedisRepositoryError::ConnectionError)
                .map_err(VersionedRepositoryError::RepoErr)?;

            match append_watched::<SM, DTO, DTOErr>(&mut connection, version, stream, &prepared)
                .await?
            {
                AppendAttempt::Committed(version) => {
                    return Ok((events.to_owned(), version));
                }
                AppendAttempt::Conflict(diff) => {
                    return Err(VersionedRepositoryError::VersionConflict(diff));
                }
                // EXEC aborted on a watched key, so retry from the WATCH.
                AppendAttempt::WatchInvalidated => {}
            }
        }
    }
}

enum AppendAttempt {
    Committed(RepositoryVersion<RedisVersion>),
    Conflict(VersionDiff<RedisVersion>),
    WatchInvalidated,
}

/// redis-om 0.1 exposes no prepared publish, so the XADD command is built
/// directly.
fn prepare_publish<SM>(dto: &SM::Data) -> Result<Cmd, RedisError>
where
    SM: StreamModel,
{
    let args = encoded_publish_args(dto)?;

    let mut command = cmd("XADD");
    command.arg(SM::stream_key()).arg("*");
    for arg in args {
        command.arg(arg.as_slice());
    }
    Ok(command)
}

/// Non field/value encodings are rejected before MULTI, which cannot roll back.
fn encoded_publish_args<DTO>(dto: &DTO) -> Result<Vec<Vec<u8>>, RedisError>
where
    DTO: ToRedisArgs,
{
    let args = dto.to_redis_args();
    if args.is_empty() || args.len() & 1 != 0 {
        return Err(RedisError::from((
            ErrorKind::TypeError,
            "XADD DTO must encode nonempty field/value pairs",
        )));
    }
    Ok(args)
}

/// Returns `None` when a watched key changed, in which case nothing ran.
async fn execute_prepared<DTOErr>(
    connection: &mut Connection,
    prepared: &[Cmd],
) -> Result<
    Option<RepositoryVersion<RedisVersion>>,
    VersionedRepositoryError<RedisRepositoryError<DTOErr>, RedisVersion>,
>
where
    DTOErr: Debug + Error,
{
    if prepared.is_empty() {
        return Ok(Some(RepositoryVersion::NoStream));
    }

    let mut pipeline = pipe();
    pipeline.atomic();
    for command in prepared {
        pipeline.add_command(command.clone());
    }

    let ids: Option<Vec<String>> = pipeline
        .query_async(connection)
        .await
        .map_err(RedisRepositoryError::ConnectionError)
        .map_err(VersionedRepositoryError::RepoErr)?;

    let Some(ids) = ids else {
        return Ok(None);
    };

    let last_id = ids
        .last()
        .expect("a nonempty prepared batch returns one id per XADD");
    let version = RedisVersion::try_from(last_id.as_str())
        .map_err(RedisRepositoryError::Version)
        .map_err(VersionedRepositoryError::RepoErr)?;
    Ok(Some(RepositoryVersion::Exact(version)))
}

async fn lane_head<SM, DTO, DTOErr>(
    connection: &mut Connection,
    stream: &str,
) -> Result<Option<RedisVersion>, RedisRepositoryError<DTOErr>>
where
    SM: StreamModel<Data = DTO>,
    DTO: WithFineGrainedStreamId + FromRedisValue,
    DTOErr: Debug + Error,
{
    let messages = <SM as StreamModel>::range_all(connection)
        .await
        .map_err(RedisRepositoryError::ReadError)?;

    for message in messages {
        let dto = message
            .data::<DTO>()
            .map_err(RedisRepositoryError::ParseDTO)?;

        if dto.fine_grained_eq(stream) {
            let version = RedisVersion::try_from(message.id.as_str())
                .map_err(RedisRepositoryError::Version)?;
            return Ok(Some(version));
        }
    }

    Ok(None)
}

/// The caller must WATCH the stream key before this reads the lane head.
/// A commit to that key after the WATCH aborts the following EXEC.
async fn append_watched<SM, DTO, DTOErr>(
    connection: &mut Connection,
    expected: &RepositoryVersion<RedisVersion>,
    stream: &str,
    prepared: &[Cmd],
) -> Result<AppendAttempt, VersionedRepositoryError<RedisRepositoryError<DTOErr>, RedisVersion>>
where
    SM: StreamModel<Data = DTO>,
    DTO: WithFineGrainedStreamId + FromRedisValue,
    DTOErr: Debug + Error,
{
    let actual = lane_head::<SM, DTO, DTOErr>(connection, stream)
        .await
        .map_err(VersionedRepositoryError::RepoErr)?;

    let conflict = match (*expected, actual) {
        (RepositoryVersion::Any, _) => None,
        (RepositoryVersion::Exact(v), Some(head)) if v == head => None,
        (RepositoryVersion::Exact(_), Some(head)) => Some(RepositoryVersion::Exact(head)),
        (RepositoryVersion::Exact(_), None) => Some(RepositoryVersion::NoStream),
        (RepositoryVersion::NoStream, None) => None,
        (RepositoryVersion::NoStream, Some(head)) => Some(RepositoryVersion::Exact(head)),
        (RepositoryVersion::StreamExists, Some(_)) => None,
        (RepositoryVersion::StreamExists, None) => Some(RepositoryVersion::NoStream),
    };

    if let Some(actual) = conflict {
        return Ok(AppendAttempt::Conflict(VersionDiff::new(*expected, actual)));
    }

    let executed = execute_prepared::<DTOErr>(connection, prepared).await?;

    Ok(match executed {
        Some(version) => AppendAttempt::Committed(version),
        None => AppendAttempt::WatchInvalidated,
    })
}

#[cfg(test)]
mod tests {
    use std::convert::Infallible;

    use redis_om::redis::streams::StreamMaxlen;
    use redis_om::redis::{RedisWrite, Value};
    use redis_om::{FromRedisValue, RedisResult, ToRedisArgs};
    use serde::{Deserialize, Serialize};

    use super::*;
    use crate::test_helpers::{
        occ_replay::ordered_replay_spec,
        redis::{TestUserEventDTO, TestUserEventDTOManager},
        repository::{
            versioned_event_repository_with_streams_occ_spec,
            versioned_event_repository_with_streams_spec,
        },
    };

    async fn client_from_environment() -> Client {
        let _ = dotenvy::dotenv().expect("File .env or Env Vars not found");

        let settings: String = dotenvy::var("REDIS_CONNECTION_STRING")
            .expect("Redis to be set in env")
            .parse()
            .expect("Redis connection string to parse");

        let client = Client::open(settings).expect("Redis Client");

        let mut conn = client.get_multiplexed_async_connection().await.unwrap();
        TestUserEventDTOManager::trim(StreamMaxlen::Equals(0), &mut conn)
            .await
            .unwrap();

        client
    }

    type TestRepository = RedisStreamsEventRepository<TestUserEventDTOManager, TestUserEventDTO>;

    async fn fresh_repository() -> TestRepository {
        let client = client_from_environment().await;
        RedisStreamsEventRepository::new(&client)
    }

    #[actix_rt::test]
    async fn repository_spec_tests() {
        // All specs share one physical stream key, so each starts from a
        // trimmed key.
        versioned_event_repository_with_streams_spec(fresh_repository().await).await;
        versioned_event_repository_with_streams_occ_spec(fresh_repository().await).await;
        ordered_replay_spec(fresh_repository().await).await;
    }

    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
    struct OccEvent {
        lane: String,
        label: String,
        malformed: bool,
    }

    impl Event for OccEvent {
        type EntityId = String;

        fn event_type(&self) -> String {
            "OccEvent".to_owned()
        }

        fn get_id(&self) -> Self::EntityId {
            self.lane.clone()
        }
    }

    // Dedicated keys let these tests run beside the shared spec, which trims
    // its own key.
    #[derive(StreamModel, Debug, Clone)]
    #[redis(key = "epoch-redis-occ-mechanisms-v1")]
    pub struct OccTestDTO {
        lane: String,
        label: String,
    }

    impl WithFineGrainedStreamId for OccTestDTO {
        fn to_fine_grained_id(&self) -> String {
            self.lane.clone()
        }
    }

    impl StreamModelDTO<OccTestDTOManager, Infallible> for OccEvent {
        fn into_dto(self) -> OccTestDTO {
            OccTestDTO {
                lane: self.lane,
                label: self.label,
            }
        }

        fn try_from_dto(model: OccTestDTO) -> Result<Self, Infallible> {
            Ok(OccEvent {
                lane: model.lane,
                label: model.label,
                malformed: false,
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
            "epoch-redis-occ-malformed-v1"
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

    impl StreamModelDTO<MalformedOccDTOManager, Infallible> for OccEvent {
        fn into_dto(self) -> MalformedOccDTO {
            MalformedOccDTO {
                inner: OccTestDTO {
                    lane: self.lane,
                    label: self.label,
                },
                dangling: self.malformed,
            }
        }

        fn try_from_dto(model: MalformedOccDTO) -> Result<Self, Infallible> {
            Ok(OccEvent {
                lane: model.inner.lane,
                label: model.inner.label,
                malformed: false,
            })
        }
    }

    type OccRepository = RedisStreamsEventRepository<OccTestDTOManager, OccTestDTO>;
    type MalformedRepository = RedisStreamsEventRepository<MalformedOccDTOManager, MalformedOccDTO>;

    fn unique_lane() -> String {
        format!("occ-{}", rusty_ulid::generate_ulid_string())
    }

    fn occ_event(lane: &str, label: &str) -> OccEvent {
        OccEvent {
            lane: lane.to_owned(),
            label: label.to_owned(),
            malformed: false,
        }
    }

    async fn occ_client_from_environment() -> Client {
        let _ = dotenvy::dotenv().ok();
        let settings = dotenvy::var("REDIS_CONNECTION_STRING").expect("Redis connection string");
        Client::open(settings).expect("Redis client")
    }

    async fn append_any(
        repo: &mut OccRepository,
        lane: &str,
        label: &str,
    ) -> RepositoryVersion<RedisVersion> {
        let lane = lane.to_owned();
        repo.append(
            &RepositoryVersion::Any,
            &lane,
            &vec![occ_event(&lane, label)],
        )
        .await
        .expect("unconditional append")
        .1
    }

    #[test]
    fn encoded_args_require_field_value_pairs() {
        assert!(encoded_publish_args(&Vec::<Vec<u8>>::new()).is_err());
        assert!(encoded_publish_args(&vec![b"only".to_vec()]).is_err());
        assert!(encoded_publish_args(&vec![b"field".to_vec(), b"value".to_vec()]).is_ok());
    }

    #[actix_rt::test]
    async fn forced_watch_invalidation_is_detected_and_rechecked() {
        let client = occ_client_from_environment().await;
        let mut repo = RedisStreamsEventRepository::<OccTestDTOManager, OccTestDTO>::new(&client);

        let lane_a = unique_lane();
        let lane_b = unique_lane();
        let lane_a_head = append_any(&mut repo, &lane_a, "a0").await;

        let dto = <OccEvent as StreamModelDTO<OccTestDTOManager, Infallible>>::into_dto(occ_event(
            &lane_a, "a1",
        ));
        let prepared = vec![
            prepare_publish::<OccTestDTOManager>(&dto).expect("valid DTO encodes field pairs")
        ];

        // Another lane shares the watched physical key, so EXEC aborts even
        // though lane A's head is unchanged.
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

        let attempt = append_watched::<OccTestDTOManager, OccTestDTO, Infallible>(
            &mut watched,
            &lane_a_head,
            &lane_a,
            &prepared,
        )
        .await
        .expect("aborted EXEC is not an I/O error");

        assert!(matches!(attempt, AppendAttempt::WatchInvalidated));
        let (events, head): (Vec<OccEvent>, _) =
            repo.load(Some(&lane_a)).await.expect("lane loads");
        assert_eq!(events, vec![occ_event(&lane_a, "a0")]);
        assert_eq!(head, lane_a_head);

        // EXEC clears the watch, so each append-loop attempt re-watches.
        cmd("WATCH")
            .arg(OccTestDTOManager::stream_key())
            .query_async::<_, String>(&mut watched)
            .await
            .expect("re-watch physical stream key");
        append_any(&mut repo, &lane_a, "a1").await;

        let attempt = append_watched::<OccTestDTOManager, OccTestDTO, Infallible>(
            &mut watched,
            &lane_a_head,
            &lane_a,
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
        let lane = unique_lane();

        let mut connection = client
            .get_async_connection()
            .await
            .expect("malformed fixture connection");
        let _: usize = cmd("DEL")
            .arg(MalformedOccDTOManager::stream_key())
            .query_async(&mut connection)
            .await
            .expect("clear malformed stream");

        let batch = vec![
            occ_event(&lane, "valid"),
            OccEvent {
                malformed: true,
                ..occ_event(&lane, "malformed")
            },
        ];
        let result = repo.append(&RepositoryVersion::Any, &lane, &batch).await;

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
}
