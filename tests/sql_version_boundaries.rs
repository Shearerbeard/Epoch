//! Strictly positive SQL version boundaries.
//!
//! Constructor, ordering and serde-shape checks for `PgVersion` and
//! `SqliteVersion`, plus backend parity for the append lifecycle:
//! `NoStream` -> `Exact(1)` -> `Exact(2)` -> stale-positive conflict.
//!
//! The PostgreSQL cases read `EPOCH_PG_TEST_URL`; see `.env.example`.

#![cfg(any(feature = "sqlite", feature = "postgres"))]

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Recorded {
    marker: u32,
}

impl epoch::decider::Event for Recorded {
    type EntityId = ();

    fn event_type(&self) -> String {
        "Recorded".to_owned()
    }

    fn get_id(&self) -> Self::EntityId {}
}

#[cfg(feature = "sqlite")]
mod sqlite_version {
    use epoch::repository::sqlite::version::SqliteVersion;

    #[test]
    fn rejects_zero_and_negative_sequences() {
        assert!(SqliteVersion::try_from(0).is_err(), "0 is not a position");
        assert!(SqliteVersion::try_from(-1).is_err(), "-1 is not a position");
        assert!(
            SqliteVersion::try_from(i64::MIN).is_err(),
            "i64::MIN is not a position"
        );
    }

    #[test]
    fn accepts_one_and_max_and_exposes_the_sequence() {
        let one = SqliteVersion::try_from(1).expect("1 is a position");
        assert_eq!(one.sequence(), 1);

        let max = SqliteVersion::try_from(i64::MAX).expect("i64::MAX is a position");
        assert_eq!(max.sequence(), i64::MAX);
    }

    #[test]
    fn orders_by_sequence() {
        let one = SqliteVersion::try_from(1).expect("1 is a position");
        let two = SqliteVersion::try_from(2).expect("2 is a position");
        let max = SqliteVersion::try_from(i64::MAX).expect("i64::MAX is a position");

        assert!(one < two);
        assert!(two < max);
        assert_eq!(one, SqliteVersion::try_from(1).expect("1 is a position"));
    }
}

#[cfg(feature = "postgres")]
mod postgres_version {
    use epoch::repository::postgres::version::PgVersion;
    use epoch::repository::RepositoryVersion;

    #[test]
    fn rejects_zero_and_negative_sequences() {
        assert!(PgVersion::try_from(0).is_err(), "0 is not a position");
        assert!(PgVersion::try_from(-1).is_err(), "-1 is not a position");
        assert!(
            PgVersion::try_from(i64::MIN).is_err(),
            "i64::MIN is not a position"
        );
    }

    #[test]
    fn accepts_one_and_max_and_exposes_the_sequence() {
        let one = PgVersion::try_from(1).expect("1 is a position");
        assert_eq!(one.sequence(), 1);

        let max = PgVersion::try_from(i64::MAX).expect("i64::MAX is a position");
        assert_eq!(max.sequence(), i64::MAX);
    }

    #[test]
    fn orders_by_sequence() {
        let one = PgVersion::try_from(1).expect("1 is a position");
        let two = PgVersion::try_from(2).expect("2 is a position");
        let max = PgVersion::try_from(i64::MAX).expect("i64::MAX is a position");

        assert!(one < two);
        assert!(two < max);
        assert_eq!(one, PgVersion::try_from(1).expect("1 is a position"));
    }

    #[test]
    fn serializes_as_the_object_wire_shape() {
        let one = PgVersion::try_from(1).expect("1 is a position");
        let serialized = serde_json::to_value(one).expect("serializes");

        assert_eq!(serialized, serde_json::json!({"sequence": 1}));
    }

    #[test]
    fn nested_exact_round_trips_through_the_object_shape() {
        let one = PgVersion::try_from(1).expect("1 is a position");
        let nested = RepositoryVersion::Exact(one);
        let serialized = serde_json::to_value(nested).expect("serializes");

        assert_eq!(serialized, serde_json::json!({"Exact": {"sequence": 1}}));

        let round_tripped: RepositoryVersion<PgVersion> =
            serde_json::from_value(serialized).expect("deserializes");
        assert_eq!(round_tripped, nested);
    }

