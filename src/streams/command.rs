//! Load, decide, and append at the observed stream version.
//! A conflict reloads and decides again.
//!
//! Only a `Committed` receipt authorizes caller effects.
//! An append fault is an unknown outcome; ADR 0011 defines its contract.
//!
//! `load` folds through any evolver, independent of any decider.
//! `execute` folds through the decider's own `evolve`, retries
//! conflicts, and carries the caller's envelope on every appended
//! record.

use std::time::Duration;

use thiserror::Error;

use crate::decider::{DeciderWithContext, Evolver};

use super::retry::RetryPolicy;
use super::{
    AppendError, EventBatch, EventMetadata, EventStreams, ExpectedVersion, RecordedEvent,
    StreamSequence, StreamState, StreamVersion, VersionConflict,
};

/// The receipt for one command's execution.
/// Carries no command data by design.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CommitReceipt<E> {
    /// The decider proposed no events; nothing was appended.
    NoEvents,
    /// This command's events at their committed position.
    Committed(CommittedEvents<E>),
}

/// The events one command appended, and their stream position.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommittedEvents<E> {
    events: EventBatch<E>,
    at: StreamSequence,
}

impl<E> CommittedEvents<E> {
    /// The records this command appended.
    pub fn events(&self) -> &EventBatch<E> {
        &self.events
    }

    /// The position the append committed at.
    pub fn at(&self) -> StreamSequence {
        self.at
    }

    /// Consume the receipt into its batch and position.
    pub fn into_parts(self) -> (EventBatch<E>, StreamSequence) {
        (self.events, self.at)
    }
}

/// Why a command execution ended without a committed receipt.
///
/// `Rejected`, `Load`, `RetryExhausted`, and `AppendTimedOut` guarantee nothing was appended.
/// `Append` does not; the backend may have committed before its acknowledgement was lost.
#[derive(Debug, Error)]
pub enum CommandError<DecideErr, StreamsErr> {
    /// The decider rejected the command; nothing was appended.
    #[error("the decider rejected the command")]
    Rejected(DecideErr),
    /// The stream could not be loaded; nothing was appended.
    #[error("loading the stream failed")]
    Load(StreamsErr),
    /// The append returned the backend's mechanical fault; its commit outcome is unknown.
    /// Never retried automatically.
    #[error("the append's commit outcome is unknown")]
    Append(StreamsErr),
    /// The append's serialized wait expired; retryable and appended nothing.
    #[error("the append's lock wait expired after {0:?}; retryable")]
    AppendTimedOut(Duration),
    /// Every attempt conflicted; the stream kept moving and appended nothing.
    #[error("the retry budget ran out on a moving stream; last conflict: {0:?}")]
    RetryExhausted(VersionConflict),
}

/// A state observed at a stream position; one atomic store read.
/// Only this module constructs it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VersionedState<State> {
    /// The observed state.
    state: State,
    /// The stream position the state was observed at.
    version: StreamVersion,
}

impl<State> VersionedState<State> {
    /// The observed state.
    pub fn state(&self) -> &State {
        &self.state
    }

    /// The stream position the state was observed at.
    pub fn version(&self) -> StreamVersion {
        self.version
    }

    /// Consume the observation into its state and position.
    pub fn into_parts(self) -> (State, StreamVersion) {
        (self.state, self.version)
    }
}

/// Fold one stream's recorded history into a read-model state through any [`Evolver`].
/// A missing stream returns the initial state at `NoStream`.
pub async fn load<Streams, Ev>(
    streams: &Streams,
    stream_id: &<Streams as EventStreams<Ev::Evt>>::Id,
    initial: Ev::State,
) -> Result<VersionedState<Ev::State>, <Streams as EventStreams<Ev::Evt>>::Error>
where
    Streams: EventStreams<Ev::Evt> + Send + Sync,
    Ev: Evolver,
    Ev::State: Send + Sync,
    Ev::Evt: Send + Sync + std::fmt::Debug,
{
    let (state, version) = match streams.load_stream(stream_id).await? {
        StreamState::Missing => (initial, StreamVersion::NoStream),
        StreamState::Present(history) => {
            let entries = history.into_entries();
            let head = entries
                .last()
                .expect("a present history holds at least one entry")
                .position();
            let folded = entries.into_iter().fold(initial, |state, entry| {
                Ev::evolve(state, entry.record().event())
            });
            (folded, StreamVersion::Exact(head))
        }
    };
    Ok(VersionedState { state, version })
}

/// Run one command against one stream: load, evolve, decide, and append at the loaded version.
/// A conflict reloads, folds the unseen entries, and decides again under `retry`.
/// A lock-timeout consumes none of the conflict budget.
pub async fn execute<Streams, Decider>(
    streams: &Streams,
    stream_id: &<Streams as EventStreams<Decider::Evt>>::Id,
    initial: Decider::State,
    ctx: &Decider::Ctx,
    cmd: &Decider::Cmd,
    metadata: EventMetadata,
    retry: RetryPolicy,
) -> Result<
    CommitReceipt<Decider::Evt>,
    CommandError<Decider::Err, <Streams as EventStreams<Decider::Evt>>::Error>,
