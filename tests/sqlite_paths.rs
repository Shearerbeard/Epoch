#![cfg(feature = "sqlite")]

//! Filesystem-path acceptance for the two SQLite openers.
//!
//! The non-UTF-8 round-trip tests need a filesystem that stores arbitrary
//! name bytes. Linux filesystems do; macOS APFS rejects invalid UTF-8
//! names with `EILSEQ`, so those two tests are Linux-gated rather than
//! skipped at runtime. The opener tests below run everywhere.

#[cfg(target_os = "linux")]
use std::ffi::OsString;
#[cfg(target_os = "linux")]
use std::os::unix::ffi::OsStringExt;
#[cfg(target_os = "linux")]
use std::path::{Path, PathBuf};

use epoch::decider::Event;
use epoch::repository::sqlite::SqliteEventRepository;
#[cfg(target_os = "linux")]
use epoch::repository::{event::VersionedEventRepositoryWithStreams, RepositoryVersion};
use epoch::streams::sqlite::SqliteEventStreams;
#[cfg(target_os = "linux")]
use epoch::streams::{EventBatch, EventStreams, ExpectedVersion, StreamState};
use serde::{Deserialize, Serialize};
use tempfile::tempdir;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct PathEvent {
    value: u64,
}

impl Event for PathEvent {
    type EntityId = ();

    fn event_type(&self) -> String {
        "PathEvent".to_owned()
    }

    fn get_id(&self) -> Self::EntityId {}
}

/// A path whose final component is not valid UTF-8.
#[cfg(target_os = "linux")]
fn non_utf8_path(dir: &Path, name: &[u8]) -> PathBuf {
    let path = dir.join(OsString::from_vec(name.to_vec()));
    assert!(path.to_str().is_none(), "fixture must not be valid UTF-8");
    path
}

#[tokio::test]
async fn sqlite_streams_open_accepts_strings_and_paths() {
    let dir = tempdir().expect("temp dir");
    let base = dir.path();

    let string_path = base.join("string.db");
    let text = string_path.to_str().expect("utf-8 fixture path").to_owned();
    SqliteEventStreams::<String, PathEvent>::open(text.clone(), "accept")
        .await
        .expect("open accepts String");
    SqliteEventStreams::<String, PathEvent>::open(text.as_str(), "accept")
        .await
        .expect("open accepts &str");

    let borrowed = base.join("borrowed.db");
    SqliteEventStreams::<String, PathEvent>::open(borrowed.as_path(), "accept")
        .await
        .expect("open accepts &Path");

    let owned = base.join("owned.db");
    SqliteEventStreams::<String, PathEvent>::open(owned.clone(), "accept")
        .await
        .expect("open accepts PathBuf");
    assert!(owned.exists());
}

#[tokio::test]
async fn sqlite_repository_open_accepts_strings_and_paths() {
    let dir = tempdir().expect("temp dir");
    let base = dir.path();

    let string_path = base.join("string.db");
    let text = string_path.to_str().expect("utf-8 fixture path").to_owned();
    SqliteEventRepository::<PathEvent>::open(text.clone(), "accept")
        .await
        .expect("open accepts String");
    SqliteEventRepository::<PathEvent>::open(text.as_str(), "accept")
        .await
        .expect("open accepts &str");

    let borrowed = base.join("borrowed.db");
    SqliteEventRepository::<PathEvent>::open(borrowed.as_path(), "accept")
        .await
        .expect("open accepts &Path");

    let owned = base.join("owned.db");
    SqliteEventRepository::<PathEvent>::open(owned.clone(), "accept")
        .await
        .expect("open accepts PathBuf");
    assert!(owned.exists());
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn sqlite_streams_round_trip_through_non_utf8_filename() {
    let dir = tempdir().expect("temp dir");
    let path = non_utf8_path(dir.path(), b"streams-\xff.db");
    let id = "stream".to_owned();
    let first = PathEvent { value: 1 };
    let second = PathEvent { value: 2 };

    let store = SqliteEventStreams::<String, PathEvent>::open(&path, "journal")
        .await
        .expect("open non-utf8 path");
    store.migrate().await.expect("migrate");
    let batch = EventBatch::new(vec![first.clone(), second.clone()]).expect("nonempty batch");
    store
        .append(ExpectedVersion::NoStream, &id, &batch)
        .await
        .expect("append");
    assert!(
        path.exists(),
        "the original raw byte path must be the one written"
    );
    drop(store);

    let reopened = SqliteEventStreams::<String, PathEvent>::open(path.clone(), "journal")
        .await
        .expect("reopen non-utf8 path");
    match reopened.load_stream(&id).await.expect("load") {
        StreamState::Present(history) => {
            let entries = history.entries();
            assert_eq!(entries.len(), 2);
            assert_eq!(entries[0].record().event(), &first);
            assert_eq!(entries[1].record().event(), &second);
        }
        StreamState::Missing => panic!("the stream was appended through the same path"),
    }
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn sqlite_repository_round_trip_through_non_utf8_filename() {
    let dir = tempdir().expect("temp dir");
    let path = non_utf8_path(dir.path(), b"repository-\xfe.db");
    let id = "stream".to_owned();
    let first = PathEvent { value: 1 };
    let second = PathEvent { value: 2 };

    let mut repo = SqliteEventRepository::<PathEvent>::open(&path, "journal")
        .await
        .expect("open non-utf8 path");
    repo.migrate().await.expect("migrate");
    let (_, version) = repo
        .append(
            &RepositoryVersion::NoStream,
            &id,
            &vec![first.clone(), second.clone()],
        )
        .await
        .expect("append");
    assert!(matches!(version, RepositoryVersion::Exact(_)));
    assert!(
        path.exists(),
        "the original raw byte path must be the one written"
    );
    drop(repo);

    let repo = SqliteEventRepository::<PathEvent>::open(path.clone(), "journal")
        .await
        .expect("reopen non-utf8 path");
    let (events, version) = repo.load(Some(&id)).await.expect("load");
    assert_eq!(events, vec![first, second]);
    assert!(matches!(version, RepositoryVersion::Exact(_)));
}
