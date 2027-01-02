//! Memory-mapped slab file format for Rondo time-series storage.
//!
//! A slab is one file holding one tier's ring buffer in columnar layout. The
//! process that owns the store maps it read-write ([`Slab`]); any other
//! process maps it read-only ([`SlabView`]).
//!
//! # File Format
//!
//! ```text
//! [0..64)        Header
//! [64..64+N)     Series directory (N = max_series * 4 bytes, padded to 8)
//! [64+N..)       Data region (columnar: timestamps then per-series f64 values)
//! ```
//!
//! `docs/storage-format.md` has the header fields and their offsets.
//!
//! # How the bytes are accessed
//!
//! The same bytes are mapped by a writer and by any number of readers, in
//! other processes or in the writer's own (a second mapping of the file in
//! another thread), and they change under the readers. Every access in this
//! module keeps the following contract.
//!
//! **Every access to a shared field is an atomic access of the field's own
//! width.** The fields are the header's `u32`s and `u64`s, the `u32`
//! directory entries, and the `u64` timestamps and values. Each is only ever
//! loaded or stored whole, at its own aligned address, as an `AtomicU32` or
//! an `AtomicU64`. Rust defines a data race as conflicting unsynchronized
//! accesses of which at least one is not atomic, and forbids atomic accesses
//! that partly overlap. With every access atomic and of one width per field,
//! neither can happen, whichever threads or mappings the accesses come
//! through. (Until this was so, a reader used volatile loads, which Rust
//! counts as non-atomic: a writer thread and a reader thread in one process
//! were then a data race.)
//!
//! **A reader's loads are `Relaxed`.** A reader maps the file read-only
//! (`PROT_READ`), so that it needs no write permission. Atomic operations on
//! read-only memory are undefined in general, with one documented exception
//! (`std::sync::atomic`, "Atomic accesses to read-only memory"): a `Relaxed`
//! load of at most 8 bytes, on the architectures listed there. Those are the
//! only operations a reader's loads (`load_u32`, `load_u64`) perform, and this module
//! refuses to compile for an architecture that is not on that list. Where a
//! reader needs an acquire load, it does what that section prescribes: a
//! relaxed load followed by an acquire [`fence`].
//!
//! **A reader's atomics are not made with `from_ptr`.** `AtomicU64::from_ptr`
//! requires memory valid for writes. The loads take `&AtomicU64` from a raw
//! pointer cast instead. A shared reference to an atomic needs memory that is
//! aligned and readable for its lifetime, which here is one load; it asserts
//! nothing about the value staying the same, and nothing about the memory
//! being writable.
//!
//! **A writer stores through atomics on a read-write mapping**, made with
//! `from_ptr`, which is valid there.
//!
//! **No other references into a mapping.** Nothing here makes a `&u64`,
//! `&[u8]` or `&SlabHeader` that points at mapped bytes. The mappings are
//! `memmap2::MmapRaw`, which hands out raw pointers only and cannot be
//! borrowed as a slice. That type decides who owns a mapping and how long it
//! lives; it has no part in synchronization, which is all of the above.
//!
//! ## Ordering
//!
//! The write sequence is a seqlock, in the form Boehm gives for the C++
//! memory model ("Can seqlocks get along with programming language memory
//! models?", 2012), which Rust's atomics follow:
//!
//! ```text
//! writer                                 reader
//! seq.store(odd, Relaxed)                s0 = seq.load(Relaxed)
//! fence(Release)                         fence(Acquire)
//! data.store(.., Relaxed) ...            data.load(Relaxed) ...
//! seq.store(even, Release)               fence(Acquire)
//!                                        s1 = seq.load(Relaxed)
//! ```
//!
//! If `s0 == s1` and it is even, every data load came between two complete
//! writes: a data store the reader could have seen comes after an odd store
//! that the reader's second load would then have seen too.
//!
//! ## Targets
//!
//! | Architecture | Status |
//! | ------------ | ------ |
//! | `x86_64`, `aarch64` | Supported. Tested in CI; the loads were checked in the optimized code to be single `mov`/`ldr` instructions that do not write |
//! | `loongarch64`, `mips64`, `mips64r6`, `powerpc64`, `riscv64`, `sparc64`, `s390x` | Compiles, on the strength of the same documented guarantee. Not tested |
//! | anything else | Compile error. There is no fallback |
//!
//! ## Other processes
//!
//! Rust's rules describe the threads of one program. Two processes are not
//! that, so nothing in the language reference covers a reader in one process
//! and a writer in another. What can be said is that both sides perform
//! exactly the accesses that would be defined if they were threads, and that
//! an aligned load racing an aligned store of the same width returns the old
//! or the new value on every supported architecture. The write sequence then
//! decides whether a loaded value is used.
//!
//! # What a reader's mapping needs from the file
//!
//! A slab file never changes size after it is created, and is never
//! truncated: [`Slab::create`] refuses a path that exists. A reader checks
//! the size once, on open. Truncating a slab file from outside rondo while it
//! is mapped ends the reading process with `SIGBUS`; nothing in a process can
//! prevent that.

// The architectures on which a Relaxed atomic load of 8 bytes is documented
// to work on read-only memory (std::sync::atomic, "Atomic accesses to
// read-only memory"). A reader's mapping is read-only, so there is no sound
// way to read a slab anywhere else.
#[cfg(not(all(
    target_has_atomic = "64",
    any(
        target_arch = "x86_64",
        target_arch = "aarch64",
        target_arch = "loongarch64",
        target_arch = "mips64",
        target_arch = "mips64r6",
        target_arch = "powerpc64",
        target_arch = "riscv64",
        target_arch = "sparc64",
        target_arch = "s390x",
    )
)))]
compile_error!(
    "rondo's slab format needs an architecture on which a relaxed 8-byte atomic load is \
     valid on read-only memory (see the module documentation of rondo::slab)"
);

use std::fs::{File, OpenOptions, TryLockError};
use std::marker::PhantomData;
use std::mem::ManuallyDrop;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering, compiler_fence, fence};

use memmap2::MmapRaw;

use crate::error::{Result, SlabIoError};
use crate::lease::WriterLease;

/// Magic bytes identifying a Rondo slab file.
const SLAB_MAGIC: [u8; 4] = *b"RNDO";

/// Current slab format version.
///
/// Version 2 added `write_seq` to the header and pads the series directory so
/// that the data region starts on an 8-byte boundary. Version 1 slabs are not
/// supported: a store made before version 2 has to be created again.
const SLAB_VERSION: u32 = 2;

/// Alignment of the data region, and of every timestamp and value in it.
const DATA_ALIGN: usize = 8;

/// How often a reader tries a slot again before it gives up on it.
const READ_RETRIES: u32 = 64;

/// Size of the slab header in bytes.
const HEADER_SIZE: usize = 64;

/// Size of each series directory entry in bytes (u32 column offset).
const SERIES_DIR_ENTRY_SIZE: usize = 4;

/// Size of timestamp column entries in bytes.
const TIMESTAMP_SIZE: usize = 8;

/// Size of value column entries in bytes.
const VALUE_SIZE: usize = 8;

/// Byte offsets of the header fields. These are the file format.
///
/// Fields are written once when the slab is created, except those marked
/// mutable, which the writer changes while readers load them.
mod field {
    /// `[u8; 4]`: the magic bytes.
    pub(super) const MAGIC: usize = 0;
    /// `u32`: the format version.
    pub(super) const VERSION: usize = 4;
    /// `u64`: stable hash of the schema the slab was made for.
    pub(super) const SCHEMA_HASH: usize = 8;
    /// `u32`: number of slots in the ring.
    pub(super) const SLOT_COUNT: usize = 16;
    /// `u32`: number of value columns.
    pub(super) const MAX_SERIES: usize = 20;
    /// `u64`: nanoseconds per slot.
    pub(super) const INTERVAL_NS: usize = 24;
    /// `u32`, mutable: the slot of the newest write.
    pub(super) const WRITE_CURSOR: usize = 32;
    /// `u32`, mutable: the number of registered series.
    pub(super) const SERIES_COUNT: usize = 36;
    /// `u64`, mutable: the write sequence, odd while a slot is being changed.
    pub(super) const WRITE_SEQ: usize = 40;
    /// `u32`, mutable: the slot the write in progress is changing. Means
    /// something only while the write sequence is odd.
    pub(super) const PENDING_SLOT: usize = 48;
    // Bytes 52..56 are reserved and zero.
    /// `u64`, mutable: the retention high-water mark, the largest timestamp
    /// ever committed. Stored after the write that raises it is published,
    /// so it may lag the newest row; it never runs ahead of a commit.
    pub(super) const HIGH_WATER: usize = 56;
}

/// Value of the pending slot field in a slab that has never been written.
const NO_PENDING_SLOT: u32 = u32::MAX;

/// Largest slab file this build creates or maps: 1 TiB.
///
/// A bound that no real schema comes near, so that a header or a schema
/// with absurd numbers is refused by arithmetic instead of by the operating
/// system, after it has been asked for the space.
pub const MAX_SLAB_BYTES: u64 = 1 << 40;

/// Loads a `u32` that a writer may be storing, from a mapping that may be
/// read-only.
///
/// # Safety
///
/// `base` must be the start of live memory that is readable for at least
/// `offset + 4` bytes, and `base + offset` must be 4-byte aligned. Every
/// other access to those four bytes, in any thread or process, must be an
/// atomic access to the same four bytes.
#[inline]
unsafe fn load_u32(base: *const u8, offset: usize) -> u32 {
    // SAFETY: The caller guarantees a readable, aligned u32 at the address,
    // which is all a shared reference to an atomic requires. The memory may
    // be mapped read-only, so the reference is not made with `from_ptr`, and
    // the only operation on it is a Relaxed load of 4 bytes, which is
    // documented not to write on every architecture this module compiles
    // for. The reference lives for this one load.
    unsafe { (*base.add(offset).cast::<AtomicU32>()).load(Ordering::Relaxed) }
}

/// Loads a `u64` that a writer may be storing, from a mapping that may be
/// read-only.
///
/// # Safety
///
/// `base` must be the start of live memory that is readable for at least
/// `offset + 8` bytes, and `base + offset` must be 8-byte aligned. Every
/// other access to those eight bytes, in any thread or process, must be an
/// atomic access to the same eight bytes.
#[inline]
unsafe fn load_u64(base: *const u8, offset: usize) -> u64 {
    // SAFETY: As in load_u32, for a Relaxed load of 8 bytes.
    unsafe { (*base.add(offset).cast::<AtomicU64>()).load(Ordering::Relaxed) }
}

/// The fixed shape of a slab, written once when it is created.
///
/// Read once from the header when a slab is opened and kept, so that nothing
/// afterwards depends on header bytes staying what they were.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Geometry {
    /// Stable hash of the schema the slab was made for.
    pub schema_hash: u64,
    /// Number of slots in the ring.
    pub slot_count: u32,
    /// Number of value columns.
    pub max_series: u32,
    /// Nanoseconds per slot.
    pub interval_ns: u64,
}

impl Geometry {
    /// Checks the shape and returns the size of the file it needs.
    ///
    /// Nothing is allocated or mapped: this is arithmetic, and it is checked
    /// arithmetic, so a shape whose size does not fit in a `u64` is an error
    /// like any other.
    ///
    /// # Errors
    ///
    /// Returns a description of the problem if a dimension or the interval
    /// is zero, if there are `u32::MAX` slots (that number marks "no slot"
    /// in the header), or if the file would be larger than
    /// [`MAX_SLAB_BYTES`].
    pub fn file_size(&self) -> std::result::Result<u64, String> {
        SlabLayout::new(self).map(|layout| layout.file_size as u64)
    }
}

/// Helper for computing slab layout sizes and offsets.
#[derive(Debug, Clone, Copy)]
struct SlabLayout {
    /// Total file size in bytes.
    file_size: usize,
    /// Offset to the series directory.
    series_dir_offset: usize,
    /// Offset to the timestamp column.
    timestamp_column_offset: usize,
    /// Offset to the first value column.
    value_columns_offset: usize,
    /// Size of each value column in bytes.
    value_column_size: usize,
}

impl SlabLayout {
    /// Computes the layout for a slab of the given shape, or says what is
    /// wrong with the shape. See [`Geometry::file_size`].
    fn new(geometry: &Geometry) -> std::result::Result<Self, String> {
        if geometry.slot_count == 0 {
            return Err("slot count is zero".to_string());
        }
        if geometry.slot_count == NO_PENDING_SLOT {
            return Err(format!("slot count {} is reserved", geometry.slot_count));
        }
        if geometry.max_series == 0 {
            return Err("series limit is zero".to_string());
        }
        if geometry.interval_ns == 0 {
            return Err("interval is zero".to_string());
        }

        // u64 throughout, so that the result does not depend on the size of
        // usize, and checked, so that it cannot wrap.
        let slot_count = u64::from(geometry.slot_count);
        let max_series = u64::from(geometry.max_series);
        let too_large = || {
            format!(
                "{} slots of {} series need more than the {MAX_SLAB_BYTES} bytes a slab may have",
                geometry.slot_count, geometry.max_series
            )
        };
        let bounded = |bytes: Option<u64>| bytes.filter(|&bytes| bytes <= MAX_SLAB_BYTES);

        // Series directory: max_series * 4 bytes per entry, then padding so
        // that every timestamp and value is 8-byte aligned whatever
        // max_series is. Atomic access to the data depends on it.
        let series_dir_offset = HEADER_SIZE as u64;
        let data_region_offset = bounded(
            max_series
                .checked_mul(SERIES_DIR_ENTRY_SIZE as u64)
                .and_then(|size| size.checked_add(series_dir_offset))
                .and_then(|end| end.checked_next_multiple_of(DATA_ALIGN as u64)),
        )
        .ok_or_else(too_large)?;

        // Data region: timestamp column + value columns
        let column_size =
            bounded(slot_count.checked_mul(VALUE_SIZE as u64)).ok_or_else(too_large)?;
        let value_columns_offset =
            bounded(data_region_offset.checked_add(column_size)).ok_or_else(too_large)?;
        let file_size = bounded(
            max_series
                .checked_mul(column_size)
                .and_then(|size| size.checked_add(value_columns_offset)),
        )
        .ok_or_else(too_large)?;

        // Everything is at most MAX_SLAB_BYTES, which fits a 64-bit usize.
        let to_usize = |bytes: u64| usize::try_from(bytes).map_err(|_| too_large());
        Ok(Self {
            file_size: to_usize(file_size)?,
            series_dir_offset: to_usize(series_dir_offset)?,
            timestamp_column_offset: to_usize(data_region_offset)?,
            value_columns_offset: to_usize(value_columns_offset)?,
            value_column_size: to_usize(column_size)?,
        })
    }

    /// Returns the byte offset for a specific value column.
    ///
    /// For a column below `max_series` this cannot overflow: the result is
    /// below `file_size`.
    fn value_column_offset(&self, series_column: u32) -> usize {
        self.value_columns_offset + (series_column as usize * self.value_column_size)
    }