>
where
    Streams: EventStreams<Decider::Evt> + Send + Sync,
    Decider: DeciderWithContext + Evolver,
    Decider::State: Send + Sync,
    Decider::Ctx: Send + Sync,
    Decider::Err: Send + Sync,
    Decider::Evt: Send + Sync + std::fmt::Debug,
{
    let (mut state, mut version, mut folded_through) = match streams
        .load_stream(stream_id)
        .await
        .map_err(CommandError::Load)?
    {
        StreamState::Missing => (initial, StreamVersion::NoStream, None),
        StreamState::Present(history) => {
            let entries = history.into_entries();
            let head = entries
                .last()
                .expect("a present history holds at least one entry")
                .position();
            let folded = entries.into_iter().fold(initial, |state, entry| {
                Decider::evolve(state, entry.record().event())
            });
            (folded, StreamVersion::Exact(head), Some(head))
        }
    };

    let mut delays = retry.delays();
    let mut attempts_left = retry.attempts();
    loop {
        let decided = Decider::decide(ctx, &state, cmd).map_err(CommandError::Rejected)?;
        if decided.is_empty() {
            return Ok(CommitReceipt::NoEvents);
        }
        let batch = EventBatch::from_records(
            decided
                .into_iter()
                .map(|event| RecordedEvent::keyed(event, metadata.clone()))
                .collect(),
        )
        .expect("a nonempty decision holds at least one event");

        match streams
            .append(ExpectedVersion::from(version), stream_id, &batch)
            .await
        {
            Ok(at) => {
                return Ok(CommitReceipt::Committed(CommittedEvents {
                    events: batch,
                    at,
                }))
            }
            Err(AppendError::Conflict(conflict)) => {
                attempts_left -= 1;
                if attempts_left == 0 {
                    return Err(CommandError::RetryExhausted(conflict));
                }
                tokio::time::sleep(delays.next().expect("a wait per conflict retry")).await;
                // The prefix before `folded_through` is already in
                // `state`; the reload folds only the unseen suffix.
                let from = folded_through.map(|position| {
                    StreamSequence::new(position.get() + 1)
                        .expect("the position after a folded entry is nonzero")
                });
                let slice = streams
                    .load_stream_from(stream_id, from)
                    .await
                    .map_err(CommandError::Load)?;
                state = slice.entries().iter().fold(state, |state, entry| {
                    Decider::evolve(state, entry.record().event())
                });
                version = slice.at();
                if let Some(last) = slice.entries().last() {
                    folded_through = Some(last.position());
                }
            }
            Err(AppendError::LockTimeout(wait)) => return Err(CommandError::AppendTimedOut(wait)),
            Err(AppendError::Backend(fault)) => return Err(CommandError::Append(fault)),
        }
    }
}

#[cfg(all(test, feature = "in_memory"))]
mod tests {
    use std::collections::VecDeque;
    use std::fmt::Debug;
    use std::sync::atomic::{AtomicI64, AtomicU64, Ordering};
    use std::sync::Mutex;

    use assert_matches::assert_matches;
    use serde::{Deserialize, Serialize};
    use thiserror::Error;

    use crate::decider::Event;

    use super::super::in_memory::{InMemoryError, InMemoryEventStreams};
    use super::super::{
        AppendError, BackoffSchedule, CategoryEvent, ExpectedVersion, LoadError, RecordedEvent,
        RetryBudget, StreamId, StreamSlice, StreamState,
    };
    use super::*;

    // The probe domain the suite folds. `Noted(n)` events are
    // fixture-seeded history; `Reported(n)` is the decider's committed
    // report of the fold count its deciding state carried. The report
    // makes the folded state itself observable in the landed events,
    // which is how the fold-suffix row rejects a loop that re-folds
    // the prefix into the carried state: the re-fold reports a count
    // the suffix fold never produces.
    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
    enum ProbeEvent {
        Noted(u64),
        Reported(u64),
    }

    impl Event for ProbeEvent {
        type EntityId = ();

        fn event_type(&self) -> String {
            "probe".to_owned()
        }

        fn get_id(&self) -> Self::EntityId {}
    }

    /// The deciding state: one counter per evolve invocation.
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
    struct Tally {
        folds: u64,
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum ProbeCommand {
        Commit,
        StaySilent,
        Refuse,
    }

    /// The probe decider refused the command.
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
    #[error("the probe decider refused the command")]
    struct ProbeRefused;

    struct ProbeDecider;

    impl crate::decider::Evolver for ProbeDecider {
        type State = Tally;
        type Evt = ProbeEvent;

        fn evolve(mut state: Tally, _event: &ProbeEvent) -> Tally {
            state.folds += 1;
            state
        }
    }

    impl crate::decider::DeciderWithContext for ProbeDecider {
        type Ctx = ();
        type Cmd = ProbeCommand;
        type Err = ProbeRefused;

