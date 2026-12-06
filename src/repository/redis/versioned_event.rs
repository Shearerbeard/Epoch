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
        // Validate and encode every DTO before any write. MULTI has no
        // rollback, so a malformed field list after a valid XADD would leave
        // partial events behind.
        let prepared = events
            .iter()
            .map(|event| {
                prepare_publish::<SM>(&event.clone().into_dto())
                    .map_err(RedisRepositoryError::SaveError)
                    .map_err(VersionedRepositoryError::RepoErr)
            })
            .collect::<Result<Vec<Cmd>, _>>()?;

        // A dedicated (not multiplexed) connection is required because
        // WATCH/MULTI/EXEC is connection state: a multiplexed connection
        // could interleave another caller's commands between WATCH and EXEC.
        let mut connection = self
            .client
            .get_async_connection()
            .await
            .map_err(RedisRepositoryError::ConnectionError)
            .map_err(VersionedRepositoryError::RepoErr)?;

        // `Any` has no condition to check, so it neither watches nor retries;
        // the MULTI/EXEC batch still commits atomically.
        if matches!(version, RepositoryVersion::Any) {
            let version = execute_prepared::<DTOErr>(&mut connection, &prepared)
                .await?
                .expect("EXEC without a watched key cannot abort");
            return Ok((events.to_owned(), version));
        }

        loop {
            // Watch the physical stream key while the lane head is read. The
            // lane head itself is decoded in Rust because one stream key holds
            // many fine-grained lanes.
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
                // EXEC aborted because the watched key changed. No command in
                // the transaction ran, so re-read the lane head and try again.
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

/// Build the default publish command; redis-om 0.1 exposes no prepared override.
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

/// Reject non field/value encodings before MULTI, which cannot roll back.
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

/// Run the prepared batch; `None` means a watched key changed.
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

/// Find the newest id for `stream` in the shared stream key.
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

/// Check the lane expectation against the watched head, then run the batch.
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
    use redis_om::redis::streams::StreamMaxlen;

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

    #[actix_rt::test]
    async fn repository_spec_tests() {
        let client = client_from_environment().await;
        let event_repository =
            RedisStreamsEventRepository::<TestUserEventDTOManager, TestUserEventDTO>::new(&client);

        // Run both tests in sequence because we cannot specify a stream identifier per test in redis
        let _ = versioned_event_repository_with_streams_spec(event_repository.clone()).await;

        // The OCC spec generates User IDs from 1 again; give it a freshly
        // trimmed physical key so it does not inherit the generic spec's lanes.
        let occ_client = client_from_environment().await;
        let occ_repository =
            RedisStreamsEventRepository::<TestUserEventDTOManager, TestUserEventDTO>::new(
                &occ_client,
            );
        let _ = versioned_event_repository_with_streams_occ_spec(occ_repository).await;

        // The replay spec seeds lanes 100..102; trim the physical key again
        // so it does not inherit the generic spec's lanes.
        let replay_client = client_from_environment().await;
        let replay_repository = RedisStreamsEventRepository::<
            TestUserEventDTOManager,
            TestUserEventDTO,
        >::new(&replay_client);
        ordered_replay_spec(replay_repository).await;
    }
}

#[cfg(test)]
#[path = "versioned_event_occ.rs"]
mod occ_tests;