    /// Returns the byte offset of a slot's timestamp.
    fn timestamp_offset(&self, slot_index: u32) -> usize {
        self.timestamp_column_offset + (slot_index as usize * TIMESTAMP_SIZE)
    }

    /// Returns the byte offset of one series' value in a slot.
    fn value_offset(&self, slot_index: u32, series_column: u32) -> usize {
        self.value_column_offset(series_column) + (slot_index as usize * VALUE_SIZE)
    }

    /// Returns the byte offset of a series directory entry.
    fn directory_offset(&self, series_id: u32) -> usize {
        self.series_dir_offset + (series_id as usize * SERIES_DIR_ENTRY_SIZE)
    }
}

/// Builds the error for a file that is not a usable slab.
fn corrupted(path: &str, reason: String) -> crate::error::RondoError {
    SlabIoError::CorruptedSlab {
        path: path.to_string(),
        reason,
    }
    .into()
}

/// Checks that a mapping holds a slab: a valid header, and exactly the size
/// its header implies. Returns its geometry and layout.
///
/// The header is read one field at a time. Another process may be writing
/// the mutable fields, so the header is never copied as a whole.
///
/// # Safety
///
/// `base` must be the start of live memory readable for `len` bytes and
/// aligned to at least 8 bytes, as a page-aligned mapping is.
unsafe fn check_mapping(base: *const u8, len: usize, path: &str) -> Result<(Geometry, SlabLayout)> {
    if len < HEADER_SIZE {
        return Err(corrupted(
            path,
            format!("file too small: {len} bytes, expected at least {HEADER_SIZE}"),
        ));
    }

    // SAFETY: The mapping is at least HEADER_SIZE bytes and page aligned, so
    // every header field is readable and aligned for its width.
    let (magic, version, geometry) = unsafe {
        (
            load_u32(base, field::MAGIC).to_ne_bytes(),
            load_u32(base, field::VERSION),
            Geometry {
                schema_hash: load_u64(base, field::SCHEMA_HASH),
                slot_count: load_u32(base, field::SLOT_COUNT),
                max_series: load_u32(base, field::MAX_SERIES),
                interval_ns: load_u64(base, field::INTERVAL_NS),
            },
        )
    };

    if magic != SLAB_MAGIC {
        return Err(corrupted(
            path,
            format!("invalid magic bytes: expected {SLAB_MAGIC:?}, found {magic:?}"),
        ));
    }
    if version != SLAB_VERSION {
        return Err(corrupted(
            path,
            format!(
                "unsupported slab format version {version} (this build reads version \
                 {SLAB_VERSION}); a store made by another version of rondo has to be created again"
            ),
        ));
    }

    let layout = SlabLayout::new(&geometry)
        .map_err(|reason| corrupted(path, format!("invalid header: {reason}")))?;
    if len != layout.file_size {
        return Err(corrupted(
            path,
            format!(
                "file size mismatch: {len} bytes, expected {}",
                layout.file_size
            ),
        ));
    }

    // The two header fields that index into the file. A value outside the
    // slab is never followed: see SlabRef::cursor and set_series_directory.
    // SAFETY: As above.
    let (cursor, series_count) = unsafe {
        (
            load_u32(base, field::WRITE_CURSOR),
            load_u32(base, field::SERIES_COUNT),
        )
    };
    if cursor >= geometry.slot_count {
        return Err(corrupted(
            path,
            format!(
                "write cursor {cursor} is outside the slab's {} slots",
                geometry.slot_count
            ),
        ));
    }
    if series_count > geometry.max_series {
        return Err(corrupted(
            path,
            format!(
                "series count {series_count} is more than the slab's {} columns",
                geometry.max_series
            ),
        ));
    }

    Ok((geometry, layout))
}

/// A slot as a reader found it.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum SlotRead {
    /// The slot's timestamp and one series' value, read consistently.
    Value(u64, f64),
    /// The writer kept changing slots for as long as the reader tried. The
    /// point is reported as missing instead of being guessed at.
    Contended,
}

/// A read-only view of a slab's bytes, borrowed from whatever maps them.
///
/// Everything that reads a slab goes through this, whether the mapping is the
/// writer's own ([`Slab::view`]) or a read-only one in another process
/// ([`SlabView::view`]). It only ever loads, with relaxed atomic loads, and
/// hands out no reference to mapped bytes. See the
/// [module documentation](self) for why.
#[derive(Debug, Clone, Copy)]
pub struct SlabRef<'a> {
    base: *const u8,
    geometry: Geometry,
    layout: SlabLayout,
    _mapping: PhantomData<&'a [u8]>,
}

// SAFETY: A SlabRef is a borrowed, load-only view. Its lifetime keeps the
// mapping alive. It never stores, so any number of threads may load through
// copies of it at once. Stores by this process's own writer need `&mut Slab`,
// which the borrow excludes; stores through another mapping, in this process
// or another, are atomic, as every load here is.
unsafe impl Send for SlabRef<'_> {}
// SAFETY: As for Send: every method takes `&self` and only loads.
unsafe impl Sync for SlabRef<'_> {}

impl SlabRef<'_> {
    /// Returns the slab's fixed shape.
    #[must_use]
    pub fn geometry(&self) -> Geometry {
        self.geometry
    }

    /// Returns the schema hash from the header.
    #[must_use]
    pub fn schema_hash(&self) -> u64 {
        self.geometry.schema_hash
    }

    /// Returns the number of time slots in the ring buffer.
    #[must_use]
    pub fn slot_count(&self) -> u32 {
        self.geometry.slot_count
    }

    /// Returns the maximum number of series columns.
    #[must_use]
    pub fn max_series(&self) -> u32 {
        self.geometry.max_series
    }

    /// Returns the sample interval in nanoseconds.
    #[must_use]
    pub fn interval_ns(&self) -> u64 {
        self.geometry.interval_ns
    }

    /// Returns the write cursor as the header holds it: the slot of the
    /// newest write.
    ///
    /// A slab's own writer only ever stores a valid slot here. The file is
    /// still outside this process's control, so nothing indexes with this
    /// value: see [`SlabRef::check_live`].
    #[must_use]
    pub fn write_cursor(&self) -> u32 {
        // SAFETY: The header is inside the mapping and the field is aligned.
        unsafe { load_u32(self.base, field::WRITE_CURSOR) }
    }

    /// The write cursor, for indexing: the header's value if it names a
    /// slot, and 0 if it does not.
    #[inline]
    #[must_use]
    pub fn cursor(&self) -> u32 {
        let cursor = self.write_cursor();
        if cursor < self.geometry.slot_count {
            cursor
        } else {
            0
        }
    }

    /// Returns the number of registered series, as the header holds it.
    #[must_use]
    pub fn series_count(&self) -> u32 {
        // SAFETY: The header is inside the mapping and the field is aligned.
        unsafe { load_u32(self.base, field::SERIES_COUNT) }
    }

    /// Checks the header fields that can change after a slab is opened.
    ///
    /// They were in range when the slab was opened, and a writer keeps them
    /// so. A reader checks again before a query, because the file belongs to
    /// another process.
    ///
    /// # Errors
    ///
    /// Returns [`SlabIoError::CorruptedSlab`] if the cursor does not name a
    /// slot or the series count is more than the slab has columns.
    pub fn check_live(&self, path: &str) -> Result<()> {
        let cursor = self.write_cursor();
        if cursor >= self.geometry.slot_count {
            return Err(corrupted(
                path,
                format!(
                    "write cursor {cursor} is outside the slab's {} slots",
                    self.geometry.slot_count
                ),
            ));
        }
        let series_count = self.series_count();
        if series_count > self.geometry.max_series {
            return Err(corrupted(
                path,
                format!(
                    "series count {series_count} is more than the slab's {} columns",
                    self.geometry.max_series
                ),
            ));
        }
        Ok(())
    }

    /// Returns the column the series directory gives a series, or `None` if
    /// the series ID is out of range or has no column.
    #[must_use]
    pub fn series_column(&self, series_id: u32) -> Option<u32> {
        if series_id >= self.geometry.max_series {
            return None;
        }
        let offset = self.layout.directory_offset(series_id);
        // SAFETY: series_id is below max_series, so the entry is inside the
        // series directory, which is inside the mapping and 4-byte aligned.
        let column = unsafe { load_u32(self.base, offset) };
        // An entry that names no column of this slab is not handed out,
        // whether it is the empty marker or anything else out of range.
        (column < self.geometry.max_series).then_some(column)
    }

    /// Loads the write sequence: odd while a write is in progress.
    #[inline]
    #[must_use]
    pub fn write_seq(&self) -> u64 {
        // SAFETY: The header is inside the mapping and the field is aligned.
        unsafe { load_u64(self.base, field::WRITE_SEQ) }
    }

    /// Loads the pending slot: the slot the write in progress is changing.
    /// It means something only while [`SlabRef::write_seq`] is odd.
    #[must_use]
    pub fn pending_slot(&self) -> u32 {
        // SAFETY: The header is inside the mapping and the field is aligned.
        unsafe { load_u32(self.base, field::PENDING_SLOT) }
    }

    /// Loads the retention high-water field: the largest timestamp that
    /// was ever committed, as far as the writer has recorded it. It can be
    /// behind the newest row by one commit; use
    /// [`SlabRef::retention_newest`] for what retention is decided by.
    #[must_use]
    pub fn high_water(&self) -> u64 {
        // SAFETY: The header is inside the mapping and the field is aligned.
        unsafe { load_u64(self.base, field::HIGH_WATER) }
    }

    /// Reads a slot's timestamp.
    ///
    /// # Panics
    ///
    /// Panics if `slot_index` is not below `slot_count`.
    #[inline]
    #[must_use]
    pub fn read_timestamp(&self, slot_index: u32) -> u64 {
        assert!(slot_index < self.geometry.slot_count);
        let offset = self.layout.timestamp_offset(slot_index);
        debug_assert!(offset.is_multiple_of(DATA_ALIGN));
        // SAFETY: The offset is an entry of the timestamp column for an
        // in-bounds slot, inside the mapping and 8-byte aligned.
        unsafe { load_u64(self.base, offset) }
    }

    /// Reads one series' value in a slot.
    ///
    /// # Panics
    ///
    /// Panics if `slot_index` is not below `slot_count` or `series_column`
    /// not below `max_series`. An address inside the file is not enough: a
    /// column past the last one would land in no column at all, and a slot
    /// past the last one in the next column.
    #[inline]
    #[must_use]
    pub fn read_value(&self, slot_index: u32, series_column: u32) -> f64 {
        assert!(slot_index < self.geometry.slot_count);
        assert!(series_column < self.geometry.max_series);
        let offset = self.layout.value_offset(slot_index, series_column);
        debug_assert!(offset.is_multiple_of(DATA_ALIGN));
        // SAFETY: The offset is an entry of a value column for in-bounds
        // indices, inside the mapping and 8-byte aligned.
        f64::from_bits(unsafe { load_u64(self.base, offset) })
    }

    /// Reads a slot's timestamp and one series' value so that the two belong
    /// to the same committed write, when another process may be writing.
    ///
    /// The write sequence is loaded before and after. The pair is returned
    /// only if both loads gave the same even number: then no write was in
    /// progress at either load and none completed in between, so the pair is
    /// what the last committed write left. Otherwise the read is tried again,
    /// 64 times in all, and then given up as
    /// [`SlotRead::Contended`].
    ///
    /// A sequence that stays odd is also `Contended`. It does not show that
    /// the writer is gone: a writer that was descheduled inside a batch looks
    /// the same, and the slot may hold part of that batch. Nothing
    /// uncommitted is ever returned.
    ///
    /// # Ordering
    ///
    /// The loads themselves carry no ordering. The fence after the first
    /// sequence load keeps the data loads from being moved before it, and the
    /// fence before the second keeps them from being moved after it. The
    /// writer's side is in [`Slab::begin_write`].
    ///
    /// # Panics
    ///
    /// Panics if `slot_index` is not below `slot_count` or `series_column`
    /// not below `max_series`.
    #[must_use]
    pub fn read_slot(&self, slot_index: u32, series_column: u32) -> SlotRead {
        for _ in 0..READ_RETRIES {
            let before = self.write_seq();
            fence(Ordering::Acquire);
            let timestamp = self.read_timestamp(slot_index);
            let value = self.read_value(slot_index, series_column);
            fence(Ordering::Acquire);
            let after = self.write_seq();

            if before == after && before & 1 == 0 {
                return SlotRead::Value(timestamp, value);
            }
            std::hint::spin_loop();
        }

        SlotRead::Contended
    }

    /// Whether the slab holds no retained row.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.newest_timestamp().is_none()
    }

    /// The timestamp that decides what is retained: the largest that was
    /// ever committed.
    ///
    /// That is the high-water field or the timestamp of the row at the
    /// cursor, whichever is later. The field is stored just after the commit
    /// that raises it, so right after a commit the row is ahead of it. The
    /// row can be behind it for good: a row that was committed and then lost
    /// to an interrupted write still decides what the ring keeps. Expiry is
    /// not undone by losing the row that caused it.
    ///
    /// 0 for a slab nothing was ever committed to.
    #[must_use]
    pub fn retention_newest(&self) -> u64 {
        self.high_water().max(self.read_timestamp(self.cursor()))
    }

    /// The slot a timestamp's row belongs in.
    #[inline]
    #[must_use]
    #[allow(clippy::cast_possible_truncation)]
    pub fn slot_of(&self, timestamp: u64) -> u32 {
        let interval = timestamp / self.geometry.interval_ns;
        // Below slot_count, which is a u32.
        (interval % u64::from(self.geometry.slot_count)) as u32
    }

    /// Whether a row with `timestamp` is still part of the ring, given the
    /// timestamp retention is decided by ([`SlabRef::retention_newest`]).
    ///
    /// The ring holds one lap: that timestamp's interval and the
    /// `slot_count - 1` intervals before it. A slot that has not been
    /// written since an earlier lap still holds that lap's row, and after a
    /// gap in time there can be many such slots. They are not retained: they
    /// are what the next write to the slot replaces. Nor is a slot that was
    /// never written (timestamp 0).
    #[inline]
    #[must_use]
    pub fn is_retained(&self, timestamp: u64, newest_timestamp: u64) -> bool {
        let interval = self.geometry.interval_ns;
        let newest = newest_timestamp / interval;
        let row = timestamp / interval;
        timestamp != 0 && row <= newest && newest - row < u64::from(self.geometry.slot_count)
    }

    /// Whether the retained rows wrap round the end of the slab: one of
    /// them sits in a slot after the newest one's.
    ///
    /// Looks at every slot after the cursor, not just the next: with gaps in
    /// time the next slot can be empty in a ring that has gone round.
    #[must_use]
    pub fn has_wrapped(&self) -> bool {
        if self.newest_timestamp().is_none() {
            return false;
        }
        let newest = self.retention_newest();
        (self.cursor() + 1..self.slot_count())
            .any(|slot_index| self.is_retained(self.read_timestamp(slot_index), newest))
    }

    /// The slot after `slot_index`, going round. `slot_index` must be below
    /// `slot_count`, which keeps the sum from overflowing: there are fewer
    /// than `u32::MAX` slots.
    #[inline]
    #[must_use]
    pub fn slot_after(&self, slot_index: u32) -> u32 {
        let next = slot_index + 1;
        if next >= self.geometry.slot_count {
            0
        } else {
            next
        }
    }

    /// The timestamp of the newest retained row, if there is one.
    ///
    /// The cursor names the row with the largest timestamp in the slab. If
    /// that one is not retained, none is.
    #[must_use]
    pub fn newest_timestamp(&self) -> Option<u64> {
        let timestamp = self.read_timestamp(self.cursor());
        self.is_retained(timestamp, self.retention_newest())
            .then_some(timestamp)
    }

    /// The timestamp of the oldest retained row, if there is one.
    ///
    /// Scans forward from the slot after the one the newest interval
    /// belongs in, which is oldest first for the rows of one lap, and skips
    /// slots that are empty or hold a row from an earlier lap. Nothing has
    /// to be remembered from an earlier look at the slab.
    #[must_use]
    pub fn oldest_timestamp(&self) -> Option<u64> {
        let newest = self.retention_newest();
        let mut slot_index = self.slot_of(newest);
        for _ in 0..self.slot_count() {
            slot_index = self.slot_after(slot_index);
            let timestamp = self.read_timestamp(slot_index);
            if self.is_retained(timestamp, newest) {
                return Some(timestamp);
            }
        }
        None
    }

    /// Reads one series' value in a slot as [`SlabRef::read_slot`] does, and
    /// between the same two loads of the sequence reads what retention is
    /// decided by ([`SlabRef::retention_newest`]), to tell whether the
    /// slot's row is still retained.
    ///
    /// A row that is not retained ([`SlabRef::is_retained`]) is returned as
    /// a slot that was never written: timestamp 0 and NaN.
    ///
    /// # Panics
    ///
    /// Panics if `slot_index` is not below `slot_count` or `series_column`
    /// not below `max_series`.
    #[must_use]
    pub fn read_retained_slot(&self, slot_index: u32, series_column: u32) -> SlotRead {
        for _ in 0..READ_RETRIES {
            let before = self.write_seq();
            fence(Ordering::Acquire);
            let timestamp = self.read_timestamp(slot_index);
            let value = self.read_value(slot_index, series_column);
            let newest = self.retention_newest();
            fence(Ordering::Acquire);
            let after = self.write_seq();

            if before == after && before & 1 == 0 {
                return if self.is_retained(timestamp, newest) {
                    SlotRead::Value(timestamp, value)
                } else {
                    SlotRead::Value(0, f64::NAN)
                };
            }
            std::hint::spin_loop();
        }

        SlotRead::Contended
    }
}