    #[test]
    fn deserialization_rejects_non_positive_sequences() {
        for sequence in [0, -1, i64::MIN] {
            let raw = format!(r#"{{"sequence":{sequence}}}"#);
            assert!(
                serde_json::from_str::<PgVersion>(&raw).is_err(),
                "deserialization must reject {raw}"
            );
        }
    }

    #[test]
    fn deserialization_accepts_and_round_trips_the_maximum() {
        let max = PgVersion::try_from(i64::MAX).expect("i64::MAX is a position");
        let serialized = serde_json::to_value(max).expect("serializes");

        assert_eq!(serialized, serde_json::json!({"sequence": i64::MAX}));

        let round_tripped: PgVersion = serde_json::from_value(serialized).expect("deserializes");
        assert_eq!(round_tripped.sequence(), i64::MAX);
    }

    #[test]
    fn deserialization_requests_the_historical_struct_name() {
        use std::cell::Cell;

        use serde::de::{self, Visitor};
        use serde::forward_to_deserialize_any;

        struct NameChecked<'a> {
            requested: &'a Cell<Option<String>>,
        }

        impl<'de, 'a> de::Deserializer<'de> for NameChecked<'a> {
            type Error = de::value::Error;

            fn deserialize_any<V>(self, _visitor: V) -> Result<V::Value, Self::Error>
            where
                V: Visitor<'de>,
            {
                Err(de::Error::custom("expected a named struct"))
            }

            fn deserialize_struct<V>(
                self,
                name: &'static str,
                _fields: &'static [&'static str],
                visitor: V,
            ) -> Result<V::Value, Self::Error>
            where
                V: Visitor<'de>,
            {
                self.requested.set(Some(name.to_owned()));
                let key: &'de str = "sequence";
                let entries = [(key, 1_i64)];
                let map: de::value::MapDeserializer<'de, _, de::value::Error> =
                    de::value::MapDeserializer::new(entries.into_iter());
                visitor.visit_map(map)
            }

            forward_to_deserialize_any! {
                bool i8 i16 i32 i64 i128 u8 u16 u32 u64 u128 f32 f64 char str string
                bytes byte_buf option unit unit_struct newtype_struct seq tuple
                tuple_struct map enum identifier ignored_any
            }
        }

        let requested = Cell::new(None);
        let version = <PgVersion as serde::Deserialize>::deserialize(NameChecked {
            requested: &requested,
        })
        .expect("deserializes the sequence field");

        assert_eq!(
            requested.take().as_deref(),
            Some("PgVersion"),
            "deserialize_struct must request the historical struct name"
        );
        assert_eq!(version.sequence(), 1);
    }
}

#[cfg(feature = "sqlite")]
mod sqlite_backend {
    use super::Recorded;
    use epoch::repository::event::VersionedEventRepositoryWithStreams;
    use epoch::repository::sqlite::error::SqliteRepositoryError;
    use epoch::repository::sqlite::version::SqliteVersion;
    use epoch::repository::sqlite::SqliteEventRepository;
    use epoch::repository::{RepositoryVersion, VersionedRepositoryError};

    const FIRST_POSITION: i64 = 1;
    const SECOND_POSITION: i64 = 2;
    const STALE_POSITION: i64 = 7;

    fn expect_version(sequence: i64) -> RepositoryVersion<SqliteVersion> {
        RepositoryVersion::Exact(
            SqliteVersion::try_from(sequence).expect("test constant is a position"),
        )
    }

    #[actix_rt::test]
    async fn invalid_stored_head_returns_a_version_error() {
        use tokio_rusqlite::Connection;

        let connection = Connection::open_in_memory().await.expect("open sqlite");
        let mut repo = SqliteEventRepository::<Recorded>::new(connection.clone(), "invalid-head");
        repo.migrate().await.expect("schema migrates");
        let stream = "boundaries".to_string();
        let events = vec![Recorded { marker: 1 }];
        repo.append(&RepositoryVersion::NoStream, &stream, &events)
            .await
            .expect("seed the stream");

        // The disabled CHECK lets this reach version decoding instead of failing at the SQL boundary.
        connection
            .call(|conn| {
                conn.execute_batch(
                    "PRAGMA ignore_check_constraints = ON;
                     UPDATE events SET sequence = 0;",
                )
            })
            .await
            .expect("replace the stored sequence");

        assert!(matches!(
            repo.load(Some(&stream)).await,
            Err(VersionedRepositoryError::RepoErr(
                SqliteRepositoryError::InvalidVersion(_)
            ))
        ));
        assert!(matches!(
            repo.append(&RepositoryVersion::Any, &stream, &events).await,
            Err(VersionedRepositoryError::RepoErr(
                SqliteRepositoryError::InvalidVersion(_)
            ))
        ));
    }

