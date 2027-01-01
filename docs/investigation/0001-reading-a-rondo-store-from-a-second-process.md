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
boundary, and timestamps and values are read and written as atomics.
[INV-0002](0002-undefined-behaviour-in-how-slab-data-is-accessed.md) has
the whole of it, including why nothing ever complained.

<!--docz:findings:end-->

<!--docz:conclusion:start-->
## Conclusion

**Answer:** Yes, with this branch. Before it, no.

All three issues were real, and #8 could be observed: about one point in
10,000 was wrong with a writer and a reader at full speed. Three more
problems turned up: a reused slot kept stale values (a bug in a single
process as well), a reader that stayed open stopped seeing new series and,
once the ring wrapped, most of the data, and the data region was accessed
through misaligned pointers when `max_series` is odd.

All six are fixed on this branch. A second process can open a store with
read permission only, without knowing its schemas, see what the writer
records as it records it, and never pair a timestamp with a value from
another write.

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
- **Retries** are bounded at 64, as decided. One case was added: a
  sequence that stays at the same odd value for all 64 tries means the
  writer is stopped inside a write or ended there, and the slot is returned
  as it is. Without that, a writer that crashed mid-write would hide every
  point from every reader until another writer opened the store.

### Left open

- The 3 ns that finding 4 added to `record()` is accepted but unexplained.
  It is worth an hour with `perf`.
- The write sequence was measured on x86_64 only. Measure it on aarch64
  before naos's macOS backend depends on the write path.
- Registering a series is not under the write sequence. A reader can see
  the new series count before the index file is renamed into place;
  `refresh()` then reports no change and the next call picks it up.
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