/// A slab mapped read-only, for a process that does not own the store.
///
/// The file is opened without write access and mapped `PROT_READ`, so a
/// reader needs only read permission and cannot change the store. The mapping
/// is shared: what the writer stores shows up here without the reader doing
/// anything.
#[derive(Debug)]
pub struct SlabView {
    mmap: MmapRaw,
    geometry: Geometry,
    layout: SlabLayout,
    path: String,
}

impl SlabView {
    /// Opens an existing slab file read-only.
    ///
    /// # Errors
    ///
    /// Returns an error if the file cannot be opened for reading, is not a
    /// slab, or has a size its header does not imply.
    pub fn open<P: AsRef<Path>>(path: P) -> Result<Self> {
        let path = path.as_ref();
        let path_str = path.to_string_lossy().to_string();

        let file =
            OpenOptions::new()
                .read(true)
                .open(path)
                .map_err(|e| SlabIoError::ReadFailed {
                    path: path_str.clone(),
                    offset: 0,
                    source: e,
                })?;

        // A writer may change the file while it is mapped. The mapping is
        // kept only to own the pages: `MmapRaw` gives out no slice, and every
        // load goes through `SlabRef`'s atomic loads.
        let mmap = memmap2::MmapOptions::new()
            .map_raw_read_only(&file)
            .map_err(|e| SlabIoError::ReadFailed {
                path: path_str.clone(),
                offset: 0,
                source: e,
            })?;

        // SAFETY: The pointer and length are those of the live mapping.
        let (geometry, layout) = unsafe { check_mapping(mmap.as_ptr(), mmap.len(), &path_str)? };

        Ok(Self {
            mmap,
            geometry,
            layout,
            path: path_str,
        })
    }

    /// Returns a view for reading the slab.
    #[must_use]
    pub fn view(&self) -> SlabRef<'_> {
        SlabRef {
            base: self.mmap.as_ptr(),
            geometry: self.geometry,
            layout: self.layout,
            _mapping: PhantomData,
        }
    }

    /// Returns the path to the slab file.
    #[must_use]
    pub fn path(&self) -> &str {
        &self.path
    }
}

/// Memory-mapped slab file for storing time-series data, mapped read-write
/// by the one process that owns the store.
///
/// A writable slab can only be had with the [`WriterLease`] of its directory,
/// and keeps the lease alive. Slot data can only be changed through
/// [`Slab::begin_write`], which is the publication protocol readers rely on.
///
/// Every method that changes the slab takes `&mut self`, and every method
/// that takes `&self` only loads, so the compiler's own `Send` and `Sync` for
/// the fields are right and no manual implementation is needed.
#[derive(Debug)]
pub struct Slab {
    /// The slab's bytes: the memory-mapped file.
    mmap: Backing,
    /// The slab's fixed shape, as read when it was opened or created.
    geometry: Geometry,
    /// Layout information for offset calculations.
    layout: SlabLayout,
    /// Path to the slab file (for error reporting).
    path: String,
    /// The write sequence, as last stored to the header. Kept here so that a
    /// write stores it without loading it first.
    write_seq: u64,
    /// The retention high-water mark, as last stored to the header or about
    /// to be: the largest timestamp this slab has ever had committed.
    high_water: u64,
    /// The slab file, open and exclusively locked for as long as this value
    /// lives. This is what makes it the file's only writable owner: see
    /// [`Slab::open`]. Dropped after the mapping, which is declared first.
    /// Every slab that is a file has one.
    _file: Option<File>,
    /// The lease of the store the slab belongs to. Dropped last.
    _lease: Option<Arc<WriterLease>>,
}

/// Where a writer's slab bytes are.
#[derive(Debug)]
enum Backing {
    /// A file mapped read-write. Every slab outside this crate's own tests.
    File(MmapRaw),
    /// Plain memory holding the same bytes a file would. For tests that run
    /// the access code under an interpreter that checks every load and
    /// store, which cannot map files. 8-byte elements give it the alignment
    /// a page-aligned mapping has, and atomic ones make it memory that may
    /// be changed through a shared borrow, as a mapping is.
    /// Held through an `Arc` and only ever borrowed shared: a unique borrow
    /// of the bytes would itself be a write in the eyes of the interpreter.
    #[cfg(test)]
    Memory(Arc<[AtomicU64]>),
}

impl Backing {
    #[inline]
    fn as_ptr(&self) -> *const u8 {
        match self {
            Self::File(mmap) => mmap.as_ptr(),
            #[cfg(test)]
            Self::Memory(words) => words.as_ptr().cast(),
        }
    }

    #[inline]
    fn as_mut_ptr(&mut self) -> *mut u8 {
        match self {
            Self::File(mmap) => mmap.as_mut_ptr(),
            #[cfg(test)]
            Self::Memory(words) => words.as_ptr().cast_mut().cast(),
        }
    }

    #[inline]
    fn len(&self) -> usize {
        match self {
            Self::File(mmap) => mmap.len(),
            #[cfg(test)]
            Self::Memory(words) => words.len() * 8,
        }
    }

    fn flush(&self) -> std::io::Result<()> {
        match self {
            Self::File(mmap) => mmap.flush(),
            #[cfg(test)]
            Self::Memory(_) => Ok(()),
        }
    }
}

/// A point at which recovery can be cut short, for tests that stand in for
/// a process ending in the middle of it. Returns `false` to stop.
type RecoveryGate<'a> = &'a mut dyn FnMut() -> bool;

impl Slab {
    /// Checks that `lease` covers `path`.
    /// Takes the exclusive lock that makes the caller the one writable owner
    /// of a slab file. The lock lasts as long as `file` stays open.
    fn lock_file(file: &File, path: &str) -> Result<()> {
        match file.try_lock() {
            Ok(()) => Ok(()),
            Err(TryLockError::WouldBlock) => Err(SlabIoError::AlreadyOpenForWriting {
                path: path.to_string(),
            }
            .into()),
            Err(TryLockError::Error(source)) => Err(SlabIoError::ReadFailed {
                path: path.to_string(),
                offset: 0,
                source,
            }
            .into()),
        }
    }

    fn check_lease(path: &Path, lease: &WriterLease) -> Result<()> {
        if lease.covers(path) {
            Ok(())
        } else {
            Err(SlabIoError::NotCoveredByLease {
                path: path.display().to_string(),
                lease_dir: lease.dir().display().to_string(),
            }
            .into())
        }
    }

    /// Creates a new slab file with the specified parameters.
    ///
    /// The file must not exist. An existing slab is never truncated or
    /// overwritten, because another process may have it mapped.
    ///
    /// # Errors
    ///
    /// Returns an error if `lease` does not cover `path`, if the shape is
    /// refused (see [`Geometry::file_size`]), if the path exists, or if the
    /// file cannot be created, sized or mapped. A refused shape creates no
    /// file.
    pub fn create<P: AsRef<Path>>(
        path: P,
        lease: &Arc<WriterLease>,
        schema_hash: u64,
        slot_count: u32,
        max_series: u32,
        interval_ns: u64,
    ) -> Result<Self> {
        let path = path.as_ref();
        Self::check_lease(path, lease)?;
        let path_str = path.to_string_lossy().to_string();
        let write_failed = |source| SlabIoError::WriteFailed {
            path: path_str.clone(),
            offset: 0,
            source,
        };

        let geometry = Geometry {
            schema_hash,
            slot_count,
            max_series,
            interval_ns,
        };
        let layout = SlabLayout::new(&geometry).map_err(|reason| SlabIoError::InvalidGeometry {
            path: path_str.clone(),
            reason,
        })?;

        let file = OpenOptions::new()
            .create_new(true)
            .read(true)
            .write(true)
            .open(path)
            .map_err(write_failed)?;
        // Nobody else can have opened it for writing yet and kept it: it has
        // no magic bytes, so it is not a slab to them.
        Self::lock_file(&file, &path_str)?;
        file.set_len(layout.file_size as u64)
            .map_err(write_failed)?;

        // The file was just created by this call with the size the layout
        // needs. Nothing else can have a valid view of it yet: its magic
        // bytes are still zero.
        let mmap = MmapRaw::map_raw(&file).map_err(write_failed)?;

        let mut slab = Self {
            mmap: Backing::File(mmap),
            geometry,
            layout,
            path: path_str,
            write_seq: 0,
            high_water: 0,
            _file: Some(file),
            _lease: Some(Arc::clone(lease)),
        };
        slab.initialize();
        Ok(slab)
    }

    /// Fills in a new, zeroed slab file. The magic bytes go in last, so that a
    /// file which is only partly initialized is not taken for a slab.
    fn initialize(&mut self) {
        let geometry = self.geometry;
        self.store_header_u64(field::SCHEMA_HASH, geometry.schema_hash, Ordering::Relaxed);
        self.store_header_u32(field::SLOT_COUNT, geometry.slot_count, Ordering::Relaxed);
        self.store_header_u32(field::MAX_SERIES, geometry.max_series, Ordering::Relaxed);
        self.store_header_u64(field::INTERVAL_NS, geometry.interval_ns, Ordering::Relaxed);
        self.store_header_u32(field::PENDING_SLOT, NO_PENDING_SLOT, Ordering::Relaxed);
        // The cursor, series count and write sequence start at zero, which a
        // new file already holds.

        for series_id in 0..geometry.max_series {
            self.set_series_column(series_id, u32::MAX);
        }

        // Timestamps start at zero, which a new file already holds. Values
        // start as NaN.
        for series_column in 0..geometry.max_series {
            for slot_index in 0..geometry.slot_count {
                // SAFETY: Both indices are below the slab's own limits.
                unsafe { self.store_value(slot_index, series_column, f64::NAN) };
            }
        }

        self.store_header_u32(field::VERSION, SLAB_VERSION, Ordering::Relaxed);
        self.store_header_u32(
            field::MAGIC,
            u32::from_ne_bytes(SLAB_MAGIC),
            Ordering::Release,
        );
    }

    /// Opens an existing slab file for writing.
    ///
    /// If the last writer stopped inside a write, the write is undone first:
    /// see [Recovery](#recovery).
    ///
    /// # Recovery
    ///
    /// An odd write sequence means a writer stopped between
    /// [`Slab::begin_write`] and [`SlotWriter::commit`]. The slot it was
    /// changing may hold part of a write. With the lease held, no writer is
    /// alive, so the slot cannot change any more.
    ///
    /// The slot is taken from the header's pending slot field, which a writer
    /// stores before it makes the sequence odd and leaves alone until the
    /// sequence is even again. It is never inferred from the cursor: a write
    /// goes to the slot its timestamp names, which after a gap in time is
    /// not next to the cursor.
    ///
    /// Recovery then, in this order:
    ///
    /// 1. sets every value of that slot to NaN and its timestamp to 0, so
    ///    the slot reads as never written;
    /// 2. sets the cursor to the slot with the newest timestamp left, or to
    ///    0 if none is left;
    /// 3. makes the sequence even.
    ///
    /// The pending slot and the odd sequence are untouched until step 3, and
    /// steps 1 and 2 give the same result however often they are run. A
    /// recovery that is itself interrupted is therefore simply run again by
    /// the next writer to open the slab.
    ///
    /// # Order of stores
    ///
    /// Recovery trusts two things about what a dead writer left: that an
    /// odd sequence comes with the pending slot of that same write, and that
    /// an even sequence comes with every store of the last write. Both are
    /// about the order in which one thread's stores reach memory.
    ///
    /// A process is stopped between two instructions, never inside one, and
    /// every store it executed before that point is in the shared pages:
    /// they are the kernel's page cache, not the process's, and a store
    /// buffer is drained in order whatever happens to the thread. So the
    /// bytes a dead writer leaves are those of a prefix of its stores, in
    /// the order the machine code has them.
    ///
    /// The machine code has them in source order at the two points that
    /// matter. [`Slab::begin_write`] stores the pending slot, then a
    /// `compiler_fence`, then the odd sequence. Publishing, by a commit, an
    /// abandoned write or a recovery, puts a `compiler_fence` before the
    /// even sequence. Without the fences a compiler could swap relaxed
    /// stores to different fields; the release fence that follows the odd
    /// store orders it for readers, not against the store before it.
    ///
    /// So at whatever instruction a writer stops:
    ///
    /// | Sequence | Pending slot | Slot |
    /// | -------- | ------------ | ---- |
    /// | even | this write's or the last one's; not read | as the last complete write left it |
    /// | odd | this write's | anything from untouched to fully stored |
    ///
    /// and the same holds for a recovery that stops, which changes only
    /// that slot and the cursor before it makes the sequence even.
    ///
    /// # What had expired stays expired
    ///
    /// A ring keeps one lap behind the latest interval ever committed.
    /// Recovery can empty the row of that interval, and the largest
    /// timestamp left is then an older one. Retention is not taken from
    /// that: the header's high-water mark holds the largest timestamp that
    /// was ever committed, and recovery does not touch it.
    ///
    /// The mark is stored after the commit that raises it is published,
    /// never inside a write, and on every open it is raised to the newest
    /// row if it is behind it. So a write that stopped before it was
    /// published has not moved the mark and has let nothing expire; a row
    /// that was published and whose mark was not yet stored is still there
    /// to take it from; and while a write is open the mark is at least
    /// every timestamp committed before that write began. A slab with a
    /// write open and a later timestamp in some other slot was not left by
    /// this protocol, and is refused with
    /// [`SlabIoError::RecoveryRequired`] before anything is stored.
    ///
    /// What is lost is the whole interrupted row: the write that was in
    /// progress, and any values already committed to the same slot for the
    /// same interval. Nothing in the file says which of the slot's values
    /// are which.
    ///
    /// This covers a process that stops. It is not a claim about power loss:
    /// nothing here orders writes to disk.
    ///
    /// # One writable owner
    ///
    /// The file is locked exclusively (`flock`) before anything in it is
    /// read, and stays locked for as long as the `Slab` lives. A second
    /// `open` of the same file is refused with
    /// [`SlabIoError::AlreadyOpenForWriting`], whichever lease it is given,
    /// whichever name it reaches the file by (a hard link, a symbolic link),
    /// and whether it comes from this process or another. It is refused
    /// before it can look at the write sequence, so it cannot mistake a live
    /// writer's open write for an interrupted one.
    ///
    /// The lease says which store the caller is the writer of. The file lock
    /// is what excludes: two leases on nested directories are different lock
    /// files and both cover a slab below them, and one lease can be passed
    /// to `open` any number of times.
    ///
    /// [`SlabView`] takes no lock and is never refused.
    ///
    /// # Errors
    ///
    /// Returns an error if `lease` does not cover `path`, if the file is
    /// already open for writing, or if the file cannot be opened read-write,
    /// is not a slab, or has a size its header does not imply. Returns [`SlabIoError::RecoveryRequired`] if the
    /// sequence is odd and the pending slot field does not name a slot of
    /// this slab; the file is then left exactly as it was.
    pub fn open<P: AsRef<Path>>(path: P, lease: &Arc<WriterLease>) -> Result<Self> {
        let mut slab = Self::open_unrecovered(path.as_ref(), lease)?;
        slab.recover(&mut || true)?;
        Ok(slab)
    }

