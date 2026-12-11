# Broker-backed feeds attach at the EventFeed seam when pulled, never at the store

- Status: accepted (card E46's fill completes the store-side surface
  the pinned seam rides; a pulled broker feed stays this record's own
  trigger, per the pattern ADR 0007 set)
- Date: 2026-12
- Deciders: Mike Shearer

## Context and problem statement

Consumers export state across bounded contexts. Inside one
deployment, a consumer group on the shared store already covers it.
The group's cursor is the checkpoint; delivery is at-least-once;
the store is the single source of truth (ADR 0010). The next consumer
shape is a separate deployment that receives the committed log through
Kafka/Pulsar-class subscription infrastructure and translates events
into its own bounded context. The question is where such a transport
attaches.

The structural fact answers before any design does. `EventFeed`'s
contract - poll and ack over durable per-group cursors, with
positions taken from the committed log - is the shape broker
subscriptions already expose, and an in-memory implementation beside
the two SQL backends proves the trait is backend-portable.
`EventStreams` and `AtomicStreams` are storage-coupled by
construction: optimistic version checks, per-stream positions, and
the single-writer funnel are store obligations. No honest broker
implementation of the store traits exists to be built.

## Decision drivers

- The store MUST remain the single commit point; a broker MUST NOT
  become a second one. Dual write is excluded for the reason it is
  excluded inside one deployment: two commit points are two truths.
- Delivery over any transport MUST be at-least-once with
  consumer-owned idempotency; "transactional" never describes
  delivery (ADR 0010's delivery language).
- Whole-category order MUST survive the hop, because the outbox
  executor's park-and-hold protocol depends on order preserved
  through delivery.
- Effect delivery MUST stay on the outbox's port path. A broker feed
  is a read-side export, never a second effect mechanism.
- Broker machinery SHOULD wait for a consumer that pulls it, the
  discipline ADR 0007 set for the feed itself, restated for a
  transport.

## Considered options

1. Defer with the seam pinned: `EventFeed` is the chartered landing
   spot, and this record names the caveats any implementation must
   hold.
2. Build the store-to-broker relay now.
3. Never attach a broker; cross-context export runs through effect
   ports only.

## Decision outcome

Option 1. Option 2 is rejected on ADR 0007's own rule: no consumer
has pulled a broker feed, and the store-side feeds cover every
shipping consumer. Option 3 is rejected because the feed trait's
shape makes a broker implementation cheap - poll and ack
with durable per-group cursors is what a subscription already is -
and a translating read-side consumer over a network is an export the
crate can serve without adopting broker topology for effects.

The caveats any pulled implementation must hold:

- One partition per category. The write side is single-writer, so
  whole-category order is the delivery contract and a single
  partition is fidelity rather than compromise. Cross-partition
  sharding for consumer parallelism reopens the delivery contract
  and is its own record.
- Fed by a relay, never dual write: a consumer group on the
  store-side feed publishes each entry and then acks, so the broker
  is a rebuildable projection of the committed log and the relay's
  cursor is an ordinary group row.
- Store-local classification never crosses. The saga runner's
  redelivery classification reads the outbox stream in the store; a
  broker consumer neither can nor needs to do that. It owns an
  idempotent translation instead, with the envelope keys riding
  each entry for correlation.
- Positions are implementation detail. Broker offsets are 0-based
  while `FeedPosition` is 1-based and nonzero; the mapping belongs
  to the implementer, so long as ack stays monotonic and the relay
  assigns broker positions in the store's commit order.

## Consequences

- Positive: the network-hop consumer has a named home with a
  recorded contract, and consumers already composing against
  `EventFeed` carry their loop to a broker unchanged.
- Positive: no store-side cursor semantics need extending for the
  broker case - the trait already says everything the caveats
  require.
- Negative: deferral risks the second-half slip ADR 0007 named;
  this record keeps the seam explicit and revisitable.
- Negative: one partition per category caps broker-side consumer
  parallelism per category. That is accepted because the write side
  is already structurally serial; a future that needs delivery
  parallelism reopens both this record and ADR 0010's funnel.

## Links

- [ADR 0007 - the deferral pattern this record follows](0007-saga-and-feed-deferred-until-pulled.md)
- [ADR 0010 - the feed, the funnel, the delivery language, and the
  outbox stance a broker feed must not displace](0010-allocation-ledger-honest-cursor.md)
- [The upstream delivery survey - Axon token stores, one poller per
  group, the outbox school](../research/saga-delivery-upstream.md)
- The seam itself: `src/streams/feed.rs`; the store obligations a
  broker cannot take: `src/streams.rs`
- The draft consumer guide annex:
  `../design/epoch-docs-coordinating-streams.html`
