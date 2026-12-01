//! Cancellation after submission, on the SQLite actor: the batch and
//! feed paths `a_cancelled_append_still_commits` in the parent module
//! does not reach. The ack case also checks its cursor claim against a
//! reopened file.

use std::future::Future;

use super::*;

/// A blocker closure holds the actor while `operation` is submitted
/// behind it; dropping the awaiting future then cancels after
/// submission. The two
/// pending polls are the submission observation - neither closure can
/// run before the blocker releases, so no timing is inferred. The
/// awaited blocker finishing only ends the block: the dropped
/// operation closure still sits in the actor's queue, so a closure
/// queued next on the same connection observes whatever the operation
/// committed.
async fn cancel_after_submission<O>(connection: &Connection, mut operation: O)
where
    O: Future + Send + Unpin,
{
    let (releasing, released) = std::sync::mpsc::channel::<()>();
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

/// A cancelled transact still commits the whole batch: the closure was
/// already queued on the actor when the awaiting future was dropped.
/// Both categories' writes land; nothing partial survives.
#[tokio::test(flavor = "multi_thread")]
async fn a_cancelled_transact_still_commits_the_batch() {
    under_deadline(async {
        let file = temp_database();
        let path = file.path().to_str().expect("utf8 path").to_owned();

        // Every handle shares `conn`'s actor: the transact queues on
        // it, and the loads queue behind the transact, so they observe
        // exactly what it committed. One migrate installs the schema
        // for the whole file.
        let conn = Connection::open(&path)
            .await
            .expect("a database connection");
        let db = SqliteDatabase::new(conn.clone());
        db.migrate().await.expect("schema migrates");
        let kids = SqliteEventStreams::<String, KidHoldsCard>::new(conn.clone(), KIDS);
        let chores = SqliteEventStreams::<String, CardAssigned>::new(conn.clone(), CHORES);

        let (kid, chore) = (unique_key("kid"), unique_key("chore"));

        cancel_after_submission(&conn, Box::pin(db.transact(draw(&db, &kid, &chore, false)))).await;

        assert_eq!(
            kids.load_stream(&kid).await.expect("load succeeds"),
            StreamState::Present(kid_event()),
            "the kid write committed"
        );
        assert_eq!(
            chores.load_stream(&chore).await.expect("load succeeds"),
            StreamState::Present(chore_event()),
            "the chore write committed: the whole batch, nothing partial"
        );
    })
    .await;
}

/// A cancelled poll still commits the delivered watermark without
/// moving the cursor: the group's row exists with delivery recorded,
/// and the entry redelivers until an ack the stored watermark admits.
#[tokio::test(flavor = "multi_thread")]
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

        // The scout learns the position without touching the main
        // group's row, so the row asserted below can only be the
        // cancelled poll's commit.
        let delivered = feed.poll(&scout, limit).await.expect("scout poll succeeds");
        assert!(!delivered.is_empty(), "the appended event is visible");
        let tip = delivered[0].position();

        cancel_after_submission(&handle, Box::pin(feed.poll(&group, limit))).await;

        // The main group's stored progress, read through the same
        // actor: the cancelled poll committed delivery, and the cursor
        // never moved.
        let category = "cancel-poll".to_owned();
        let group_name = group.as_str().to_owned();
        let stored = handle
            .call(move |conn| {
                let row = conn.query_row(
                    "SELECT cursor, delivered_to FROM epoch_feed_cursors \
                     WHERE category = ?1 AND group_name = ?2",
                    tokio_rusqlite::rusqlite::params![&category, &group_name],
                    |row| Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?)),
                );
                match row {
                    Ok(stored) => Ok(Some(stored)),
                    Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
                    Err(error) => Err(error),
                }
            })
            .await
            .expect("the stored progress reads");
        assert_eq!(
            stored,
            Some((0, i64::try_from(tip.get()).expect("a position fits i64"))),
            "the cancelled poll committed the delivered watermark, cursor unmoved"
        );

        // Redelivery: the cursor is unmoved, so the entry comes again.
        let redelivered = feed.poll(&group, limit).await.expect("poll succeeds");
        assert_eq!(redelivered.len(), 1, "the unacked entry redelivers");
        assert_eq!(redelivered[0].position(), tip, "the same position again");

        // The stored watermark admits the ack.
        feed.ack(&group, tip)
            .await
            .expect("the stored watermark admits the ack");
    })
    .await;
}

/// A cancelled ack still advances the cursor, so the acknowledged entry
/// is no longer delivered and a repeat ack lands as the no-op at the
/// cursor. The reopen at the end pins the cursor surviving the file.
#[tokio::test(flavor = "multi_thread")]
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

        // The cursor advanced: rows are read strictly after it, so the
        // acknowledged entry is no longer delivered.
        let after = feed.poll(&group, limit).await.expect("poll succeeds");
        assert!(after.is_empty(), "the cancelled ack advanced the cursor");

        // Idempotence only: the retried ack lands on the cursor.
        feed.ack(&group, tip)
            .await
            .expect("the repeat ack is a no-op");

        // Reopen the file: the cursor survived the restart.
        drop(feed);
        drop(writer);
        drop(handle);
        let reopened = SqliteEventStreams::<String, SomethingHappened>::open(&path, "cancel-ack")
            .await
            .expect("reopen");
        reopened.migrate().await.expect("schema migrates");
        let reopened_feed =
            SqliteEventFeed::<SomethingHappened>::new(reopened.connection.clone(), "cancel-ack");
        let after_restart = reopened_feed
            .poll(&group, limit)
            .await
            .expect("poll succeeds");
        assert!(
            after_restart.is_empty(),
            "the cursor survived the reopen: {after_restart:?}"
        );
    })
    .await;
}