    /// Opens like [`Slab::open`], asking `gate` before each store of a
    /// recovery, and stopping the recovery where it answers `false`.
    ///
    /// For tests that end a process part of the way through a recovery: the
    /// gate is where such a test reports how far it got and waits to be
    /// killed. Only built with the `recovery-test-hook` feature, which no
    /// ordinary build enables.
    ///
    /// # Errors
    ///
    /// As [`Slab::open`]. A recovery that the gate stops returns
    /// [`SlabIoError::RecoveryRequired`] and no slab: the file is left with
    /// its sequence odd and its pending slot as it was.
    #[cfg(feature = "recovery-test-hook")]
    #[doc(hidden)]
    pub fn open_with_recovery_gate<P: AsRef<Path>>(
        path: P,
        lease: &Arc<WriterLease>,
        gate: &mut dyn FnMut() -> bool,
    ) -> Result<Self> {
        let mut slab = Self::open_unrecovered(path.as_ref(), lease)?;
        slab.recover(gate)?;
        Ok(slab)
    }

    /// Maps an existing slab for writing, without looking at its sequence.
    fn open_unrecovered(path: &Path, lease: &Arc<WriterLease>) -> Result<Self> {
        Self::check_lease(path, lease)?;
        let path_str = path.to_string_lossy().to_string();
        let read_failed = |source| SlabIoError::ReadFailed {
            path: path_str.clone(),
            offset: 0,
            source,
        };

        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .open(path)
            .map_err(read_failed)?;

        // Before a byte of it is read: a second writable owner must not get
        // as far as seeing an odd sequence, which it would take for a dead
        // writer's and undo.
        Self::lock_file(&file, &path_str)?;

        // Readers may have the file mapped; nothing here takes a reference
        // to the mapped bytes.
        let mmap = MmapRaw::map_raw(&file).map_err(read_failed)?;

        // SAFETY: The pointer and length are those of the live mapping.
        let (geometry, layout) = unsafe { check_mapping(mmap.as_ptr(), mmap.len(), &path_str)? };

        let write_seq = {
            // SAFETY: check_mapping found the header inside the mapping.
            unsafe { load_u64(mmap.as_ptr(), field::WRITE_SEQ) }
        };

        Ok(Self {
            mmap: Backing::File(mmap),
            geometry,
            layout,
            path: path_str,
            write_seq,
            high_water: 0,
            _file: Some(file),
            _lease: Some(Arc::clone(lease)),
        })
    }

    /// Undoes an interrupted write, if there is one. See [`Slab::open`].
    ///
    /// `gate` is asked before every store. Production passes one that always
    /// says yes; a test passes one that says no at some point, which leaves
    /// the bytes as a process ending there would, and is an error.
    fn recover(&mut self, gate: RecoveryGate<'_>) -> Result<()> {
        self.high_water = self.view().high_water();
        if self.write_seq & 1 == 0 {
            self.settle_high_water();
            return Ok(());
        }

        let pending = self.view().pending_slot();
        if pending >= self.geometry.slot_count {
            return Err(SlabIoError::RecoveryRequired {
                path: self.path.clone(),
                reason: format!(
                    "a write was in progress (sequence {}), but the pending slot field holds                      {pending}, which is not one of the slab's {} slots",
                    self.write_seq, self.geometry.slot_count
                ),
            }
            .into());
        }

        // The high-water mark is what keeps expired rows expired once the
        // pending row is emptied, so it has to be one this writer's
        // protocol could have left: at least every timestamp that was
        // committed before the interrupted write began, which is every
        // timestamp outside the pending slot. A field that is behind one of
        // them was not written by that protocol, and there is then no
        // telling what had expired. Checked before anything is stored.
        let view = self.view();
        let ahead = (0..self.geometry.slot_count)
            .filter(|&slot_index| slot_index != pending)
            .map(|slot_index| (view.read_timestamp(slot_index), slot_index))
            .filter(|&(timestamp, _)| timestamp > self.high_water)
            .max();
        if let Some((timestamp, slot_index)) = ahead {
            return Err(SlabIoError::RecoveryRequired {
                path: self.path.clone(),
                reason: format!(
                    "a write to slot {pending} was in progress, and slot {slot_index} holds \
                     timestamp {timestamp}, which is later than the retention high-water mark \
                     {}; what the slab had let expire cannot be established",
                    self.high_water
                ),
            }
            .into());
        }

        if self.invalidate_slot(pending, gate) && self.rebuild_cursor(gate) && gate() {
            self.publish();
            // Nothing to raise: every row left is at or below the mark.
            self.settle_high_water();
            return Ok(());
        }
        // Only a test's gate gets here. The slab is not usable: its sequence
        // is odd. Saying so keeps every caller from handing it out.
        Err(SlabIoError::RecoveryRequired {
            path: self.path.clone(),
            reason: format!("the recovery of slot {pending} was interrupted"),
        }
        .into())
    }

    /// Makes a slot read as never written: every value NaN, timestamp 0.
    /// Returns `false` if the gate stopped it.
    fn invalidate_slot(&mut self, slot_index: u32, gate: RecoveryGate<'_>) -> bool {
        assert!(slot_index < self.geometry.slot_count);
        for series_column in 0..self.geometry.max_series {
            if !gate() {
                return false;
            }
            // SAFETY: The slot was checked above and the column is below
            // max_series.
            unsafe { self.store_value(slot_index, series_column, f64::NAN) };
        }
        if !gate() {
            return false;
        }
        // SAFETY: The slot was checked above.
        unsafe { self.store_timestamp(slot_index, 0) };
        true
    }

    /// Points the cursor at the slot with the newest timestamp, or at slot 0
    /// if no slot holds data. Returns `false` if the gate stopped it.
    fn rebuild_cursor(&mut self, gate: RecoveryGate<'_>) -> bool {
        let view = self.view();
        let newest = (0..self.geometry.slot_count)
            .map(|slot_index| (view.read_timestamp(slot_index), slot_index))
            .filter(|&(timestamp, _)| timestamp != 0)
            .max()
            .map_or(0, |(_, slot_index)| slot_index);
        if !gate() {
            return false;
        }
        self.store_header_u32(field::WRITE_CURSOR, newest, Ordering::Relaxed);
        true
    }

    /// The `u32` at `offset`, as an atomic to store through.
    ///
    /// # Safety
    ///
    /// `offset` must be the offset of a `u32` header field or of a series
    /// directory entry of this slab: 4-byte aligned and inside the mapping.
    #[inline]
    unsafe fn cell_u32(&mut self, offset: usize) -> &AtomicU32 {
        debug_assert!(offset.is_multiple_of(4) && offset + 4 <= self.mmap.len());
        // SAFETY: The caller puts the whole u32 inside the mapping, and the
        // page-aligned base makes it 4-byte aligned. The mapping is
        // read-write, so it is valid for the reads and writes `from_ptr`
        // requires, for as long as `self` is borrowed.
        unsafe { AtomicU32::from_ptr(self.mmap.as_mut_ptr().add(offset).cast()) }
    }

    /// The `u64` at `offset`, as an atomic to store through.
    ///
    /// # Safety
    ///
    /// `offset` must be the offset of a `u64` header field, a timestamp or a
    /// value of this slab: 8-byte aligned and inside the mapping.
    #[inline]
    unsafe fn cell_u64(&mut self, offset: usize) -> &AtomicU64 {
        debug_assert!(offset.is_multiple_of(8) && offset + 8 <= self.mmap.len());
        // SAFETY: As in cell_u32, for an 8-byte aligned u64.
        unsafe { AtomicU64::from_ptr(self.mmap.as_mut_ptr().add(offset).cast()) }
    }

    /// Stores a `u32` header field.
    #[inline]
    fn store_header_u32(&mut self, offset: usize, value: u32, ordering: Ordering) {
        const { assert!(HEADER_SIZE == 64) };
        assert!(offset.is_multiple_of(4) && offset + 4 <= HEADER_SIZE);
        // SAFETY: The assertion puts the field inside the header, which every
        // mapped slab has: check_mapping and create both guarantee it.
        unsafe { self.cell_u32(offset) }.store(value, ordering);
    }

    /// Stores a `u64` header field.
    #[inline]
    fn store_header_u64(&mut self, offset: usize, value: u64, ordering: Ordering) {
        assert!(offset.is_multiple_of(8) && offset + 8 <= HEADER_SIZE);
        // SAFETY: As in store_header_u32.
        unsafe { self.cell_u64(offset) }.store(value, ordering);
    }

    /// Starts a change to one slot. Nothing of it is visible to a reader in
    /// another process until [`SlotWriter::commit`].
    ///
    /// This is the only way to change a slot's timestamp or values, or the
    /// cursor. Check everything that can be refused (values, columns, the
    /// timestamp) before calling it: once it returns, the slot is marked as
    /// being written.
    ///
    /// # Protocol
    ///
    /// In this order:
    ///
    /// 1. `pending_slot` is stored: the slot about to change.
    /// 2. `write_seq` is stored, odd. A fence follows, so that no store to
    ///    the slot can become visible before it.
    /// 3. The [`SlotWriter`] stores timestamp, values and cursor.
    /// 4. [`SlotWriter::commit`] stores `write_seq`, even, with release
    ///    ordering: everything in step 3 is visible before it.
    ///
    /// A reader that loads the same even sequence before and after reading
    /// the slot therefore read it entirely before step 2 or entirely after
    /// step 4 ([`SlabRef::read_slot`]).
    ///
    /// For a process that stops, the stores it had executed stay in the
    /// shared pages. Step 1 comes before step 2 in the program, so whenever
    /// the sequence is found odd, the pending slot is the slot of that
    /// write. Nothing stores to the pending slot while the sequence is odd.
    ///
    /// # Errors
    ///
    /// Returns [`SlabIoError::InvalidSlot`] if `slot_index` is not below the
    /// slot count, and [`SlabIoError::RecoveryRequired`] if an earlier write
    /// was started and never committed or dropped. Nothing is changed in
    /// either case: the pending slot and the sequence are as they were.
    #[inline]
    pub fn begin_write(&mut self, slot_index: u32) -> Result<SlotWriter<'_>> {
        if slot_index >= self.geometry.slot_count {
            return Err(SlabIoError::InvalidSlot {
                slot: slot_index,
                slot_count: self.geometry.slot_count,
            }
            .into());
        }
        // A SlotWriter makes the sequence even again when it is committed or
        // dropped. Safe code can keep it from being dropped (`mem::forget`),
        // and then a write is still open: starting another would make the
        // sequence even with the first one's row half stored, and would
        // overwrite the record of which slot that is. Refused before
        // anything is stored.
        if self.write_seq & 1 != 0 {
            return Err(SlabIoError::RecoveryRequired {
                path: self.path.clone(),
                reason: format!(
                    "a write to slot {} was started and never finished; the slab has to be \
                     opened again",
                    self.view().pending_slot()
                ),
            }
            .into());
        }

        self.store_header_u32(field::PENDING_SLOT, slot_index, Ordering::Relaxed);
        // The pending slot has to be in memory before the odd sequence is:
        // see "Order of stores" on `Slab::open`. Both are relaxed stores to
        // different fields, which a compiler may otherwise swap.
        compiler_fence(Ordering::SeqCst);
        self.write_seq = self.write_seq.wrapping_add(1);
        self.store_header_u64(field::WRITE_SEQ, self.write_seq, Ordering::Relaxed);
        fence(Ordering::Release);

