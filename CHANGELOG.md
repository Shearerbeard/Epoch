# Changelog

## [Unreleased]

## [0.2.0-beta.5] - 2026-12-10

### Added

- `streams::command` runs a decider's command against one stream.
  `execute` loads, folds, decides, and appends at the loaded
  version, retrying conflicts by folding only the unseen suffix
  under the caller's retry policy, and `load` folds any stream
  into a read-model state through any evolver. ADR 0011's command
  contract and ADR 0012's feed-seam deferral are accepted.

## [0.2.0-beta.4] - 2026-12-05

### Changed

- PostgreSQL pool builders accept `tokio_postgres::Config` and preserve
  parse errors as error sources on both repository and streams APIs.
- SQL repository versions reject non-positive positions at construction.
  Invalid stored heads and sequence exhaustion return typed errors.
  Callers construct versions with `TryFrom<i64>` instead of `From<i64>`.
  `PgVersion` retains its serialized object shape.
- SQLite repository constructors accept native filesystem paths.

### Fixed

- Command retries apply each committed event once when replaying after
  an optimistic concurrency conflict, preserving the caller's initial state.
- Command retry backoff yields without blocking the async executor.
- Redis appends check the logical stream's version atomically with
  the batch write and reject stale writes without persisting their events.

## [0.2.0-beta.3] - 2026-12-04

### Changed

- Stream reads return `StreamEntry<E>` values containing a stored
  `StreamSequence` and `RecordedEvent<E>`. Full reads carry a nonempty
  `StreamHistory<E>` instead of an append batch. Stream slices expose
  `entries()` instead of `records()`, and category results expose
  `entry()` instead of a bare `event` field. These are source-breaking
  prerelease API changes; append inputs and feed positions are unchanged.

## [0.2.0-beta.2] - 2026-12-02

Second beta release of the 0.2.0 line. The beta API can still change
before the stable 0.2.0 release.

### Added

- A `test_drive` example binary: a local dev harness for test-driving
  event journal backends. It seeds a deterministic event set into a
  chosen backend (in-memory or SQLite) and prints stream, event, and
  reified-state views, so identical seeds can be diffed
  backend-to-backend. Not a shipped API.
- A `checkout_saga` example: a teaching walkthrough of one checkout
  over the SQLite streams backend. The runner commits two command
  ledgers and the outbox intent in one SQLite transaction, and the
  executor calls a fake Stripe port later and records `Done`. The
  port is a modeled subset with no credentials and no network calls;
  the example is illustrative, not stock or payment correctness
  evidence.
- Tests for cancelled SQLite stream operations: a `transact`, `poll`,
  or `ack` future dropped after its work was submitted still commits.
  The dropped `transact` lands the whole batch, the dropped `poll`
  commits the delivered watermark and leaves the cursor unmoved, and
  the dropped `ack` advances the cursor and holds it across a close
  and reopen of the file-backed store. The reopen is graceful only;
  the tests add no process-death or power-loss certification.

## [0.2.0-beta.1] - 2026-11-21

Beta release for the SQLite journal experiment. The beta API can
still change before the stable 0.2.0 release.

### Added

- SQLite event repository backend behind the opt-in `sqlite` feature
  (`tokio-rusqlite` with bundled SQLite). Implements
  `VersionedEventRepositoryWithStreams` with the same semantics as the
  PostgreSQL backend; runs the generic spec and OCC conformance suites
  by trait bounds, needs no external service.
- SQLite streams backend behind the same opt-in `sqlite` feature. It
  implements the new surface's `EventStreams`, `AtomicStreams`, and
  `EventFeed`, passes the shared stream and feed suites unchanged, and
  needs no external service. SQLite serializes writers database-wide
  and every write path opens its transaction with `BEGIN IMMEDIATE`, so
  the feed cursor is an honest plain maximum and the intent-key
  uniqueness index rejects repeated outbox intents. The schema arrives
  as numbered migration steps recorded in a ledger; call
  `SqliteEventStreams::migrate` before using the store. A
  `SqliteDatabase` handle is the root an application holds:
  `category`, `feed`, and `migrate` hand out per-category stores,
  feeds, and the schema over its one shared connection.
- Bounded page reads on the streams surface: `EventStreams::load_stream_page`
  returns the stored records inside an inclusive position range,
  oldest first, at most a caller-supplied count, with the stream's
  observed position. The range bounds which history a replay owns and
  the count bounds each fetch; both SQL backends apply the range and
  the count inside the query, so rows outside the page are never
  decoded and an empty page still reports the observed head. Existing
  callers are unaffected; external `EventStreams` implementors must
  add the method.

### Changed

- PostgreSQL repository schema: streams key on the
  `(stream_type, stream_key)` pair instead of a concatenated
  `stream_name`, the unused `id` surrogate column is gone (the global
  sequence is the primary key), and per-stream positions are enforced
  1-based in storage. Existing databases keep the previous table until
  recreated; the previous shape allowed two distinct repositories
  (`a-b`/`c` and `a`/`b-c`) to collide on one stream.

