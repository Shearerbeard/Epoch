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

Shared conformance tests cover all read methods, metadata, ordering,
empty results, page bounds and snapshot heads.
SQL-local fixtures distinguish stored positions from inferred offsets
at noninitial and maximum signed positions.
A consumer-shaped test reads an application payload that fails domain
decoding and obtains its position from the entry.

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
