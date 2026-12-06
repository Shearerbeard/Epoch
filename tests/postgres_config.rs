//! Typed pool construction and error-source proofs for both PostgreSQL surfaces.

#![cfg(feature = "postgres")]

use std::error::Error as _;

use epoch::repository::postgres::error::PgRepositoryError;
use epoch::repository::postgres::PgEventRepository;
use epoch::streams::postgres::{pool_from_config, pool_from_conn_str, PgStreamsError};

/// An unknown configuration option, rejected by the pure parser before
/// any connection attempt.
const MALFORMED_DSN: &str = "bogus_option=1";

fn conn_str() -> String {
    let _ = dotenvy::dotenv();
    std::env::var("EPOCH_PG_TEST_URL").expect(
        "EPOCH_PG_TEST_URL must be set (see .env.example; \
         `cp .env.example .env && docker compose up -d`)",
    )
}

/// `Config` must retain the driver error as its source, and the driver
/// error must retain a source of its own. A flattened or misclassified
/// error fails either link.
fn assert_config_source_chain(error: &dyn std::error::Error) {
    let driver = error
        .source()
        .expect("Config retains the driver error as its source")
        .downcast_ref::<tokio_postgres::Error>()
        .expect("Config source is the driver error");
    assert!(
        driver.source().is_some(),
        "the driver error retains its own source"
    );
}

#[tokio::test]
async fn streams_malformed_conn_str_retains_config_source() {
    let error = match pool_from_conn_str(MALFORMED_DSN).await {
        Ok(_) => panic!("a malformed DSN must not build a pool"),
        Err(error) => error,
    };
    assert!(
        matches!(&error, PgStreamsError::Config(_)),
        "expected Config, got {error:?}"
    );
    assert_config_source_chain(&error);
}

#[tokio::test]
async fn streams_valid_typed_config_builds_usable_pool() {
    let config: tokio_postgres::Config = conn_str().parse().expect("fixture parses");
    let pool = pool_from_config(config)
        .await
        .expect("typed config builds a pool");
    let conn = pool.get().await.expect("pool yields a connection");
    let row = conn.query_one("SELECT 1", &[]).await.expect("SELECT 1");
    assert_eq!(row.get::<_, i32>(0), 1);
}

#[tokio::test]
async fn streams_valid_conn_str_builds_usable_pool() {
    let pool = pool_from_conn_str(&conn_str())
        .await
        .expect("conn string builds a pool");
    let conn = pool.get().await.expect("pool yields a connection");
    let row = conn.query_one("SELECT 1", &[]).await.expect("SELECT 1");
    assert_eq!(row.get::<_, i32>(0), 1);
}

#[test]
fn streams_driver_errors_map_to_connection() {
    let driver: tokio_postgres::Error = MALFORMED_DSN
        .parse::<tokio_postgres::Config>()
        .expect_err("malformed DSN fails to parse");
    let mapped: PgStreamsError = driver.into();
    assert!(
        matches!(mapped, PgStreamsError::Connection(_)),
        "the blanket From must still map driver errors to Connection"
    );
}

#[tokio::test]
async fn repository_malformed_conn_str_retains_config_source() {
    let error = match PgEventRepository::<()>::pool_from_conn_str(MALFORMED_DSN).await {
        Ok(_) => panic!("a malformed DSN must not build a pool"),
        Err(error) => error,
    };
    assert!(
        matches!(&error, PgRepositoryError::Config(_)),
        "expected Config, got {error:?}"
    );
    assert_config_source_chain(&error);
}

#[tokio::test]
async fn repository_valid_typed_config_builds_usable_pool() {
    let config: tokio_postgres::Config = conn_str().parse().expect("fixture parses");
    let pool = PgEventRepository::<()>::pool_from_config(config)
        .await
        .expect("typed config builds a pool");
    let conn = pool.get().await.expect("pool yields a connection");
    let row = conn.query_one("SELECT 1", &[]).await.expect("SELECT 1");
    assert_eq!(row.get::<_, i32>(0), 1);
}

#[tokio::test]
async fn repository_valid_conn_str_builds_usable_pool() {
    let pool = PgEventRepository::<()>::pool_from_conn_str(&conn_str())
        .await
        .expect("conn string builds a pool");
    let conn = pool.get().await.expect("pool yields a connection");
    let row = conn.query_one("SELECT 1", &[]).await.expect("SELECT 1");
    assert_eq!(row.get::<_, i32>(0), 1);
}

#[test]
fn repository_driver_errors_map_to_connection() {
    let driver: tokio_postgres::Error = MALFORMED_DSN
        .parse::<tokio_postgres::Config>()
        .expect_err("malformed DSN fails to parse");
    let mapped: PgRepositoryError = driver.into();
    assert!(
        matches!(mapped, PgRepositoryError::Connection(_)),
        "the blanket From must still map driver errors to Connection"
    );
}