### Fixed

- The outbox executor honors a stored `Done` record before retrying an
  effect or applying the restart failure budget, so a restart after the
  effect succeeded but before acknowledgement replays without
  re-performing the effect or firing the hook again.
- Constrain `rusty_ulid` below 2.0.2, which declares a Rust 1.95 floor,
  so fresh unlocked consumers resolve a Rust 1.88-compatible version.
  The same latent spec ships in `0.2.0-alpha.1`; its lockfile pins a
  compatible version, and registry consumers resolve their own.

### Known limits

- A caller must run `SqliteEventStreams::migrate` before using the
  SQLite stream store, and `PgEventStreams::migrate` for PostgreSQL.
  The PostgreSQL writer assumes no pre-funnel writers during a
  mixed-version deployment.
- This beta carries no new power-loss or process-death certification,
  and no broad cancellation proof. A feed may redeliver after a crash;
  effect ports and compensation hooks must dedupe by intent key.
- The EventStoreDB and RedisJSON backends remain on the earlier
  repository API. Neither implements the new batch, feed, or
  page-read interfaces.

## [0.2.0-alpha.1] - 2026-10-03

First prerelease of the stream and saga redesign under the
`epoch-journal` package name. The Rust import remains `epoch`.
The alpha API can change before the stable 0.2.0 release.

### Added

- Versioned streams, atomic multi-stream batches, and an event feed
  with per-group cursors. The PostgreSQL feed persists its cursor;
  the in-memory feed's cursor lives only as long as its database.
- A saga runner that commits command events and outbox intents in
  one batch. The outbox executor performs effects through a
  caller-supplied port. Delivery is ordered and at least once;
  ports and compensation hooks must dedupe by intent key.
- PostgreSQL schema migrations, an intent-key uniqueness index for
  the outbox category, and event metadata preserved across appends
  and feed reads. The in-memory backend does not enforce the
  PostgreSQL intent uniqueness rule.

### Changed

- PostgreSQL event transactions use a single-writer funnel so a
  feed cursor cannot skip committed events. The tradeoff is
  bounded append throughput under concurrent load.
- Stream loads return `RecordedEvent` values with their stored
  metadata. `EventBatch` and `StreamSlice` accessors now expose
  records rather than bare events.
- Version and constraint failures have distinct error variants;
  lock timeouts remain retryable.
- The EventStoreDB client moves to 4.0. Test fixtures use `dotenvy`.

### Known limits

- A caller must run `PgEventStreams::migrate` before using the
  PostgreSQL stream store. The PostgreSQL writer assumes no
  pre-funnel writers during a mixed-version deployment.
- The EventStoreDB and RedisJSON backends remain on the earlier
  repository API. Neither implements the new batch or feed traits.

## [0.1.1] - 2026-10-03

- Constrain `uuid` below 1.27 so fresh default-feature consumers
  can build on Rust 1.88. CI uses a committed lockfile. The repo
  gained a tag-driven publish workflow.

## [0.1.0] - 2026-10-02

- First crates.io release of `epoch-journal` with the `epoch` Rust
  import, Decider/Evolver traits, the in-memory, EventStoreDB, and
  RedisJSON repositories, and an opt-in PostgreSQL repository.

## Repository history (unpublished)

The repository previously used `1.0.0-alpha.18` as a development
version. It was not a crates.io release of `epoch-journal`. That
code line introduced deciders, repository abstractions, and
optimistic concurrency. Git history holds its detailed changes.

[Unreleased]: https://github.com/Shearerbeard/Epoch/compare/v0.2.0-beta.5...HEAD
[0.2.0-beta.5]: https://github.com/Shearerbeard/Epoch/compare/v0.2.0-beta.4...v0.2.0-beta.5
[0.2.0-beta.4]: https://github.com/Shearerbeard/Epoch/compare/v0.2.0-beta.3...v0.2.0-beta.4
[0.2.0-beta.3]: https://github.com/Shearerbeard/Epoch/compare/v0.2.0-beta.2...v0.2.0-beta.3
[0.2.0-beta.2]: https://github.com/Shearerbeard/Epoch/compare/v0.2.0-beta.1...v0.2.0-beta.2
[0.2.0-beta.1]: https://github.com/Shearerbeard/Epoch/compare/v0.2.0-alpha.1...v0.2.0-beta.1
[0.2.0-alpha.1]: https://github.com/Shearerbeard/Epoch/compare/v0.1.1...v0.2.0-alpha.1
[0.1.1]: https://github.com/Shearerbeard/Epoch/releases/tag/v0.1.1
[0.1.0]: https://github.com/Shearerbeard/Epoch/releases/tag/v0.1.0
