# Positioned stream reads

Stream reads carry `StreamEntry<E>`, composed from `StreamSequence` and
`RecordedEvent<E>`. Its accessors follow `FeedEntry`: `position`, `record`
and `into_parts`. Stream positions and global feed positions remain
different types.

## Type relationships

| Type | Rule | Excluded state |
| --- | --- | --- |
| `StreamEntry<E>` | Each read entry has a stream-local position and its recorded payload. | A global feed position cannot replace a stream position. |
| `StreamHistory<E>` | A full present stream has at least one entry. | An empty present stream is rejected. |
| `EmptyHistory` | History construction rejects an empty collection. | The caller cannot mistake rejection for a missing stored stream. |

`StreamSlice` carries entries and a separate observed head.
`StreamState::Present` carries `StreamHistory`, not the write-side
`EventBatch`. `CategoryEvent` composes a typed id with the same entry.
Append inputs contain no assigned positions.

## Seams and visibility

All result types and their constructors are public.
Their stored fields remain private except the existing category id field.
SQL backends read the stored sequence alongside payload and metadata.
The in-memory root assigns positions under its write lock.
Feed entries and acknowledgements have no dependency on these result types.

## Verification

| Contract | Test |
| --- | --- |
| Entry composition and maximum unsigned position | `an_entry_preserves_its_components_without_payload_decoding` |
| Nonempty full history | `a_history_rejects_an_empty_present_stream` |
| Supplied positions survive construction | `a_history_preserves_stored_positions` |
| Noninitial tails and empty results | `a_slice_reads_from_the_cursor_to_the_head` |
| Position, metadata and count/range parity | `a_page_reads_exactly_the_requested_bounds` |
| Category stream-local positions and metadata | `a_category_read_round_trips_ids_in_append_order` |
| Snapshot head consistency | `a_slice_read_during_a_rival_append_stays_one_view`, `a_page_read_during_a_rival_append_stays_one_view` |
| Stored signed-ceiling positions on all read paths | `a_page_discriminates_the_i64_max_boundary`, `postgres_a_page_discriminates_the_i64_max_boundary` |
| Application decode failure and sparse stored positions | `sqlite_positions_survive_application_decode_failure_and_gaps` |
| Completion before cursor increment | `a_consumer_pages_a_backlog_to_a_captured_endpoint` |

The unchanged feed spec owns feed positions and acknowledgements.
Existing saga/outbox suites and `checkout_saga` cover internal read consumers.
Epoch deserialization errors remain covered by `a_page_selects_before_decoding`.

## Reading entries

Full histories and slices expose `entries()`. Category results expose
`entry()`, and each entry exposes its `RecordedEvent` through `record()`.
Consuming accessors return the same component types.

```rust
let page = store.load_stream_page(&id, start..=end, limit).await?;
for entry in page.entries() {
    let position = entry.position();
    let event = entry.record().event();
    let metadata = entry.record().metadata();
}
```

`StreamSlice::at()` is the whole observed head, not the last returned
position. Consumers advance from the final entry's position.
Check completion before incrementing to avoid overflow at the maximum
position. Empty pages end catch-up even if their observed head is nonempty.

This API changes the prerelease read result types and their accessors.
`StreamState::Present` holds `StreamHistory`, whose `into_entries()`
returns positioned entries rather than append records.
`CategoryEvent::into_parts()` returns the typed id and the same entry type.

## Limits

Epoch deserialization failures remain read errors because this interface
does not expose raw rows. Stream retention is outside its scope.
Each paged call has its own snapshot, and publication requires separate approval.
Backend conformance tests own ordering; result constructors do not reorder entries.