        fn decide(
            _ctx: &(),
            state: &Tally,
            cmd: &ProbeCommand,
        ) -> Result<Vec<ProbeEvent>, ProbeRefused> {
            match cmd {
                ProbeCommand::Commit => Ok(vec![ProbeEvent::Reported(state.folds)]),
                ProbeCommand::StaySilent => Ok(Vec::new()),
                ProbeCommand::Refuse => Err(ProbeRefused),
            }
        }
    }

    /// A projection that is not the decider's own evolve: the highest
    /// `Noted` marker in the stream. The standalone-evolver row folds
    /// with this and checks the result against expectations computed
    /// from the fixture inputs alone.
    struct MaxMarker;

    impl crate::decider::Evolver for MaxMarker {
        type State = u64;
        type Evt = ProbeEvent;

        fn evolve(max: u64, event: &ProbeEvent) -> u64 {
            match event {
                ProbeEvent::Noted(marker) => max.max(*marker),
                ProbeEvent::Reported(_) => max,
            }
        }
    }

    /// A scripted fault the fixture can return from `append`.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum ScriptedFault {
        /// The backend's own mechanical fault; the commit outcome is
        /// unknown to the caller.
        Backend,
        /// The serialized write path's lock wait expired.
        LockTimeout(Duration),
    }

    /// One step of the fixture's append script.
    enum ScriptedStep<E> {
        /// Return the fault without writing anything.
        Fault(ScriptedFault),
        /// Return a conflict one position past the caller's own
        /// assertion, without writing anything.
        ConflictPastAssertion,
        /// Append the rival batch first, then attempt the caller's
        /// append against the moved head.
        RivalThenAppend(EventBatch<E>),
    }

    /// The scripted backend fault fired; the commit outcome it stands
    /// for is unknown by construction.
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
    #[error("the scripted backend fault fired")]
    struct ScriptedFaultError;

    /// The conflict one position past the caller's own assertion: the
    /// moving stream the fixture reports without writing. The loop
    /// appends at the version it observed, so `Any` and `StreamExists`
    /// never reach this arm.
    fn conflict_past_assertion(expected: ExpectedVersion) -> VersionConflict {
        let actual = match expected {
            ExpectedVersion::NoStream => StreamVersion::Exact(position(1)),
            ExpectedVersion::Exact(sequence) => StreamVersion::Exact(position(sequence.get() + 1)),
            ExpectedVersion::Any | ExpectedVersion::StreamExists => {
                panic!("the loop appends at the observed version, never {expected:?}")
            }
        };
        VersionConflict::new(expected, actual).expect("the assertion just failed")
    }

    /// Translate the inner store's append error; the in-memory backend
    /// has no mechanical fault, so its `Backend` arm is uninhabited.
    fn pass_through_error(err: AppendError<InMemoryError>) -> AppendError<ScriptedFaultError> {
        match err {
            AppendError::Conflict(conflict) => AppendError::Conflict(conflict),
            AppendError::LockTimeout(wait) => AppendError::LockTimeout(wait),
            AppendError::Backend(fault) => match fault {},
        }
    }

    /// The test-local fault-injecting `EventStreams` fixture. Every
    /// read delegates to the wrapped in-memory store; each `append`
    /// first consumes one scripted step, and an exhausted script
    /// passes the append through. The fault paths the coverage
    /// manifest assigns to it - the indeterminate backend fault, the
    /// lock timeout, and the failed read - are deterministic here,
    /// which a live backend cannot promise. A fixture, not
    /// production logic.
    struct FaultScripted<E> {
        inner: InMemoryEventStreams<E>,
        script: Mutex<VecDeque<ScriptedStep<E>>>,
        read_faults: AtomicI64,
        append_calls: AtomicU64,
    }

    impl<E> FaultScripted<E> {
        /// A pass-through wrapper with an empty script.
        fn around(inner: InMemoryEventStreams<E>) -> Self {
            Self {
                inner,
                script: Mutex::new(VecDeque::new()),
                read_faults: AtomicI64::new(0),
                append_calls: AtomicU64::new(0),
            }
        }

        /// A wrapper whose first appends follow `steps`.
        fn scripted(inner: InMemoryEventStreams<E>, steps: Vec<ScriptedStep<E>>) -> Self {
            Self {
                inner,
                script: Mutex::new(steps.into_iter().collect()),
                read_faults: AtomicI64::new(0),
                append_calls: AtomicU64::new(0),
            }
        }

        /// Script the next `faults` read calls to fail, whichever
        /// read path the loop takes; later reads pass through.
        fn with_failing_reads(mut self, faults: u32) -> Self {
            self.read_faults = AtomicI64::new(i64::from(faults));
            self
        }

        /// Consume one scripted read fault, if any remain.
        fn take_read_fault(&self) -> bool {
            self.read_faults.fetch_sub(1, Ordering::SeqCst) > 0
        }

        /// How many append calls this fixture has witnessed.
        fn append_calls(&self) -> u64 {
            self.append_calls.load(Ordering::SeqCst)
        }
    }

