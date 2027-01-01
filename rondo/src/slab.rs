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
//! The same bytes are mapped by a writer and by readers in other processes,
//! and change under the readers. Three rules follow, and every access in this
//! module keeps them.
//!
//! **No references into a mapping.** Nothing here makes a `&T` or `&[T]` that
//! points at mapped bytes which can change. Values are copied out through raw
//! pointers.
//!
//! **A reader only loads, with plain volatile loads.** A reader's mapping is
//! read-only (`PROT_READ`), so that it needs no write permission on the
//! file. `AtomicU64::from_ptr` cannot be used on it: that function requires
//! memory valid for writes. Every load on the read side is therefore
//! [`ptr::read_volatile`] of an aligned `u32` or `u64` through a raw pointer
//! ([`SlabRef`]). A volatile load is exactly one load of that width, is never
//! invented, repeated or merged by the compiler, and never writes. Ordering
//! against the writer comes from [`fence`], not from the load.
//!
//! **A writer stores through atomics.** The writer's mapping is read-write, so
//! `from_ptr` is valid there. Every field a reader may load while it changes
//! (write sequence, cursor, series count, timestamps, values) is stored with
//! an atomic store of the same width as the reader's load.
//!
//! What this relies on, beyond the language: an aligned load of 4 or 8 bytes
//! racing with an aligned store of the same width returns either the old or
//! the new value, never a mix. That holds on 64-bit targets with native
//! 64-bit atomics, and this module refuses to compile anywhere else. Rust's
//! rules describe the threads of one program and say nothing about memory
//! another process changes; the volatile load is the language's mechanism for
//! memory that changes outside the program's control, and the write sequence
//! (see [`SlabRef::read_slot`]) is what decides whether a loaded value is
//! used.
//!
//! # What a reader's mapping needs from the file
//!
//! A slab file never changes size after it is created, and is never
//! truncated: [`Slab::create`] refuses a path that exists. A reader checks
//! the size once, on open. Truncating a slab file from outside rondo while it
//! is mapped ends the reading process with `SIGBUS`; nothing in a process can
//! prevent that.

// The access rules above need an aligned 8-byte load to be a single load.
#[cfg(not(all(target_pointer_width = "64", target_has_atomic = "64")))]
compile_error!(
    "rondo's slab format needs a 64-bit target with native 64-bit atomics \
     (see the module documentation of rondo::slab)"
);

use std::fs::OpenOptions;
use std::marker::PhantomData;
use std::path::Path;
use std::ptr;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering, fence};

use memmap2::{Mmap, MmapMut};

use crate::error::{Result, SlabIoError};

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
/// Fields are written once when the slab is created, except the three marked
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
    // Bytes 48..64 are reserved and zero.
}

/// Loads a `u32` from a mapping that another process may be writing.
///
/// # Safety
///
/// `base` must be the start of a live mapping that is readable for at least
/// `offset + 4` bytes, and `base + offset` must be 4-byte aligned.
#[inline]
unsafe fn load_u32(base: *const u8, offset: usize) -> u32 {
    // SAFETY: The caller guarantees a readable, aligned u32 at the address.
    // A volatile load does not write, so a read-only mapping is enough.
    unsafe { ptr::read_volatile(base.add(offset).cast::<u32>()) }
}

