# Storage Format Specification

This document describes the byte-level format of rondo slab files.

## Store Directory Layout

```text
<store_path>/
  .rondo.lock                  # Empty; locked by the store's one writer
  meta.json                    # JSON: schema configs + hashes
  series_index.bin             # JSON: registered series metadata
  consolidation_cursors.json   # JSON: consolidation progress per tier
  schema_0/
    tier_0.slab                # Highest resolution ring buffer
    tier_1.slab                # Consolidated mid-resolution
    tier_2.slab                # Consolidated low-resolution
  schema_1/
    tier_0.slab
    ...
```

## Slab File Format

Each `.slab` file is a fixed-size, memory-mapped file containing a ring buffer of time-series data in columnar layout.

### Header (64 bytes)

| Offset | Size | Type    | Field         | Description                          |
|--------|------|---------|---------------|--------------------------------------|
| 0      | 4    | `[u8;4]`| magic         | `b"RNDO"` — file type identifier    |
| 4      | 4    | `u32`   | version       | Format version (currently `2`)       |
| 8      | 8    | `u64`   | schema_hash   | Stable hash of the schema config     |
| 16     | 4    | `u32`   | slot_count    | Number of time slots in ring buffer  |
| 20     | 4    | `u32`   | max_series    | Maximum number of series columns     |
| 24     | 8    | `u64`   | interval_ns   | Sample interval in nanoseconds       |
| 32     | 4    | `u32`   | write_cursor  | Current write position (slot index)  |
| 36     | 4    | `u32`   | series_count  | Number of registered series          |
| 40     | 8    | `u64`   | write_seq     | Write sequence (see below)           |
| 48     | 4    | `u32`   | pending_slot  | Slot of the write in progress (see below) |
| 52     | 4    | `[u8]`  | _reserved     | Zero-filled, reserved for future use |
| 56     | 8    | `u64`   | high_water    | Largest timestamp ever committed (see "What a tier holds") |

