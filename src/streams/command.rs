//! The command strategy over [`EventStreams`]: load a stream, evolve the
//! decider's state, decide, and append only if the version the decision
//! was made from still holds. A version conflict reloads and decides
//! again; the caller receives a receipt for the events this command
//! committed, or learns that the decision was empty.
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

use crate::decider::DeciderWithContext;

use super::retry::RetryPolicy;
use super::{
    EventBatch, EventMetadata, EventStreams, StreamSequence, StreamVersion, VersionConflict,
};

/// What one command execution committed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CommandReceipt<E> {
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
/// `Rejected`, `Load`, `RetryExhausted`, and `AppendTimedOut` guarantee
/// that nothing was appended. `Append` does not: the backend may have
/// committed before its acknowledgement was lost.
#[derive(Debug, Error)]
pub enum CommandError<DecideErr, StreamsErr> {
    /// The decider rejected the command; nothing was appended.
    #[error("the decider rejected the command")]
    Rejected(DecideErr),
    /// The stream could not be loaded; nothing was appended.
    #[error("loading the stream failed")]
    Load(StreamsErr),
    /// The append returned a backend fault whose commit outcome is
    /// unknown: the backend may have committed before the
    /// acknowledgement was lost. Never retry this automatically; only a
    /// returned `Committed` receipt authorizes effects.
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

/// The state a decision is made from, paired with the stream position it
/// was folded through.
struct Loaded<State> {
    /// The decision state.
    state: State,
    /// The stream position the state was folded through.
    version: StreamVersion,
}

/// Run one command against one stream: load, evolve, decide, and append
/// at the loaded version. A version conflict reloads, folds the unseen
/// entries, and decides again under `retry`. Returns the events this
/// command appended, or `NoEvents` when the decision was empty.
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
    CommandReceipt<Decider::Evt>,
    CommandError<Decider::Err, <Streams as EventStreams<Decider::Evt>>::Error>,
>
where
    Streams: EventStreams<Decider::Evt> + Send + Sync,
    Decider: DeciderWithContext,
    Decider::State: Send + Sync,
    Decider::Ctx: Send + Sync,
    Decider::Err: Send + Sync,
    Decider::Evt: Send + Sync + std::fmt::Debug,
{
    todo!()
}
