use epoch::streams::{EmptyHistory, RecordedEvent, StreamEntry, StreamHistory, StreamSequence};

#[test]
fn a_history_rejects_an_empty_present_stream() {
    assert_eq!(StreamHistory::<()>::new(Vec::new()), Err(EmptyHistory));
}

#[test]
fn an_entry_preserves_its_components_without_payload_decoding() {
    let position = StreamSequence::new(u64::MAX).unwrap();
    let record = RecordedEvent::new("not application JSON".to_owned());
    let entry = StreamEntry::new(position, record.clone());
    assert_eq!(entry.position(), position);
    assert_eq!(entry.record(), &record);
    assert_eq!(entry.into_parts(), (position, record));
}

#[test]
fn a_history_preserves_stored_positions() {
    let entries = vec![
        StreamEntry::new(StreamSequence::new(7).unwrap(), RecordedEvent::new("a")),
        StreamEntry::new(StreamSequence::new(11).unwrap(), RecordedEvent::new("b")),
    ];
    let history = StreamHistory::new(entries.clone()).unwrap();
    assert_eq!(history.entries(), entries);
    assert_eq!(history.into_entries(), entries);
}

#[cfg(feature = "sqlite")]
#[tokio::test]
async fn sqlite_positions_survive_application_decode_failure_and_gaps() {
    use epoch::decider::Event;
    use epoch::streams::sqlite::SqliteEventStreams;
    use epoch::streams::{EventBatch, EventStreams, ExpectedVersion, StreamState, StreamVersion};
    use serde::{Deserialize, Serialize};
    use tokio_rusqlite::Connection;

    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
    struct Envelope {
        payload: String,
    }

    impl Event for Envelope {
        type EntityId = ();

        fn event_type(&self) -> String {
            "Envelope".to_owned()
        }

        fn get_id(&self) -> Self::EntityId {}
    }

    let connection = Connection::open_in_memory().await.unwrap();
    let store = SqliteEventStreams::<String, Envelope>::new(connection.clone(), "journal");
    store.migrate().await.unwrap();
    let id = "session".to_owned();
    let batch = EventBatch::new(vec![
        Envelope {
            payload: "not JSON".to_owned(),
        },
        Envelope {
            payload: "also not JSON".to_owned(),
        },
    ])
    .unwrap();
    store
        .append(ExpectedVersion::NoStream, &id, &batch)
        .await
        .unwrap();

    // Sparse stored sequences distinguish row positions from a page's offset.
    connection
        .call(|conn| conn.execute("UPDATE stream_events SET sequence = sequence * 4 + 3", []))
        .await
        .unwrap();

    let seven = StreamSequence::new(7).unwrap();
    let eleven = StreamSequence::new(11).unwrap();
    let full = match store.load_stream(&id).await.unwrap() {
        StreamState::Present(history) => history,
        StreamState::Missing => panic!("the journal exists"),
    };
    let tail = store.load_stream_from(&id, Some(seven)).await.unwrap();
    let page = store
        .load_stream_page(&id, seven..=eleven, 2)
        .await
        .unwrap();
    let category = store.load_category().await.unwrap();
    assert_eq!(tail.entries(), full.entries());
    assert_eq!(page.entries(), full.entries());
    assert_eq!(page.at(), StreamVersion::Exact(eleven));
    assert_eq!(
        full.entries()
            .iter()
            .map(StreamEntry::position)
            .collect::<Vec<_>>(),
        [seven, eleven]
    );
    for (entry, category_event) in full.entries().iter().zip(category) {
        assert_eq!(category_event.id(), &id);
        assert_eq!(category_event.entry(), entry);
        assert!(
            serde_json::from_str::<serde_json::Value>(&entry.record().event().payload).is_err()
        );
    }
    let (_, head) = page.into_parts();
    assert_eq!(head, StreamVersion::Exact(eleven));
}