        Ok(SlotWriter {
            slab: self,
            slot_index,
            timestamp: 0,
        })
    }

    /// Makes the write sequence even: everything stored since it went odd
    /// becomes what readers see.
    #[inline]
    /// Raises the high-water mark to the newest row's timestamp, if it is
    /// behind it.
    ///
    /// A commit stores the mark after it publishes, so a writer that
    /// stopped between the two left a committed row ahead of the mark. The
    /// sequence is even then and the row is there to read, so nothing is
    /// lost: this stores what that writer was about to. It runs on every
    /// open, before any write can begin, which is what lets recovery rely
    /// on the mark covering every committed row.
    fn settle_high_water(&mut self) {
        let view = self.view();
        let newest = view.read_timestamp(view.cursor());
        self.raise_high_water(newest);
    }

    /// Stores `timestamp` as the high-water mark if it is later than the
    /// mark. Only ever called for a timestamp whose row has been published.
    ///
    /// Readers take the later of the mark and the newest row
    /// ([`SlabRef::retention_newest`]), and the row is already published, so
    /// this store changes nothing a reader computes. It is not part of a
    /// write and needs no sequence.
    #[inline]
    fn raise_high_water(&mut self, timestamp: u64) {
        if timestamp > self.high_water {
            self.high_water = timestamp;
            self.store_header_u64(field::HIGH_WATER, timestamp, Ordering::Relaxed);
        }
    }

    fn publish(&mut self) {
        debug_assert!(self.write_seq & 1 == 1);
        // Every store of the change is in memory before the even sequence
        // is: see "Order of stores" on `Slab::open`.
        compiler_fence(Ordering::SeqCst);
        self.write_seq = self.write_seq.wrapping_add(1);
        self.store_header_u64(field::WRITE_SEQ, self.write_seq, Ordering::Release);
    }

    /// Returns a view for reading the slab.
    #[must_use]
    pub fn view(&self) -> SlabRef<'_> {
        SlabRef {
            base: self.mmap.as_ptr(),
            geometry: self.geometry,
            layout: self.layout,
            _mapping: PhantomData,
        }
    }

    /// Returns the slab's fixed shape.
    #[must_use]
    pub fn geometry(&self) -> Geometry {
        self.geometry
    }

    /// Returns the schema hash from the header.
    pub fn schema_hash(&self) -> u64 {
        self.geometry.schema_hash
    }

    /// Returns the number of time slots in the ring buffer.
    pub fn slot_count(&self) -> u32 {
        self.geometry.slot_count
    }

    /// Returns the maximum number of series columns.
    pub fn max_series(&self) -> u32 {
        self.geometry.max_series
    }

    /// Returns the sample interval in nanoseconds.
    pub fn interval_ns(&self) -> u64 {
        self.geometry.interval_ns
    }

    /// Returns the current write cursor position.
    pub fn write_cursor(&self) -> u32 {
        self.view().write_cursor()
    }

    /// Returns the number of registered series.
    pub fn series_count(&self) -> u32 {
        self.view().series_count()
    }

    /// Stores a slot's timestamp. Only inside a write.
    ///
    /// # Safety
    ///
    /// `slot_index` must be below `slot_count`.
    #[inline]
    unsafe fn store_timestamp(&mut self, slot_index: u32, timestamp: u64) {
        debug_assert!(slot_index < self.geometry.slot_count);
        let offset = self.layout.timestamp_offset(slot_index);
        // SAFETY: For an in-bounds slot the offset is an entry of the
        // timestamp column, which the layout puts inside the mapping on an
        // 8-byte boundary.
        unsafe { self.cell_u64(offset) }.store(timestamp, Ordering::Relaxed);
    }

    /// Stores one series' value in a slot. Only inside a write.
    ///
    /// # Safety
    ///
    /// `slot_index` must be below `slot_count` and `series_column` below
    /// `max_series`.
    #[inline]
    unsafe fn store_value(&mut self, slot_index: u32, series_column: u32, value: f64) {
        debug_assert!(slot_index < self.geometry.slot_count);
        debug_assert!(series_column < self.geometry.max_series);
        let offset = self.layout.value_offset(slot_index, series_column);
        // SAFETY: For in-bounds indices the offset is an entry of a value
        // column, which the layout puts inside the mapping on an 8-byte
        // boundary.
        unsafe { self.cell_u64(offset) }.store(value.to_bits(), Ordering::Relaxed);
    }

    /// Reads a timestamp from the specified slot: 0 if it was never written.
    ///
    /// `slot_index` must be below `slot_count`.
    pub fn read_timestamp(&self, slot_index: u32) -> u64 {
        self.view().read_timestamp(slot_index)
    }

    /// Reads a value from the specified slot and series column: NaN if it
    /// was never written.
    ///
    /// Both indices must be in bounds.
    pub fn read_value(&self, slot_index: u32, series_column: u32) -> f64 {
        self.view().read_value(slot_index, series_column)
    }

    /// Gets the column for a series from the series directory.
    ///
    /// Returns `None` if the series ID is out of range or has no column.
    pub fn get_series_column(&self, series_id: u32) -> Option<u32> {
        self.view().series_column(series_id)
    }

    /// Stores one series directory entry.
    fn set_series_column(&mut self, series_id: u32, column: u32) {
        assert!(series_id < self.geometry.max_series);
        let offset = self.layout.directory_offset(series_id);
        // SAFETY: series_id is below max_series, so the entry is inside the
        // series directory, which is inside the mapping and 4-byte aligned.
        unsafe { self.cell_u32(offset) }.store(column, Ordering::Relaxed);
    }

    /// Sets the slab's registered series: `columns[id]` is the column of
    /// series `id`.
    ///
    /// This is the only way to change the series directory and the series
    /// count. The count decides how many columns a reused slot is cleared
    /// for, so a wrong one either leaves stale values or reaches outside
    /// the slab; it is therefore only ever stored together with a directory
    /// that was checked against this slab.
    ///
    /// Columns must be handed out densely: `columns` has to be a permutation
    /// of `0..columns.len()`. That is what makes "the first `count` columns"
    /// the registered ones.
    ///
    /// The entries are stored first and the count last, and the call can be
    /// repeated with the same result. A process that stops in the middle
    /// leaves the old count with some newer entries, which the next call
    /// puts right.
    ///
    /// # Errors
    ///
    /// Returns [`SlabIoError::InvalidSeriesDirectory`] if there are more
    /// columns than the slab has, or if they are not a permutation of
    /// `0..columns.len()`. Nothing is changed then.
    pub fn set_series_directory(&mut self, columns: &[u32]) -> Result<()> {
        let invalid = |reason: String| SlabIoError::InvalidSeriesDirectory {
            path: self.path.clone(),
            reason,
        };

        let max_series = self.geometry.max_series;
        let count = u32::try_from(columns.len())
            .ok()
            .filter(|&count| count <= max_series)
            .ok_or_else(|| {
                invalid(format!(
                    "{} series, but the slab has room for {max_series}",
                    columns.len()
                ))
            })?;

        let mut seen = vec![false; columns.len()];
        for (series_id, &column) in columns.iter().enumerate() {
            match seen.get_mut(column as usize) {
                Some(taken) if !*taken => *taken = true,
                Some(_) => {
                    return Err(invalid(format!(
                        "column {column} is given to more than one series"
                    ))
                    .into());
                }
                None => {
                    return Err(invalid(format!(
                        "series {series_id} has column {column}, but {count} series take                          columns 0 to {}",
                        count.saturating_sub(1)
                    ))
                    .into());
                }
            }
        }

        for (series_id, &column) in (0..count).zip(columns) {
            self.set_series_column(series_id, column);
        }
        for series_id in count..max_series {
            self.set_series_column(series_id, u32::MAX);
        }
        self.store_header_u32(field::SERIES_COUNT, count, Ordering::Relaxed);
        Ok(())
    }

    /// Syncs the memory-mapped data to disk.
    ///
    /// # Errors
    ///
    /// Returns [`SlabIoError::SyncFailed`] if the sync operation fails.
    pub fn sync(&self) -> Result<()> {
        self.mmap.flush().map_err(|e| {
            SlabIoError::SyncFailed {
                path: self.path.clone(),
                source: e,
            }
            .into()
        })
    }

    /// Returns the path to the slab file.
    pub fn path(&self) -> &str {
        &self.path
    }
}

/// Unpublished stores, for tests of the layout that predate the write
/// protocol. Bounds are checked here.
#[cfg(test)]
impl Slab {
    /// Makes a slab in plain memory: the bytes [`Slab::create`] would put in
    /// a file, by the same code.
    pub(crate) fn memory_create(geometry: Geometry) -> Result<Self> {
        let path = "(memory)".to_string();
        let layout = SlabLayout::new(&geometry).map_err(|reason| SlabIoError::InvalidGeometry {
            path: path.clone(),
            reason,
        })?;
        assert!(layout.file_size.is_multiple_of(8));
        let mut slab = Self {
            mmap: Backing::Memory(
                (0..layout.file_size / 8)
                    .map(|_| AtomicU64::new(0))
                    .collect(),
            ),
            geometry,
            layout,
            path,
            write_seq: 0,
            high_water: 0,
            _file: None,
            _lease: None,
        };
        slab.initialize();
        Ok(slab)
    }

    /// Opens a slab from the bytes of one, as [`Slab::open`] does from a
    /// file: the same checks, and the same recovery, which stops where
    /// `gate` says no.
    pub(crate) fn memory_open(words: Vec<u64>, gate: RecoveryGate<'_>) -> Result<Self> {
        let path = "(memory)".to_string();
        let words: Arc<[AtomicU64]> = words.into_iter().map(AtomicU64::new).collect();
        // SAFETY: The pointer and length are those of the boxed slice, which
        // is 8-byte aligned and lives, unmoved, in the slab that is returned.
        let (geometry, layout) =
            unsafe { check_mapping(words.as_ptr().cast(), words.len() * 8, &path)? };
        // SAFETY: check_mapping found the header inside the buffer.
        let write_seq = unsafe { load_u64(words.as_ptr().cast(), field::WRITE_SEQ) };
        let mut slab = Self {
            mmap: Backing::Memory(words),
            geometry,
            layout,
            path,
            write_seq,
            high_water: 0,
            _file: None,
            _lease: None,
        };
        slab.recover(gate)?;
        Ok(slab)
    }

    /// A view that does not borrow the slab, for a test that reads while
    /// another thread writes: what a second mapping of the same file gives.
    ///
    /// # Safety
    ///
    /// The slab must outlive every use of the view.
    pub(crate) unsafe fn detached_view(&self) -> SlabRef<'static> {
        SlabRef {
            base: self.mmap.as_ptr(),
            geometry: self.geometry,
            layout: self.layout,
            _mapping: PhantomData,
        }
    }

    /// The bytes a recovery leaves when `gate` stops it, and whether it
    /// finished. What a process that dies inside a recovery leaves behind.
    pub(crate) fn memory_recover(words: Vec<u64>, gate: RecoveryGate<'_>) -> (Vec<u64>, bool) {
        let path = "(memory)".to_string();
        let words: Arc<[AtomicU64]> = words.into_iter().map(AtomicU64::new).collect();
        // SAFETY: As in memory_open.
        let (geometry, layout) =
            unsafe { check_mapping(words.as_ptr().cast(), words.len() * 8, &path).unwrap() };
        // SAFETY: check_mapping found the header inside the buffer.
        let write_seq = unsafe { load_u64(words.as_ptr().cast(), field::WRITE_SEQ) };
        let mut slab = Self {
            mmap: Backing::Memory(words),
            geometry,
            layout,
            path,
            write_seq,
            high_water: 0,
            _file: None,
            _lease: None,
        };
        let finished = slab.recover(gate).is_ok();
        (slab.memory_words(), finished)
    }

    /// A copy of the bytes of a slab made in memory.
    pub(crate) fn memory_words(&self) -> Vec<u64> {
        match &self.mmap {
            Backing::Memory(words) => words.iter().map(|w| w.load(Ordering::Relaxed)).collect(),
            Backing::File(_) => panic!("not a slab in memory"),
        }
    }

    fn write_timestamp(&mut self, slot_index: u32, timestamp: u64) {
        assert!(slot_index < self.geometry.slot_count);
        // SAFETY: The slot was checked.
        unsafe { self.store_timestamp(slot_index, timestamp) };
    }

    fn write_value(&mut self, slot_index: u32, series_column: u32, value: f64) {
        assert!(slot_index < self.geometry.slot_count);
        assert!(series_column < self.geometry.max_series);
        // SAFETY: Both indices were checked.
        unsafe { self.store_value(slot_index, series_column, value) };
    }

    fn set_write_cursor(&mut self, pos: u32) {
        self.store_header_u32(field::WRITE_CURSOR, pos, Ordering::Relaxed);
    }

    fn set_series_count(&mut self, count: u32) {
        self.store_header_u32(field::SERIES_COUNT, count, Ordering::Relaxed);
    }
}

/// A change to one slot that is in progress, from [`Slab::begin_write`].
///
/// While it exists the slab's write sequence is odd, and readers in other
/// processes report the slab's points as contended instead of reading them.
/// [`SlotWriter::commit`] publishes the change.
///
/// Dropping it without committing abandons the change: the slot is made to
/// read as never written, exactly as recovery does after a process stops
/// ([`Slab::open`]), and the sequence is made even. A change is never
/// published half done.
///
/// If it is neither committed nor dropped (`mem::forget`), the write stays
/// open. [`Slab::begin_write`] then refuses every further write with
/// [`SlabIoError::RecoveryRequired`], and the slab has to be dropped and
/// opened again, which undoes the open write.
#[derive(Debug)]
pub struct SlotWriter<'a> {
    slab: &'a mut Slab,
    slot_index: u32,
    /// The timestamp this write stored, or 0 if it stored none.
    timestamp: u64,
}

impl SlotWriter<'_> {
    /// The slot being changed.
    #[must_use]
    pub fn slot_index(&self) -> u32 {
        self.slot_index
    }

    /// Resets the first `columns` values of the slot to NaN.
    ///
    /// A ring buffer does this when a slot is reused for a new interval, so
    /// that a series which is not written this time does not keep the value
    /// it held one lap earlier.
    ///
    /// # Panics
    ///
    /// Panics if `columns` is more than the slab's `max_series`.
    #[inline]
    pub fn clear(&mut self, columns: u32) {
        assert!(columns <= self.slab.geometry.max_series);
        for series_column in 0..columns {
            // SAFETY: begin_write checked the slot, and the column is below
            // max_series by the assertion.
            unsafe {
                self.slab
                    .store_value(self.slot_index, series_column, f64::NAN);
            }
        }
    }

    /// Sets the slot's timestamp.
    #[inline]
    pub fn set_timestamp(&mut self, timestamp: u64) {
        self.timestamp = timestamp;
        // SAFETY: begin_write checked the slot.
        unsafe { self.slab.store_timestamp(self.slot_index, timestamp) };
    }

    /// Sets one series' value in the slot.
    ///
    /// # Panics
    ///
    /// Panics if `series_column` is not below the slab's `max_series`.
    #[inline]
    pub fn set_value(&mut self, series_column: u32, value: f64) {
        assert!(series_column < self.slab.geometry.max_series);
        // SAFETY: begin_write checked the slot, and the assertion the column.
        unsafe {
            self.slab.store_value(self.slot_index, series_column, value);
        }
    }

    /// Makes this slot the cursor: the newest write.
    #[inline]
    pub fn make_newest(&mut self) {
        self.slab
            .store_header_u32(field::WRITE_CURSOR, self.slot_index, Ordering::Relaxed);
    }

    /// Publishes the change.
    #[inline]
    pub fn commit(self) {
        let mut this = ManuallyDrop::new(self);
        this.slab.publish();
        // After the publish, never before: a write that stops short of
        // being published must not have let anything expire.
        let timestamp = this.timestamp;
        this.slab.raise_high_water(timestamp);
    }
}

impl Drop for SlotWriter<'_> {
    /// Abandons the change. See the type's documentation.
    fn drop(&mut self) {
        let gate: RecoveryGate<'_> = &mut || true;
        if self.slab.invalidate_slot(self.slot_index, gate) && self.slab.rebuild_cursor(gate) {
            self.slab.publish();
        }
    }
}

