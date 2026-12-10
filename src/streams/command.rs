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
    /// This command's own events are now the stream's tail.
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

    /// The stream's position after the append.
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

impl<State> Loaded<State> {
    /// The number of entries this state has evolved. Positions are
    /// 1-based and contiguous (ADR 0003).
    fn folded(&self) -> usize {
        match self.version {
            StreamVersion::NoStream => 0,
            StreamVersion::Exact(position) => usize::try_from(position.get())
                .expect("a loaded stream's entry count fits in memory"),
        }
    }
}

/// Run one command against one stream: load, evolve, decide, and append
/// at the loaded version. A version conflict reloads, folds the unseen
/// entries, and decides again under `retry`. Returns the events this
/// command appended, or `NoEvents` when the decision was empty.
#[expect(unused_variables, reason = "todo!() body; filled by E46")]
pub async fn execute<S, D>(
    streams: &S,
    stream: &<S as EventStreams<D::Evt>>::Id,
    initial: D::State,
    ctx: &D::Ctx,
    cmd: &D::Cmd,
    metadata: EventMetadata,
    retry: RetryPolicy,
) -> Result<CommandReceipt<D::Evt>, CommandError<D::Err, <S as EventStreams<D::Evt>>::Error>>
where
    S: EventStreams<D::Evt> + Send + Sync,
    D: DeciderWithContext,
    D::State: Send + Sync,
    D::Ctx: Send + Sync,
    D::Err: Send + Sync,
    D::Evt: Send + Sync + std::fmt::Debug,
{
    todo!()
}