    impl<E> EventStreams<E> for FaultScripted<E>
    where
        E: Event + Clone + Send + Sync + Debug + 'static,
    {
        type Id = String;
        type Error = ScriptedFaultError;

        async fn load_stream(&self, id: &Self::Id) -> Result<StreamState<E>, Self::Error> {
            if self.take_read_fault() {
                return Err(ScriptedFaultError);
            }
            Ok(self
                .inner
                .load_stream(id)
                .await
                .expect("in-memory reads never fail"))
        }

        async fn load_stream_from(
            &self,
            id: &Self::Id,
            from: Option<StreamSequence>,
        ) -> Result<StreamSlice<E>, Self::Error> {
            if self.take_read_fault() {
                return Err(ScriptedFaultError);
            }
            Ok(self
                .inner
                .load_stream_from(id, from)
                .await
                .expect("in-memory reads never fail"))
        }

        async fn load_stream_page(
            &self,
            id: &Self::Id,
            range: std::ops::RangeInclusive<StreamSequence>,
            limit: usize,
        ) -> Result<StreamSlice<E>, Self::Error> {
            if self.take_read_fault() {
                return Err(ScriptedFaultError);
            }
            Ok(self
                .inner
                .load_stream_page(id, range, limit)
                .await
                .expect("in-memory reads never fail"))
        }

        async fn load_category(
            &self,
        ) -> Result<
            Vec<CategoryEvent<Self::Id, E>>,
            LoadError<Self::Error, <Self::Id as StreamId>::ParseError>,
        > {
            if self.take_read_fault() {
                return Err(LoadError::Backend(ScriptedFaultError));
            }
            Ok(self
                .inner
                .load_category()
                .await
                .expect("in-memory reads never fail"))
        }

        async fn append(
            &self,
            expected: ExpectedVersion,
            stream: &Self::Id,
            events: &EventBatch<E>,
        ) -> Result<StreamSequence, AppendError<Self::Error>> {
            self.append_calls.fetch_add(1, Ordering::SeqCst);
            let step = self
                .script
                .lock()
                .expect("script lock poisoned")
                .pop_front();
            match step {
                Some(ScriptedStep::Fault(ScriptedFault::Backend)) => {
                    Err(AppendError::Backend(ScriptedFaultError))
                }
                Some(ScriptedStep::Fault(ScriptedFault::LockTimeout(wait))) => {
                    Err(AppendError::LockTimeout(wait))
                }
                Some(ScriptedStep::ConflictPastAssertion) => {
                    Err(AppendError::Conflict(conflict_past_assertion(expected)))
                }
                Some(ScriptedStep::RivalThenAppend(rivals)) => {
                    self.inner
                        .append(ExpectedVersion::Any, stream, &rivals)
                        .await
                        .expect("rivals append at Any on the shared root");
                    self.inner
                        .append(expected, stream, events)
                        .await
                        .map_err(pass_through_error)
                }
                None => self
                    .inner
                    .append(expected, stream, events)
                    .await
                    .map_err(pass_through_error),
            }
        }
    }

    /// The 1-based position `raw` names; test inputs are positions by
    /// construction.
    fn position(raw: u64) -> StreamSequence {
        StreamSequence::new(raw).expect("test positions are nonzero")
    }

    /// A batch of `Noted` marker events.
    fn noted(markers: &[u64]) -> EventBatch<ProbeEvent> {
        EventBatch::new(
            markers
                .iter()
                .map(|marker| ProbeEvent::Noted(*marker))
                .collect(),
        )
        .expect("a marker batch is nonempty")
    }

    /// Seed `key` with the markers, appending at the observed head.
    async fn seed(store: &InMemoryEventStreams<ProbeEvent>, key: &str, markers: &[u64]) {
        let observed = store
            .load_stream(&key.to_owned())
            .await
            .expect("in-memory reads never fail");
        store
            .append(
                ExpectedVersion::from(observed.version()),
                &key.to_owned(),
                &noted(markers),
            )
            .await
            .expect("seeding appends uncontended");
    }

    /// The re-loaded events of an existing stream, oldest first.
    fn reloaded_events(state: StreamState<ProbeEvent>) -> Vec<ProbeEvent> {
        match state {
            StreamState::Present(history) => history
                .into_entries()
                .into_iter()
                .map(|entry| entry.into_parts().1.into_parts().0)
                .collect(),
            StreamState::Missing => panic!("a seeded stream re-loads as present"),
        }
    }

    /// The re-loaded records of an existing stream, oldest first.
    fn reloaded_records(state: StreamState<ProbeEvent>) -> Vec<RecordedEvent<ProbeEvent>> {
        match state {
            StreamState::Present(history) => history
                .into_entries()
                .into_iter()
                .map(|entry| entry.into_parts().1)
                .collect(),
            StreamState::Missing => panic!("a seeded stream re-loads as present"),
        }
    }