/// Shortcuts for tests that want a slab without a store around it.
#[cfg(test)]
pub(crate) mod testing {
    use std::path::Path;

    use super::Slab;
    use crate::error::Result;
    use crate::lease::WriterLease;

    /// Creates a slab, taking the lease of the directory it is in. The lease
    /// lives as long as the slab, so two slabs of one directory cannot be
    /// made this way at the same time.
    pub(crate) fn create<P: AsRef<Path>>(
        path: P,
        schema_hash: u64,
        slot_count: u32,
        max_series: u32,
        interval_ns: u64,
    ) -> Result<Slab> {
        let lease = WriterLease::acquire(path.as_ref().parent().unwrap())?;
        Slab::create(
            path,
            &lease,
            schema_hash,
            slot_count,
            max_series,
            interval_ns,
        )
    }

    /// Opens a slab for writing, taking the lease of the directory it is in.
    pub(crate) fn open<P: AsRef<Path>>(path: P) -> Result<Slab> {
        let lease = WriterLease::acquire(path.as_ref().parent().unwrap())?;
        Slab::open(path, &lease)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn layout_of(slot_count: u32, max_series: u32) -> SlabLayout {
        SlabLayout::new(&Geometry {
            schema_hash: 0,
            slot_count,
            max_series,
            interval_ns: 1,
        })
        .unwrap()
    }

    #[test]
    fn test_slab_layout() {
        let layout = layout_of(1000, 10);

        // Header: 64 bytes
        // Series dir: 10 * 4 = 40 bytes
        // Data region starts at: 64 + 40 = 104
        // Timestamp column: 1000 * 8 = 8000 bytes
        // Value columns: 10 * (1000 * 8) = 80000 bytes
        // Total: 104 + 8000 + 80000 = 88104 bytes

        assert_eq!(layout.series_dir_offset, 64);
        assert_eq!(layout.timestamp_column_offset, 104);
        assert_eq!(layout.value_columns_offset, 8104);
        assert_eq!(layout.value_column_size, 8000);
        assert_eq!(layout.file_size, 88104);

        // Check value column offsets
        assert_eq!(layout.value_column_offset(0), 8104);
        assert_eq!(layout.value_column_offset(1), 16104);
        assert_eq!(layout.value_column_offset(9), 80104);
    }

    #[test]
    fn test_slab_create_and_open() {
        let temp_dir = tempfile::tempdir().unwrap();
        let slab_path = temp_dir.path().join("test.slab");

        // Create a new slab
        let slab = testing::create(
            &slab_path,
            0x1234567890abcdef,
            100,           // 100 slots
            5,             // 5 series max
            1_000_000_000, // 1 second interval
        )
        .unwrap();

        assert_eq!(slab.schema_hash(), 0x1234567890abcdef);
        assert_eq!(slab.slot_count(), 100);
        assert_eq!(slab.max_series(), 5);
        assert_eq!(slab.interval_ns(), 1_000_000_000);
        assert_eq!(slab.write_cursor(), 0);
        assert_eq!(slab.series_count(), 0);

        drop(slab);

        // Reopen the slab
        let slab = testing::open(&slab_path).unwrap();

        assert_eq!(slab.schema_hash(), 0x1234567890abcdef);
        assert_eq!(slab.slot_count(), 100);
        assert_eq!(slab.max_series(), 5);
        assert_eq!(slab.interval_ns(), 1_000_000_000);
        assert_eq!(slab.write_cursor(), 0);
        assert_eq!(slab.series_count(), 0);
    }

    #[test]
    fn test_slab_header_updates() {
        let temp_dir = tempfile::tempdir().unwrap();
        let slab_path = temp_dir.path().join("test.slab");

        let mut slab =
            testing::create(&slab_path, 0x1234567890abcdef, 100, 5, 1_000_000_000).unwrap();

        // Update cursor and series count
        slab.set_write_cursor(42);
        slab.set_series_count(3);

        assert_eq!(slab.write_cursor(), 42);
        assert_eq!(slab.series_count(), 3);

        drop(slab);

        // Verify persistence
        let slab = testing::open(&slab_path).unwrap();
        assert_eq!(slab.write_cursor(), 42);
        assert_eq!(slab.series_count(), 3);
    }

    #[test]
    fn test_timestamp_operations() {
        let temp_dir = tempfile::tempdir().unwrap();
        let slab_path = temp_dir.path().join("test.slab");

        let mut slab =
            testing::create(&slab_path, 0x1234567890abcdef, 100, 5, 1_000_000_000).unwrap();

        // Initially timestamps should be zero
        assert_eq!(slab.read_timestamp(0), 0);
        assert_eq!(slab.read_timestamp(50), 0);
        assert_eq!(slab.read_timestamp(99), 0);

        // Write some timestamps
        slab.write_timestamp(0, 1000);
        slab.write_timestamp(50, 2000);
        slab.write_timestamp(99, 3000);

        // Verify reads
        assert_eq!(slab.read_timestamp(0), 1000);
        assert_eq!(slab.read_timestamp(50), 2000);
        assert_eq!(slab.read_timestamp(99), 3000);

        // Other slots should still be zero
        assert_eq!(slab.read_timestamp(1), 0);
        assert_eq!(slab.read_timestamp(49), 0);
        assert_eq!(slab.read_timestamp(98), 0);
    }

    #[test]
    fn test_value_operations() {
        let temp_dir = tempfile::tempdir().unwrap();
        let slab_path = temp_dir.path().join("test.slab");

        let mut slab =
            testing::create(&slab_path, 0x1234567890abcdef, 100, 5, 1_000_000_000).unwrap();

        // Initially values should be NaN
        assert!(slab.read_value(0, 0).is_nan());
        assert!(slab.read_value(50, 2).is_nan());
        assert!(slab.read_value(99, 4).is_nan());

        // Write some values
        slab.write_value(0, 0, 42.0);
        slab.write_value(50, 2, 3.125);
        slab.write_value(99, 4, -273.15);

        // Verify reads
        assert_eq!(slab.read_value(0, 0), 42.0);
        assert_eq!(slab.read_value(50, 2), 3.125);
        assert_eq!(slab.read_value(99, 4), -273.15);

        // Other slots/columns should still be NaN
        assert!(slab.read_value(0, 1).is_nan());
        assert!(slab.read_value(1, 0).is_nan());
        assert!(slab.read_value(50, 0).is_nan());
    }

    #[test]
    fn test_series_directory() {
        let temp_dir = tempfile::tempdir().unwrap();
        let slab_path = temp_dir.path().join("test.slab");

        let mut slab =
            testing::create(&slab_path, 0x1234567890abcdef, 100, 5, 1_000_000_000).unwrap();

        // Initially no series registered
        assert_eq!(slab.get_series_column(0), None);
        assert_eq!(slab.get_series_column(4), None);

        // Register some series
        slab.set_series_column(0, 0); // series 0 -> column 0
        slab.set_series_column(2, 1); // series 2 -> column 1
        slab.set_series_column(4, 3); // series 4 -> column 3

        // Verify lookups
        assert_eq!(slab.get_series_column(0), Some(0));
        assert_eq!(slab.get_series_column(2), Some(1));
        assert_eq!(slab.get_series_column(4), Some(3));

        // Unregistered series should return None
        assert_eq!(slab.get_series_column(1), None);
        assert_eq!(slab.get_series_column(3), None);
    }

    #[test]
    fn test_invalid_header() {
        let temp_dir = tempfile::tempdir().unwrap();
        let slab_path = temp_dir.path().join("invalid.slab");

        // Create a file with invalid magic but correct size
        let mut invalid_header = vec![0u8; 64];
        invalid_header[0..4].copy_from_slice(b"BAD\0");
        fs::write(&slab_path, invalid_header).unwrap();

        let result = testing::open(&slab_path);
        assert!(result.is_err());
        assert!(
            result
                .unwrap_err()
                .to_string()
                .contains("invalid magic bytes")
        );
    }

    #[test]
    fn test_file_size_validation() {
        let temp_dir = tempfile::tempdir().unwrap();
        let slab_path = temp_dir.path().join("small.slab");

        // Create a file that's too small
        fs::write(&slab_path, b"small").unwrap();

        let result = testing::open(&slab_path);
        assert!(result.is_err());
        assert!(result.unwrap_err().to_string().contains("file too small"));
    }

    /// Overwrites a header field of a slab file that is not mapped.
    fn patch_header(path: &Path, offset: usize, bytes: &[u8]) {
        let mut data = std::fs::read(path).unwrap();
        data[offset..offset + bytes.len()].copy_from_slice(bytes);
        std::fs::write(path, data).unwrap();
    }

    const VERSION_OFFSET: usize = field::VERSION;

    #[test]
    fn test_header_layout_is_stable() {
        // These offsets are the file format.
        assert_eq!(field::MAGIC, 0);
        assert_eq!(field::VERSION, 4);
        assert_eq!(field::SCHEMA_HASH, 8);
        assert_eq!(field::SLOT_COUNT, 16);
        assert_eq!(field::MAX_SERIES, 20);
        assert_eq!(field::INTERVAL_NS, 24);
        assert_eq!(field::WRITE_CURSOR, 32);
        assert_eq!(field::SERIES_COUNT, 36);
        assert_eq!(field::WRITE_SEQ, 40);
        assert_eq!(field::PENDING_SLOT, 48);
        assert_eq!(field::HIGH_WATER, 56);
        assert_eq!(HEADER_SIZE, 64);
    }

    #[test]
    fn test_header_bytes_on_disk() {
        let temp_dir = tempfile::tempdir().unwrap();
        let path = temp_dir.path().join("bytes.slab");
        let mut slab = testing::create(&path, 0x1122_3344_5566_7788, 10, 3, 1_000_000_000).unwrap();
        let mut slot = slab.begin_write(7).unwrap();
        slot.make_newest();
        slot.commit();
        slab.set_series_count(2);
        drop(slab);

        let bytes = std::fs::read(&path).unwrap();
        let u32_at = |o: usize| u32::from_ne_bytes(bytes[o..o + 4].try_into().unwrap());
        let u64_at = |o: usize| u64::from_ne_bytes(bytes[o..o + 8].try_into().unwrap());
        assert_eq!(&bytes[0..4], b"RNDO");
        assert_eq!(u32_at(4), 2);
        assert_eq!(u64_at(8), 0x1122_3344_5566_7788);
        assert_eq!(u32_at(16), 10);
        assert_eq!(u32_at(20), 3);
        assert_eq!(u64_at(24), 1_000_000_000);
        assert_eq!(u32_at(32), 7);
        assert_eq!(u32_at(36), 2);
        assert_eq!(u64_at(40), 2);
        assert_eq!(u32_at(48), 7, "the pending slot stays after the commit");
        assert!(bytes[52..64].iter().all(|&b| b == 0));
        // Directory: three empty entries, then 4 bytes of padding.
        assert!(bytes[64..76].iter().all(|&b| b == 0xff));
        assert!(bytes[76..80].iter().all(|&b| b == 0));
    }

    #[test]
    fn test_create_refuses_an_existing_file() {
        let temp_dir = tempfile::tempdir().unwrap();
        let path = temp_dir.path().join("twice.slab");
        let mut slab = testing::create(&path, 1, 10, 4, 1_000_000_000).unwrap();
        slab.write_timestamp(3, 42);
        let view = SlabView::open(&path).unwrap();

        // A second create must not truncate the file under the mapping. The
        // first writer is gone, so the refusal is about the file.
        drop(slab);
        let error = testing::create(&path, 1, 10, 4, 1_000_000_000).unwrap_err();
        assert!(error.to_string().contains("File exists"), "{error}");
        assert_eq!(view.view().read_timestamp(3), 42);
        assert_eq!(std::fs::metadata(&path).unwrap().len(), 64 + 16 + 80 + 320);
    }

    #[test]
    fn test_a_partly_initialized_file_is_not_a_slab() {
        // What a crash during create leaves: the right size, no magic yet.
        let temp_dir = tempfile::tempdir().unwrap();
        let path = temp_dir.path().join("partial.slab");
        drop(testing::create(&path, 1, 10, 4, 1_000_000_000).unwrap());
        patch_header(&path, field::MAGIC, &[0; 4]);

        assert!(testing::open(&path).is_err());
        assert!(SlabView::open(&path).is_err());
    }

    #[test]
    fn test_read_only_view_loads_everything_a_writer_stores() {
        let temp_dir = tempfile::tempdir().unwrap();
        let path = temp_dir.path().join("view.slab");
        let mut slab = testing::create(&path, 9, 10, 3, 1_000_000_000).unwrap();
        let view = SlabView::open(&path).unwrap();
        assert_eq!(view.view().geometry(), slab.geometry());

        // Stored after the view was mapped, through the writer's atomics.
        let mut slot = slab.begin_write(9).unwrap();
        slot.set_timestamp(77);
        slot.set_value(2, 2.5);
        slot.make_newest();
        slot.commit();
        slab.set_series_count(3);

        let reader = view.view();
        assert_eq!(reader.write_cursor(), 9);
        assert_eq!(reader.series_count(), 3);
        assert_eq!(reader.write_seq(), 2);
        assert_eq!(reader.read_slot(9, 2), SlotRead::Value(77, 2.5));
        assert_eq!(reader.newest_timestamp(), Some(77));
    }

    fn assert_send_sync<T: Send + Sync>() {}

    #[test]
    fn test_slab_types_are_send_and_sync() {
        assert_send_sync::<Slab>();
        assert_send_sync::<SlabView>();
        assert_send_sync::<SlabRef<'_>>();
    }

    /// Writes one row through the publication protocol.
    fn write_row(slab: &mut Slab, slot_index: u32, timestamp: u64, values: &[(u32, f64)]) {
        let mut slot = slab.begin_write(slot_index).unwrap();
        slot.set_timestamp(timestamp);
        for &(column, value) in values {
            slot.set_value(column, value);
        }
        slot.make_newest();
        slot.commit();
    }

    /// Ten slots, four columns, rows in slots 0, 1 and 2, cursor at 2.
    fn three_rows(path: &Path) -> Slab {
        let mut slab = testing::create(path, 1, 10, 4, 1_000_000_000).unwrap();
        for slot_index in 0..3u32 {
            let timestamp = u64::from(slot_index + 1) * 1_000_000_000;
            write_row(
                &mut slab,
                slot_index,
                timestamp,
                &[
                    (0, f64::from(slot_index)),
                    (1, 10.0 + f64::from(slot_index)),
                ],
            );
        }
        slab
    }

    /// Every value a reader can get out of a slab, bit for bit.
    fn snapshot(path: &Path) -> Vec<u8> {
        std::fs::read(path).unwrap()
    }

    #[test]
    fn test_write_seq_is_odd_only_inside_a_write() {
        let temp_dir = tempfile::tempdir().unwrap();
        let path = temp_dir.path().join("seq.slab");
        let mut slab = testing::create(&path, 1, 10, 4, 1_000_000_000).unwrap();
        let view = SlabView::open(&path).unwrap();

        assert_eq!(view.view().write_seq(), 0);
        assert_eq!(view.view().pending_slot(), NO_PENDING_SLOT);

        let mut slot = slab.begin_write(3).unwrap();
        assert_eq!(view.view().write_seq(), 1);
        assert_eq!(view.view().pending_slot(), 3);
        slot.set_timestamp(42);
        slot.set_value(0, 1.5);
        slot.commit();

        assert_eq!(view.view().write_seq(), 2);
        assert_eq!(view.view().read_slot(3, 0), SlotRead::Value(42, 1.5));
    }

    #[test]
    fn test_begin_write_refuses_a_slot_the_slab_does_not_have() {
        let temp_dir = tempfile::tempdir().unwrap();
        let path = temp_dir.path().join("bounds.slab");
        let mut slab = three_rows(&path);
        let before = snapshot(&path);

        for slot_index in [10, 11, u32::MAX] {
            assert!(slab.begin_write(slot_index).is_err());
        }
        assert_eq!(snapshot(&path), before, "a refused write changes nothing");
    }

    #[test]
    fn test_reader_gets_nothing_from_a_writer_paused_inside_a_batch() {
        let temp_dir = tempfile::tempdir().unwrap();
        let path = temp_dir.path().join("paused.slab");
        let mut slab = three_rows(&path);
        let view = SlabView::open(&path).unwrap();
        assert_eq!(
            view.view().read_slot(1, 0),
            SlotRead::Value(2_000_000_000, 1.0)
        );

        // The writer has stored the new timestamp and one of two values, and
        // stays there. The sequence does not move, however long a reader
        // looks.
        let mut slot = slab.begin_write(7).unwrap();
        slot.set_timestamp(8_000_000_000);
        slot.set_value(0, 70.0);

        for slot_index in 0..10 {
            for column in 0..4 {
                assert_eq!(
                    view.view().read_slot(slot_index, column),
                    SlotRead::Contended,
                    "slot {slot_index} column {column}"
                );
            }
        }

        // It resumes and commits: the whole row, and only then.
        slot.set_value(1, 71.0);
        slot.make_newest();
        slot.commit();
        assert_eq!(
            view.view().read_slot(7, 0),
            SlotRead::Value(8_000_000_000, 70.0)
        );
        assert_eq!(
            view.view().read_slot(7, 1),
            SlotRead::Value(8_000_000_000, 71.0)
        );
        assert_eq!(
            view.view().read_slot(1, 0),
            SlotRead::Value(2_000_000_000, 1.0)
        );
    }

    #[test]
    fn test_an_abandoned_write_leaves_the_slot_unwritten() {
        let temp_dir = tempfile::tempdir().unwrap();
        let path = temp_dir.path().join("abandoned.slab");
        let mut slab = three_rows(&path);
        let before = snapshot(&path);

        let mut slot = slab.begin_write(7).unwrap();
        slot.set_timestamp(8_000_000_000);
        slot.set_value(0, 70.0);
        slot.make_newest();
        drop(slot);

        let view = slab.view();
        assert_eq!(view.write_seq(), 2 * 3 + 2, "even again");
        assert_eq!(view.read_timestamp(7), 0);
        assert!(view.read_value(7, 0).is_nan());
        assert_eq!(view.write_cursor(), 2, "back on the newest row left");

        // Apart from the sequence and the pending slot, nothing differs.
        let mut after = snapshot(&path);
        after[field::WRITE_SEQ..field::PENDING_SLOT + 4]
            .copy_from_slice(&before[field::WRITE_SEQ..field::PENDING_SLOT + 4]);
        assert_eq!(after, before);
    }

    /// Leaves `slab` as a writer killed inside a write to `slot_index`
    /// would: sequence odd, pending slot set, part of the row stored.
    fn interrupt_write(mut slab: Slab, slot_index: u32) {
        let mut slot = slab.begin_write(slot_index).unwrap();
        slot.set_timestamp(8_000_000_000);
        slot.set_value(0, 70.0);
        slot.make_newest();
        // Neither committed nor abandoned: the process is gone.
        std::mem::forget(slot);
        drop(slab);
    }

    #[test]
    fn test_recovery_invalidates_the_pending_slot_and_nothing_else() {
        // Ten slots, cursor at 2. After a gap of five intervals the next
        // write goes to slot 7. Slots 2 and 3, by the cursor, have nothing
        // to do with it.
        let temp_dir = tempfile::tempdir().unwrap();
        let path = temp_dir.path().join("skipped.slab");
        let slab = three_rows(&path);
        let committed = snapshot(&path);
        interrupt_write(slab, 7);

        let view = SlabView::open(&path).unwrap();
        assert_eq!(view.view().write_seq() & 1, 1);
        assert_eq!(view.view().pending_slot(), 7);
        assert_eq!(view.view().read_slot(1, 0), SlotRead::Contended);

        let slab = testing::open(&path).unwrap();
        let reader = view.view();
        assert_eq!(reader.write_seq() & 1, 0);
        assert_eq!(reader.write_cursor(), 2);
        assert!(
            matches!(reader.read_slot(7, 0), SlotRead::Value(0, value) if value.is_nan()),
            "slot 7 reads as never written"
        );
        for slot_index in 0..3u32 {
            assert_eq!(
                reader.read_slot(slot_index, 1),
                SlotRead::Value(
                    u64::from(slot_index + 1) * 1_000_000_000,
                    10.0 + f64::from(slot_index)
                )
            );
        }
        drop(slab);

        // Byte for byte what was committed before the interrupted write,
        // apart from the sequence and the pending slot.
        let mut after = snapshot(&path);
        after[field::WRITE_SEQ..field::PENDING_SLOT + 4]
            .copy_from_slice(&committed[field::WRITE_SEQ..field::PENDING_SLOT + 4]);
        assert_eq!(after, committed);
    }

    #[test]
    fn test_recovery_of_the_only_row_leaves_an_empty_slab() {
        let temp_dir = tempfile::tempdir().unwrap();
        let path = temp_dir.path().join("only.slab");
        let slab = testing::create(&path, 1, 10, 4, 1_000_000_000).unwrap();
        interrupt_write(slab, 7);

        let slab = testing::open(&path).unwrap();
        assert_eq!(slab.write_cursor(), 0);
        assert!(slab.view().is_empty());
        assert_eq!(slab.view().write_seq(), 2);
    }

    #[test]
    fn test_recovery_survives_being_interrupted_at_every_step() {
        let temp_dir = tempfile::tempdir().unwrap();
        let reference = temp_dir.path().join("reference.slab");
        interrupt_write(three_rows(&reference), 7);
        drop(testing::open(&reference).unwrap());
        let recovered = snapshot(&reference);
        std::fs::remove_file(&reference).unwrap();

        // Four values, the timestamp, the cursor and the sequence: seven
        // stores. Stop before each of them in turn, then let the next writer
        // finish the job.
        for stop_before in 0..7 {
            let path = temp_dir.path().join(format!("cut_{stop_before}.slab"));
            interrupt_write(three_rows(&path), 7);

            {
                let lease = WriterLease::acquire(temp_dir.path()).unwrap();
                let mut slab = Slab::open_unrecovered(&path, &lease).unwrap();
                let mut stores = 0;
                let stopped = slab
                    .recover(&mut || {
                        stores += 1;
                        stores <= stop_before
                    })
                    .unwrap_err();
                assert!(
                    matches!(
                        stopped,
                        crate::error::RondoError::SlabIo(SlabIoError::RecoveryRequired { .. })
                    ),
                    "{stopped}"
                );
                assert_eq!(stores, stop_before + 1);
            }
            let view = SlabView::open(&path).unwrap();
            assert_eq!(view.view().write_seq() & 1, 1, "cut {stop_before}");
            assert_eq!(view.view().pending_slot(), 7, "cut {stop_before}");
            assert_eq!(view.view().read_slot(0, 0), SlotRead::Contended);

            drop(testing::open(&path).unwrap());
            assert_eq!(snapshot(&path), recovered, "cut {stop_before}");
            std::fs::remove_file(&path).unwrap();
        }
    }

    #[test]
    fn test_recovery_fails_closed_without_a_pending_slot() {
        for pending in [NO_PENDING_SLOT, 10, 11] {
            let temp_dir = tempfile::tempdir().unwrap();
            let path = temp_dir.path().join("ambiguous.slab");
            interrupt_write(three_rows(&path), 7);
            patch_header(&path, field::PENDING_SLOT, &pending.to_ne_bytes());
            let before = snapshot(&path);

            let error = testing::open(&path).unwrap_err();
            assert!(
                matches!(
                    error,
                    crate::error::RondoError::SlabIo(SlabIoError::RecoveryRequired { .. })
                ),
                "{error}"
            );
            assert_eq!(snapshot(&path), before, "left exactly as it was");

            // Readers still get nothing uncommitted.
            let view = SlabView::open(&path).unwrap();
            assert_eq!(view.view().read_slot(7, 0), SlotRead::Contended);
            assert_eq!(view.view().read_slot(0, 0), SlotRead::Contended);
        }
    }

    #[test]
    fn test_writable_slab_needs_the_lease_of_its_directory() {
        let temp_dir = tempfile::tempdir().unwrap();
        let other_dir = tempfile::tempdir().unwrap();
        let path = temp_dir.path().join("leased.slab");
        let lease = WriterLease::acquire(temp_dir.path()).unwrap();
        let other = WriterLease::acquire(other_dir.path()).unwrap();

        let refused = |result: Result<Slab>| {
            matches!(
                result,
                Err(crate::error::RondoError::SlabIo(
                    SlabIoError::NotCoveredByLease { .. }
                ))
            )
        };
        assert!(refused(Slab::create(
            &path,
            &other,
            1,
            10,
            4,
            1_000_000_000
        )));
        assert!(!path.exists());

        drop(Slab::create(&path, &lease, 1, 10, 4, 1_000_000_000).unwrap());
        assert!(refused(Slab::open(&path, &other)));
        Slab::open(&path, &lease).unwrap();
    }

    #[test]
    fn test_series_directory_is_set_whole_or_not_at_all() {
        let temp_dir = tempfile::tempdir().unwrap();
        let path = temp_dir.path().join("directory.slab");
        let mut slab = testing::create(&path, 1, 10, 4, 1_000_000_000).unwrap();
        let directory = |slab: &Slab| -> Vec<Option<u32>> {
            (0..5).map(|id| slab.get_series_column(id)).collect()
        };

        slab.set_series_directory(&[0, 1, 2]).unwrap();
        assert_eq!(slab.series_count(), 3);
        assert_eq!(directory(&slab), [Some(0), Some(1), Some(2), None, None]);
        let before = snapshot(&path);

        // Too many, out of range, and used twice: each refused, nothing
        // changed.
        for bad in [&[0, 1, 2, 3, 4][..], &[0, 3], &[0, 4], &[1, 1], &[u32::MAX]] {
            let error = slab.set_series_directory(bad).unwrap_err();
            assert!(
                matches!(
                    error,
                    crate::error::RondoError::SlabIo(SlabIoError::InvalidSeriesDirectory { .. })
                ),
                "{bad:?}: {error}"
            );
            assert_eq!(snapshot(&path), before, "{bad:?}");
        }

        // The same again changes nothing; any permutation is accepted.
        slab.set_series_directory(&[0, 1, 2]).unwrap();
        assert_eq!(snapshot(&path), before);
        slab.set_series_directory(&[2, 0, 1, 3]).unwrap();
        assert_eq!(slab.series_count(), 4);
        assert_eq!(directory(&slab), [Some(2), Some(0), Some(1), Some(3), None]);

        // Fewer series: the entries that no longer apply are emptied.
        slab.set_series_directory(&[0]).unwrap();
        assert_eq!(slab.series_count(), 1);
        assert_eq!(directory(&slab), [Some(0), None, None, None, None]);
        slab.set_series_directory(&[]).unwrap();
        assert_eq!(slab.series_count(), 0);
    }

    fn shape(slot_count: u32, max_series: u32, interval_ns: u64) -> Geometry {
        Geometry {
            schema_hash: 1,
            slot_count,
            max_series,
            interval_ns,
        }
    }

    #[test]
    fn test_impossible_shapes_are_refused_by_arithmetic() {
        // Zero anywhere.
        assert!(shape(0, 4, 1).file_size().is_err());
        assert!(shape(10, 0, 1).file_size().is_err());
        assert!(shape(10, 4, 0).file_size().is_err());
        // The slot count that means "no slot".
        assert!(shape(u32::MAX, 1, 1).file_size().is_err());
        // Products that do not fit in 64 bits, and ones that do but are
        // past the limit.
        assert!(shape(u32::MAX - 1, u32::MAX, 1).file_size().is_err());
        assert!(shape(1_000_000_000, u32::MAX, 1).file_size().is_err());
        assert!(shape(1 << 20, 1 << 20, 1).file_size().is_err());
        assert!(shape(1, u32::MAX, 1).file_size().is_ok(), "48 GiB: allowed");

        // Exactly at the limit, and one column past it.
        // size = 64 + 4 * columns + 8 * slots * (columns + 1), columns even.
        let columns: u32 = 1 << 16;
        let fixed = 64 + 4 * u64::from(columns);
        let per_slot = 8 * (u64::from(columns) + 1);
        let slots = u32::try_from((MAX_SLAB_BYTES - fixed) / per_slot).unwrap();
        let at = shape(slots, columns, 1).file_size().unwrap();
        assert_eq!(at, fixed + per_slot * u64::from(slots));
        assert!(at <= MAX_SLAB_BYTES && at + per_slot > MAX_SLAB_BYTES);
        assert!(shape(slots + 1, columns, 1).file_size().is_err());

        // The smallest slab there is.
        assert_eq!(shape(1, 1, 1).file_size().unwrap(), 64 + 8 + 8 + 8);
    }

    #[test]
    fn test_create_refuses_an_impossible_shape_without_making_a_file() {
        let temp_dir = tempfile::tempdir().unwrap();
        let path = temp_dir.path().join("impossible.slab");

        for (slots, series, interval) in [
            (0, 4, 1),
            (10, 0, 1),
            (10, 4, 0),
            (u32::MAX, 1, 1),
            (u32::MAX - 1, u32::MAX, 1),
            (1 << 20, 1 << 20, 1),
        ] {
            let error = testing::create(&path, 1, slots, series, interval).unwrap_err();
            assert!(
                matches!(
                    error,
                    crate::error::RondoError::SlabIo(SlabIoError::InvalidGeometry { .. })
                ),
                "{slots} x {series}: {error}"
            );
            assert!(!path.exists(), "{slots} x {series}");
        }
    }

    #[test]
    fn test_a_header_that_points_outside_the_file_is_refused() {
        let temp_dir = tempfile::tempdir().unwrap();
        let path = temp_dir.path().join("header.slab");
        drop(three_rows(&path));
        let good = snapshot(&path);

        let cases: [(&str, usize, Vec<u8>); 9] = [
            ("no slots", field::SLOT_COUNT, 0u32.to_ne_bytes().into()),
            ("more slots", field::SLOT_COUNT, 11u32.to_ne_bytes().into()),
            (
                "reserved slots",
                field::SLOT_COUNT,
                u32::MAX.to_ne_bytes().into(),
            ),
            ("no columns", field::MAX_SERIES, 0u32.to_ne_bytes().into()),
            (
                "more columns",
                field::MAX_SERIES,
                u32::MAX.to_ne_bytes().into(),
            ),
            ("no interval", field::INTERVAL_NS, 0u64.to_ne_bytes().into()),
            (
                "cursor at end",
                field::WRITE_CURSOR,
                10u32.to_ne_bytes().into(),
            ),
            (
                "cursor far",
                field::WRITE_CURSOR,
                u32::MAX.to_ne_bytes().into(),
            ),
            ("count over", field::SERIES_COUNT, 5u32.to_ne_bytes().into()),
        ];
        for (what, offset, bytes) in cases {
            std::fs::write(&path, &good).unwrap();
            patch_header(&path, offset, &bytes);
            assert!(testing::open(&path).is_err(), "writer: {what}");
            assert!(SlabView::open(&path).is_err(), "reader: {what}");
        }

        std::fs::write(&path, &good).unwrap();
        testing::open(&path).unwrap();
    }

    #[test]
    fn test_a_reader_does_not_follow_a_cursor_that_leaves_the_ring() {
        let temp_dir = tempfile::tempdir().unwrap();
        let path = temp_dir.path().join("live.slab");
        let mut slab = three_rows(&path);
        let view = SlabView::open(&path).unwrap();
        assert!(view.view().check_live(view.path()).is_ok());

        // Valid when the view was opened, not any more.
        for cursor in [10, u32::MAX] {
            slab.set_write_cursor(cursor);
            let reader = view.view();
            assert_eq!(reader.write_cursor(), cursor);
            assert_eq!(reader.cursor(), 0);
            assert!(reader.check_live(view.path()).is_err());
            // None of these index with it.
            assert!(!reader.is_empty());
            assert_eq!(reader.newest_timestamp(), Some(1_000_000_000));
            // Slot 0 is taken for the newest row, and the rows after it are
            // then newer than the newest: not part of that ring.
            assert_eq!(reader.oldest_timestamp(), Some(1_000_000_000));
            let _ = reader.has_wrapped();
        }

        slab.set_write_cursor(2);
        slab.set_series_count(5);
        assert!(view.view().check_live(view.path()).is_err());
    }

    /// A 10-slot, 4-column view to index out of.
    fn small_view(temp_dir: &tempfile::TempDir) -> SlabView {
        let path = temp_dir.path().join("small.slab");
        drop(three_rows(&path));
        SlabView::open(&path).unwrap()
    }

    #[test]
    fn test_reads_inside_the_slab_are_allowed_up_to_the_last_index() {
        let temp_dir = tempfile::tempdir().unwrap();
        let view = small_view(&temp_dir);
        let _ = view.view().read_timestamp(9);
        let _ = view.view().read_value(9, 3);
        let _ = view.view().read_slot(9, 3);
        assert_eq!(view.view().series_column(4), None);
        assert_eq!(view.view().series_column(u32::MAX), None);
    }

    #[test]
    #[should_panic(expected = "slot_index < self.geometry.slot_count")]
    fn test_read_timestamp_panics_on_the_first_slot_past_the_end() {
        let temp_dir = tempfile::tempdir().unwrap();
        let _ = small_view(&temp_dir).view().read_timestamp(10);
    }

    #[test]
    #[should_panic(expected = "slot_index < self.geometry.slot_count")]
    fn test_read_timestamp_panics_on_the_largest_slot() {
        let temp_dir = tempfile::tempdir().unwrap();
        let _ = small_view(&temp_dir).view().read_timestamp(u32::MAX);
    }

    #[test]
    #[should_panic(expected = "slot_index < self.geometry.slot_count")]
    fn test_read_value_panics_on_the_first_slot_past_the_end() {
        // Slot 10 of column 0 is inside the file: it is slot 0 of column 1.
        let temp_dir = tempfile::tempdir().unwrap();
        let _ = small_view(&temp_dir).view().read_value(10, 0);
    }

    #[test]
    #[should_panic(expected = "series_column < self.geometry.max_series")]
    fn test_read_value_panics_on_the_first_column_past_the_end() {
        let temp_dir = tempfile::tempdir().unwrap();
        let _ = small_view(&temp_dir).view().read_value(0, 4);
    }

    #[test]
    #[should_panic(expected = "series_column < self.geometry.max_series")]
    fn test_read_slot_panics_on_the_largest_column() {
        let temp_dir = tempfile::tempdir().unwrap();
        let _ = small_view(&temp_dir).view().read_slot(0, u32::MAX);
    }

    #[test]
    fn test_a_write_to_a_column_the_slab_lacks_changes_nothing() {
        let temp_dir = tempfile::tempdir().unwrap();
        let path = temp_dir.path().join("column.slab");
        let mut slab = three_rows(&path);
        let before = snapshot(&path);

        for column in [4, u32::MAX] {
            let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                let mut slot = slab.begin_write(7).unwrap();
                slot.set_timestamp(8_000_000_000);
                slot.set_value(0, 70.0);
                slot.set_value(column, 71.0);
                slot.commit();
            }));
            assert!(outcome.is_err(), "column {column} is refused");

