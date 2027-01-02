---
id: INV-0002
title: "Undefined behaviour in how slab data is accessed"
status: Concluded
author: Donald Gifford
created: 2026-12-31
---

<!-- markdownlint-disable-file MD025 MD041 -->

# INV-0002: Undefined behaviour in how slab data is accessed

<!--toc:start-->
<!-- markdownlint-capture -->
<!-- markdownlint-disable MD013 -->
- [Question](#question)
- [Hypothesis](#hypothesis)
- [Context](#context)
- [Approach](#approach)
- [Environment](#environment)
- [Findings](#findings)
  - [1. Where the data lands](#1-where-the-data-lands)
  - [2. Why that is undefined behaviour: this part is Rust](#2-why-that-is-undefined-behaviour-this-part-is-rust)
  - [3. Why nothing ever complained](#3-why-nothing-ever-complained)
  - [4. Other machines](#4-other-machines)
  - [5. A misaligned value can be seen half-stored: this part is the machine](#5-a-misaligned-value-can-be-seen-half-stored-this-part-is-the-machine)
  - [6. The second undefined behaviour: memory another process changes](#6-the-second-undefined-behaviour-memory-another-process-changes)
  - [7. What was done first](#7-what-was-done-first)
  - [8. Atomics on a read-only mapping: a third one, introduced by the fix](#8-atomics-on-a-read-only-mapping-a-third-one-introduced-by-the-fix)
  - [9. Volatile loads were not the answer either](#9-volatile-loads-were-not-the-answer-either)
- [Conclusion](#conclusion)
- [Recommendation](#recommendation)
  - [The slab format version](#the-slab-format-version)
  - [Options](#options)
  - [Decision](#decision)
  - [Left open](#left-open)
- [References](#references)
<!-- markdownlint-restore -->
<!--toc:end-->

<!--docz:question:start-->
## Question

Is the way rondo reads and writes timestamps and values in a slab defined
behaviour, in Rust's terms and on the machines it runs on? If not, what
does it take to make it so?

<!--docz:question:end-->

<!--docz:hypothesis:start-->
## Hypothesis

It was assumed to be fine: the code has `// SAFETY:` comments that say the
pointers are "properly aligned", every test passes, and nothing has ever
crashed.

<!--docz:hypothesis:end-->

<!--docz:context:start-->
## Context

**Triggered by:** [INV-0001](0001-reading-a-rondo-store-from-a-second-process.md),
finding 6.

While building the read-only reader for #6, the shared read code was first
written with `AtomicU64::from_ptr`. That function requires an aligned
pointer, so its safety comment needed the slab layout to guarantee one.
The layout does not. Looking further turned up a second problem of the
same kind, which the reader makes relevant: memory that another process
changes while it is read.

Neither is a bug anyone has seen. Both are cases where the program's
meaning is not defined, and it works because of what today's compiler and
today's CPUs happen to do.

<!--docz:context:end-->

<!--docz:approach:start-->
## Approach

1. Read the slab layout and work out where the data lands for each
   `max_series`.
2. Check what Rust requires of the calls the slab used (`ptr::read`,
   `ptr::write`), and why no debug build ever complained.
3. Check what x86_64 does with a misaligned load or store, with small
   programs outside the repository: one for the debug checks and the
   generated code, one that has a second thread watch a value being
   stored at aligned and misaligned addresses.
4. Set out the ways to fix it and what each costs.

The two programs are not kept in the repository. Findings 3 and 5 say
what each did.

<!--docz:approach:end-->

<!--docz:environment:start-->
## Environment

| Component | Version / Value |
| --------- | --------------- |
| rondo     | branch `feat/cross-process-reader`, on `main` at `d197575` |
| Rust      | 1.101.0, x86_64-unknown-linux-gnu |
| CPU       | AMD Ryzen 7 6800H |
| Kernel    | Linux 6.18 |
| Not available | Miri (not installed for this toolchain), an aarch64 machine |

<!--docz:environment:end-->

<!--docz:findings:start-->
## Findings

### 1. Where the data lands

A slab file is three regions, one after the other:

```text
[0, 64)                  header
[64, 64 + 4 * M)         series directory: one u32 per series, M = max_series
[64 + 4 * M, end)        data: the timestamp column, then one value column
                         per series; every entry is 8 bytes
```

The file is mapped at a page boundary, so an offset in the file is also
the address modulo 4096. The data starts at `64 + 4 * M`:

| `max_series` | Data starts at | Modulo 8 |
| ------------ | -------------- | -------- |
| 2            | 72             | 0        |
| 3            | 76             | 4        |
| 30 (the demo VMM) | 184       | 0        |
| 31           | 188            | 4        |

With an even `max_series` every timestamp and value is 8-byte aligned.
With an odd one, every timestamp and value in the file is at an address
that is 4 modulo 8. Of those, one in eight starts at 60 modulo 64 and so
lies across two cache lines, and one in 512 lies across two pages.

Nothing chose this. The directory entry is 4 bytes because a column number
is a `u32`, and the data was put straight after it.

### 2. Why that is undefined behaviour: this part is Rust

The slab stored and loaded these with `ptr::write` and `ptr::read` on
`*mut u64` and `*mut f64`. Both functions require the pointer to be
aligned for its type. Calling them with a misaligned pointer is undefined
behaviour: not "may be slow" or "may trap", but "the compiler may assume
it never happens".

This is a rule of the language, not of the machine. Rust gives every type
an alignment (8 for `u64` and `f64` on 64-bit targets) and lets the
compiler rely on it everywhere: to pick instructions, to combine loads and
stores, to vectorise loops. C and C++ have the same rule. The functions
that carry no such promise are `ptr::read_unaligned` and
`ptr::write_unaligned`.

The safety comments said "properly aligned u64 within the memory-mapped
region". That was true for the header and assumed for the data.

### 3. Why nothing ever complained

Three things line up.

**The debug check does not cover these calls.** A debug build checks a
plain dereference of a raw pointer and panics if it is misaligned. It does
not check `ptr::read` or `ptr::write`. Measured, with a `u64` pointer at 4
modulo 8:

```text
opt-level=0
ptr::read  -> 42
fill ok
thread 'main' panicked at a.rs:13:43:
misaligned pointer dereference: address must be a multiple of 0x8 but is 0x59f2d1bafd54
```

The first two lines are `ptr::write`, `ptr::read` and a fill loop using
`ptr::write`: no complaint. The panic is `*p`. Had the slab been written
with `*ptr = value`, the first test with an odd `max_series` would have
failed.

**x86_64 does not care.** An ordinary load or store (`mov`) works at any
address. The CPU has an alignment-check flag, and no mainstream operating
system turns it on. The instructions that do fault are the aligned vector
moves (`movaps`, `movdqa`) and, on recent kernels, a locked instruction
that spans two cache lines.

**Today's compiler does not use the promise.** The one loop that could be
vectorised is the fill of a new slab with NaN. Compiled at `opt-level=3`,
the same loop comes out with `movups`, the unaligned move:

```text
movups  %xmm0, -144(%rdi,%rax,8)
movups  %xmm0, -128(%rdi,%rax,8)
```

A 16-byte vector store needs 16-byte alignment, the compiler only knows of
8, and it took the safe instruction. It would be within its rights to
first step to a 16-byte boundary, on the assumption that the pointer is
8-aligned, and then use `movaps`. From an address that is 4 modulo 8 that
boundary is never reached, and the store would fault. That did not happen
with this compiler. Nothing says the next one will not.

So: the rule is Rust's, and x86_64 is why breaking it was invisible.

### 4. Other machines

Not measured here; from the architectures' documentation.

- **aarch64** (naos's macOS backend, Graviton): ordinary loads and stores
  work at any address, as on x86_64. The exclusive instructions that
  atomics compile to on older cores fault on a misaligned address.
- **RISC-V**: a misaligned access may trap to the kernel and be emulated,
  hundreds of times slower.
- **Older ARM, MIPS, SPARC**: a bus error.

### 5. A misaligned value can be seen half-stored: this part is the machine

Leave Rust aside. Does it matter to a second process where the bytes are?
A writer thread stored all-ones and zero alternately into one 8-byte
place, 400 million times, while a second thread read it and counted values
that were neither:

| Where the 8 bytes are | Reads | Neither value |
| --------------------- | ----- | ------------- |
| Aligned (8 modulo 64) | 4,100,678,704 | 0 |
| Misaligned, inside one cache line (4 modulo 64) | 4,183,770,463 | 0 |
| Misaligned, across two cache lines (60 modulo 64) | 71,546,383 | 6,105,633 |
| Misaligned, across two pages | 1,148,475,798 | 43,639,859 |

A store inside one cache line arrives whole, aligned or not. A store
across two cache lines arrives as two halves, and a reader can catch it
between them: here 4% to 9% of reads did. The number it sees then was
never stored by anyone.

With an odd `max_series`, one value in eight is in that position. The
write sequence added for #8 catches it, because a half-stored value means
a write is in progress and the reader reads again. A version 1 slab has
no write sequence, and before this branch nothing had one.

The stores across two lines also took about 40% longer in this test (35 ns
against 22 to 25 ns). That is with a reader fighting for the same lines,
so it says the direction and not the size.

### 6. The second undefined behaviour: memory another process changes

In Rust, two threads touching the same memory at the same time, at least
one of them writing, with neither access atomic, is a data race, and a
data race is undefined behaviour. The compiler may assume that memory it
is reading does not change underneath it: it may load a value once and use
it twice, or twice and expect the same answer.

A slab mapped by a writer and a reader is exactly that memory. The
language's rules are written for threads of one program and do not mention
other processes, which makes it worse, not better: the compiler cannot see
the other process at all. This is why `memmap2::Mmap::map` is an `unsafe`
function. Its documentation says the caller must make sure the file is not
changed while it is mapped, which is the one thing a rondo reader cannot
promise.

Before this branch it was mostly theory, because the only way to read a
store was `Store`, and two of those on one directory was already wrong.
`StoreReader` makes it the normal case.

What the code may and may not do with such memory:

| Access | Allowed? |
| ------ | -------- |
| Make a `&u64`, `&[f64]` or `&SlabHeader` into the mapping | No. A reference promises the value does not change while it lives |
| `ptr::read` of a value the writer may be storing | A data race in the language's terms. Works in practice |
| An atomic load (`AtomicU64`, any ordering) | Between threads, yes: racing atomic accesses are defined. Needs an aligned address, and memory that may be written (finding 8) |

On x86_64 and aarch64 a relaxed atomic load or store of 8 bytes is the
same instruction as a plain one. The difference is only in what the
compiler is allowed to assume around it.

### 7. What was done first

This is the first version of the fix. Finding 8 changes the reader's side
of it.

Decided on 2027-01-01 (see Recommendation): pad the directory in version
2, and do not support version 1.

| Access | Before | Now |
| ------ | ------ | --- |
| Where the data starts | `64 + 4 * M` | that, rounded up to a multiple of 8 |
| Header fields, reader | whole-header `ptr::read` | atomic loads; the header is always aligned |
| Write sequence | did not exist | atomic, both sides |
| Timestamps and values, writer | `ptr::write`, misaligned when `max_series` is odd | relaxed atomic store |
| Timestamps and values, reader | `ptr::read`, misaligned when `max_series` is odd | relaxed atomic load, checked by the write sequence |
| References into the data | none | none (`SlabRef` copies values out) |
| A version 1 slab | the only version | refused, by writer and reader |

Every access to a timestamp or a value goes through one function,
`data_cell`, which returns the entry as an `&AtomicU64`. Its safety
comment rests on the layout, and a debug build asserts the offset is a
multiple of 8.

Both findings are closed. No access is misaligned, whatever `max_series`
is, and no value lies across a cache line. The writer's stores and a
reader's loads of the same entry are atomic on both sides, which the
language defines. The write sequence is still what makes a slot's
timestamp and value belong together; it no longer has to catch a
half-stored value as well.

Tests: the layout is aligned for `max_series` 1 to 9; a slab with
`max_series = 3` round-trips through a writer and a read-only view, with
the last directory entry intact; versions 1 and 3 are refused. The
writer-against-reader race test of INV-0001 still reads no wrong point.

Cost on the write path, two full runs against the run before the write
sequence:

| Benchmark | Before | Run 1 | Run 2 |
| --------- | ------ | ----- | ----- |
| `record`, 1 series | 9.0 ns | 13.1 ns | 8.6 ns |
| `record`, 30 series at one timestamp | 269.6 ns | 254.1 ns | 260.2 ns |
| `record`, 100 series | 924 ns | 880 ns | 876 ns |
| `record_batch`, 30 series | 497 ns | 507 ns | 512 ns |
| `record_batch`, 100 series | 1.44 µs | 1.46 µs | 1.42 µs |

`record` of several series is 4% to 6% faster in both runs, and
`record_batch` is within 3%. The 13.1 ns is one run of one benchmark; two
more runs of that benchmark alone gave 8.5 and 9.7 ns, so it is the
benchmark that is unsteady, not the code that is slower. The row is in
"Write-path floor" in `docs/benchmarks.md`.

### 8. Atomics on a read-only mapping: a third one, introduced by the fix

Review of the pull request found that finding 7 had traded one undefined
behaviour for another on the reader's side.

`AtomicU64::from_ptr` requires, in its safety section, a pointer that is
valid for both reads and writes. Every method of an atomic type is allowed
to write, and the compiler may turn a load into something that does. A
`StoreReader` maps the file read-only, on purpose (issue #6: a reader
needs no write permission). So the reader was making atomics out of
memory that must not be written. It worked, because a relaxed load is a
plain `mov`, and it was wrong for the same reason the misaligned pointers
were: the rule is the language's, not the machine's.

What the reader does now:

| Access | First fix | Now |
| ------ | --------- | --- |
| Any field, reader | `AtomicU32`/`AtomicU64` load | `ptr::read_volatile` of an aligned `u32` or `u64`, through a raw pointer |
| Ordering, reader | the atomic's ordering | `fence(Acquire)` after the first sequence load and before the second |
| Any field, writer | atomic store | atomic store, unchanged: the writer's mapping is read-write |
| Header, reader | one field at a time | one field at a time; fixed fields once, changing fields compared with the fixed ones before use |
| References into the mapping | none | none |

A volatile load is exactly one load of that width at that address. The
compiler may not drop it, repeat it or merge it with another. Both sides
access each field at one width and one aligned address, so on the machines
this compiles for (64-bit, with 64-bit atomics; anything else is a compile
error) a load sees either the value before a store or the value after it,
never a mixture. Which rows belong together is still the write sequence's
job.

**What this does and does not settle.** Rust's rules about data races are
about threads of one program. A store by another process is not something
the language describes at all, with atomics or without. So there is no
form of cross-process shared memory that the language reference blesses.
What can be done is to make no promise the other process can break: no
references, no assumption that two loads agree, every load a real load,
and a check (the sequence) that discards anything read while a write was
open. That is the position this code is now in, and it is the usual one
for shared memory. Within one process the question does not come up: a
reader's view borrows the slab, so the borrow checker keeps it apart from
the writer.

**Miri.** The slab's access code now runs over plain memory as well as
over a mapped file (`rondo/src/pure_buffer.rs`), which is what Miri needs.
`just miri` runs those tests under a pinned nightly with
`-Zmiri-strict-provenance -Zmiri-symbolic-alignment-check`: every shape
from 1 to 9 columns, ring writes and wrapping, the write protocol,
recovery stopped at each store, corrupted headers and out-of-range
indices. They pass. As a control, the directory padding was taken out and
debug assertions turned off; Miri stopped at the first value with
"constructing invalid value of type `&Atomic<u64>`: encountered an
unaligned reference (required 8 byte alignment but found 4)", which is
finding 2. Miri cannot model two processes, so it says nothing about the
paragraph above.

**Another machine.** The test suite runs on a native 64-bit ARM runner in
CI, debug and release, including the writer-against-reader race test.

### 9. Volatile loads were not the answer either

A second review pointed at what finding 8 left out. Rust counts a volatile
access as non-atomic where threads are concerned, and a writer thread and a
reader thread in one process, each with its own mapping of the file, are
threads. The stress test in `integration_reader.rs` is exactly that. So
finding 8's reader was a data race in the one arrangement the language does
describe, and its "no form the language blesses" was too quick: for the
in-process case there is one.

The standard library documents it (`std::sync::atomic`, "Atomic accesses
to read-only memory"). Atomic operations on read-only memory are undefined
in general, with one exception: a `Relaxed` load of at most 8 bytes on
`x86_64`, `aarch64` and seven other 64-bit architectures, and 4 bytes on
the 32-bit ones. For an acquire load it says to do a relaxed load followed
by an acquire fence. And a data race needs at least one non-atomic access.

| Access | Finding 8 | Now |
| ------ | --------- | --- |
| Any field, reader | `ptr::read_volatile` | `Relaxed` atomic load of the same width |
| How the reader gets its atomic | n/a | a pointer cast to `&AtomicU64` for the one load; not `from_ptr`, which requires writable memory |
| Ordering, reader | acquire fences | acquire fences, as that section prescribes |
| Any field, writer | atomic store | unchanged |
| Mapping type | `Mmap` / `MmapMut` | `MmapRaw`, both sides |
| Unsupported architecture | compile error unless 64-bit with 64-bit atomics | compile error unless on the documented list |

With every access atomic and of one width per field, a writer and a reader
in one process are defined behaviour, and the write sequence is the seqlock
Boehm gives for this memory model: relaxed store of the odd value, release
fence, relaxed data stores, release store of the even value; on the other
side a relaxed load, acquire fence, relaxed data loads, acquire fence,
relaxed load.

`MmapRaw` was looked at for what it is: ownership of a mapping. It hands out
raw pointers only, so nobody can borrow the mapped bytes as a `&[u8]` by
accident, and the writer's pointer no longer needs `&mut`. It does nothing
for synchronization.

Evidence:

- **Miri, two threads.** `pure_buffer.rs` now has a writer thread and a
  reader thread on the same bytes. It passes. With the volatile load put
  back, Miri stops with "Data race detected between (1) atomic store ...
  and (2) non-atomic read", which is the review's point.
- **The compiled code.** `SlabRef::read_slot`, release build, Rust 1.101.
  The loop body on each machine:

  ```text
  x86_64                          aarch64
  movq 40(%rax), %r11             ldr x16, [x9, #40]
  movq (%r8,%rdx,8), %r9          dmb ishld
  movq (%rcx,%rdx,8), %r10        ldr x14, [x10, w1, uxtw #3]
  movq 40(%rax), %rbx             ldr x15, [x12, w1, uxtw #3]
  testb $1, %r11b                 dmb ishld
  cmpq %rbx, %r11                 ldr x17, [x9, #40]
  ```

  Four loads, each a single instruction that cannot write; no exclusive
  load, no compare-and-swap. On x86_64 the fences cost no instruction. On
  aarch64 each is a `dmb ishld`.
- **Two processes and two threads**, both kept: `integration_process.rs`
  and the stress test.

Across processes the language still says nothing, and cannot. What has
changed is that both sides now perform exactly the accesses that are
defined between threads, so the argument no longer leans on "volatile" and
on nothing going wrong.

<!--docz:findings:end-->

<!--docz:conclusion:start-->
## Conclusion

**Answer:** No, it was not. It is now.

It was undefined in two ways:

1. **Misaligned access**, when `max_series` is odd. A Rust rule, broken by
   a layout nobody chose, and hidden by x86_64 and by the debug checks not
   covering `ptr::read` and `ptr::write`.
2. **Racing access** between the writer and a reader in another process.
   Also a Rust rule, and the normal case once `StoreReader` exists.

Both start from the same fix: put the data region on an 8-byte boundary.
The writer then stores through atomics. A reader in another process loads
with volatile reads of the same width and relies on the write sequence,
because its mapping is read-only and an atomic may not be made of memory
that cannot be written (finding 8, a third undefined behaviour that the
first version of the fix introduced). Volatile loads turned out to be a
fourth, between threads of one process; the reader now uses relaxed atomic
loads, the one atomic operation documented as valid on read-only memory
(finding 9). That is done on this branch, at no
measurable cost to the write path.

<!--docz:conclusion:end-->

<!--docz:recommendation:start-->
## Recommendation

**Decided on 2027-01-01: option B, with no support for version 1.** It is
implemented on this branch (finding 7). The options are kept below for
the record.

### The slab format version

Every slab header has a `version` field (a `u32` at offset 4), checked
when the file is opened. It is 1 on `main`. This branch makes it 2,
because the write sequence took 8 header bytes that version 1 kept zero.
No release of rondo exists (no tag, crate version `0.0.1`), so what
version 2 means can still be changed freely. Once it ships, changing the
layout again costs another version and another upgrade path.

### Options

| | Option | Format change | Misalignment | Race |
| - | ------ | ------------- | ------------ | ---- |
| A | Leave the layout, use unaligned access (the branch today) | none | defined, data still misaligned | contained |
| B | Pad the series directory to a multiple of 8, in version 2 | data moves 4 bytes when `max_series` is odd | gone | can be closed with atomics |
| C | Round `max_series` up to an even number when a slab is created | none | gone for new slabs | can be closed for new slabs |
| D | Refuse an odd `max_series` in a schema | none | gone for new stores | can be closed for new stores |
| E | Make directory entries 8 bytes, or move the directory after the data | everything moves | gone | can be closed |

**A, leave it.** Nothing more to do, every existing store keeps working,
and the benchmarks do not move. But one value in eight stays across a
cache line for odd `max_series`, atomics can never be used on the data,
and every future piece of code that touches the data has to remember to
use the unaligned functions. The compiler will not remind it, as finding 3
shows.

**B, pad the directory.** The data region starts at `64 + 4 * M` rounded
up to 8. At most 4 bytes per slab.

- For: alignment becomes a property of the file, not of the code that
  reads it. Timestamps and values can then be read and written as relaxed
  atomics, the same instructions as now, which closes the race in the
  language's terms as well. No value lies across a cache line. A safety
  comment that says "aligned" is true.
- Against: a version 1 slab with an odd `max_series` has its data 4 bytes
  earlier, so it cannot be upgraded by changing the version field. It
  needs one of: the writer rewrites the file when it opens it; both
  layouts are supported for good, chosen by version; or it is refused.
  That is the only real cost. Nothing measurable is gained for an even
  `max_series`, which is every schema in the repository today (the demo
  VMM uses 30).

**C, round up.** A schema that asks for 31 series gets a slab with room
for 32. No format change. It costs a whole unused column (`slot_count * 8`
bytes, against 4 bytes for B), the header's `max_series` stops matching
the schema's, and existing odd slabs are still there and still need one of
B's three answers.

**D, refuse odd.** The same result as C with the work pushed onto every
user, and an error for something that is not their mistake.

**E, a bigger rearrangement.** Gets the same alignment as B by moving
more. No advantage over B.

### Decision

Pad the directory in version 2, and do not support version 1 slabs at
all. In the words of the decision: the lack of backwards compatibility
travels with this fix, to any version cut before it was added.

So there is one layout and one code path:

1. Version 2 pads the directory. Every slab is aligned.
2. Timestamps and values are stored through `AtomicU64` by the writer and
   loaded with relaxed atomic loads by a reader (findings 8 and 9).
3. A slab of any other version is refused on open, by the writer and by a
   reader, with an error that says the store has to be created again.
   There is no upgrade and no migration.

This is a breaking change to the on-disk format. The commit that carries
it has to be marked as one, so that the changelog says it.

### Left open

- Miri checks the access code over plain memory (finding 8). It does not
  run the code that maps files, and it cannot model a second process.
- The tests run on aarch64 in CI. The benchmarks were not run there.

<!--docz:recommendation:end-->

<!--docz:references:start-->
## References

- [INV-0001](0001-reading-a-rondo-store-from-a-second-process.md), findings
  3 and 6
- [docs/storage-format.md](../storage-format.md), "Format versions",
  "Write sequence" and "Alignment"
- [rondo/src/slab.rs](../../rondo/src/slab.rs): `SlabLayout::new`,
  `SlabRef`, `Slab::begin_write`
- [`std::ptr::read`, Safety](https://doc.rust-lang.org/std/ptr/fn.read.html#safety)
- [Rust Reference, "Behavior considered undefined"](https://doc.rust-lang.org/reference/behavior-considered-undefined.html)
- [`AtomicU64::from_ptr`, Safety](https://doc.rust-lang.org/std/sync/atomic/struct.AtomicU64.html#method.from_ptr)
- [`std::ptr::read_volatile`](https://doc.rust-lang.org/std/ptr/fn.read_volatile.html)
- [`std::sync::atomic`, "Atomic accesses to read-only memory"](https://doc.rust-lang.org/std/sync/atomic/index.html#atomic-accesses-to-read-only-memory)
- [Boehm, "Can seqlocks get along with programming language memory models?"](https://doi.org/10.1145/2247684.2247688)
- [Miri](https://github.com/rust-lang/miri)
- [`memmap2::Mmap`, Safety](https://docs.rs/memmap2/latest/memmap2/struct.Mmap.html#safety)

<!--docz:references:end-->