/// Loads a `u64` from a mapping that another process may be writing.
///
/// # Safety
///
/// `base` must be the start of a live mapping that is readable for at least
/// `offset + 8` bytes, and `base + offset` must be 8-byte aligned.
#[inline]
unsafe fn load_u64(base: *const u8, offset: usize) -> u64 {
    // SAFETY: The caller guarantees a readable, aligned u64 at the address.
    // A volatile load does not write, so a read-only mapping is enough.
    unsafe { ptr::read_volatile(base.add(offset).cast::<u64>()) }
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
    /// Computes the layout for a slab with the given parameters.
    fn new(slot_count: u32, max_series: u32) -> Self {
        let slot_count = slot_count as usize;
        let max_series = max_series as usize;

        // Series directory: max_series * 4 bytes per entry
        let series_dir_size = max_series * SERIES_DIR_ENTRY_SIZE;
        let series_dir_offset = HEADER_SIZE;
        // Padded, so that every timestamp and value is 8-byte aligned whatever
        // max_series is. Atomic access to the data depends on it.
        let data_region_offset = (series_dir_offset + series_dir_size).next_multiple_of(DATA_ALIGN);

        // Data region: timestamp column + value columns
        let timestamp_column_size = slot_count * TIMESTAMP_SIZE;
        let value_column_size = slot_count * VALUE_SIZE;
        let total_value_columns_size = max_series * value_column_size;

        let timestamp_column_offset = data_region_offset;
        let value_columns_offset = timestamp_column_offset + timestamp_column_size;

        let file_size = value_columns_offset + total_value_columns_size;

        Self {
            file_size,
            series_dir_offset,
            timestamp_column_offset,
            value_columns_offset,
            value_column_size,
        }
    }

    /// Returns the byte offset for a specific value column.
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
/// `base` must be the start of a live, page-aligned mapping readable for
/// `len` bytes.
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

    let layout = SlabLayout::new(geometry.slot_count, geometry.max_series);
    if len != layout.file_size {
        return Err(corrupted(
            path,
            format!(
                "file size mismatch: {len} bytes, expected {}",
                layout.file_size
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
/// ([`SlabView::view`]). It only ever loads, with volatile loads through raw
/// pointers, and hands out no reference to mapped bytes. See the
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
// which the borrow excludes; stores by another process are what the volatile
// loads and the write sequence are for.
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

    /// Returns the write cursor: the slot of the newest write.
    #[must_use]
    pub fn write_cursor(&self) -> u32 {
        // SAFETY: The header is inside the mapping and the field is aligned.
        unsafe { load_u32(self.base, field::WRITE_CURSOR) }
    }

    /// Returns the number of registered series.
    #[must_use]
    pub fn series_count(&self) -> u32 {
        // SAFETY: The header is inside the mapping and the field is aligned.
        unsafe { load_u32(self.base, field::SERIES_COUNT) }
    }

    /// Loads the write sequence.
    #[inline]
    fn write_seq(&self) -> u64 {
        // SAFETY: The header is inside the mapping and the field is aligned.
        unsafe { load_u64(self.base, field::WRITE_SEQ) }
    }

    /// Reads a slot's timestamp. `slot_index` must be below `slot_count`.
    #[inline]
    #[must_use]
    pub fn read_timestamp(&self, slot_index: u32) -> u64 {
        let offset = self.layout.timestamp_offset(slot_index);
        debug_assert!(offset.is_multiple_of(DATA_ALIGN));
        // SAFETY: The offset is an entry of the timestamp column for an
        // in-bounds slot, inside the mapping and 8-byte aligned.
        unsafe { load_u64(self.base, offset) }
    }

    /// Reads one series' value in a slot. Both indices must be in bounds.
    #[inline]
    #[must_use]
    pub fn read_value(&self, slot_index: u32, series_column: u32) -> f64 {
        let offset = self.layout.value_offset(slot_index, series_column);
        debug_assert!(offset.is_multiple_of(DATA_ALIGN));
        // SAFETY: The offset is an entry of a value column for in-bounds
        // indices, inside the mapping and 8-byte aligned.
        f64::from_bits(unsafe { load_u64(self.base, offset) })
    }

    /// Reads a slot's timestamp and one series' value so that the two belong
    /// to the same write, when another process may be writing.
    ///
    /// The write sequence is loaded before and after. If it was odd or
    /// changed, the read is tried again, up to a limit. Two ways out of the
    /// limit: a sequence that stays odd and never moves means the writer is
    /// stopped inside a write (or died there), so the slot is returned as it
    /// is, since waiting cannot improve it; a sequence that keeps moving
    /// returns [`SlotRead::Contended`].
    ///
    /// # Ordering
    ///
    /// The loads themselves carry no ordering. The fence after the first
    /// sequence load keeps the data loads from being moved before it, and the
    /// fence before the second keeps them from being moved after it. The
    /// writer's side is in [`Slab::begin_write`] and [`Slab::end_write`].
    #[must_use]
    pub fn read_slot(&self, slot_index: u32, series_column: u32) -> SlotRead {
        let mut stalled_at = None;
        let mut last = (0, f64::NAN);
        for attempt in 0..READ_RETRIES {
            let before = self.write_seq();
            fence(Ordering::Acquire);
            last = (
                self.read_timestamp(slot_index),
                self.read_value(slot_index, series_column),
            );
            fence(Ordering::Acquire);
            let after = self.write_seq();

            if before == after && before & 1 == 0 {
                return SlotRead::Value(last.0, last.1);
            }
            if before == after && (attempt == 0 || stalled_at == Some(before)) {
                stalled_at = Some(before);
            } else {
                stalled_at = None;
            }
            std::hint::spin_loop();
        }

        if stalled_at.is_some() {
            SlotRead::Value(last.0, last.1)
        } else {
            SlotRead::Contended
        }
    }

    /// Whether nothing has been written yet.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.read_timestamp(self.write_cursor()) == 0
    }

    /// Whether the ring has gone round at least once: the slot after the
    /// newest one holds data.
    #[must_use]
    pub fn has_wrapped(&self) -> bool {
        let slot_count = self.slot_count();
        if slot_count < 2 {
            return false;
        }
        let next = (self.write_cursor() + 1) % slot_count;
        self.read_timestamp(next) != 0
    }

    /// The timestamp of the newest write, if there is one.
    #[must_use]
    pub fn newest_timestamp(&self) -> Option<u64> {
        let timestamp = self.read_timestamp(self.write_cursor());
        (timestamp != 0).then_some(timestamp)
    }

    /// The timestamp of the oldest slot that holds data, if there is one.
    ///
    /// Scans forward from the slot after the newest. That finds the oldest
    /// whether or not the ring has wrapped, so nothing has to be remembered
    /// from an earlier look at the slab.
    #[must_use]
    pub fn oldest_timestamp(&self) -> Option<u64> {
        let cursor = self.write_cursor();
        let slot_count = self.slot_count();
        (1..=slot_count)
            .map(|offset| self.read_timestamp((cursor + offset) % slot_count))
            .find(|&timestamp| timestamp != 0)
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
    mmap: Mmap,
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

        // SAFETY: The file is open for reading. Another process may change it
        // while it is mapped. That is sound here because nothing takes a
        // reference to the mapped bytes: the `Mmap` is kept only to own the
        // mapping, and every load goes through `SlabRef`'s raw-pointer
        // volatile loads.
        let mmap = unsafe {
            Mmap::map(&file).map_err(|e| SlabIoError::ReadFailed {
                path: path_str.clone(),
                offset: 0,
                source: e,
            })?
        };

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
/// Every method that changes the slab takes `&mut self`, and every method
/// that takes `&self` only loads, so the compiler's own `Send` and `Sync` for
/// the fields are right and no manual implementation is needed.
#[derive(Debug)]
pub struct Slab {
    /// The memory-mapped file.
    mmap: MmapMut,
    /// The slab's fixed shape, as read when it was opened or created.
    geometry: Geometry,
    /// Layout information for offset calculations.
    layout: SlabLayout,
    /// Path to the slab file (for error reporting).
    path: String,
    /// The write sequence, as last stored to the header. Kept here so that a
    /// write stores it without loading it first.
    write_seq: u64,
}

impl Slab {
    /// Creates a new slab file with the specified parameters.
    ///
    /// The file must not exist. An existing slab is never truncated or
    /// overwritten, because another process may have it mapped.
    ///
    /// # Errors
    ///
    /// Returns an error if the path exists, or if the file cannot be
    /// created, sized or mapped.
    pub fn create<P: AsRef<Path>>(
        path: P,
        schema_hash: u64,
        slot_count: u32,
        max_series: u32,
        interval_ns: u64,
    ) -> Result<Self> {
        let path = path.as_ref();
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
        let layout = SlabLayout::new(slot_count, max_series);

        let file = OpenOptions::new()
            .create_new(true)
            .read(true)
            .write(true)
            .open(path)
            .map_err(write_failed)?;
        file.set_len(layout.file_size as u64)
            .map_err(write_failed)?;

        // SAFETY: The file was just created by this call with the size the
        // layout needs. No other process can have a valid view of it yet: its
        // magic bytes are still zero.
        let mmap = unsafe { MmapMut::map_mut(&file).map_err(write_failed)? };

        let mut slab = Self {
            mmap,
            geometry,
            layout,
            path: path_str,
            write_seq: 0,
        };
        slab.initialize();
        Ok(slab)
    }

    /// Fills in a new, zeroed slab file. The magic bytes go in last, so that a
    /// file which is only partly initialized is not taken for a slab.
    fn initialize(&mut self) {
        let geometry = self.geometry;
        self.cell_u64(field::SCHEMA_HASH)
            .store(geometry.schema_hash, Ordering::Relaxed);
        self.cell_u32(field::SLOT_COUNT)
            .store(geometry.slot_count, Ordering::Relaxed);
        self.cell_u32(field::MAX_SERIES)
            .store(geometry.max_series, Ordering::Relaxed);
        self.cell_u64(field::INTERVAL_NS)
            .store(geometry.interval_ns, Ordering::Relaxed);
        // The cursor, series count and write sequence start at zero, which a
        // new file already holds.

        for series_id in 0..geometry.max_series {
            let offset = self.layout.directory_offset(series_id);
            self.cell_u32(offset).store(u32::MAX, Ordering::Relaxed);
        }

        // Timestamps start at zero, which a new file already holds. Values
        // start as NaN.
        let nan_bits = f64::NAN.to_bits();
        for series_column in 0..geometry.max_series {
            for slot_index in 0..geometry.slot_count {
                let offset = self.layout.value_offset(slot_index, series_column);
                self.cell_u64(offset).store(nan_bits, Ordering::Relaxed);
            }
        }

        self.cell_u32(field::VERSION)
            .store(SLAB_VERSION, Ordering::Relaxed);
        self.cell_u32(field::MAGIC)
            .store(u32::from_ne_bytes(SLAB_MAGIC), Ordering::Release);
    }

    /// Opens an existing slab file for writing.
    ///
    /// # Errors
    ///
    /// Returns an error if the file cannot be opened read-write, is not a
    /// slab, or has a size its header does not imply.
    pub fn open<P: AsRef<Path>>(path: P) -> Result<Self> {
        let path = path.as_ref();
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

        // SAFETY: The file is open read-write. Readers in other processes may
        // have it mapped; nothing here takes a reference to the mapped bytes.
        let mmap = unsafe { MmapMut::map_mut(&file).map_err(read_failed)? };

        // SAFETY: The pointer and length are those of the live mapping.
        let (geometry, layout) = unsafe { check_mapping(mmap.as_ptr(), mmap.len(), &path_str)? };

        let mut slab = Self {
            mmap,
            geometry,
            layout,
            path: path_str,
            write_seq: 0,
        };
        slab.adopt_for_writing();

        Ok(slab)
    }

    /// Takes over an existing slab as its writer.
    ///
    /// A sequence left odd means the last writer stopped inside a write. It
    /// is made even, so that readers stop treating the slot as in progress.
    fn adopt_for_writing(&mut self) {
        self.write_seq = self.view().write_seq();
        if self.write_seq & 1 == 1 {
            self.end_write();
        }
    }

    /// The `u32` at `offset`, as an atomic to store through.
    ///
    /// Callers pass the offset of a `u32` header field or of a series
    /// directory entry.
    #[inline]
    fn cell_u32(&mut self, offset: usize) -> &AtomicU32 {
        assert!(offset.is_multiple_of(4) && offset + 4 <= self.mmap.len());
        // SAFETY: The assertion puts the whole u32 inside the mapping and the
        // page-aligned base makes it 4-byte aligned. The mapping is
        // read-write, so it is valid for the reads and writes `from_ptr`
        // requires, for as long as `self` is borrowed.
        unsafe { AtomicU32::from_ptr(self.mmap.as_mut_ptr().add(offset).cast()) }
    }

    /// The `u64` at `offset`, as an atomic to store through.
    ///
    /// Callers pass the offset of a `u64` header field, a timestamp or a
    /// value.
    #[inline]
    fn cell_u64(&mut self, offset: usize) -> &AtomicU64 {
        assert!(offset.is_multiple_of(8) && offset + 8 <= self.mmap.len());
        // SAFETY: As in cell_u32, for an 8-byte aligned u64.
        unsafe { AtomicU64::from_ptr(self.mmap.as_mut_ptr().add(offset).cast()) }
    }

    /// Marks the start of a change to the slab that a reader in another
    /// process must not see half of. Pair with [`Slab::end_write`].
    ///
    /// The sequence becomes odd. The fence keeps the stores that follow from
    /// becoming visible before it on machines that reorder stores.
    #[inline]
    pub fn begin_write(&mut self) {
        self.write_seq = self.write_seq.wrapping_add(1);
        let seq = self.write_seq;
        self.cell_u64(field::WRITE_SEQ)
            .store(seq, Ordering::Relaxed);
        fence(Ordering::Release);
    }

    /// Marks the end of a change started with [`Slab::begin_write`]. The
    /// sequence becomes even again, after everything stored since.
    #[inline]
    pub fn end_write(&mut self) {
        self.write_seq = self.write_seq.wrapping_add(1);
        let seq = self.write_seq;
        self.cell_u64(field::WRITE_SEQ)
            .store(seq, Ordering::Release);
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

    /// Updates the write cursor position.
    pub fn set_write_cursor(&mut self, pos: u32) {
        self.cell_u32(field::WRITE_CURSOR)
            .store(pos, Ordering::Relaxed);
    }

    /// Returns the number of registered series.
    pub fn series_count(&self) -> u32 {
        self.view().series_count()
    }

    /// Updates the number of registered series.
    pub fn set_series_count(&mut self, count: u32) {
        self.cell_u32(field::SERIES_COUNT)
            .store(count, Ordering::Relaxed);
    }

    /// Writes a timestamp to the specified slot.
    ///
    /// `slot_index` must be below `slot_count`.
    pub fn write_timestamp(&mut self, slot_index: u32, timestamp: u64) {
        let offset = self.layout.timestamp_offset(slot_index);
        self.cell_u64(offset).store(timestamp, Ordering::Relaxed);
    }

    /// Reads a timestamp from the specified slot: 0 if it was never written.
    ///
    /// `slot_index` must be below `slot_count`.
    pub fn read_timestamp(&self, slot_index: u32) -> u64 {
        self.view().read_timestamp(slot_index)
    }

    /// Writes a value to the specified slot and series column.
    ///
    /// Both indices must be in bounds.
    pub fn write_value(&mut self, slot_index: u32, series_column: u32, value: f64) {
        let offset = self.layout.value_offset(slot_index, series_column);
        self.cell_u64(offset)
            .store(value.to_bits(), Ordering::Relaxed);
    }

    /// Reads a value from the specified slot and series column: NaN if it
    /// was never written.
    ///
    /// Both indices must be in bounds.
    pub fn read_value(&self, slot_index: u32, series_column: u32) -> f64 {
        self.view().read_value(slot_index, series_column)
    }

    /// Resets the first `columns` value columns of a slot to NaN.
    ///
    /// A ring buffer calls this when a slot is reused for a new interval, so
    /// that a series which is not written this time does not keep the value
    /// it held one lap earlier.
    ///
    /// `slot_index` must be below `slot_count` and `columns` at most
    /// `max_series`.
    pub fn clear_slot(&mut self, slot_index: u32, columns: u32) {
        for series_column in 0..columns {
            self.write_value(slot_index, series_column, f64::NAN);
        }
    }

    /// Gets the column for a series from the series directory.
    ///
    /// Returns `None` if the series ID is out of range or has no column.
    pub fn get_series_column(&self, series_id: u32) -> Option<u32> {
        if series_id >= self.max_series() {
            return None;
        }
        let offset = self.layout.directory_offset(series_id);
        // SAFETY: series_id is below max_series, so the entry is inside the
        // series directory, which is inside the mapping and 4-byte aligned.
        let column = unsafe { load_u32(self.mmap.as_ptr(), offset) };
        (column != u32::MAX).then_some(column)
    }

    /// Sets the column for a series in the series directory.
    ///
    /// `series_id` must be below `max_series`.
    pub fn set_series_column(&mut self, series_id: u32, column: u32) {
        let offset = self.layout.directory_offset(series_id);
        self.cell_u32(offset).store(column, Ordering::Relaxed);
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn test_slab_layout() {
        let layout = SlabLayout::new(1000, 10);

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
        let slab = Slab::create(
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
        let slab = Slab::open(&slab_path).unwrap();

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

        let mut slab = Slab::create(&slab_path, 0x1234567890abcdef, 100, 5, 1_000_000_000).unwrap();

        // Update cursor and series count
        slab.set_write_cursor(42);
        slab.set_series_count(3);

        assert_eq!(slab.write_cursor(), 42);
        assert_eq!(slab.series_count(), 3);

        drop(slab);

        // Verify persistence
        let slab = Slab::open(&slab_path).unwrap();
        assert_eq!(slab.write_cursor(), 42);
        assert_eq!(slab.series_count(), 3);
    }

    #[test]
    fn test_timestamp_operations() {
        let temp_dir = tempfile::tempdir().unwrap();
        let slab_path = temp_dir.path().join("test.slab");

        let mut slab = Slab::create(&slab_path, 0x1234567890abcdef, 100, 5, 1_000_000_000).unwrap();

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

        let mut slab = Slab::create(&slab_path, 0x1234567890abcdef, 100, 5, 1_000_000_000).unwrap();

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

        let mut slab = Slab::create(&slab_path, 0x1234567890abcdef, 100, 5, 1_000_000_000).unwrap();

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

        let result = Slab::open(&slab_path);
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

        let result = Slab::open(&slab_path);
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
        assert_eq!(HEADER_SIZE, 64);
    }

    #[test]
    fn test_header_bytes_on_disk() {
        let temp_dir = tempfile::tempdir().unwrap();
        let path = temp_dir.path().join("bytes.slab");
        let mut slab = Slab::create(&path, 0x1122_3344_5566_7788, 10, 3, 1_000_000_000).unwrap();
        slab.set_write_cursor(7);
        slab.set_series_count(2);
        slab.begin_write();
        slab.end_write();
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
        assert!(bytes[48..64].iter().all(|&b| b == 0));
        // Directory: three empty entries, then 4 bytes of padding.
        assert!(bytes[64..76].iter().all(|&b| b == 0xff));
        assert!(bytes[76..80].iter().all(|&b| b == 0));
    }

    #[test]
    fn test_create_refuses_an_existing_file() {
        let temp_dir = tempfile::tempdir().unwrap();
        let path = temp_dir.path().join("twice.slab");
        let mut slab = Slab::create(&path, 1, 10, 4, 1_000_000_000).unwrap();
        slab.write_timestamp(3, 42);
        let view = SlabView::open(&path).unwrap();

        // A second create must not truncate the file under the mapping.
        assert!(Slab::create(&path, 1, 10, 4, 1_000_000_000).is_err());
        assert_eq!(view.view().read_timestamp(3), 42);
        assert_eq!(std::fs::metadata(&path).unwrap().len(), 64 + 16 + 80 + 320);
    }

    #[test]
    fn test_a_partly_initialized_file_is_not_a_slab() {
        // What a crash during create leaves: the right size, no magic yet.
        let temp_dir = tempfile::tempdir().unwrap();
        let path = temp_dir.path().join("partial.slab");
        drop(Slab::create(&path, 1, 10, 4, 1_000_000_000).unwrap());
        patch_header(&path, field::MAGIC, &[0; 4]);

        assert!(Slab::open(&path).is_err());
        assert!(SlabView::open(&path).is_err());
    }

    #[test]
    fn test_read_only_view_loads_everything_a_writer_stores() {
        let temp_dir = tempfile::tempdir().unwrap();
        let path = temp_dir.path().join("view.slab");
        let mut slab = Slab::create(&path, 9, 10, 3, 1_000_000_000).unwrap();
        let view = SlabView::open(&path).unwrap();
        assert_eq!(view.view().geometry(), slab.geometry());

        // Stored after the view was mapped, through the writer's atomics.
        slab.begin_write();
        slab.write_timestamp(9, 77);
        slab.write_value(9, 2, 2.5);
        slab.set_write_cursor(9);
        slab.end_write();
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

    #[test]
    fn test_write_seq_is_odd_only_inside_a_write() {
        let temp_dir = tempfile::tempdir().unwrap();
        let path = temp_dir.path().join("seq.slab");
        let mut slab = Slab::create(&path, 1, 10, 4, 1_000_000_000).unwrap();
        let view = SlabView::open(&path).unwrap();
        let seq = |view: &SlabView| view.view().write_seq();

        assert_eq!(seq(&view), 0);
        slab.begin_write();
        assert_eq!(seq(&view), 1);
        slab.write_timestamp(3, 42);
        slab.write_value(3, 0, 1.5);
        slab.end_write();
        assert_eq!(seq(&view), 2);

        assert_eq!(view.view().read_slot(3, 0), SlotRead::Value(42, 1.5));
    }

    #[test]
    fn test_reader_returns_a_slot_whose_writer_stopped_mid_write() {
        let temp_dir = tempfile::tempdir().unwrap();
        let path = temp_dir.path().join("stalled.slab");
        let mut slab = Slab::create(&path, 1, 10, 4, 1_000_000_000).unwrap();
        slab.write_timestamp(3, 42);
        slab.write_value(3, 0, 1.5);
        // The writer stops here, inside a write, and never comes back.
        slab.begin_write();

        let view = SlabView::open(&path).unwrap();
        assert_eq!(view.view().read_slot(3, 0), SlotRead::Value(42, 1.5));

        // The next writer to open the slab closes the write.
        drop(slab);
        let slab = Slab::open(&path).unwrap();
        assert_eq!(slab.view().write_seq(), 2);
    }

    #[test]
    fn test_other_versions_are_refused() {
        for version in [1, SLAB_VERSION + 1] {
            let temp_dir = tempfile::tempdir().unwrap();
            let path = temp_dir.path().join("other.slab");
            drop(Slab::create(&path, 1, 10, 4, 1_000_000_000).unwrap());
            patch_header(&path, VERSION_OFFSET, &version.to_ne_bytes());

            let error = Slab::open(&path).unwrap_err().to_string();
            assert!(error.contains("created again"), "{error}");
            assert!(SlabView::open(&path).is_err());
        }
    }

    #[test]
    fn test_data_is_aligned_for_any_series_limit() {
        for max_series in 1..=9 {
            let layout = SlabLayout::new(10, max_series);
            assert!(layout.timestamp_column_offset >= HEADER_SIZE + max_series as usize * 4);
            assert_eq!(layout.timestamp_column_offset % DATA_ALIGN, 0);
            assert_eq!(layout.value_columns_offset % DATA_ALIGN, 0);
            for column in 0..max_series {
                assert_eq!(layout.value_column_offset(column) % DATA_ALIGN, 0);
            }
        }
        // An odd limit leaves 4 bytes of padding after the directory.
        assert_eq!(SlabLayout::new(10, 3).timestamp_column_offset, 80);
        assert_eq!(SlabLayout::new(10, 4).timestamp_column_offset, 80);
    }

    #[test]
    fn test_odd_series_limit_round_trips() {
        let temp_dir = tempfile::tempdir().unwrap();
        let path = temp_dir.path().join("odd.slab");
        let mut slab = Slab::create(&path, 1, 10, 3, 1_000_000_000).unwrap();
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
                Slab::create(&slab_path, 0x1234567890abcdef, 10, 3, 1_000_000_000).unwrap();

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
            let slab = Slab::open(&slab_path).unwrap();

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