            // The write was abandoned as a whole: slot 7 is unwritten, the
            // sequence is even, and no other byte moved.
            assert_eq!(slab.view().write_seq() & 1, 0);
            let mut after = snapshot(&path);
            after[field::WRITE_SEQ..field::PENDING_SLOT + 4]
                .copy_from_slice(&before[field::WRITE_SEQ..field::PENDING_SLOT + 4]);
            assert_eq!(after, before, "column {column}");
        }

        for columns in [5, u32::MAX] {
            let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                let mut slot = slab.begin_write(1).unwrap();
                slot.clear(columns);
                slot.commit();
            }));
            assert!(outcome.is_err(), "clearing {columns} columns is refused");
        }
    }

    fn assert_already_open(result: Result<Slab>, what: &str) {
        match result {
            Err(crate::error::RondoError::SlabIo(SlabIoError::AlreadyOpenForWriting {
                ..
            })) => {}
            Err(other) => panic!("{what}: expected a refused second open, got {other}"),
            Ok(_) => panic!("{what}: a second writable open was let in"),
        }
    }

    #[test]
    fn test_a_slab_has_one_writable_owner_however_it_is_reached() {
        let temp_dir = tempfile::tempdir().unwrap();
        let store = temp_dir.path().join("store");
        let schema_dir = store.join("schema_0");
        std::fs::create_dir_all(&schema_dir).unwrap();
        let path = schema_dir.join("tier_0.slab");

        let lease = WriterLease::acquire(&store).unwrap();
        let mut slab = Slab::create(&path, &lease, 1, 10, 4, 1_000_000_000).unwrap();
        slab.set_series_directory(&[0, 1]).unwrap();
        write_row(&mut slab, 0, 1_000_000_000, &[(0, 1.0), (1, 2.0)]);
        let before = snapshot(&path);

        // The same lease, again.
        assert_already_open(Slab::open(&path, &lease), "same lease");
        // A lease on the schema directory: another lock file, and it covers
        // the slab as well.
        let nested = WriterLease::acquire(&schema_dir).unwrap();
        assert!(nested.covers(&path) && lease.covers(&path));
        assert_already_open(Slab::open(&path, &nested), "nested lease");
        // Other names for the same file.
        let hard = schema_dir.join("hard.slab");
        std::fs::hard_link(&path, &hard).unwrap();
        assert_already_open(Slab::open(&hard, &lease), "hard link");
        let soft = schema_dir.join("soft.slab");
        std::os::unix::fs::symlink(&path, &soft).unwrap();
        assert_already_open(Slab::open(&soft, &lease), "symbolic link");
        // Creating over it is refused because it exists.
        assert!(Slab::create(&path, &lease, 1, 10, 4, 1_000_000_000).is_err());

        assert_eq!(snapshot(&path), before, "a refused open changes nothing");

        // With the owner in the middle of a row. A second owner that got in
        // would see an odd sequence and undo the row under the first.
        let mut slot = slab.begin_write(7).unwrap();
        slot.set_timestamp(8_000_000_000);
        slot.set_value(0, 70.0);
        let during = snapshot(&path);
        assert_eq!(during[field::WRITE_SEQ] & 1, 1);
        assert_already_open(Slab::open(&path, &lease), "same lease, mid-write");
        assert_already_open(Slab::open(&path, &nested), "nested lease, mid-write");
        assert_already_open(Slab::open(&hard, &lease), "hard link, mid-write");
        assert_eq!(snapshot(&path), during, "the open row was left alone");

        // Readers are not part of this.
        let view = SlabView::open(&path).unwrap();
        assert_eq!(view.view().read_slot(0, 0), SlotRead::Contended);

        slot.set_value(1, 71.0);
        slot.make_newest();
        slot.commit();
        assert_eq!(
            view.view().read_slot(7, 1),
            SlotRead::Value(8_000_000_000, 71.0)
        );

        // Once the owner is gone, any of those ways in works, one at a time.
        drop(slab);
        let by_nested = Slab::open(&path, &nested).unwrap();
        assert_eq!(by_nested.read_timestamp(7), 8_000_000_000);
        assert_already_open(Slab::open(&hard, &lease), "while the nested one is open");
        drop(by_nested);
        let by_link = Slab::open(&hard, &lease).unwrap();
        assert_eq!(by_link.read_value(7, 0).to_bits(), 70.0f64.to_bits());
        assert_eq!(
            view.view().read_slot(7, 0),
            SlotRead::Value(8_000_000_000, 70.0)
        );
    }

    #[test]
    fn test_a_forgotten_write_stops_the_slab_and_is_undone_on_reopen() {
        let temp_dir = tempfile::tempdir().unwrap();
        let path = temp_dir.path().join("forgotten.slab");
        let mut slab = three_rows(&path);
        let before = snapshot(&path);

        // Half a row in slot 7, and then the guard is leaked: no commit, no
        // drop. Safe code can do this.
        let mut slot = slab.begin_write(7).unwrap();
        slot.set_timestamp(8_000_000_000);
        slot.set_value(0, 70.0);
        std::mem::forget(slot);
        let open = snapshot(&path);
        assert_eq!(open[field::WRITE_SEQ] & 1, 1);

        // Every further write is refused, to slot 7 or any other, and
        // nothing is stored by the refusal: the sequence stays odd and the
        // pending slot still says 7.
        for slot_index in [7, 3, 0] {
            let error = slab.begin_write(slot_index).unwrap_err();
            assert!(
                matches!(
                    error,
                    crate::error::RondoError::SlabIo(SlabIoError::RecoveryRequired { .. })
                ),
                "slot {slot_index}: {error}"
            );
            assert_eq!(snapshot(&path), open, "slot {slot_index}");
        }
        assert!(slab.begin_write(10).is_err());
        assert_eq!(slab.view().pending_slot(), 7);
        assert_eq!(slab.view().read_slot(0, 0), SlotRead::Contended);

        // Opening it again undoes that row and no other.
        drop(slab);
        let mut slab = testing::open(&path).unwrap();
        let mut after = snapshot(&path);
        assert_eq!(after[field::WRITE_SEQ] & 1, 0);
        after[field::WRITE_SEQ..field::PENDING_SLOT + 4]
            .copy_from_slice(&before[field::WRITE_SEQ..field::PENDING_SLOT + 4]);
        assert_eq!(after, before);

        // And it writes again.
        write_row(&mut slab, 7, 8_000_000_000, &[(0, 7.0)]);
        assert_eq!(
            slab.view().read_slot(7, 0),
            SlotRead::Value(8_000_000_000, 7.0)
        );
    }

    #[test]
    fn test_other_versions_are_refused() {
        for version in [1, SLAB_VERSION + 1] {
            let temp_dir = tempfile::tempdir().unwrap();
            let path = temp_dir.path().join("other.slab");
            drop(testing::create(&path, 1, 10, 4, 1_000_000_000).unwrap());
            patch_header(&path, VERSION_OFFSET, &version.to_ne_bytes());

            let error = testing::open(&path).unwrap_err().to_string();
            assert!(error.contains("created again"), "{error}");
            assert!(SlabView::open(&path).is_err());
        }
    }

    #[test]
    fn test_data_is_aligned_for_any_series_limit() {
        for max_series in 1..=9 {
            let layout = layout_of(10, max_series);
            assert!(layout.timestamp_column_offset >= HEADER_SIZE + max_series as usize * 4);
            assert_eq!(layout.timestamp_column_offset % DATA_ALIGN, 0);
            assert_eq!(layout.value_columns_offset % DATA_ALIGN, 0);
            for column in 0..max_series {
                assert_eq!(layout.value_column_offset(column) % DATA_ALIGN, 0);
            }
        }
        // An odd limit leaves 4 bytes of padding after the directory.
        assert_eq!(layout_of(10, 3).timestamp_column_offset, 80);
        assert_eq!(layout_of(10, 4).timestamp_column_offset, 80);
    }

    #[test]
    fn test_odd_series_limit_round_trips() {
        let temp_dir = tempfile::tempdir().unwrap();
        let path = temp_dir.path().join("odd.slab");
        let mut slab = testing::create(&path, 1, 10, 3, 1_000_000_000).unwrap();
        slab.write_timestamp(9, u64::MAX - 1);
        slab.write_value(9, 2, -0.25);
        slab.set_series_column(2, 2);

        let view = SlabView::open(&path).unwrap();
        assert_eq!(
            view.view().read_slot(9, 2),
            SlotRead::Value(u64::MAX - 1, -0.25)
        );
        assert_eq!(slab.read_timestamp(9), u64::MAX - 1);
        // The padding does not overlap the last directory entry.
        assert_eq!(slab.get_series_column(2).unwrap(), 2);
        assert_eq!(slab.read_timestamp(0), 0);
    }

    #[test]
    fn test_persistence() {
        let temp_dir = tempfile::tempdir().unwrap();
        let slab_path = temp_dir.path().join("persist.slab");

        // Create slab and write some data
        {
            let mut slab =
                testing::create(&slab_path, 0x1234567890abcdef, 10, 3, 1_000_000_000).unwrap();

            slab.set_write_cursor(5);
            slab.set_series_count(2);
            slab.set_series_column(0, 0);
            slab.set_series_column(1, 1);

            slab.write_timestamp(0, 1000000000);
            slab.write_timestamp(5, 2000000000);

            slab.write_value(0, 0, 42.5);
            slab.write_value(5, 1, -17.25);

            slab.sync().unwrap();
        }

        // Reopen and verify data
        {
            let slab = testing::open(&slab_path).unwrap();

            assert_eq!(slab.write_cursor(), 5);
            assert_eq!(slab.series_count(), 2);
            assert_eq!(slab.get_series_column(0), Some(0));
            assert_eq!(slab.get_series_column(1), Some(1));

            assert_eq!(slab.read_timestamp(0), 1000000000);
            assert_eq!(slab.read_timestamp(5), 2000000000);

            assert_eq!(slab.read_value(0, 0), 42.5);
            assert_eq!(slab.read_value(5, 1), -17.25);

            // Unwritten slots should have default values
            assert_eq!(slab.read_timestamp(1), 0);
            assert!(slab.read_value(1, 0).is_nan());
        }
    }
}