    #[actix_rt::test]
    async fn append_lifecycle_and_stale_conflict() {
        let connection = tokio_rusqlite::Connection::open_in_memory()
            .await
            .expect("open in-memory sqlite");
        let mut repo = SqliteEventRepository::<Recorded>::new(connection.clone(), "issue42");
        repo.migrate().await.expect("schema migrates");

        let stream = "boundaries".to_string();

        let (_, first_head) = repo
            .append(
                &RepositoryVersion::NoStream,
                &stream,
                &vec![Recorded { marker: 1 }],
            )
            .await
            .expect("first append on a new stream");
        assert_eq!(first_head, expect_version(FIRST_POSITION));

        let (_, second_head) = repo
            .append(
                &expect_version(FIRST_POSITION),
                &stream,
                &vec![Recorded { marker: 2 }],
            )
            .await
            .expect("append at the exact head");
        assert_eq!(second_head, expect_version(SECOND_POSITION));

        let stale = expect_version(STALE_POSITION);
        let conflict = repo
            .append(&stale, &stream, &vec![Recorded { marker: 3 }])
            .await
            .expect_err("stale positive expectation must conflict");
        match conflict {
            VersionedRepositoryError::VersionConflict(diff) => {
                assert_eq!(diff.expected(), stale);
                assert_eq!(diff.actual(), expect_version(SECOND_POSITION));
            }
            other => panic!("expected a version conflict, got {other:?}"),
        }

        let (history, head) = repo.load(Some(&stream)).await.expect("history loads");
        assert_eq!(head, expect_version(SECOND_POSITION));
        assert_eq!(
            history,
            vec![Recorded { marker: 1 }, Recorded { marker: 2 }]
        );

        for sequence in [i64::MAX - 1, i64::MAX] {
            connection
                .call(move |conn| {
                    conn.execute(
                        "UPDATE events SET sequence = ?1 WHERE sequence > 1",
                        [sequence],
                    )
                })
                .await
                .expect("set the stored head near exhaustion");
            let outcome = repo
                .append(
                    &expect_version(sequence),
                    &stream,
                    &vec![Recorded { marker: 3 }, Recorded { marker: 4 }],
                )
                .await;
            assert!(matches!(
                outcome,
                Err(VersionedRepositoryError::RepoErr(
                    SqliteRepositoryError::SequenceExhausted
                ))
            ));
            assert_eq!(
                repo.load(Some(&stream)).await.expect("history loads"),
                (history.clone(), expect_version(sequence)),
                "exhaustion rolls back the entire batch"
            );
        }
    }
}

#[cfg(feature = "postgres")]
mod postgres_backend {
    use super::Recorded;
    use epoch::repository::event::VersionedEventRepositoryWithStreams;
    use epoch::repository::postgres::error::PgRepositoryError;
    use epoch::repository::postgres::version::PgVersion;
    use epoch::repository::postgres::PgEventRepository;
    use epoch::repository::{RepositoryVersion, VersionedRepositoryError};

    const FIRST_POSITION: i64 = 1;
    const SECOND_POSITION: i64 = 2;
    const STALE_POSITION: i64 = 7;

    fn conn_str() -> String {
        let _ = dotenvy::dotenv();
        std::env::var("EPOCH_PG_TEST_URL").expect(
            "EPOCH_PG_TEST_URL must be set (see .env.example; \
             `cp .env.example .env && docker compose up -d`)",
        )
    }

    fn expect_version(sequence: i64) -> RepositoryVersion<PgVersion> {
        RepositoryVersion::Exact(
            PgVersion::try_from(sequence).expect("test constant is a position"),
        )
    }

    #[actix_rt::test]
    async fn append_lifecycle_and_stale_conflict() {
        let pool = PgEventRepository::<Recorded>::pool_from_conn_str(&conn_str())
            .await
            .expect("pg pool from EPOCH_PG_TEST_URL");
        let stream_type = format!("issue42-{}", rusty_ulid::generate_ulid_string());
        let mut repo = PgEventRepository::<Recorded>::new(pool.clone(), &stream_type);
        repo.migrate().await.expect("schema migrates");

        let stream = "boundaries".to_string();

        let (_, first_head) = repo
            .append(
                &RepositoryVersion::NoStream,
                &stream,
                &vec![Recorded { marker: 1 }],
            )
            .await
            .expect("first append on a new stream");
        assert_eq!(first_head, expect_version(FIRST_POSITION));

        let (_, second_head) = repo
            .append(
                &expect_version(FIRST_POSITION),
                &stream,
                &vec![Recorded { marker: 2 }],
            )
            .await
            .expect("append at the exact head");
        assert_eq!(second_head, expect_version(SECOND_POSITION));

        let stale = expect_version(STALE_POSITION);
        let conflict = repo
            .append(&stale, &stream, &vec![Recorded { marker: 3 }])
            .await
            .expect_err("stale positive expectation must conflict");
        match conflict {
            VersionedRepositoryError::VersionConflict(diff) => {
                assert_eq!(diff.expected(), stale);
                assert_eq!(diff.actual(), expect_version(SECOND_POSITION));
            }
            other => panic!("expected a version conflict, got {other:?}"),
        }

        let (history, head) = repo.load(Some(&stream)).await.expect("history loads");
        assert_eq!(head, expect_version(SECOND_POSITION));
        assert_eq!(
            history,
            vec![Recorded { marker: 1 }, Recorded { marker: 2 }]
        );

        for sequence in [i64::MAX - 1, i64::MAX] {
            pool.get()
                .await
                .expect("pool connection")
                .execute(
                    "UPDATE events SET sequence = $1 \
                     WHERE stream_type = $2 AND stream_key = $3 AND sequence > 1",
                    &[&sequence, &stream_type, &stream],
                )
                .await
                .expect("set the stored head near exhaustion");
            let outcome = repo
                .append(
                    &expect_version(sequence),
                    &stream,
                    &vec![Recorded { marker: 3 }, Recorded { marker: 4 }],
                )
                .await;
            assert!(matches!(
                outcome,
                Err(VersionedRepositoryError::RepoErr(
                    PgRepositoryError::SequenceExhausted
                ))
            ));
            assert_eq!(
                repo.load(Some(&stream)).await.expect("history loads"),
                (history.clone(), expect_version(sequence)),
                "exhaustion rolls back the entire batch"
            );
        }
    }
}