    /// A policy of `budget` attempts under a zero backoff, so no row
    /// depends on wall-clock time.
    fn attempts(budget: u32) -> RetryPolicy {
        RetryPolicy::new(
            RetryBudget::new(budget).expect("the row's budget is nonzero"),
            BackoffSchedule::new(Duration::ZERO, Duration::ZERO)
                .expect("a zero base under a zero cap is a schedule"),
        )
    }

    /// One execution of the probe `Commit` command against `key`.
    async fn commit<S>(
        store: &S,
        key: &str,
    ) -> Result<CommitReceipt<ProbeEvent>, CommandError<ProbeRefused, S::Error>>
    where
        S: EventStreams<ProbeEvent, Id = String> + Send + Sync,
    {
        execute::<S, ProbeDecider>(
            store,
            &key.to_owned(),
            Tally::default(),
            &(),
            &ProbeCommand::Commit,
            EventMetadata::new(),
            attempts(3),
        )
        .await
    }

    /// The `NoEvents` row: the decider proposes nothing, the receipt
    /// says so, and the store re-loads unchanged.
    #[tokio::test(flavor = "multi_thread")]
    async fn noevents_leaves_the_store_unchanged() {
        let store = InMemoryEventStreams::<ProbeEvent>::new();
        seed(&store, "probe", &[1, 2]).await;

        let receipt = execute::<InMemoryEventStreams<ProbeEvent>, ProbeDecider>(
            &store,
            &"probe".to_owned(),
            Tally::default(),
            &(),
            &ProbeCommand::StaySilent,
            EventMetadata::new(),
            attempts(3),
        )
        .await
        .expect("a silent decision executes");

        assert_eq!(receipt, CommitReceipt::NoEvents);
        let reloaded = store
            .load_stream(&"probe".to_owned())
            .await
            .expect("in-memory reads never fail");
        assert_eq!(
            reloaded_events(reloaded.clone()),
            vec![ProbeEvent::Noted(1), ProbeEvent::Noted(2)]
        );
        assert_eq!(reloaded.version(), StreamVersion::Exact(position(2)));
    }

    /// The `Committed` row: the receipt's events and landed position
    /// are verified by re-loading the stream, never by trusting the
    /// append return.
    #[tokio::test(flavor = "multi_thread")]
    async fn committed_lands_at_the_position_the_reload_observes() {
        let store = InMemoryEventStreams::<ProbeEvent>::new();
        seed(&store, "probe", &[1, 2]).await;

        let receipt = commit(&store, "probe").await.expect("the commit executes");
        let CommitReceipt::Committed(committed) = receipt else {
            panic!("a committing decision returns Committed")
        };
        assert_eq!(
            committed.events().records(),
            &[RecordedEvent::new(ProbeEvent::Reported(2))]
        );

        let reloaded = store
            .load_stream(&"probe".to_owned())
            .await
            .expect("in-memory reads never fail");
        assert_eq!(
            reloaded_events(reloaded.clone()),
            vec![
                ProbeEvent::Noted(1),
                ProbeEvent::Noted(2),
                ProbeEvent::Reported(2)
            ]
        );
        assert_eq!(reloaded.version(), StreamVersion::Exact(position(3)));
        assert_eq!(
            committed.at(),
            position(3),
            "the receipt's position is the re-loaded head"
        );
    }

    /// The fold-from-initial row: the decision observes state evolved
    /// from the caller's initial state through the loaded events. The
    /// initial state is nonzero, so a loop that folds from a default
    /// zero state reports a different count and fails.
    #[tokio::test(flavor = "multi_thread")]
    async fn the_decision_folds_from_the_callers_initial_state() {
        let store = InMemoryEventStreams::<ProbeEvent>::new();
        seed(&store, "probe", &[1, 2, 3]).await;

        let receipt = execute::<InMemoryEventStreams<ProbeEvent>, ProbeDecider>(
            &store,
            &"probe".to_owned(),
            Tally { folds: 7 },
            &(),
            &ProbeCommand::Commit,
            EventMetadata::new(),
            attempts(3),
        )
        .await
        .expect("the commit executes");
        let CommitReceipt::Committed(committed) = receipt else {
            panic!("a committing decision returns Committed")
        };

        assert_eq!(
            committed.events().records(),
            &[RecordedEvent::new(ProbeEvent::Reported(10))],
            "seven caller folds plus three loaded events"
        );
        let reloaded = store
            .load_stream(&"probe".to_owned())
            .await
            .expect("in-memory reads never fail");
        assert_eq!(reloaded.version(), StreamVersion::Exact(position(4)));
        assert_eq!(
            reloaded_events(reloaded).last(),
            Some(&ProbeEvent::Reported(10))
        );
    }

    /// The conflict fold-suffix row: a rival append lands mid-decision,
    /// and the retry folds only the unseen suffix into the carried
    /// state - the committed report witnesses three seeded folds plus
    /// two rival folds. A loop that re-folds the consumed prefix into
    /// the carried state reports eight and fails this row.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_conflict_folds_only_the_unseen_suffix() {
        let store = InMemoryEventStreams::<ProbeEvent>::new();
        seed(&store, "probe", &[1, 2, 3]).await;
        let fixture = FaultScripted::scripted(
            store.clone(),
            vec![ScriptedStep::RivalThenAppend(noted(&[90, 91]))],
        );

