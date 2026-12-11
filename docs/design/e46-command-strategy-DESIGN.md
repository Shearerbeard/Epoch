# E46 command strategy - design record

Layer-1 typed-holes skeleton for the command loop over
`EventStreams`, `src/streams/command.rs`. The panel reads the
skeleton commit against ADR 0011 - the maintainer accepted it on
2026-12-10, in the same PR as ADR 0012 - with this record as the
map. Revision 4, post-fill: the ledger below runs through the
red suite's gate repairs, and both `todo!()` bodies are filled;
every disposition is carried below.

Anchor stamp: the surface this record maps is the fill on
`card/e46` (`8cff118`) with its doc-sync (`b1d81ae`), cut from
the redesign/bootstrap tip `ff30959`. Re-verifying against a
later commit bumps this stamp.

## Type relationships

| Public item | ADR | Business rule | Invalid state it forbids |
| --- | --- | --- | --- |
| `execute` | 0011 | One execution runs one command against one stream: load, fold from the caller's initial state, decide, append at the loaded version, and on conflict reload and fold only the unseen suffix, under the caller's retry policy | A cross-stream command entering this loop (it composes through `AtomicStreams` or a saga instead); an effect performed inside the loop; an append retried on an unknown outcome; a lock-timeout charged against the conflict budget |
| `CommitReceipt<E>` | 0011 | The receipt for one execution's committed events, either ending - nothing proposed, or these events now the stream's tail - with only the committed arm authorizing the caller's effects | "Committed" without a landed position; empty and committed at once; a receipt carrying command data (correlation rides the metadata envelope) |
| `CommittedEvents<E>` | 0011, 0003 | The command's own records and the position they reached travel as one value, the position 1-based and nonzero | A zero landing position; a tail the caller can mutate (fields are private; `events`, `at`, and `into_parts` are the whole surface) |
| `CommandError<DecideErr, StreamsErr>` | 0011, 0010 | An ending without a receipt is classified by what the caller may do next: `Rejected`, `Load`, `RetryExhausted`, and `AppendTimedOut` each guarantee nothing was appended, while `Append` guarantees nothing at all - the backend may have committed before its acknowledgement was lost, so the caller never auto-retries it | One conflated failure class, leaving a caller to guess whether a retry is safe; a bare domain value riding a variant (payloads are `DecideErr`, `StreamsErr`, `VersionConflict`, `Duration`) |
| `load` | 0011 | Any `Evolver` folds any stream's history into a read-model state from the caller's initial state, over any backend - the read-model axis the legacy `StateFromEventRepository` carried, decider-independent | A read-model welded to a decider (the evolver is a free axis); a missing stream reported as an error (the result is `initial` at `NoStream`) |
| `VersionedState<State>` | 0011, 0003 | A read-model state at the stream position it was observed at - one atomic observation, the receipt of a `load`, and the loop's own decision bookkeeping | A state decided from without the position it was observed at; a hand-assembled pair (no public constructor; `state`, `version`, and `into_parts` are the whole surface) |

The loop's bookkeeping rides the public `VersionedState`: the fill
selects the unseen suffix by that position through the stream
reads, never by counting a materialized lane (the types gate
dropped the fold-count helper).

