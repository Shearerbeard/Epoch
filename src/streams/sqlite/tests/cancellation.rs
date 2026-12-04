use std::future::Future;

use super::*;

async fn cancel_after_submission<O>(connection: &Connection, mut operation: O)
where
    O: Future + Send + Unpin,
{
    let (releasing, released) = std::sync::mpsc::channel::<()>();
    // The blocker prevents SQLite from running the operation before the test drops its future.
    let mut blocker = Box::pin(connection.call(move |_conn| {
        let _ = released.recv();
        Ok::<(), rusqlite::Error>(())
    }));
    let polled = futures::poll!(&mut blocker);
    assert!(polled.is_pending(), "the blocker is queued on the actor");

    let polled = futures::poll!(&mut operation);
    assert!(
        polled.is_pending(),
        "the operation is still in flight after the work was enqueued"
    );
    drop(operation);

    releasing.send(()).expect("the blocker releases");
    blocker.await.expect("the blocker resolves");
}

async fn stored_progress(
    connection: &Connection,
    category: &str,
    group: &ConsumerGroup,
) -> (i64, i64) {
    let category = category.to_owned();
    let group_name = group.as_str().to_owned();
    connection
        .call(move |conn| {
            conn.query_row(
                "SELECT cursor, delivered_to FROM epoch_feed_cursors \
                 WHERE category = ?1 AND group_name = ?2",
                rusqlite::params![&category, &group_name],
                |row| Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?)),
            )
        })
        .await
        .expect("the group's progress row is stored")
}

#[tokio::test]
async fn a_cancelled_transact_still_commits_the_batch() {
    under_deadline(async {
        let conn = Connection::open_in_memory()
            .await
            .expect("memory connection");
        let db = SqliteDatabase::new(conn.clone());
        db.migrate().await.expect("schema migrates");
        let kids = SqliteEventStreams::<String, KidHoldsCard>::new(conn.clone(), KIDS);
        let chores = SqliteEventStreams::<String, CardAssigned>::new(conn.clone(), CHORES);

        let (kid, chore) = (unique_key("kid"), unique_key("chore"));

        cancel_after_submission(&conn, Box::pin(db.transact(draw(&db, &kid, &chore, false)))).await;

        assert_eq!(
            kids.load_stream(&kid).await.expect("load succeeds"),
            StreamState::Present(crate::streams::spec::expected_history(kid_event())),
            "the kid write committed"
        );
        assert_eq!(
            chores.load_stream(&chore).await.expect("load succeeds"),
            StreamState::Present(crate::streams::spec::expected_history(chore_event())),
            "the chore write committed: the whole batch, nothing partial"
        );
    })
    .await;
}

#[tokio::test]
async fn a_cancelled_poll_still_commits_the_delivered_watermark() {
    under_deadline(async {
        let writer = SqliteEventStreams::<String, SomethingHappened>::open_in_memory("cancel-poll")
            .await
            .expect("memory connection");
        writer.migrate().await.expect("schema migrates");
        let feed =
            SqliteEventFeed::<SomethingHappened>::new(writer.connection.clone(), "cancel-poll");
        let handle = writer.connection.clone();

        let group = ConsumerGroup::new("main").expect("a non-empty group");
        let scout = ConsumerGroup::new("scout").expect("a non-empty group");
        let limit = PollLimit::new(10).expect("a nonzero limit");

        let key = unique_key("cancelled-poll");
        writer
            .append(ExpectedVersion::NoStream, &key, &one_event())
            .await
            .expect("append succeeds");

        // A separate consumer group reveals the position without updating the group under test.
        let delivered = feed.poll(&scout, limit).await.expect("scout poll succeeds");
        assert!(!delivered.is_empty(), "the appended event is visible");
        let tip = delivered[0].position();

        cancel_after_submission(&handle, Box::pin(feed.poll(&group, limit))).await;

        let (cursor, delivered_to) = stored_progress(&handle, "cancel-poll", &group).await;
        assert_eq!(
            (cursor, delivered_to),
            (0, i64::try_from(tip.get()).expect("a position fits i64")),
            "the cancelled poll committed the delivered watermark, cursor unmoved"
        );

        let redelivered = feed.poll(&group, limit).await.expect("poll succeeds");
        assert_eq!(redelivered.len(), 1, "the unacked entry redelivers");
        assert_eq!(redelivered[0].position(), tip, "the same position again");

        feed.ack(&group, tip)
            .await
            .expect("the stored watermark admits the ack");
    })
    .await;
}

#[tokio::test]
async fn a_cancelled_ack_still_advances_the_cursor() {
    under_deadline(async {
        let file = temp_database();
        let path = file.path().to_str().expect("utf8 path").to_owned();

        let writer = SqliteEventStreams::<String, SomethingHappened>::open(&path, "cancel-ack")
            .await
            .expect("open");
        writer.migrate().await.expect("schema migrates");
        let feed =
            SqliteEventFeed::<SomethingHappened>::new(writer.connection.clone(), "cancel-ack");
        let handle = writer.connection.clone();

        let group = ConsumerGroup::new("acked").expect("a non-empty group");
        let limit = PollLimit::new(10).expect("a nonzero limit");

        let key = unique_key("cancelled-ack");
        writer
            .append(ExpectedVersion::NoStream, &key, &one_event())
            .await
            .expect("append succeeds");

        let delivered = feed.poll(&group, limit).await.expect("poll succeeds");
        assert_eq!(
            delivered.len(),
            1,
            "the group is caught up to the one event"
        );
        let tip = delivered[0].position();

        cancel_after_submission(&handle, Box::pin(feed.ack(&group, tip))).await;

        let after = feed.poll(&group, limit).await.expect("poll succeeds");
        assert!(after.is_empty(), "the cancelled ack advanced the cursor");

        drop(feed);
        drop(writer);
        handle.close().await.expect("the actor closes");

        let reopened = SqliteEventStreams::<String, SomethingHappened>::open(&path, "cancel-ack")
            .await
            .expect("reopen");
        reopened.migrate().await.expect("schema migrates");
        let reopened_feed =
            SqliteEventFeed::<SomethingHappened>::new(reopened.connection.clone(), "cancel-ack");

        let tip_i64 = i64::try_from(tip.get()).expect("a position fits i64");
        let (cursor, delivered_to) =
            stored_progress(&reopened.connection, "cancel-ack", &group).await;
        assert_eq!(
            (cursor, delivered_to),
            (tip_i64, tip_i64),
            "the reopened file stores the acked cursor and the delivered watermark at the tip"
        );

        reopened_feed
            .ack(&group, tip)
            .await
            .expect("the repeat ack is a no-op at the stored cursor");
    })
    .await;
}
