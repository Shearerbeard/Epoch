# The command loop ships over EventStreams; a committed receipt gates effects

- Status: proposed (gates the streams surface's command-strategy fill
  unit; the entry point does not exist at this record's branch)
- Date: 2026-12
- Deciders: Mike Shearer

## Context and problem statement

The legacy surface runs its commands through a load-decide-append
strategy: load a stream, fold the decider's state from its events,
decide, append at the observed version, and on conflict reload and
fold again. First-party consumers call that loop against
`VersionedEventRepositoryWithStreams` (`src/strategies/mod.rs`).

The streams surface replaced the repository traits (ADRs 0002-0005)
and shipped the feed and saga runtime (ADR 0010), but no command loop.
The write-side pattern consumers call exists only on the legacy
traits. Under ADR 0001's port path, consumer applications move their
writes onto the streams store as their single source of truth. Already
trucker_buddy_rs replaces its home-grown repository with the crate's
postgres feature on that path. That move demands the pattern natively
on the streams surface. Otherwise every consumer hand-rolls its subtle
parts - conflict retry with fold bookkeeping and unknown-outcome
handling - as private code.

## Decision drivers

- The loop MUST preserve the semantics the legacy strategies layer
  established. It decides from folded state and appends at the loaded
  version. On conflict, it reloads and folds only the unseen suffix,
  never re-folding the prefix the decision already consumed.
- An append fault whose commit outcome is unknown MUST NOT retry
  automatically; only a returned committed receipt authorizes the
  caller's effects.
- The funnel's bounded lock wait MUST surface as its own retryable
  outcome, never as a conflict (ADR 0010's funnel contract).
- Effects MUST NOT run inside the loop; reactions are recorded facts
  and performed separately, the rule ADR 0010's outbox-saga section
  already pins.
- The loop SHOULD accept the crate's `DeciderWithContext` unchanged,
  so consumer deciders and evolvers port without edits.

## Considered options

1. Ship the command loop over `EventStreams` as the streams surface's
   command module.
2. Ship traits only; each consumer application owns its loop.
3. Bridge the legacy strategies module onto the streams traits
   through a shared base repository.

## Decision outcome

Option 1. Option 2 is rejected for the reason ADR 0007 rejected
consumers-bring-their-own-delivery: the retry, fold, and
unknown-outcome semantics are subtle. This infrastructure is repeated
logic a library should own once. The legacy strategies layer already
proved the pattern's shape. Option 3 is rejected because the legacy
trait shape is the defect record, on three counts:

- a `&mut` receiver against ADR 0005's shared-handle contract;
- a 0-based version in which an empty stream and a one-event stream
  are indistinguishable (ADR 0003's defect);
- no envelope to carry ADR 0010's intent keys.

An adapter re-imports all three and blocks the seam consumers are
moving to.

The contract this record gates:

- One execution runs one command against one stream. A command
  whose events must commit across streams composes through
  `AtomicStreams` directly or through a saga, never through this
  loop.
- One execution loads the stream, folds from the caller's initial
  state, decides, and appends at the loaded version; a conflict
  reloads and folds only the suffix.
- The caller receives a receipt: `NoEvents` when the decider proposed
  nothing, `Committed` with the events and the position they reached.
  A rejected command, a load failure, an exhausted retry budget, and
  an expired lock wait each guarantee nothing was appended; an
  indeterminate append fault guarantees nothing - the backend may
  have committed before its acknowledgement was lost - so the caller
  never auto-retries it and no effect is authorized by it.
- The envelope rides the write path: the caller supplies the
  metadata map, and the framework records it at append (ADR 0010's
  keyed envelope seam).
- The caller's retry policy governs conflict retries; a lock-timeout
  consumes none of that budget.

## Consequences

- Positive:
  <!-- vale ai-tells.VerbTricolon = NO -->
  <!-- Reason: the three benefits are a factual enumeration, not
       rhetorical patterning - the same false-positive class the
       board recorded 2026-08-14. -->
  one implementation owns the pattern instead of many.
  Since deciders and evolvers port without edits, a consumer's commands,
  read models, and sagas all run on one store.
  <!-- vale ai-tells.VerbTricolon = YES -->
- Positive: the unknown-outcome class is named in the type surface
  rather than left to each caller's folklore.
- Negative: two command loops coexist until the legacy surface's
  teardown; the legacy strategies stay for un-ported consumers, with
  the drift ADR 0001 already records for pinned consumers.
- Negative: a new public entry point lands ahead of a driving
  consumer's port. This record stays proposed and gates the fill, so
  the semantics are reviewed before the entry point ships.
- Open, with an owner: how a command's reactions feed a saga is not
  decided here. The runner's contract is ADR 0010's outbox-saga
  section, unchanged by this record.

## Links

- [ADR 0001 - the consumer port path this loop rides](0001-breaking-change-budget.md)
- [ADR 0003](0003-split-expected-and-stream-version.md) and
  [ADR 0005](0005-shared-reference-append.md) - the version and
  handle semantics the loop runs on
- [ADR 0010 - the funnel contract, the envelope seam, and the
  receipt-gated effect language](0010-allocation-ledger-honest-cursor.md)
- [ADR 0007 - the deferral discipline this record borrows its
  rejection reasoning from](0007-saga-and-feed-deferred-until-pulled.md)
- The legacy loop and its fold-suffix precedent:
  `src/strategies/mod.rs`; the unchanged shared contract:
  `src/decider.rs`
- The draft consumer guide annex:
  `../design/epoch-docs-coordinating-streams.html`
