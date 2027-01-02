---
id: INV-0001
title: "Reading a rondo store from a second process"
status: Concluded
author: Donald Gifford
created: 2026-12-31
---

<!-- markdownlint-disable-file MD025 MD041 -->

# INV-0001: Reading a rondo store from a second process

<!--toc:start-->
<!-- markdownlint-capture -->
<!-- markdownlint-disable MD013 -->
- [Question](#question)
- [Hypothesis](#hypothesis)
- [Context](#context)
- [Approach](#approach)
- [Environment](#environment)
- [Findings](#findings)
  - [1. A store cannot be opened read-only (#6): confirmed, fixed here](#1-a-store-cannot-be-opened-read-only-6-confirmed-fixed-here)
  - [2. A reader must bring the store's schemas (#7): confirmed, fixed here](#2-a-reader-must-bring-the-stores-schemas-7-confirmed-fixed-here)
  - [3. A reader can see a half-written slot (#8): confirmed and observed, fixed here](#3-a-reader-can-see-a-half-written-slot-8-confirmed-and-observed-fixed-here)
  - [4. A reused slot kept the last lap's values: confirmed, fixed here](#4-a-reused-slot-kept-the-last-laps-values-confirmed-fixed-here)
  - [5. A reader that stays open goes stale: new](#5-a-reader-that-stays-open-goes-stale-new)
  - [6. Timestamps and values were stored through misaligned pointers: new, fixed here](#6-timestamps-and-values-were-stored-through-misaligned-pointers-new-fixed-here)
  - [7. A writer that dies inside a write: new, fixed here](#7-a-writer-that-dies-inside-a-write-new-fixed-here)
  - [8. Nothing stopped a second writer: new, fixed here](#8-nothing-stopped-a-second-writer-new-fixed-here)
  - [9. A schema's series counts went to another schema's slabs: new, fixed here](#9-a-schemas-series-counts-went-to-another-schemas-slabs-new-fixed-here)
  - [10. A safe call could compute an address outside a slab: new, fixed here](#10-a-safe-call-could-compute-an-address-outside-a-slab-new-fixed-here)
  - [Evidence for findings 3 and 7 to 10](#evidence-for-findings-3-and-7-to-10)
- [Conclusion](#conclusion)
- [Recommendation](#recommendation)
  - [Decisions](#decisions)
  - [What was built, against what was proposed](#what-was-built-against-what-was-proposed)
  - [Left open](#left-open)
- [References](#references)
<!-- markdownlint-restore -->
<!--toc:end-->

<!--docz:question:start-->
## Question

Can a second process read a rondo store correctly while the process that
owns it keeps writing, and what has to change in rondo before it can?

This is the use naos has in mind: the VMM writes a store, and another
program reads it from the files.

<!--docz:question:end-->

<!--docz:hypothesis:start-->
## Hypothesis

Not yet. Issues #6, #7 and #8 each describe one obstacle: a reader needs
write permission, a reader has to bring the store's exact schemas, and a
reader can see a slot while it is being written. The expectation was that
all three are real, and that fixing them would be enough.

<!--docz:hypothesis:end-->

<!--docz:context:start-->
## Context

**Triggered by:** issues #6, #7 and #8, which came out of naos
`docs/investigation/0003-integrating-rondo-metrics-from-inside-the-vmm.md`
(findings 4 and 7).

rondo is documented as single-writer, multiple-reader. Inside one process
the borrow checker enforces that. Between processes nothing does, and the
store was only ever exercised with one process at a time.

<!--docz:context:end-->

<!--docz:approach:start-->
## Approach

1. Read the open, write and read paths in `rondo/src/slab.rs`,
   `rondo/src/ring.rs` and `rondo/src/store.rs` against each issue.
2. Probe the two things the issues left open with a throwaway test: whether
   a slot reused on a new lap keeps the last lap's values for series that
   are not written again, and what a `Store` opened earlier sees after the
   writer registers a series and wraps the ring. A second `Store` on the
   same directory stands in for a second process; both map the same files.
3. Fix what is small and has no design question in it, and measure the
   write path before and after with `cargo bench -p rondo --bench record`.
4. With the decisions below taken, build the read-only reader and the write
   sequence on the same branch, and race a writer against a reader at full
   speed, before and after the sequence, to see whether #8 can be observed
   and whether the sequence closes it.

<!--docz:approach:end-->

<!--docz:environment:start-->
## Environment

| Component | Version / Value |
| --------- | --------------- |
| rondo     | `main` at `d197575`, branch `feat/cross-process-reader` |
| Race test | 8 series, 10 slots, 2,000,000 batches, release build, writer and reader on one thread each |
| Rust      | 1.101.0 |
| Host      | x86_64 Linux 6.18 |
| Probe store | one tier, 1 s interval, 10 s retention (10 slots) |

<!--docz:environment:end-->

<!--docz:findings:start-->
## Findings

### 1. A store cannot be opened read-only (#6): confirmed, fixed here

`Slab::open` opens the file with `.read(true).write(true)` and maps it with
`MmapMut::map_mut`. `Slab` holds an `MmapMut`, so no part of the library
could hold a read-only mapping. The issue has the error a reader without
write permission gets.

Fixed on this branch: `StoreReader::open(path)` opens every file read-only
and maps the slabs with `memmap2::Mmap` (`SlabView`). It has `query`,
`query_auto`, `handles`, `series_info`, `tier_info` and `refresh`, and no
way to record, register or consolidate. A test removes the write bits from
a store and reads it; the writer's `Store::open_existing` is refused on the
same files. `rondo-cli info` and `rondo-cli query` use the reader.

### 2. A reader must bring the store's schemas (#7): confirmed, fixed here

`Store::open(path, schemas)` refuses a store whose recorded hash differs
from the hash of the schemas passed in. `rondo-cli` worked around it by
parsing `meta.json` itself.

Fixed on this branch: `Store::open_existing(path)` takes the schemas from
`meta.json`. It does not create a store that is not there, and it checks
that each slab carries the schema hash `meta.json` records, so a store
whose files do not belong together is still refused. `rondo-cli` now uses
it and its own `meta.json` parsing is gone.

### 3. A reader can see a half-written slot (#8): confirmed and observed, fixed here

`RingBuffer::write` stores the slot's timestamp and then the value, as two
plain stores to the mapping. `write_batch` stores the timestamp and then
every series' value. Nothing marked a slot as being written.

Observed: a writer recorded batches of 8 series into a ring of 10 slots as
fast as it could, each value equal to the batch's index, while a
`StoreReader` on the same files queried every series in a loop and checked
each value against its timestamp. Three runs of 2,000,000 batches, in a
release build, before the fix:

```text
checked=40289172 wrong=3958 contended=0
checked=40392715 wrong=4214 contended=0
checked=46089450 wrong=5501 contended=0
```

About one point in 10,000 carried a value from a different write than its
timestamp. This is the worst case, not a VMM writing once a second, but it
is not rare under load.

Fixed on this branch with a write sequence in the slab header
(`write_seq`, format version 2; see `docs/storage-format.md`). The writer
makes it odd before it changes a slot and even after. A reader loads it
before and after reading a slot and reads again if it was odd or changed.
The same three runs after the fix:

```text
checked=35373185 wrong=0 contended=15
checked=35963342 wrong=0 contended=18
checked=35037356 wrong=0 contended=3
```

No wrong points. `contended` is points the reader gave up on after 64
tries and left out; they are counted in `QueryResult::contended`. The test
is kept, with fewer batches, as
`reader_never_pairs_a_timestamp_with_another_writes_value`.

Cost on the write path, same benchmark as finding 4, sequence on every
write:

| Benchmark | Before the sequence | After |
| --------- | ------------------- | ----- |
| `record`, 1 series | 9.0 ns | 8.9 ns |
| `record`, 30 series at one timestamp | 269.6 ns (9.0 ns each) | 266.1 ns (8.9 ns each) |
| `record_batch`, 30 series | 497 ns | 506 ns |
| `record_batch`, 100 series | 1.44 µs | 1.48 µs |

Every figure is within 2.5% of the one before, in both directions, which
is the run-to-run noise of this benchmark. The sequence has no measurable
cost on x86_64. It was not measured on aarch64, where the fence after the
first store is a real barrier instruction.

The first version of this fix had two faults, found in review of the pull
request and corrected on the branch; findings 7 to 10 are the rest of that
review.

- A reader that saw the same odd sequence 64 times took the writer for
  dead and returned the slot as it was. A writer that is merely paused
  looks the same, so this could return half a row, which is the thing the
  sequence exists to prevent. A reader now has one outcome when it runs
  out of tries: the point is left out and counted. It never returns what
  it read under an odd or changing sequence.
- The reader loaded through `AtomicU64`, on a mapping it had opened
  read-only. See [INV-0002](0002-undefined-behaviour-in-how-slab-data-is-accessed.md),
  finding 8.

### 4. A reused slot kept the last lap's values: confirmed, fixed here

This was the open question in #8, and it is not a reader problem. It
happens in one process.

The probe wrote series `a` and `b` for one full lap, then only `a` for five
more seconds, and queried `b` over those five seconds:

```text
[(1640000010000000000, 111.0), (1640000011000000000, 111.0),
 (1640000012000000000, 111.0), (1640000013000000000, 111.0),
 (1640000014000000000, 111.0)]
```

Five points that were never recorded. Any series that stops being written
comes back one lap later with its old values under new timestamps. The
same holds in the consolidated tiers, which are written through the same
function.

Fixed on this branch: the first write to a slot in a new interval resets
every registered series column of that slot to NaN before writing
(`RingBuffer::begin_slot`). Three tests in `ring.rs` cover the single
write, the batch write, and that a second series written in the same
interval is not cleared.

Cost on the write path, from `benches/record.rs`. The benchmark advances
the timestamp by one interval on every iteration, so every iteration
starts a new slot, which is the worst case for this change:

| Benchmark | Before | After |
| --------- | ------ | ----- |
| `record`, 1 series | 6.4 ns | 8.5 ns |
| `record`, 30 series at one timestamp | 182 ns (6.1 ns each) | 274 ns (9.1 ns each) |
| `record_batch`, 30 series | 494 ns | 515 ns |
| `record_batch`, 100 series | 1.39 µs | 1.43 µs |

`record_batch` pays about 4%, which is the clear itself. `record` pays
about 3 ns a call, including the 29 of 30 calls that take the early
return. Three variants of the early return (compare the slot's timestamp,
compare a cached interval start, compare a cached timestamp) all measured
the same, and disabling the check restores the old number, so the cost is
real but its cause was not found. It is not the clearing.

### 5. A reader that stays open goes stale: new

A second `Store` was opened after the writer's first point. The writer then
registered a second series and wrote 14 more points, wrapping the ring:

```text
reader handles: 1   writer handles: 2
points of a: reader sees 5, writer sees 10
```

Two causes:

- `RingBuffer` works out `has_wrapped` once, in `RingBuffer::new`, and the
  read iterator trusts it. A reader that opened before the ring wrapped
  walks only slots `0..=cursor` forever.
  (Since then no iterator uses it: every one goes over all the slots from
  the slot after the newest row's and keeps the rows of the current lap.
  Judging by the one slot after the cursor also lost rows in the writer's
  own process after a reopen, when that slot was empty in a ring that had
  gone round. And what a ring retains is decided by the
  largest timestamp ever committed, kept in the slab header, not by the
  newest row left: a recovery that empties the newest row must not bring
  back the rows it had let expire.)
- The series index is loaded once, in `Store::open`. A series registered
  later does not exist for the reader.

So a read-only open (#6) alone would have given naos a reader that is
correct when it opens and wrong some time after.

Fixed on this branch, as part of the reader. A query remembers nothing
between calls: it reads the write cursor and visits every slot starting
after the newest, which is chronological whether or not the ring has
wrapped. `StoreReader::refresh` loads the series index again when a slab's
series count differs from what the reader holds, and `is_stale` reports
that without loading. The writer now saves the index by writing a
temporary file and renaming it, so a reader never loads half of one.

### 6. Timestamps and values were stored through misaligned pointers: new, fixed here

The data region of a slab starts at `64 + max_series * 4`. With an odd
`max_series` that is 4 bytes off an 8-byte boundary, and the slab wrote and
read `u64` and `f64` there with `ptr::write` and `ptr::read`, which require
alignment. It worked on x86_64 and was undefined behaviour all the same.

Fixed on this branch by moving the data: version 2 of the format pads the
series directory so that the data region always starts on an 8-byte
boundary, so that every timestamp and value is aligned.
[INV-0002](0002-undefined-behaviour-in-how-slab-data-is-accessed.md) has
the whole of it, including why nothing ever complained.

### 7. A writer that dies inside a write: new, fixed here

With the reader no longer guessing (finding 3), a writer that ends between
making the sequence odd and making it even leaves every reader reporting
contention. Something has to undo the write, and it has to know which slot
the write was in.

The slot cannot be worked out from the cursor. A write goes to the slot its
timestamp names: in a ring of ten slots with the cursor at 2, a write five
intervals later is in slot 7, and the cursor still says 2 when the process
dies.

So the writer records it. `pending_slot` (four of the reserved header
bytes) is stored before the sequence goes odd and left alone until it is
even again. Opening a store for writing, with an odd sequence, sets that
slot's timestamp to 0 and its values to NaN, puts the cursor on the newest
row left, and only then makes the sequence even. Each step gives the same
result if it is run twice, so a recovery that is itself killed is run again
by the next writer. An odd sequence with a `pending_slot` that is not a
slot is refused (`RecoveryRequired`) and the file is not touched.

What is lost is that one row. This is about a process that stops, not
about power loss: rondo does not order its writes to disk.

### 8. Nothing stopped a second writer: new, fixed here

Recovery is only sound if no writer is alive, and the single-writer rule
was a comment. A writer now holds an exclusive `flock` on `.rondo.lock` in
the store directory (`File::try_lock`, no new dependency) from before it
looks at the directory until it has closed every slab. A second writer is
refused at once with `WriterAlreadyActive`. The lock dies with the process,
so there is nothing stale to clean up. Readers do not take it.
`Slab::create` and `Slab::open` take the lease as an argument, so the slab
API cannot be used to write around it.

### 9. A schema's series counts went to another schema's slabs: new, fixed here

`Store::register` handed the tiers of one schema to a function that
indexed them as schemas. Tier `i` of whichever schema was being registered
got the series count of schema `i`. With one schema and one tier, which is
what every test had, that is the right answer.

The count decides how many columns of a reused slot are cleared (finding
4), so a count that is too small brings stale values back, and one that is
too large stores past the slab's last column. It also made
`StoreReader::is_stale` wrong for every schema but the first.

Each tier now gets its own schema's directory and count, written by one
function that checks them against the slab first. Opening a store writes
them all again from the series index, which repairs a store the old code
left wrong. The index is saved before the count is published, so a reader
that sees a new count finds the series.

### 10. A safe call could compute an address outside a slab: new, fixed here

Handles are plain public structs, `SlabRef` reads were bounds-checked by
debug assertions only, the layout arithmetic was unchecked, and a slab was
identified by its schema hash, which is the same for every tier of a
schema. In a release build, a handle with a large column, a header with
large numbers, or two tier files in each other's places led to a load or a
store outside the slab.

Now: the layout is computed with checked 64-bit arithmetic and capped at
1 TiB before a file is created or mapped; reads check slot and column in
release builds; a cursor or series count is compared with the slab's shape
before it is used; `record`, `record_batch` and `query`, on `Store` and on
`StoreReader`, refuse a handle that is not in the series index; a batch is
checked as a whole before any of it is written; and each slab's shape is
compared with what `meta.json` gives its tier.

### Evidence for findings 3 and 7 to 10

- Real processes, kept in step with pipes and no sleeps
  (`rondo/tests/integration_process.rs`): a writer paused inside a row
  (readers report contention, a second writer is refused, and after it
  goes on the same readers see the whole row); a writer killed there (the
  ten-slot, cursor-at-2, slot-7 case: recovery changes slot 7 and no other
  byte); a recovery killed before each of its stores in turn; four
  processes creating one store at once, five rounds, one winner each time.
- Unequal schemas (`integration_schemas.rs`): 2 tiers and 5 columns
  against 3 tiers and 2 columns, registrations interleaved, every slab's
  count and directory checked after each.
- Refused input (`integration_bounds.rs`): the first index past each limit
  and `u32::MAX`, batches that are wrong in their last entry, schemas whose
  size overflows, swapped tier files, edited metadata. Run in a release
  build too (`just test-release`).
- Miri over plain memory (`just miri`, `rondo/src/pure_buffer.rs`), and the
  test suite on a native 64-bit ARM runner. INV-0002, finding 8.

<!--docz:findings:end-->

<!--docz:conclusion:start-->
## Conclusion

**Answer:** Yes, with this branch. Before it, no.

All three issues were real, and #8 could be observed: about one point in
10,000 was wrong with a writer and a reader at full speed. Seven more
problems turned up, three while investigating and four in review of the
fix: a reused slot kept stale values (a bug in a single process as well), a
reader that stayed open stopped seeing new series and, once the ring
wrapped, most of the data, the data region was accessed through misaligned
pointers when `max_series` is odd, a writer that died inside a write had
nothing to undo it, nothing stopped a second writer, series counts went to
the wrong schema's slabs, and a safe call could reach outside a slab.

All ten are fixed on this branch. A second process can open a store with
read permission only, without knowing its schemas, see what the writer
records as it records it, and never pair a timestamp with a value from
another write. While a write is open, and after a writer dies inside one
until the next writer opens the store, it is told that points are missing
instead of being given them.

<!--docz:conclusion:end-->

<!--docz:recommendation:start-->
## Recommendation

Merge the branch. It closes #6, #7 and #8.

### Decisions

Taken on 2026-12-31, by Donald Gifford:

1. The 3 ns that finding 4 added to `record()` is accepted. The change is
   recorded under "Write-path floor" in `docs/benchmarks.md`.
2. `Store` keeps its own `query` methods. The reader is added beside it.
3. `rondo-cli` moves to the reader.
4. A slab format version bump for the sequence counter is acceptable,
   provided the counter is benchmarked before it is adopted.
5. Whether the counter is kept on every write or only on batches is
   decided by measurement, not in advance. Measured (finding 3): on every
   write it costs nothing that can be told from noise, so it is on every
   write, and the batch-only variant has nothing to gain.
6. A reader that keeps colliding with the writer gives up after a bounded
   number of retries and reports the point as missing.

### What was built, against what was proposed

- **The reader** is a separate type, `StoreReader`, over a read-only
  `SlabView`, as proposed. `Store` keeps its own `query` methods. Both read
  through one set of accessors (`SlabRef`), so there is one implementation
  of the unsafe reads and no branch on the writer's path.
- **Staying current** needs an explicit call for series: `refresh()`.
  Points need nothing. Reloading inside `query` was not done, because
  `query` takes `&self` and a handle for a series the reader has not
  loaded cannot be held anyway.
- **The write sequence** is on every write, covers the clearing of a reused
  slot, the timestamp, the values and the cursor, and took 8 of the 16
  reserved header bytes. Version 1 slabs are refused, by the writer and by
  a reader: decision 4 allowed the version to change, and INV-0002 then
  changed the layout as well, so there is nothing to upgrade in place.
- **Retries** are bounded at 64, as decided, and running out of them has
  one outcome: the point is left out and counted. A writer that dies inside
  a write therefore hides that slab's points from readers until another
  writer opens the store and recovers it (finding 7). That was chosen over
  a reader that guesses.
- **One writer** is enforced with a lock file, and an interrupted write is
  undone from a recorded slot (findings 7 and 8). Neither was proposed;
  both came from review.

### Left open

- The 3 ns that finding 4 added to `record()` is accepted but unexplained.
  It is worth an hour with `perf`.
- The write path was benchmarked on x86_64 only. The tests run on a native
  64-bit ARM runner in CI; the benchmarks do not. Measure it on aarch64
  before naos's macOS backend depends on the write path.
- A writer that dies inside a write leaves readers without that slab's
  points until a writer opens the store again. A program that only reads
  cannot repair it, by design. Whether that is acceptable for naos, whose
  VMM is the writer, is naos's call.
- Nothing here is a claim about power loss.
- `Store` still maps a store read-write even when it is only queried.
  Programs that only read should use `StoreReader`.

<!--docz:recommendation:end-->

<!--docz:references:start-->
## References

- [Issue #6: Open a store read-only](https://github.com/donaldgifford/rondo/issues/6)
- [Issue #7: Open an existing store without bringing its schemas](https://github.com/donaldgifford/rondo/issues/7)
- [Issue #8: A reader in another process can see a half-written slot](https://github.com/donaldgifford/rondo/issues/8)
- [naos INV-0003: Integrating rondo metrics from inside the VMM](https://github.com/donaldgifford/naos/blob/main/docs/investigation/0003-integrating-rondo-metrics-from-inside-the-vmm.md)
- [Storage format](../storage-format.md)

<!--docz:references:end-->
