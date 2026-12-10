# E46 command strategy - design record

Layer-1 typed-holes skeleton for the command loop over
`EventStreams`, `src/streams/command.rs`. The panel reads the
skeleton commit against ADR 0011 - the maintainer accepted it on
2026-12-10, in the same PR as ADR 0012 - with this record as the
map. Revision 2, after the skeleton's Gate A and the maintainer's
U(types) consensus round; the ledger below carries every
disposition.

Anchor stamp: the surface this record maps is the Stage 1
amendment on `card/e46` - the skeleton plus the types-gate
revision - cut from the redesign/bootstrap tip `ff30959`.
Re-verifying against a later commit bumps this stamp.

## Type-to-ADR and business-rule map

| Public item | ADR | Business rule | Invalid state it forbids |
| --- | --- | --- | --- |
| `execute` | 0011 | One execution runs one command against one stream: load, fold from the caller's initial state, decide, append at the loaded version, and on conflict reload and fold only the unseen suffix, under the caller's retry policy | A cross-stream command entering this loop (it composes through `AtomicStreams` or a saga instead); an effect performed inside the loop; an append retried on an unknown outcome; a lock-timeout charged against the conflict budget |
| `CommandReceipt<E>` | 0011 | An execution reports exactly one of two endings - the decider proposed nothing, or these events are now the stream's tail - and only the committed arm authorizes the caller's effects | "Committed" without a landed position; empty and committed at once; effects authorized by any error arm |
| `CommittedEvents<E>` | 0011, 0003 | The command's own records and the position they reached travel as one value, the position 1-based and nonzero | A zero landing position; a tail the caller can mutate (fields are private; `events`, `at`, and `into_parts` are the whole surface) |
| `CommandError<DecideErr, StreamsErr>` | 0011, 0010 | An ending without a receipt is classified by what the caller may do next: `Rejected`, `Load`, `RetryExhausted`, and `AppendTimedOut` each guarantee nothing was appended, while `Append` guarantees nothing at all - the backend may have committed before its acknowledgement was lost, so the caller never auto-retries it | One conflated failure class, leaving a caller to guess whether a retry is safe; a bare domain value riding a variant (payloads are `DecideErr`, `StreamsErr`, `VersionConflict`, `Duration`) |

Private leaf type: `Loaded<State>` - the decision state paired with
the position it was folded through; constructible only inside this
module, from a store observation. The fill selects the unseen suffix
by that position through the stream reads, never by counting a
materialized lane (the types gate dropped the fold-count helper).

The parameter surface carries the two remaining contract lines:
`metadata: EventMetadata` is the caller's envelope riding the write
path (ADR 0010's keyed seam), and `retry: RetryPolicy` is the
caller's conflict budget, drawn unchanged from the streams module's
shared vocabulary - a lock-timeout consumes none of it.

## Visibility and seams

- `command` is a new public module under `streams`. The wiring in
  `src/streams.rs` adds one `pub mod` line and names the module in
  the surface doc; nothing else in the tree moves.
- Reaches into: `crate::decider::DeciderWithContext` (through
  `Evolver`, the shared contract ADR 0011 accepts unchanged),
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
  sites only): 1 hole at the skeleton commit - `execute`'s body.
  Trivial accessors (`CommittedEvents::{events, at, into_parts}`)
  are implemented, per the practice; `Loaded` carries its pair with
  no helpers, its fold-count conversion dropped at the types gate.
  `clippy::todo` is not enabled (no lint table in this repo; warn
  would fail the fill gate); the grep inventory is the route.
- Markers: `#[expect(unused_variables, reason = "todo!() body;
  filled by E46")]` on `execute`, the one parameter-taking hole, and
  `#![allow(dead_code)]` at module entry. The fill unit sweeps both
  by hand when the body lands; a green fill alone does not
  establish the sweep (the known marker limit).

## The coverage manifest

Stage 2 owns the suite. The assignment map, each row a named test
with expectations derived from ADR 0011 and the fixture inputs - a
receipt is verified by re-loading the stream, never by trusting the
append return:

| Surface the suite must pin | Owning Stage 2 test |
| --- | --- |
| `NoEvents`: the decider proposes nothing; the store re-loads unchanged | pending stage 2 |
| `Committed`: events and the landed position, verified by re-load | pending stage 2 |
| Fold-from-initial: the decision observes state evolved through the loaded events | pending stage 2 |
| Conflict fold-suffix: a rival append mid-decision; the retry folds only the unseen suffix, never the prefix | pending stage 2 |
| `RetryExhausted`: a stream that keeps moving; the last conflict surfaces, after exactly the policy's attempts | pending stage 2 |
| `Rejected`: the decider rejects; nothing appended | pending stage 2 |
| `Append` unknown-outcome: one indeterminate backend fault; exactly one append attempt; no effect authorized | pending stage 2 |
| `AppendTimedOut` surfaces: a scripted lock-timeout on the first append ends the execution at one attempt, the store unchanged; a loop that classifies the timeout as a conflict ends the same script in `RetryExhausted` | pending stage 2 |
| Envelope: caller-supplied metadata lands stored, verified by re-load | pending stage 2 |
| Single-stream scope: the execution touches exactly the named stream | pending stage 2 |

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