All multi-byte fields are stored in **native endianness** (the file is not portable across architectures, by design — it's ephemeral per-host storage).

### Format versions

| Version | Change |
|---------|--------|
| 1       | Original format. Not supported. |
| 2       | `write_seq` at offset 40 and `pending_slot` at offset 48. The series directory is padded so that the data region starts on an 8-byte boundary. |

Only version 2 is opened. Any other version is refused, by the writer and by a reader, with an error that says so. There is no upgrade from version 1: a store made before version 2 has to be deleted and created again. No release of rondo wrote version 1.

### Limits

A slab is created, and opened, only if all of these hold. They are checked with 64-bit checked arithmetic before a file is created or a byte of the data is touched.

- `slot_count` is between 1 and `u32::MAX - 1`. (`u32::MAX` in `pending_slot` means "no slot".)
- `max_series` and `interval_ns` are at least 1.
- The file size the header implies is at most 1 TiB, and is exactly the size of the file.
- `write_cursor` is less than `slot_count`, and `series_count` is at most `max_series`.
- The slab's `slot_count`, `max_series` and `interval_ns` are the ones `meta.json` gives its tier. The schema hash is the same in every tier of a schema, so it cannot tell that two tiers' files have changed places; their shapes can.

A store opened for writing or reading also checks `meta.json` (each schema valid, each hash the hash of its schema) and `series_index.bin` (per schema: IDs exactly `0..n`, `n` at most `max_series`, each series in the column of its ID) before it uses either.

`series_index.bin` is the only record of which series owns which column, and a store that exists always has one: it is written when the store is created. Opening a store without it fails with `StoreError::SeriesIndexMissing`; an index that cannot be read or parsed fails too, as an I/O error or as corrupted metadata. No empty index is put in its place. Each slab's series directory is then compared with the index: a slab may know of fewer series than the index (a registration that stopped before it reached that slab, which opening for writing finishes), never of more, and never of a series in another column. All of this is checked with the slabs mapped read-only, before a writer recovers or writes anything, so a store that fails to open is byte for byte as it was. There is no repair tool: the index has to be restored.

## One writer per store

A store has at most one writer at a time, in any process. The writer holds an exclusive advisory lock (`flock`, through `File::try_lock`) on `.rondo.lock` in the store directory for as long as it has the store open.

- The lock is taken before anything else: before deciding whether the directory holds a store, and before a slab is created, opened, recovered or written.
- A second writer gets `StoreError::WriterAlreadyActive` at once. It does not wait, and it has changed nothing.
- The lock belongs to the open file, so it ends when the process does, however it ends. There is no stale lock to clean up. The file itself is never removed, and its existence means nothing.
- Readers (`StoreReader`) do not take the lock and are never refused.
- `Slab::create` and `Slab::open` take the lease as an argument and refuse a path it does not cover.
- Each slab file is also locked exclusively by the `Slab` that has it open for writing, before anything in it is read. The lease alone does not make a slab's owner unique: leases on nested directories are different lock files that cover the same slab, and one lease can be handed to `Slab::open` twice. A second writable open of a slab file is refused with `SlabIoError::AlreadyOpenForWriting`, through any lease and any name for the file (hard link, symbolic link), in any process, and before it could look at the write sequence and take a live writer's open write for an interrupted one.

The lock belongs to the open file, and a process made with `fork` shares its parent's open files. Rondo opens the lock file close-on-exec, so a program the writer starts does not keep the lock. Two things follow from `fork` all the same. A child that is forked and does not exec holds the lock for as long as it lives, even after the writer is gone. And in a writer with several threads, a child that another thread is in the middle of starting holds it for the moment between `fork` and `exec`: a writer that closes its store in that moment has not yet released it, and a process that opens the store right then is refused once.

The lock is advisory: it stops a second rondo writer, not another program that writes to the files. It is as reliable as `flock` is on the filesystem. Local filesystems are what rondo is for.

`Store::open` on an empty or half-made directory creates the store, and writes `meta.json` last, by rename. A directory without `meta.json` is not a store, so a creation that is interrupted is started again by the next `Store::open`. `Store::open_existing` creates nothing.

## How a write is published

Every change to a slot is made like this, in this order:

1. The request is checked as a whole: the timestamp, every value, every handle and column. A request that is refused has stored nothing.
2. `pending_slot` is set to the slot about to change.
3. `write_seq` is increased by 1. It is now odd.
4. The slot is changed: stale columns cleared if the slot is reused for a new interval, the timestamp, each value of the batch, and the write cursor if this is now the newest row.
5. `write_seq` is increased by 1 again. It is now even.

`pending_slot` is left as it is after step 5. It means something only while `write_seq` is odd.

A write that is given up inside the process (an error or a panic between steps 3 and 5) sets the slot's timestamp to 0 and its values to NaN, puts the cursor on the newest row that is left, and then does step 5. The row is lost; no part of it is published.

A write is not begun while another is open. If the sequence is already odd (the guard of an earlier write was leaked, which safe code can do), the new write is refused with `SlabIoError::RecoveryRequired` before step 2, in release builds as in debug ones. The pending slot and the sequence stay as they were, and the slab has to be opened again, which recovers it.

The stores of steps 2 and 3 reach memory in that order, and every store of step 4 before the store of step 5. A compiler barrier sits between steps 2 and 3 and before step 5, because relaxed stores to different fields may otherwise be swapped. A process stops between instructions and leaves every store it had executed, so what a dead writer leaves is always a prefix of this list.

### What a reader does

A reader is a different process with the file mapped read-only. For each point it:

1. loads `write_seq`; if it is odd, tries again;
2. loads the slot's timestamp and the series' value, and the cursor and the timestamp of the row it names;
3. loads `write_seq` again; if it differs from step 1, tries again.

The row is returned if it is retained with respect to that newest row ("What a tier holds"); both were read between the same two loads of the sequence.

A point is returned only after two equal, even loads of `write_seq` around it. After 64 tries the reader gives up on that slot: the point is left out and counted in `QueryResult::contended()`. That is the only outcome of running out of tries. A reader never returns what it read under an odd or changing sequence, and never decides on its own that the writer has died.

The sequence covers the whole slab, not one slot. While a write is open, every slot of that slab reads as contended.

### What a query guarantees

For **each point**: the timestamp and the value were both in the slot at a moment when no write was open. They are one committed row's timestamp and that row's value for the series, never a timestamp from one write with a value from another, and never part of a row.

Across **a range**: nothing beyond that. The slots are read one after another while the writer carries on, so a result is not a snapshot. It can hold rows committed after the query began, and it can lack rows the writer replaced in the meantime.

That includes the **order**. The traversal starts at the slot after the newest interval's, as the query found it, which is oldest first for a slab that does not change. If the writer commits new intervals while the slots are being read, a new row can turn up in a slot the traversal has not reached yet, ahead of older rows in the slots after it, and rows can expire part of the way through. A live result is in ascending time order only if no row was committed during it. A caller that needs the order sorts by timestamp; the points themselves are each still coherent. Points the reader could not read are missing from it; `contended()` says how many, and it is 0 for a result that left nothing out for that reason.

A writer's own queries (`Store::query`) need none of this: the borrow checker keeps a write from overlapping them.

### A writer that stops

If the writer is paused inside a write, readers report contention until it goes on, and then see the row whole.

If the writer's process ends inside a write, `write_seq` stays odd. Readers keep reporting contention, for every slot of that slab, until a writer opens the store again. Opening it recovers the slab:

1. `write_seq` is odd, so a write was open. The slot is the one in `pending_slot`. It is not worked out from the cursor: a write goes to the slot its timestamp names, and after a gap in time that is not the slot after the cursor.
2. `high_water` is checked against every other slot: none may hold a later timestamp (see below).
3. That slot's values are set to NaN and its timestamp to 0.
4. The cursor is set to the slot with the newest timestamp left, or to 0 if none is left. That row may be one that has expired; the cursor only says where the largest timestamp is.
5. `write_seq` is made even.

`high_water` is not changed by a recovery.

Steps 3 and 4 give the same result however often they run, and `pending_slot` and the odd sequence are untouched until step 5. A recovery that is itself interrupted is simply run again by the next writer. A recovery that does not finish never yields a slab that can be written to.

What is lost is the whole row in that slot: the write that was open, and anything committed earlier to the same slot for the same interval, because nothing in the file says which of its values were which. No other slot changes.

If `write_seq` is odd and `pending_slot` does not name a slot of the slab, the slab was not left by this protocol. Opening it fails with `SlabIoError::RecoveryRequired` and the file is left exactly as it was. Readers go on reporting contention.

#### The retention mark across a recovery

The invariant: **`high_water` is never later than a committed timestamp, and whenever a write is open it is at least every timestamp committed before that write began.** The writer keeps it by when it stores the field:

- A commit stores `high_water` after it makes the sequence even, and only if the row's timestamp is later than the field. It is never stored inside a write.
- Every open for writing, after any recovery and before any write can begin, raises the field to the timestamp of the row at the cursor if it is behind it.

The store is outside the sequence on purpose. Readers take the later of the field and the row at the cursor, and the row is already published when the field is stored, so the store changes nothing a reader computes.

What that gives a recovery, for a ten-slot tier holding intervals 1 to 10 and a write to interval 25:

| The writer stopped | File | After recovery |
| --- | --- | --- |
| inside the first write to 25 | odd, `high_water` 10 | The write is undone. Nothing had expired and nothing does: the tier keeps 1 to 10, less the row that was in the slot. |
| after publishing 25, before storing the field | even, `high_water` 10, row 25 at the cursor | No recovery. 25 is committed and decides retention; the open raises the field to 25. |
| inside a second write to 25 | odd, `high_water` 25 | The row is lost. The tier still keeps 16 to 25, which is now nothing: 1 to 10 do not come back, a write to 10 is refused, a write to 20 is accepted. |

The three are told apart by the field alone, with no guess about what the pending row used to hold.

If a write is open and some slot other than the pending one holds a timestamp later than `high_water`, the invariant does not hold: the file was written by something else (an earlier build of this format, or not rondo). What it had let expire cannot be established, so it is not recovered: `SlabIoError::RecoveryRequired`, and the file is left as it was. A field that is too late rather than too early cannot be detected, and errs toward keeping less.

This is about a process that stops. It says nothing about power loss or a kernel crash: rondo does not order its writes to disk, and `Slab::sync` is the only point at which it asks for them to be written.

### How the bytes are accessed

The file is mapped shared. A reader maps it read-only, so a store can be read by a process that has no permission to write it.

- Every access to a field that can change is an atomic access of the field's own width, at its own aligned address, on both sides. That is what makes a load overlapping a store defined in Rust, whether the two are in different processes or in two threads of one process with two mappings of the file.
- A reader's loads are relaxed atomic loads. Atomic operations on read-only memory are undefined in general; a relaxed load of at most 8 bytes is the documented exception, on a fixed list of architectures. A reader orders its loads against the sequence with acquire fences, and does not make its atomics with `from_ptr`, which requires writable memory.
- The writer stores through atomic integers on its read-write mapping.
- Nothing forms any other kind of Rust reference into a mapping, and nothing copies the header as a whole. Mappings are `memmap2::MmapRaw`, which gives out pointers only.
- The fixed fields (`slot_count`, `max_series`, `interval_ns`, the schema hash) are read once and kept. The fields that change (`write_cursor`, `series_count`) are loaded each time and compared with the fixed ones before they are used as an index.

| Architecture | Status |
|--------------|--------|
| `x86_64`, `aarch64` | Supported and tested in CI. In the optimized code a reader's loads are single `mov` and `ldr` instructions |
| `loongarch64`, `mips64`, `mips64r6`, `powerpc64`, `riscv64`, `sparc64`, `s390x` | Compile, under the same documented guarantee. Not tested |
| Anything else | Does not compile. There is no fallback mode |

Rust's rules are about the threads of one program, so a reader in another process is not something they describe. Both sides do exactly what would be defined between threads, which Miri checks for a writer thread and a reader thread on the same bytes. The reader and the writer have to be on the same machine.

A slab never changes size. The writer creates it with its final size, with `O_EXCL`, and writes the magic bytes last, so a file that is only partly made is not taken for a slab. Nothing in rondo truncates or replaces a slab that exists. A reader's mapping relies on that: if another program truncates the file, a load past its new end is a `SIGBUS`, which rondo cannot catch.

### Alignment

Every timestamp and value is at an offset that is a multiple of 8, and the file is mapped at a page boundary, so each is 8-byte aligned in memory. The series directory is `max_series * 4` bytes, which is a multiple of 8 only when `max_series` is even; when it is odd, 4 bytes of zero padding follow the directory.

This is relied on. Timestamps and values are stored as atomic 64-bit integers by the writer and loaded as whole 64-bit integers by readers in other processes at the same time. That needs aligned addresses, and it keeps a value from lying across two cache lines, where another process could see it half-stored. See [INV-0002](investigation/0002-undefined-behaviour-in-how-slab-data-is-accessed.md).

### Series Directory

Immediately after the header, at offset 64:

| Offset         | Size | Type  | Description                          |
|----------------|------|-------|--------------------------------------|
| 64 + i*4       | 4    | `u32` | Column offset for series `i`         |

Size: `max_series * 4` bytes.

Each entry maps a series ID to its column index in the data region, or holds `u32::MAX` if the series is not registered. An entry that is not less than `max_series` reads as not registered. Currently this is an identity mapping (series 0 → column 0, etc.) but the indirection allows future series reordering.

The directory and `series_count` of a slab are those of its own schema, and every tier of a schema holds the same ones. Registering a series saves `series_index.bin` first, then writes the entries, then the count. A reader watches the count: when it changes, the index already has the series. Opening a store for writing writes every schema's directory and count again from the index.

`series_count` decides how many columns of a reused slot are cleared.

### Data Region

After the series directory, starting at offset `64 + max_series * 4` rounded up to a multiple of 8:

The data region uses **columnar layout**. All timestamps are stored contiguously, followed by all values for series 0, then all values for series 1, etc.

```text
┌─────────────────────────────────────────────────────────────┐
│ Timestamp Column (slot_count * 8 bytes)                     │
│ [ts_0] [ts_1] [ts_2] ... [ts_{N-1}]                        │
├─────────────────────────────────────────────────────────────┤
│ Series 0 Value Column (slot_count * 8 bytes)                │
│ [v0_0] [v0_1] [v0_2] ... [v0_{N-1}]                        │
├─────────────────────────────────────────────────────────────┤
│ Series 1 Value Column (slot_count * 8 bytes)                │
│ [v1_0] [v1_1] [v1_2] ... [v1_{N-1}]                        │
├─────────────────────────────────────────────────────────────┤
│ ... (one column per max_series)                             │
└─────────────────────────────────────────────────────────────┘
```

Each slot occupies:

- Timestamp: 8 bytes (`u64`, nanoseconds since Unix epoch)
- Value: 8 bytes (`f64`, IEEE 754 double)

### Total File Size

```text
file_size = 64                            # header
          + max_series * 4                 # series directory
          + (4 if max_series is odd)       # padding to an 8-byte boundary
          + slot_count * 8                 # timestamp column
          + slot_count * max_series * 8    # value columns
```

For a typical VMM schema (600 slots, 30 series):

```text
64 + 30*4 + 600*8 + 600*30*8 = 64 + 120 + 4800 + 144000 = 148,984 bytes (~145 KB)
```

## Slot Computation

Given a timestamp in nanoseconds:

```text
slot = (timestamp_ns / interval_ns) % slot_count
```

This maps any timestamp to a fixed slot, enabling O(1) writes. When a new write lands on a slot that holds a row of an earlier interval, that row is replaced (round-robin behavior).

A slot is chosen by the interval, not by the order of writes, so a series that is not recorded every interval leaves empty slots between its rows.

### What a tier holds

A tier holds one lap: the latest interval that was ever committed to it and the `slot_count - 1` intervals before that. A row is **retained** if its timestamp is not 0 and its interval is one of those. Every reader of a slab, the writer's queries and another process's alike, goes over all `slot_count` slots starting at the slot after the one that latest interval belongs in, and returns the retained rows. On a slab nobody is writing to they come out oldest first.

"The latest interval ever committed" is the later of two things in the file: the `high_water` field and the timestamp of the row at the cursor. Normally they agree. The field exists for the case where they cannot: the newest row was committed, which let older rows expire, and was then lost to an interrupted write (see "A writer that stops"). The field still says what was committed, so the rows it let go stay gone. **Expiry is not undone by losing the row that caused it.** The same mark decides which late writes are accepted. Nothing is concluded from whether one slot is empty, and nothing is remembered from an earlier open: the same bytes give the same rows to a writer, to a reader and to either after a reopen.

Two things follow:

- A slot that has not been written since an earlier lap still holds that lap's row. After a gap in recording there can be many. They are not retained and are not returned, although the bytes stay until the slot is written again.
- A write for an interval older than the lap is refused with `RecordError::Expired` and stores nothing. Its slot belongs to a newer row, and storing it would replace that row with an older one. A write that is late but inside the lap fills its own slot. `Store::record_batch` asks every schema the batch touches before it writes to any of them, so a batch that one schema refuses changes no slab. (That is about a batch that can be refused beforehand. A process that stops between two schemas' writes leaves the first one's written: a batch is not a transaction across slabs.)

## Sentinel Values

- **Unwritten timestamp**: `0` (zero)
- **Missing/unwritten value**: `NaN` (`f64::NAN`)

Slots that have never been written contain `0` for the timestamp and `NaN` for the value. Query operations skip these sentinel values.

## Write Cursor

The `write_cursor` field in the header is the slot of the newest row. It is always less than `slot_count`; a value that is not is refused when the slab is opened, and a reader that finds one later refuses the query. It is used to determine:

- The newest row, if it is retained
- Together with `high_water`, which rows are retained (see "What a tier holds")
- Whether the retained rows wrap round the end of the slab (`has_wrapped`): one of them is in a slot after the cursor

The cursor names the row with the largest timestamp in the slab, not the row written last: a write to an older interval than that row does not move it. After a recovery that emptied the newest row, the row it names can be one that has expired; the next write at or after that row's interval moves it.

## Consolidation Cursors

Stored in `consolidation_cursors.json`:

```json
{
  "0:1": 1700000000000000000,
  "0:2": 1700000000000000000
}
```

Key format: `"{schema_index}:{tier_index}"`, value: last consolidated timestamp.

## Export Cursors

Stored in a separate JSON file per export destination:

```json
{
  "cursors": {
    "0:0:0": 1700000000000000000,
    "0:0:1": 1700000000000000000
  }
}
```

Key format: `"{schema_index}:{tier_index}:{column}"`, value: last exported timestamp.