The parameter surface carries the two remaining contract lines:
`metadata: EventMetadata` is the caller's envelope riding the write
path (ADR 0010's keyed seam), and `retry: RetryPolicy` is the
caller's conflict budget, drawn unchanged from the streams module's
shared vocabulary - a lock-timeout consumes none of it.

## Visibility and seams

- `command` is a new public module under `streams`. The wiring in
  `src/streams.rs` adds one `pub mod` line and names the module in
  the surface doc; nothing else in the tree moves.
- Reaches into: `crate::decider::{DeciderWithContext, Evolver}` (the
  shared contract ADR 0011 accepts unchanged),
  `super::{EventBatch, EventMetadata, EventStreams, StreamSequence,
  StreamVersion, VersionConflict}` (the public stream surface), and
  `super::retry::RetryPolicy` (a private sibling module, re-exported
  at the streams root). No backend module, no `batch`, `feed`,
  `saga`, or `outbox` reach-through, no repository-surface
  reference: every store call flows through the `EventStreams`
  trait, and the loop stays single-stream by construction.
- No test-only accessors; no `#[cfg(test)]` surface at the
  skeleton. Stage 2 owns the fault-injecting fixture, and it is
  test-side, not a production seam.
- Hole inventory (`grep -n 'todo!()' src/streams/command.rs`, code
  sites only): 2 holes after the re-review repair - `execute`'s
  body and `load`'s. Trivial accessors
  (`CommittedEvents::{events, at, into_parts}`,
  `VersionedState::{state, version, into_parts}`) are implemented,
  per the practice; the fold-count conversion stays dropped from
  the types gate.
  `clippy::todo` is not enabled (no lint table in this repo; warn
  would fail the fill gate); the grep inventory is the route.
- Markers: `#[expect(unused_variables, reason = "todo!() body;
  filled by E46")]` on each parameter-taking hole, `execute` and
  `load`, and `#![allow(dead_code)]` at module entry. The fill unit
  sweeps both by hand when the body lands; a green fill alone does not
  establish the sweep (the known marker limit).

## The coverage manifest

Stage 2 owns the suite. The assignment map, each row a named test
with expectations derived from ADR 0011 and the fixture inputs - a
receipt is verified by re-loading the stream, never by trusting the
append return:

| Surface the suite must pin | Owning Stage 2 test |
| --- | --- |
| `NoEvents`: the decider proposes nothing; the store re-loads unchanged | `noevents_leaves_the_store_unchanged` |
| `Committed`: events and the landed position, verified by re-load | `committed_lands_at_the_position_the_reload_observes` |
| Fold-from-initial: the decision observes state evolved through the loaded events | `the_decision_folds_from_the_callers_initial_state` |
| Conflict fold-suffix: a rival append mid-decision; the retry folds only the unseen suffix, never the prefix | `a_conflict_folds_only_the_unseen_suffix` |
| `RetryExhausted`: a stream that keeps moving; the last conflict surfaces, after exactly the policy's attempts | `a_moving_stream_exhausts_the_budget_with_the_last_conflict` |
| `Rejected`: the decider rejects; nothing appended | `a_rejected_command_appends_nothing` |
| `Append` unknown-outcome: one indeterminate backend fault; exactly one append attempt; no effect authorized | `an_indeterminate_fault_appends_once_and_never_retries` |
| `AppendTimedOut` surfaces: a scripted lock-timeout on the first append ends the execution at one attempt, the store unchanged; a loop that classifies the timeout as a conflict ends the same script in `RetryExhausted` | `a_lock_timeout_ends_the_execution_at_one_attempt` |
| Envelope: caller-supplied metadata lands stored, verified by re-load | `the_caller_envelope_lands_stored` |
| Single-stream scope: the execution touches exactly the named stream | `the_execution_touches_exactly_the_named_stream` |
| `load` through a standalone evolver: a projection that is not the test decider's own `evolve` folds a seeded stream; the folded state is checked against independent expectations | `load_folds_through_a_standalone_evolver` |
| `load` on a missing stream: `initial` at `NoStream`, never an error | `load_on_a_missing_stream_returns_the_initial_state` |
| `Load` failure: a scripted read fault ends the execution with nothing appended on every read path, verified by re-load | `a_failed_read_ends_the_execution_with_nothing_appended` |
| Composition axes: the `execute` and `load` bounds monomorphize over the fixture backend and each feature-gated in-crate backend; the bounds are the compile-time enforcement, and each pairing is a witness that compiles and runs | `the_bounds_compose_over_the_fault_fixture`, `the_bounds_compose_over_the_in_memory_backend`, `the_bounds_compose_over_the_sqlite_backend` (feature `sqlite`); the postgres pairing is compile-time only, per the note below |

Stage 2 landed the suite on 2026-12-10. The unit rows live in
`src/streams/command.rs`'s test module. The probe domain makes
the fold-suffix row observable, because the decider's committed
event carries the fold count of its deciding state. A correct
retry folds only the rival suffix into the carried state, so a
prefix-refolding loop's landed report is higher by the prefix
length. The two deterministic fault paths are the test-local
fault-injecting `EventStreams` fixture's, per the exclusion
table. The consumer-shaped flow rides `tests/e46_command_flow.rs`
and drives a real decider over the in-memory and sqlite
backends. The postgres pairing is a compile-time witness only;
the bounds monomorphize over the postgres backend's type under
the `postgres` feature. Running them needs the live server that
the backend's own integration tests gate behind their connection
environment variable, so no postgres-dependent test joined this
suite.

The card names three critical counterexamples. One is a loop that
re-folds a consumed prefix on conflict, which the fold-suffix row
must fail. Auto-retrying an indeterminate fault is another, owned
by the unknown-outcome row. The third counterexample, a loop that
classifies a timeout as a conflict and so surfaces `RetryExhausted`
where the record demands `AppendTimedOut`, falls to the timeout row.

Exclusion rows - the surfaces this suite deliberately leaves
uncovered:

| Excluded surface | Why, or who owns it |
| --- | --- |
| Live-backend lock-wait expiry | The fault-injecting fixture owns the deterministic path; live contention timing is backend test territory |
| Effect execution | The loop performs none (ADR 0011); there is no surface to cover |
| Saga reaction wiring | ADR 0011's open question, owned by ADR 0010's outbox-saga section, unchanged here |
| Cancellation mid-execution | No documented semantics: the module doc carries only the append-fault contract, per the frontier gate's finding |
| Backend internals | The identity claim is the loop's observable behavior over the fixture and the stores it runs on; a green suite proves nothing about backend internals |
| Snapshot-based loads (`repository::state`'s family) | Deferred by the maintainer's ruling to a later card: an alternative execute-level strategy, a snapshot store composed with the tail fold at the same axes `load` uses; not this card's surface |

## Residual risks

- The compile surface cannot see partly-private ingress gaps - the
  practice's founding limit; the Gate A panel owns that check over
  this record and the skeleton commit.
- Runtime semantics are unattested until the fill lands: fold-suffix
  bookkeeping, fault classification, and budget accounting are only
  claims in this record until the named tests run green.
- The entry point ships ahead of a driving consumer's port, ADR
  0011's own negative consequence; the legacy loop remains the
  un-ported consumers' path until the teardown card.

## The review ledger

Findings carry individual dispositions. Roles and pin sources are
recorded here; the private card log carries the concrete families
and session ids.

- Pre-mint frontier gate (2026-12-10, over the planning batch):
  three friction findings, all resolved at mint. Two are contract
  pins living in the accepted record (single-stream scope; a
  lock-timeout consumes no conflict budget). The third, P2-3, is
  this module's: the draft's module doc named a cancelled execution
  an unknown outcome. Drop-safety licenses no such claim.
  Disposition: accepted - the skeleton commit narrows the module
  doc to the append-fault contract, and the exclusion row above
  marks cancellation uncovered by design.
- Stage 0 routing note (not a code finding): the pinned
  `rust-write` route resolved at Stage 0 to a class below this
  card's `executor: smart` floor, so the skeleton revision was
  authored by the board owner's class under the delegation rules'
  skeleton clause. The draft's authorship is the P0-A planning
  session, the same class. Gate A sits with the pinned
  `rust-reviewer`, read at dispatch from the harness pin files, a
  family independent of every author on this range.
- Gate A slot 1 (2026-12-10, one fresh reviewer over the skeleton
  commit, both question sets): one blocking finding, no type-surface
  defect. F1, blocking: the manifest's timeout-budget row demanded a
  scenario the accepted contract contradicts. An execution that
  surfaces `AppendTimedOut` has ended; it cannot also make conflict
  attempts. A fresh execution's by-value policy proves nothing about
  a spent one. Disposition: accepted. The row now states the
  observable semantics. A scripted first-append timeout ends the
  execution at one attempt, the store unchanged, and the wrong loop
  it rejects classifies the timeout as a conflict and surfaces
  `RetryExhausted` instead. Conflict-attempt accounting stays with the `RetryExhausted`
  row. The type surface is unchanged, and the corrected row
  re-enters independent review at the Stage 2 test gate. The reviewer
  reported its prose-lint check as unverified (denied); the owner side
  covers it, the harness pass being clean and the prose agent having
  returned no edits before the commit.
- U(types) consensus, 2026-12-10, over the shared packet. The
  coordinator, a frontier reviewer, and codex - the machine
  default, after the ordered astra model proved account-gated -
  each read it. Every seat returned PASS; no material dispute
  arose, and the round-2 budget went unspent.
  Numbered dispositions, all accepted. F2, the frontier's nuance on
  position 5: decider-level composition is design guidance, no type
  enforces it, and a heterogeneous merge needs a hand-written sum
  type; the walkthrough answers now say so. F3, the frontier's
  nuance on position 7: the uniqueness guarantee rests on the
  registry claim append, and `load_category` feeds only the advisory
  read model; the attribution is corrected. F4 through F7, codex's
  revisions, landed in the Stage 1 amendment after the maintainer's
  go. F4: the `stream_id` and `Streams`/`Decider` renames. F5: the
  removal of `Loaded::folded()`, so suffix selection works by
  position through the stream reads. F6: the `metadata`-per-execution
  and `ctx`-per-retry doc lines on `execute`. F7: the commit-time
  receipt semantics on the `Committed` arm. The gate stays open for
  the maintainer's re-review.
- Maintainer's re-review of the types gate, 2026-12-10, over the
  Stage 1 amendment: conditional approval naming three conditions,
  dispositioned individually. F8, the evolver contract: the legacy
  load axis - `StateFromEventRepository`, generic over `Ev:
  Evolver` against any repository (`strategies/mod.rs:15-62`) - had
  no successor on the streams surface, and the loop's only fold in
  scope was the decider's own. Disposition: accepted.
  `load<Streams, Ev>` joins the module and `Loaded<State>` becomes
  its public receipt; `execute` is unchanged, because the legacy
  `LoadDecideAppend` loop also folded through the decider's own
  `evolve` (`strategies/mod.rs:119,155`) - the independence lives in
  the load layer, restored, not in a re-plumbed loop. F9, the
  composition policies in tests: compile-time enforcement by the
  bounds (`streams.rs:462-465`); runtime demonstration - one Stage 2
  test per axis combination over real implementations, per the
  manifest's composition row and its standalone-evolver row for the
  axis independence. Disposition: accepted. F10, hierarchical errors: the
  separation exists at the trait level - `AppendError`
  (`streams.rs:420-438`) obliges every backend to separate a
  conflict, a lock timeout, and a mechanical fault, and
  `CommandError` carries the version structs through
  `RetryExhausted` - but the mapping was invisible on the enum
  itself. Disposition: the visibility half is accepted; the enum's
  docs now state which `AppendError` arm each ending absorbs. The
  evolve-error half is rejected with reason:
  `Evolver::evolve` is infallible by the crate's contract
  (`decider.rs:27-31`), and the legacy folds carried no error path
  either (`strategies/mod.rs:31-36,119,155`), so no such failure
  mode exists to represent; a fallible fold is a contract change
  that returns to the maintainer, never a fill-time invention. The
  repair commit also restores the `## Type relationships` heading:
  the Stage 1 amendment had inadvertently reverted the maintainer's
  own `3af4769` heading fix while editing this record against a
  stale snapshot.
- Maintainer's walkthrough of the repaired surface, 2026-12-10:
  F11, the fold capability's absence from `execute`'s where-clause -
  only `DeciderWithContext` was named, so the compose-with-`load`
  call (the decider as `load`'s `Ev`, through the supertrait bound
  at `decider.rs:15`) stayed invisible at the signature.
  Disposition: accepted; the bound now spells
  `DeciderWithContext + Evolver` - semantically redundant,
  machine-visible. Pre-edit proof by the smallest check: a scratch
  generic naming only the subtrait, with `load::<D>` in its body,
  compiled clean on the supertrait alone.
- Maintainer's walkthrough ruling on the snapshot family,
  2026-12-10, over `repository::state`
  (`VersionedStreamSnapshotRepository`, `state.rs:31-53`, its redis
  backend included): a successor at the strategy layer, as an
  alternative execute-level entry point - a snapshot store plus the
  tail fold, at the same free axes as `load`. Disposition:
  deferred to a later card; the manifest's exclusion row now names
  the later owner instead of the consumer-territory wording first
  drafted here. The `ReifyDecideSave` state-write disposition from
  the consensus round stands unchanged; this ruling covers the
  load half.
- Maintainer's walkthrough ruling on the name `Loaded`, stop 2 of
  the walkthrough: F13, a past-participle name
  about provenance where the value's identity is state at an
  atomic position. Disposition: accepted; the type is
  `VersionedState<State>` now - the maintainer's own phrase for
  it, a match for the crate's `Versioned*` family, and the typed
  form of the pair `VersionedStateRepository::reify` returns as a
  bare tuple - with the struct doc stating the atomic-observation
  rule: state and position from one store read, minted only by
  this module.
- Maintainer's post-compaction walkthrough finding, 2026-12-10:
  F14, the name `CommandReceipt` - a wrapper around
  `CommittedEvents` claiming command-ness it does not carry; the
  receipt reports event commits. Disposition: accepted; the type
  is `CommitReceipt<E>` now, arms unchanged, with the doc stating
  why the empty ending lives outside the payload ("empty and
  committed at once" stays unrepresentable, the write side's dual
  of `StreamState::Missing`) and why no command data rides it:
  the caller already has the command it passed, and correlation
  rides the metadata envelope.
- Gate A slot 2, the red-suite review, 2026-12-10, returned FAIL on
  two blocking findings and one minor; all three are dispositioned
  here. F15, blocking. The suite's moving-stream scenario ran at
  one budget only, so a loop that hard-codes three attempts
  satisfied it and the caller-selected retry policy went
  undistinguished. Disposition: accepted. The scenario now runs
  at budgets 2 and 4; each run pins the attempt count, the final
  conflict, and the reloaded history, so a hard-coded count
  fails one of the two budgets. F16, blocking. The pinned
  load-failure ending had no behavioral witness; every fixture
  read succeeded, so a loop that treats a failed load as a
  missing stream and then appends was never rejected by this
  suite, and the manifest carried no row for it. Disposition:
  accepted. The fixture gains a scripted read fault via
  `with_failing_reads` and the manifest gains the `Load` row;
  the new test
  `a_failed_read_ends_the_execution_with_nothing_appended`
  asserts the arm, the zero append count, and the unchanged
  history. F17, minor: the manifest note's consumer-flow and
  postgres sentences appeared twice, a leftover from the note's restructure.
  Disposition: accepted; the duplicate paragraph is deleted.
- Frontier seat over the completed range, 2026-12-10, returned
  PASS with two minor documentation drifts, both repaired in the
  code-review round. F18, minor. The ADR index mirrored both
  records as proposed after their status lines flipped; the index
  sat outside the doc-sync's enumerated scope and Gate D's anchor
  set alike, so the drift had no owner until this seat named it.
  Disposition: accepted. The two index rows now read accepted,
  and the card's log carries the lesson that every future
  ADR-status flip includes the index. F19, minor. The record's
  revision header still described the re-review snapshot while
  its ledger ran through F17 and the fill had landed.
  Disposition: accepted. The revision line and anchor stamp now
  name the filled surface. The seat's third note - the postgres
  pairing is a compile witness, not a test - was already
  disclosed in the row and needs no repair.