        let receipt = commit(&fixture, "probe")
            .await
            .expect("the retry commits past the rival");
        let CommitReceipt::Committed(committed) = receipt else {
            panic!("the retried decision commits")
        };

        assert_eq!(
            fixture.append_calls(),
            2,
            "one conflicted attempt, then the commit"
        );
        let reloaded = store
            .load_stream(&"probe".to_owned())
            .await
            .expect("in-memory reads never fail");
        assert_eq!(reloaded.version(), StreamVersion::Exact(position(6)));
        assert_eq!(committed.at(), position(6));
        assert_eq!(
            reloaded_events(reloaded).last(),
            Some(&ProbeEvent::Reported(5)),
            "the deciding state folded the three seeded events once, then only the two rival events"
        );
    }

    /// The moving-stream scenario at one caller-selected budget. The
    /// stream gains one rival event per append attempt, so attempt
    /// `k` asserts the head `2 + k - 1` against the rival-moved head
    /// `2 + k`, and the budget exhausts with the last conflict
    /// carrying exactly those positions.
    async fn moving_stream_exhausts(budget: u32) {
        let store = InMemoryEventStreams::<ProbeEvent>::new();
        seed(&store, "probe", &[1, 2]).await;
        let keep_moving: Vec<ScriptedStep<ProbeEvent>> = (0..budget)
            .map(|_| ScriptedStep::RivalThenAppend(noted(&[100])))
            .collect();
        let fixture = FaultScripted::scripted(store.clone(), keep_moving);

        let outcome = execute::<FaultScripted<ProbeEvent>, ProbeDecider>(
            &fixture,
            &"probe".to_owned(),
            Tally::default(),
            &(),
            &ProbeCommand::Commit,
            EventMetadata::new(),
            attempts(budget),
        )
        .await;

        let expected_conflict = VersionConflict::new(
            ExpectedVersion::Exact(position(u64::from(budget) + 1)),
            StreamVersion::Exact(position(u64::from(budget) + 2)),
        )
        .expect("the asserted head against the rival-moved head is a conflict");
        assert_matches!(
            outcome,
            Err(CommandError::RetryExhausted(conflict)) if conflict == expected_conflict
        );
        assert_eq!(
            fixture.append_calls(),
            u64::from(budget),
            "exactly the policy's attempts at this budget"
        );
        let reloaded = store
            .load_stream(&"probe".to_owned())
            .await
            .expect("in-memory reads never fail");
        let events = reloaded_events(reloaded);
        assert_eq!(
            events.len(),
            2 + budget as usize,
            "two seeded events plus one rival per attempt"
        );
        assert!(
            events
                .iter()
                .all(|event| matches!(event, ProbeEvent::Noted(_))),
            "the moving command landed nothing"
        );
    }

    /// The `RetryExhausted` row: a stream that keeps moving spends
    /// exactly the policy's attempts, and the last observed conflict
    /// surfaces. The scenario runs at two different caller budgets,
    /// so a loop that hard-codes any single attempt count fails one
    /// of the two.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_moving_stream_exhausts_the_budget_with_the_last_conflict() {
        moving_stream_exhausts(2).await;
        moving_stream_exhausts(4).await;
    }

    /// The `Rejected` row: the decider rejects, and the store
    /// re-loads unchanged.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_rejected_command_appends_nothing() {
        let store = InMemoryEventStreams::<ProbeEvent>::new();
        seed(&store, "probe", &[1]).await;

        let outcome = execute::<InMemoryEventStreams<ProbeEvent>, ProbeDecider>(
            &store,
            &"probe".to_owned(),
            Tally::default(),
            &(),
            &ProbeCommand::Refuse,
            EventMetadata::new(),
            attempts(3),
        )
        .await;

        assert_matches!(outcome, Err(CommandError::Rejected(ProbeRefused)));
        let reloaded = store
            .load_stream(&"probe".to_owned())
            .await
            .expect("in-memory reads never fail");
        assert_eq!(
            reloaded_events(reloaded.clone()),
            vec![ProbeEvent::Noted(1)]
        );
        assert_eq!(reloaded.version(), StreamVersion::Exact(position(1)));
    }

    /// The `Load` row: a failed read ends the execution with nothing
    /// appended, whichever read path the loop takes, and the store
    /// re-loads unchanged. A loop that treats a failed load as a
    /// missing stream and appends anyway fails the append count.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_failed_read_ends_the_execution_with_nothing_appended() {
        let store = InMemoryEventStreams::<ProbeEvent>::new();
        seed(&store, "probe", &[1]).await;
        let fixture = FaultScripted::scripted(store.clone(), Vec::new()).with_failing_reads(1);

        let outcome = commit(&fixture, "probe").await;

        assert_matches!(outcome, Err(CommandError::Load(ScriptedFaultError)));
        assert_eq!(
            fixture.append_calls(),
            0,
            "a failed read ends the execution before any append"
        );
        let reloaded = store
            .load_stream(&"probe".to_owned())
            .await
            .expect("in-memory reads never fail");
        assert_eq!(reloaded.version(), StreamVersion::Exact(position(1)));
        assert_eq!(reloaded_events(reloaded), vec![ProbeEvent::Noted(1)]);
    }

    /// The `Append` unknown-outcome row: one indeterminate backend
    /// fault, exactly one append attempt, nothing appended. The arm's
    /// type carries the no-authorization guarantee; a loop that
    /// auto-retried would fail the attempt count.
    #[tokio::test(flavor = "multi_thread")]
    async fn an_indeterminate_fault_appends_once_and_never_retries() {
        let store = InMemoryEventStreams::<ProbeEvent>::new();
        seed(&store, "probe", &[1]).await;
        let fixture = FaultScripted::scripted(
            store.clone(),
            vec![ScriptedStep::Fault(ScriptedFault::Backend)],
        );

        let outcome = commit(&fixture, "probe").await;

        assert_matches!(outcome, Err(CommandError::Append(ScriptedFaultError)));
        assert_eq!(
            fixture.append_calls(),
            1,
            "an unknown outcome is never retried"
        );
        let reloaded = store
            .load_stream(&"probe".to_owned())
            .await
            .expect("in-memory reads never fail");
        assert_eq!(reloaded.version(), StreamVersion::Exact(position(1)));
        assert_eq!(reloaded_events(reloaded), vec![ProbeEvent::Noted(1)]);
    }

    /// The `AppendTimedOut` row: one scripted lock-timeout ends the
    /// execution at a single attempt with the store unchanged, and a
    /// lock-timeout charges none of the conflict budget. A loop that
    /// classifies the timeout as a conflict retries into the scripted
    /// conflicts behind it and surfaces `RetryExhausted` instead,
    /// failing this row.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_lock_timeout_ends_the_execution_at_one_attempt() {
        let store = InMemoryEventStreams::<ProbeEvent>::new();
        seed(&store, "probe", &[1]).await;
        let wait = Duration::from_millis(25);
        let mut steps = vec![ScriptedStep::Fault(ScriptedFault::LockTimeout(wait))];
        steps.extend((0..4).map(|_| ScriptedStep::ConflictPastAssertion));
        let fixture = FaultScripted::scripted(store.clone(), steps);

        let outcome = commit(&fixture, "probe").await;

        assert_matches!(
            outcome,
            Err(CommandError::AppendTimedOut(observed)) if observed == wait
        );
        assert_eq!(
            fixture.append_calls(),
            1,
            "the timeout ends the execution; the scripted conflicts behind it are never reached"
        );
        let reloaded = store
            .load_stream(&"probe".to_owned())
            .await
            .expect("in-memory reads never fail");
        assert_eq!(reloaded.version(), StreamVersion::Exact(position(1)));
        assert_eq!(reloaded_events(reloaded), vec![ProbeEvent::Noted(1)]);
    }

    /// The envelope row: caller-supplied metadata rides the write
    /// path and lands stored, verified by re-load.
    #[tokio::test(flavor = "multi_thread")]
    async fn the_caller_envelope_lands_stored() {
        let store = InMemoryEventStreams::<ProbeEvent>::new();
        let mut envelope = EventMetadata::new();
        envelope.insert("correlation", "cmd-7");

        let receipt = execute::<InMemoryEventStreams<ProbeEvent>, ProbeDecider>(
            &store,
            &"probe".to_owned(),
            Tally::default(),
            &(),
            &ProbeCommand::Commit,
            envelope,
            attempts(3),
        )
        .await
        .expect("the commit executes");
        assert!(matches!(receipt, CommitReceipt::Committed(_)));

        let reloaded = store
            .load_stream(&"probe".to_owned())
            .await
            .expect("in-memory reads never fail");
        let records = reloaded_records(reloaded);
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].metadata().get("correlation"), Some("cmd-7"));
        assert_eq!(records[0].event(), &ProbeEvent::Reported(0));
    }

    /// The single-stream row: the execution touches exactly the named
    /// stream; the neighbor re-loads unchanged.
    #[tokio::test(flavor = "multi_thread")]
    async fn the_execution_touches_exactly_the_named_stream() {
        let store = InMemoryEventStreams::<ProbeEvent>::new();
        seed(&store, "lane-a", &[1]).await;
        seed(&store, "lane-b", &[9]).await;

        commit(&store, "lane-a").await.expect("the commit executes");

        let lane_a = store
            .load_stream(&"lane-a".to_owned())
            .await
            .expect("in-memory reads never fail");
        assert_eq!(
            reloaded_events(lane_a),
            vec![ProbeEvent::Noted(1), ProbeEvent::Reported(1)]
        );
        let lane_b = store
            .load_stream(&"lane-b".to_owned())
            .await
            .expect("in-memory reads never fail");
        assert_eq!(reloaded_events(lane_b), vec![ProbeEvent::Noted(9)]);
    }

    /// The standalone-evolver row: `load` folds through a projection
    /// that is not the decider's own evolve, and the folded state is
    /// checked against expectations computed from the fixture inputs.
    #[tokio::test(flavor = "multi_thread")]
    async fn load_folds_through_a_standalone_evolver() {
        let store = InMemoryEventStreams::<ProbeEvent>::new();
        seed(&store, "probe", &[10, 40, 25]).await;

        let folded =
            load::<InMemoryEventStreams<ProbeEvent>, MaxMarker>(&store, &"probe".to_owned(), 0)
                .await
                .expect("the seeded stream loads");

        assert_eq!(*folded.state(), 40, "the highest marker of 10, 40, 25");
        assert_eq!(folded.version(), StreamVersion::Exact(position(3)));
    }

    /// The missing-stream row: `load` on an absent stream returns the
    /// caller's initial state at `NoStream`, never an error.
    #[tokio::test(flavor = "multi_thread")]
    async fn load_on_a_missing_stream_returns_the_initial_state() {
        let store = InMemoryEventStreams::<ProbeEvent>::new();

        let folded = load::<InMemoryEventStreams<ProbeEvent>, ProbeDecider>(
            &store,
            &"absent".to_owned(),
            Tally { folds: 9 },
        )
        .await
        .expect("a missing stream is not an error");

        assert_eq!(*folded.state(), Tally { folds: 9 });
        assert_eq!(folded.version(), StreamVersion::NoStream);
    }

    /// The composition row, fixture pairing: both entry points
    /// monomorphize over the fault fixture itself.
    #[tokio::test(flavor = "multi_thread")]
    async fn the_bounds_compose_over_the_fault_fixture() {
        let store = InMemoryEventStreams::<ProbeEvent>::new();
        let fixture = FaultScripted::around(store.clone());

        commit(&fixture, "probe")
            .await
            .expect("the loop commits through the fixture");

        let folded = load::<FaultScripted<ProbeEvent>, ProbeDecider>(
            &fixture,
            &"probe".to_owned(),
            Tally::default(),
        )
        .await
        .expect("the fold loads through the fixture");
        assert_eq!(*folded.state(), Tally { folds: 1 });
        assert_eq!(folded.version(), StreamVersion::Exact(position(1)));
    }

    /// The composition row, in-memory pairing: both entry points
    /// monomorphize over the in-memory backend directly.
    #[tokio::test(flavor = "multi_thread")]
    async fn the_bounds_compose_over_the_in_memory_backend() {
        let store = InMemoryEventStreams::<ProbeEvent>::new();

        commit(&store, "probe")
            .await
            .expect("the loop commits over in-memory");

        let folded = load::<InMemoryEventStreams<ProbeEvent>, ProbeDecider>(
            &store,
            &"probe".to_owned(),
            Tally::default(),
        )
        .await
        .expect("the fold loads over in-memory");
        assert_eq!(*folded.state(), Tally { folds: 1 });
        assert_eq!(folded.version(), StreamVersion::Exact(position(1)));
    }

    /// The composition row, sqlite pairing: both entry points
    /// monomorphize over the feature-gated sqlite backend and run
    /// against a private database.
    #[cfg(feature = "sqlite")]
    #[tokio::test(flavor = "multi_thread")]
    async fn the_bounds_compose_over_the_sqlite_backend() {
        use super::super::sqlite::SqliteEventStreams;

        let store = SqliteEventStreams::<String, ProbeEvent>::open_in_memory("command")
            .await
            .expect("a private database opens");
        store.migrate().await.expect("the schema migrates");

        commit(&store, "probe")
            .await
            .expect("the loop commits over sqlite");

        let folded = load::<SqliteEventStreams<String, ProbeEvent>, ProbeDecider>(
            &store,
            &"probe".to_owned(),
            Tally::default(),
        )
        .await
        .expect("the fold loads over sqlite");
        assert_eq!(*folded.state(), Tally { folds: 1 });
        assert_eq!(folded.version(), StreamVersion::Exact(position(1)));
    }

    /// The composition row, postgres pairing: compile-time only. A
    /// live postgres server sits behind `EPOCH_PG_TEST_URL` in the
    /// backend's own integration tests, so this witness instantiates
    /// both entry points' bounds over the backend's type without
    /// opening a connection - the bounds are the enforcement.
    #[cfg(feature = "postgres")]
    #[allow(dead_code)]
    fn the_bounds_instantiate_over_the_postgres_backend(
        store: &super::super::postgres::PgEventStreams<String, ProbeEvent>,
    ) {
        let stream = "probe".to_owned();
        let _execution =
            execute::<super::super::postgres::PgEventStreams<String, ProbeEvent>, ProbeDecider>(
                store,
                &stream,
                Tally::default(),
                &(),
                &ProbeCommand::Commit,
                EventMetadata::new(),
                attempts(3),
            );
        let _fold = load::<super::super::postgres::PgEventStreams<String, ProbeEvent>, ProbeDecider>(
            store,
            &stream,
            Tally::default(),
        );
    }
}
