//! The command strategy over [`EventStreams`]: load a stream, evolve the
//! decider's state, decide, and append only if the version the decision
//! was made from still holds. A version conflict reloads and decides
//! again; the caller receives a receipt for the events this command
//! committed, or learns that the decision was empty.
//!
//! Both layers of the command contract live here, as
//! `StateFromEventRepository` and `LoadDecideAppend` lived in
//! `strategies`: [`load`] folds a stream into a read-model state
//! through any [`Evolver`](crate::decider::Evolver), chosen
//! independently of any decider, while [`execute`] runs the loop and
//! folds through the decider's own `evolve`, as the legacy loop did.
//!
//! Epoch owns the transaction control flow here; the domain owns
//! `decide` and `evolve`. This entry point never performs the caller's
//! effects: only a returned `Committed` receipt authorizes them. A
//! generic append fault is an unknown outcome - the backend may have
//! committed before its acknowledgement was lost - so it authorizes
//! neither effects nor an automatic retry. Every appended record
//! carries the envelope the caller supplies.
#![allow(dead_code)]

use std::time::Duration;

use thiserror::Error;

use crate::decider::{DeciderWithContext, Evolver};

use super::retry::RetryPolicy;
use super::{
    EventBatch, EventMetadata, EventStreams, StreamSequence, StreamVersion, VersionConflict,
};

/// The receipt for one execution's committed events. Carries no
/// command data by design: the caller already has the command it
/// passed, and correlation rides the metadata envelope. `NoEvents`
/// sits outside [`CommittedEvents`] so that "empty and committed at
/// once" stays unrepresentable - the write side's dual of
/// `StreamState::Missing`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CommitReceipt<E> {
    /// The decider proposed no events; nothing was appended and the
    /// stream is unchanged.
    NoEvents,
    /// This command's own events, at the position they reached when
    /// the append committed. Another writer may advance the head
    /// before the caller observes this receipt.
    Committed(CommittedEvents<E>),
}

/// The events one command appended, and the stream position they
/// reached.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommittedEvents<E> {
    events: EventBatch<E>,
    at: StreamSequence,
}

impl<E> CommittedEvents<E> {
    /// The records this command appended, with their envelopes.
    pub fn events(&self) -> &EventBatch<E> {
        &self.events
    }

    /// The position the append committed at; another writer may have
    /// advanced the head since.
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
/// The append taxonomy the trait already fixes governs these arms:
/// [`AppendError`](super::AppendError) obliges every backend to
/// separate a conflict, a retryable lock timeout, and the backend's
/// own fault. The loop peels a conflict out for retry, and on an
/// exhausted budget the last observed one - with its expected and
/// actual versions - is carried by `RetryExhausted`. The remaining
/// arms surface by concern: a lock timeout lands in `AppendTimedOut`,
/// and the backend's mechanical fault lands in `Append` with the
/// backend's own error. A load failure is mechanical by construction,
/// because a read cannot conflict, and the fold cannot fail at all:
/// [`Evolver::evolve`](crate::decider::Evolver::evolve) is infallible
/// by the crate's contract, so no evolve-error class exists to
/// represent.
///
/// `Rejected`, `Load`, `RetryExhausted`, and `AppendTimedOut` guarantee
/// that nothing was appended. `Append` does not: the backend may have
/// committed before its acknowledgement was lost.
#[derive(Debug, Error)]
pub enum CommandError<DecideErr, StreamsErr> {
    /// The decider rejected the command; nothing was appended.
    #[error("the decider rejected the command")]
    Rejected(DecideErr),
    /// The stream could not be loaded: the backend's own error, and a
    /// read cannot conflict. Nothing was appended.
    #[error("loading the stream failed")]
    Load(StreamsErr),
    /// The append returned the backend's mechanical fault - the
    /// `Backend` arm of [`AppendError`](super::AppendError) - whose
    /// commit outcome is unknown: the backend may have committed before
    /// the acknowledgement was lost. Never retry this automatically;
    /// only a returned `Committed` receipt authorizes effects.
    #[error("the append's commit outcome is unknown")]
    Append(StreamsErr),
    /// The append's serialized wait expired; under the existing append
    /// contract this is retryable and appended nothing. It is never a
    /// conflict.
    #[error("the append's lock wait expired after {0:?}; retryable")]
    AppendTimedOut(Duration),
    /// Every attempt in the retry policy conflicted; the stream kept
    /// moving and this command appended nothing. The payload is the last
    /// observed conflict.
    #[error("the retry budget ran out on a moving stream; last conflict: {0:?}")]
    RetryExhausted(VersionConflict),
}

/// A read-model state at the stream position it was observed at: one
/// atomic observation, the state and its position taken from the same
/// store read. No public constructor exists - only [`load`] and the
/// loop mint this type, so a caller cannot hand-assemble the pair.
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

/// Fold one stream's recorded history into a read-model state through
/// any [`Evolver`], starting from the caller's `initial` state. This is
/// the read-model axis of the command contract, carried over from the
/// legacy `StateFromEventRepository` load: the evolver is chosen
/// independently of any decider - a projection, a snapshot rebuilder, or
/// the decider's own `evolve` all compose with any [`EventStreams`]
/// backend.
///
/// A missing stream is not an error: the result is the caller's
/// `initial`, folded through nothing, at `NoStream`.
#[expect(unused_variables, reason = "todo!() body; filled by E46")]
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
    todo!()
}

/// Run one command against one stream: load, evolve, decide, and append
/// at the loaded version. A version conflict reloads, folds the unseen
/// entries, and decides again under `retry`. Returns the events this
/// command appended, or `NoEvents` when the decision was empty.
///
/// The loop folds through the decider's own `evolve`, as the legacy
/// `LoadDecideAppend` loop did; a read-model folded any other way is
/// [`load`]'s to express, with the evolver chosen independently.
///
/// The `metadata` envelope rides every record this execution appends,
/// and the caller's `ctx` is reused on every retry attempt.
#[expect(unused_variables, reason = "todo!() body; filled by E46")]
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
    todo!()
}
