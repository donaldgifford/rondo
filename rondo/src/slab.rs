//! Memory-mapped slab file format for Rondo time-series storage.
//!
//! This module implements the core storage format for time-series data in Rondo.
//! Slabs are memory-mapped files containing a ring buffer of time-series samples
//! arranged in columnar format for optimal cache performance.
//!
//! # File Format
//!
//! ```text
//! [0..64)        Header (SlabHeader)
//! [64..64+N)     Series directory (N = max_series * 4 bytes)
//! [64+N..)       Data region (columnar: timestamps then per-series f64 values)
//! ```
//!
//! # Safety
//!
//! This module uses unsafe operations for direct memory access to the mmap'd
//! region. All unsafe blocks are documented and bounds-checked during slab
//! creation/opening. The hot path write operations assume valid indices for
//! maximum performance.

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

/// Header structure for slab files.
///
/// This header is written at the beginning of each slab file and contains
/// metadata about the slab's configuration and current state. The repr(C)
/// layout ensures consistent binary format across platforms.
#[repr(C)]
#[derive(Debug, Clone)]
struct SlabHeader {
    /// Magic bytes for file type identification.
    magic: [u8; 4],
    /// Slab format version number.
    version: u32,
    /// Hash of the schema configuration.
    schema_hash: u64,
    /// Number of time slots in the ring buffer.
    slot_count: u32,
    /// Maximum number of series columns.
    max_series: u32,
    /// Sample interval in nanoseconds.
    interval_ns: u64,
    /// Current write cursor position.
    write_cursor: u32,
    /// Number of currently registered series.
    series_count: u32,
    /// Write sequence: odd while the writer is changing a slot, even otherwise.
    /// A reader in another process loads it before and after reading a slot and
    /// reads again if it was odd or changed.
    write_seq: u64,
    /// Reserved space for future use (padding to 64 bytes).
    _reserved: [u8; 8],
}

impl SlabHeader {
    /// Creates a new slab header with the given configuration.
    fn new(schema_hash: u64, slot_count: u32, max_series: u32, interval_ns: u64) -> Self {
        Self {
            magic: SLAB_MAGIC,
            version: SLAB_VERSION,
            schema_hash,
            slot_count,
            max_series,
            interval_ns,
            write_cursor: 0,
            series_count: 0,
            write_seq: 0,
            _reserved: [0; 8],
        }
    }

    /// Validates the header magic and version.
    ///
    /// # Errors
    ///
    /// Returns [`SlabIoError::CorruptedSlab`] if the header is invalid.
    fn validate(&self, path: &str) -> Result<()> {
        if self.magic != SLAB_MAGIC {
            return Err(SlabIoError::CorruptedSlab {
                path: path.to_string(),
                reason: format!(
                    "invalid magic bytes: expected {:?}, found {:?}",
                    SLAB_MAGIC, self.magic
                ),
            }
            .into());
        }

        if self.version != SLAB_VERSION {
            return Err(SlabIoError::CorruptedSlab {
                path: path.to_string(),
                reason: format!(
                    "unsupported slab format version {} (this build reads version {}); \
                     a store made by another version of rondo has to be created again",
                    self.version, SLAB_VERSION
                ),
            }
            .into());
        }

        Ok(())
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
}

/// Checks that a mapping holds a slab: a valid header, and exactly the size
/// its header implies. Returns the layout.
fn check_mapping(bytes: &[u8], path: &str) -> Result<SlabLayout> {
    if bytes.len() < HEADER_SIZE {
        return Err(SlabIoError::CorruptedSlab {
            path: path.to_string(),
            reason: format!(
                "file too small: {} bytes, expected at least {}",
                bytes.len(),
                HEADER_SIZE
            ),
        }
        .into());
    }

    // SAFETY: The mapping is at least HEADER_SIZE bytes, and a mapping starts on
    // a page boundary, which is aligned for SlabHeader.
    let header = unsafe { ptr::read(bytes.as_ptr() as *const SlabHeader) };
    header.validate(path)?;

    let layout = SlabLayout::new(header.slot_count, header.max_series);
    if bytes.len() != layout.file_size {
        return Err(SlabIoError::CorruptedSlab {
            path: path.to_string(),
            reason: format!(
                "file size mismatch: {} bytes, expected {}",
                bytes.len(),
                layout.file_size
            ),
        }
        .into());
    }

    Ok(layout)
}

/// The timestamp or value at `offset` in a mapping, as an atomic.
///
/// Timestamps and values are only ever touched through this. A writer in one
/// process and readers in others access the same bytes at the same time;
/// atomic access is what makes that defined. A relaxed load or store is the
/// same instruction as a plain one.
///
/// # Safety
///
/// `base` must be the start of a live slab mapping and `offset` the offset of
/// an entry of the timestamp column or of a value column inside it. To store
/// through the result, the mapping must be writable.
#[inline]
unsafe fn data_cell<'a>(base: *const u8, offset: usize) -> &'a AtomicU64 {
    debug_assert!(offset.is_multiple_of(DATA_ALIGN));
    // SAFETY: The caller guarantees the entry is inside the mapping. It is
    // 8-byte aligned: the mapping starts on a page boundary, the data region
    // on a multiple of 8 (SlabLayout::new), and entries are 8 bytes.
    unsafe { AtomicU64::from_ptr(base.add(offset).cast_mut().cast()) }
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
/// ([`SlabView::view`]). Every load is atomic and no reference to the data is
/// handed out, because it may change while another process writes.
#[derive(Debug, Clone, Copy)]
pub struct SlabRef<'a> {
    base: *const u8,
    layout: SlabLayout,
    _mapping: PhantomData<&'a [u8]>,
}

impl SlabRef<'_> {
    /// The header field at `offset`, as an atomic.
    #[inline]
    fn header_u32(&self, offset: usize) -> u32 {
        // SAFETY: `offset` is a u32 field's offset inside the header, which
        // check_mapping found in bounds. The mapping is page aligned and the
        // field 4-byte aligned. Concurrent stores by a writer are atomic or
        // plain aligned stores of the same width.
        unsafe { AtomicU32::from_ptr(self.base.add(offset).cast_mut().cast()) }
            .load(Ordering::Relaxed)
    }

    /// The header field at `offset`, as an atomic.
    #[inline]
    fn header_u64(&self, offset: usize) -> u64 {
        // SAFETY: As in header_u32, for an 8-byte aligned u64 field.
        unsafe { AtomicU64::from_ptr(self.base.add(offset).cast_mut().cast()) }
            .load(Ordering::Relaxed)
    }

    /// Returns the slab format version.
    #[must_use]
    pub fn version(&self) -> u32 {
        self.header_u32(std::mem::offset_of!(SlabHeader, version))
    }

    /// Returns the schema hash from the header.
    #[must_use]
    pub fn schema_hash(&self) -> u64 {
        self.header_u64(std::mem::offset_of!(SlabHeader, schema_hash))
    }

    /// Returns the number of time slots in the ring buffer.
    #[must_use]
    pub fn slot_count(&self) -> u32 {
        self.header_u32(std::mem::offset_of!(SlabHeader, slot_count))
    }

    /// Returns the maximum number of series columns.
    #[must_use]
    pub fn max_series(&self) -> u32 {
        self.header_u32(std::mem::offset_of!(SlabHeader, max_series))
    }

    /// Returns the sample interval in nanoseconds.
    #[must_use]
    pub fn interval_ns(&self) -> u64 {
        self.header_u64(std::mem::offset_of!(SlabHeader, interval_ns))
    }

    /// Returns the write cursor: the slot of the newest write.
    #[must_use]
    pub fn write_cursor(&self) -> u32 {
        self.header_u32(std::mem::offset_of!(SlabHeader, write_cursor))
    }

    /// Returns the number of registered series.
    #[must_use]
    pub fn series_count(&self) -> u32 {
        self.header_u32(std::mem::offset_of!(SlabHeader, series_count))
    }

    /// The write sequence, as an atomic.
    #[inline]
    fn write_seq(&self) -> &AtomicU64 {
        // SAFETY: As in header_u64. The reference lives as long as the mapping.
        unsafe {
            AtomicU64::from_ptr(
                self.base
                    .add(std::mem::offset_of!(SlabHeader, write_seq))
                    .cast_mut()
                    .cast(),
            )
        }
    }

    /// Reads a slot's timestamp. `slot_index` must be below `slot_count`.
    #[inline]
    #[must_use]
    pub fn read_timestamp(&self, slot_index: u32) -> u64 {
        let offset = self.layout.timestamp_column_offset + (slot_index as usize * TIMESTAMP_SIZE);
        // SAFETY: The offset is an entry of the timestamp column for an
        // in-bounds slot.
        unsafe { data_cell(self.base, offset) }.load(Ordering::Relaxed)
    }

    /// Reads one series' value in a slot. Both indices must be in bounds.
    #[inline]
    #[must_use]
    pub fn read_value(&self, slot_index: u32, series_column: u32) -> f64 {
        let offset =
            self.layout.value_column_offset(series_column) + (slot_index as usize * VALUE_SIZE);
        // SAFETY: The offset is an entry of a value column for in-bounds
        // indices.
        f64::from_bits(unsafe { data_cell(self.base, offset) }.load(Ordering::Relaxed))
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
    #[must_use]
    pub fn read_slot(&self, slot_index: u32, series_column: u32) -> SlotRead {
        let seq = self.write_seq();
        let mut stalled_at = None;
        let mut last = (0, f64::NAN);
        for attempt in 0..READ_RETRIES {
            let before = seq.load(Ordering::Acquire);
            last = (
                self.read_timestamp(slot_index),
                self.read_value(slot_index, series_column),
            );
            fence(Ordering::Acquire);
            let after = seq.load(Ordering::Relaxed);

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
/// The files are opened without write access, so a reader needs only read
/// permission and cannot damage the store. The mapping is shared: what the
/// writer stores shows up here without the reader doing anything.
#[derive(Debug)]
pub struct SlabView {
    mmap: Mmap,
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
        // while it is mapped; every load goes through SlabRef, which loads
        // atomically and never holds a reference to the data.
        let mmap = unsafe {
            Mmap::map(&file).map_err(|e| SlabIoError::ReadFailed {
                path: path_str.clone(),
                offset: 0,
                source: e,
            })?
        };

        let layout = check_mapping(&mmap, &path_str)?;

        Ok(Self {
            mmap,
            layout,
            path: path_str,
        })
    }

    /// Returns a view for reading the slab.
    #[must_use]
    pub fn view(&self) -> SlabRef<'_> {
        SlabRef {
            base: self.mmap.as_ptr(),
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

/// Memory-mapped slab file for storing time-series data.
///
/// A slab contains a ring buffer of time-series samples arranged in columnar
/// format. Data is stored in a memory-mapped file for persistence and
/// zero-copy access.
///
/// # Thread Safety
///
/// Slab is designed for single-writer, multiple-reader access patterns.
/// The memory mapping is `Send + Sync` safe as long as writes are properly
/// coordinated by the caller.
#[derive(Debug)]
pub struct Slab {
    /// Memory mapping of the slab file.
    mmap: MmapMut,
    /// Pre-computed layout information for fast offset calculations.
    layout: SlabLayout,
    /// Path to the slab file (for error reporting).
    path: String,
    /// The write sequence, as last stored to the header. Kept here so that a
    /// write stores it without loading it first.
    write_seq: u64,
}

// SAFETY: Slab is designed for single-writer access patterns with proper
// external synchronization. The memory mapping itself is thread-safe.
unsafe impl Send for Slab {}

// SAFETY: Slab uses memory-mapped files which are safe to share across threads.
// All access is through validated offsets and the single-writer pattern ensures
// no data races. Read operations are naturally thread-safe.
unsafe impl Sync for Slab {}

impl Slab {
    /// Creates a new slab file with the specified configuration.
    ///
    /// The file is pre-allocated to the exact size needed and initialized
    /// with appropriate defaults (NaN for data values, zero for metadata).
    ///
    /// # Arguments
    ///
    /// * `path` - Path where the slab file should be created
    /// * `schema_hash` - Hash of the schema configuration
    /// * `slot_count` - Number of time slots in the ring buffer
    /// * `max_series` - Maximum number of series that can be stored
    /// * `interval_ns` - Sample interval in nanoseconds
    ///
    /// # Errors
    ///
    /// Returns [`SlabIoError`] if file creation or memory mapping fails.
    ///
    /// # Examples
    ///
    /// ```rust,no_run
    /// use rondo::slab::Slab;
    ///
    /// # fn main() -> Result<(), Box<dyn std::error::Error>> {
    /// let slab = Slab::create(
    ///     "data.slab",
    ///     0x1234567890abcdef,
    ///     3600,  // 1 hour of 1-second samples
    ///     100,   // Up to 100 series
    ///     1_000_000_000, // 1 second interval
    /// )?;
    /// # Ok(())
    /// # }
    /// ```
    pub fn create<P: AsRef<Path>>(
        path: P,
        schema_hash: u64,
        slot_count: u32,
        max_series: u32,
        interval_ns: u64,
    ) -> Result<Self> {
        let path = path.as_ref();
        let path_str = path.to_string_lossy().to_string();

        // Compute layout
        let layout = SlabLayout::new(slot_count, max_series);

        // Create and pre-allocate the file
        let file = OpenOptions::new()
            .create(true)
            .truncate(true)
            .read(true)
            .write(true)
            .open(path)
            .map_err(|e| SlabIoError::WriteFailed {
                path: path_str.clone(),
                offset: 0,
                source: e,
            })?;

        file.set_len(layout.file_size as u64)
            .map_err(|e| SlabIoError::WriteFailed {
                path: path_str.clone(),
                offset: 0,
                source: e,
            })?;

        // Memory map the file
        // SAFETY: The file was just created and has the correct size. We have exclusive
        // access to the file descriptor.
        let mut mmap = unsafe {
            MmapMut::map_mut(&file).map_err(|e| SlabIoError::WriteFailed {
                path: path_str.clone(),
                offset: 0,
                source: e,
            })?
        };

        // Initialize header
        let header = SlabHeader::new(schema_hash, slot_count, max_series, interval_ns);
        // SAFETY: The mmap is valid and large enough for SlabHeader. The pointer
        // is properly aligned for SlabHeader due to repr(C) and file start alignment.
        unsafe {
            ptr::write(mmap.as_mut_ptr() as *mut SlabHeader, header);
        }

        // Initialize series directory to zeros (invalid column indices)
        // SAFETY: series_dir_offset is computed from validated layout and is within mmap bounds.
        let series_dir_ptr = unsafe { mmap.as_mut_ptr().add(layout.series_dir_offset) as *mut u32 };
        for i in 0..max_series {
            // SAFETY: We're writing within the series directory region that was
            // pre-allocated. The index i is bounded by max_series.
            unsafe {
                ptr::write(series_dir_ptr.add(i as usize), u32::MAX);
            }
        }

        // Initialize data region with NaN values
        Self::initialize_data_region(&mut mmap, &layout, slot_count, max_series);

        let slab = Self {
            mmap,
            layout,
            path: path_str,
            write_seq: 0,
        };

        Ok(slab)
    }

    /// Opens an existing slab file.
    ///
    /// Validates the header and memory maps the file for access.
    ///
    /// # Arguments
    ///
    /// * `path` - Path to the existing slab file
    ///
    /// # Errors
    ///
    /// Returns [`SlabIoError`] if the file cannot be opened, is corrupted,
    /// or memory mapping fails.
    ///
    /// # Examples
    ///
    /// ```rust,no_run
    /// use rondo::slab::Slab;
    ///
    /// # fn main() -> Result<(), Box<dyn std::error::Error>> {
    /// let slab = Slab::open("existing.slab")?;
    /// println!("Opened slab with {} slots", slab.slot_count());
    /// # Ok(())
    /// # }
    /// ```
    pub fn open<P: AsRef<Path>>(path: P) -> Result<Self> {
        let path = path.as_ref();
        let path_str = path.to_string_lossy().to_string();

        // Open the file
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .open(path)
            .map_err(|e| SlabIoError::ReadFailed {
                path: path_str.clone(),
                offset: 0,
                source: e,
            })?;

        // Memory map the file
        // SAFETY: The file was successfully opened and we have read/write access.
        let mmap = unsafe {
            MmapMut::map_mut(&file).map_err(|e| SlabIoError::ReadFailed {
                path: path_str.clone(),
                offset: 0,
                source: e,
            })?
        };

        let layout = check_mapping(&mmap, &path_str)?;

        let mut slab = Self {
            mmap,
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
        self.write_seq = self.write_seq_atomic().load(Ordering::Relaxed);
        if self.write_seq & 1 == 1 {
            self.end_write();
        }
    }

    /// The header's write sequence, as an atomic.
    #[inline]
    fn write_seq_atomic(&self) -> &AtomicU64 {
        // SAFETY: The header is in bounds and the mapping page aligned, so the
        // field is a valid, aligned u64 for as long as the mapping lives.
        unsafe {
            AtomicU64::from_ptr(
                self.mmap
                    .as_ptr()
                    .add(std::mem::offset_of!(SlabHeader, write_seq))
                    .cast_mut()
                    .cast(),
            )
        }
    }

    /// Marks the start of a change to the slab that a reader in another
    /// process must not see half of. Pair with [`Slab::end_write`].
    ///
    /// The sequence becomes odd. The fence keeps the stores that follow from
    /// becoming visible before it on machines that reorder stores.
    #[inline]
    pub fn begin_write(&mut self) {
        self.write_seq = self.write_seq.wrapping_add(1);
        self.write_seq_atomic()
            .store(self.write_seq, Ordering::Relaxed);
        fence(Ordering::Release);
    }

    /// Marks the end of a change started with [`Slab::begin_write`]. The
    /// sequence becomes even again, after everything stored since.
    #[inline]
    pub fn end_write(&mut self) {
        self.write_seq = self.write_seq.wrapping_add(1);
        self.write_seq_atomic()
            .store(self.write_seq, Ordering::Release);
    }

    /// Returns a view for reading the slab.
    #[must_use]
    pub fn view(&self) -> SlabRef<'_> {
        SlabRef {
            base: self.mmap.as_ptr(),
            layout: self.layout,
            _mapping: PhantomData,
        }
    }

    /// Initializes the data region with NaN values.
    fn initialize_data_region(
        mmap: &mut MmapMut,
        layout: &SlabLayout,
        slot_count: u32,
        max_series: u32,
    ) {
        // Initialize timestamp column with zeros
        // SAFETY: timestamp_column_offset is computed from validated layout parameters.
        let timestamp_ptr =
            unsafe { mmap.as_mut_ptr().add(layout.timestamp_column_offset) as *mut u64 };
        for i in 0..slot_count {
            // SAFETY: We're writing within the pre-allocated timestamp column region.
            // The index i is bounded by slot_count.
            unsafe {
                ptr::write(timestamp_ptr.add(i as usize), 0);
            }
        }

        // Initialize value columns with NaN
        let nan_bits = f64::NAN.to_bits();
        for series in 0..max_series {
            let column_offset = layout.value_column_offset(series);
            // SAFETY: column_offset is computed from validated layout parameters.
            let column_ptr = unsafe { mmap.as_mut_ptr().add(column_offset) as *mut u64 };
            for i in 0..slot_count {
                // SAFETY: We're writing within the pre-allocated value column region.
                // Both series and i are bounded by their respective limits.
                unsafe {
                    ptr::write(column_ptr.add(i as usize), nan_bits);
                }
            }
        }
    }

    /// Returns the schema hash from the header.
    pub fn schema_hash(&self) -> u64 {
        // SAFETY: The slab was validated during open/create, ensuring the header is valid.
        let header = unsafe { ptr::read(self.mmap.as_ptr() as *const SlabHeader) };
        header.schema_hash
    }

    /// Returns the number of slots in the ring buffer.
    pub fn slot_count(&self) -> u32 {
        // SAFETY: The slab was validated during open/create, ensuring the header is valid.
        let header = unsafe { ptr::read(self.mmap.as_ptr() as *const SlabHeader) };
        header.slot_count
    }

    /// Returns the maximum number of series.
    pub fn max_series(&self) -> u32 {
        // SAFETY: The slab was validated during open/create, ensuring the header is valid.
        let header = unsafe { ptr::read(self.mmap.as_ptr() as *const SlabHeader) };
        header.max_series
    }

    /// Returns the sample interval in nanoseconds.
    pub fn interval_ns(&self) -> u64 {
        // SAFETY: The slab was validated during open/create, ensuring the header is valid.
        let header = unsafe { ptr::read(self.mmap.as_ptr() as *const SlabHeader) };
        header.interval_ns
    }

    /// Returns the current write cursor position.
    pub fn write_cursor(&self) -> u32 {
        // SAFETY: The slab was validated during open/create, ensuring the header is valid.
        let header = unsafe { ptr::read(self.mmap.as_ptr() as *const SlabHeader) };
        header.write_cursor
    }

    /// Sets the write cursor position.
    ///
    /// # Arguments
    ///
    /// * `pos` - New cursor position (must be < slot_count)
    ///
    /// # Safety
    ///
    /// The caller must ensure `pos` is within valid bounds. This is not
    /// checked for performance on the hot path.
    pub fn set_write_cursor(&mut self, pos: u32) {
        let header_ptr = self.mmap.as_mut_ptr() as *mut SlabHeader;
        // SAFETY: We're modifying only the write_cursor field of a properly
        // initialized SlabHeader. The pointer is valid as it points to the
        // start of our memory mapping.
        unsafe {
            ptr::write(&mut (*header_ptr).write_cursor, pos);
        }
    }

    /// Returns the current number of registered series.
    pub fn series_count(&self) -> u32 {
        // SAFETY: The slab was validated during open/create, ensuring the header is valid.
        let header = unsafe { ptr::read(self.mmap.as_ptr() as *const SlabHeader) };
        header.series_count
    }

    /// Sets the number of registered series.
    ///
    /// # Arguments
    ///
    /// * `count` - New series count (must be <= max_series)
    ///
    /// # Safety
    ///
    /// The caller must ensure `count` is within valid bounds.
    pub fn set_series_count(&mut self, count: u32) {
        let header_ptr = self.mmap.as_mut_ptr() as *mut SlabHeader;
        // SAFETY: We're modifying only the series_count field of a properly
        // initialized SlabHeader. The pointer is valid as it points to the
        // start of our memory mapping.
        unsafe {
            ptr::write(&mut (*header_ptr).series_count, count);
        }
    }

    /// Writes a timestamp to the specified slot.
    ///
    /// # Arguments
    ///
    /// * `slot_index` - Ring buffer slot index
    /// * `timestamp` - Timestamp value in nanoseconds
    ///
    /// # Safety
    ///
    /// The caller must ensure `slot_index` is within valid bounds
    /// (< slot_count). This is not checked for performance on the hot path.
    pub fn write_timestamp(&mut self, slot_index: u32, timestamp: u64) {
        let offset = self.layout.timestamp_column_offset + (slot_index as usize * TIMESTAMP_SIZE);
        // SAFETY: The caller guarantees slot_index is in bounds, so the offset
        // is an entry of the timestamp column. The mapping is writable.
        unsafe { data_cell(self.mmap.as_mut_ptr(), offset) }.store(timestamp, Ordering::Relaxed);
    }

    /// Reads a timestamp from the specified slot.
    ///
    /// # Arguments
    ///
    /// * `slot_index` - Ring buffer slot index
    ///
    /// # Returns
    ///
    /// The timestamp value, or 0 if the slot is uninitialized.
    ///
    /// # Safety
    ///
    /// The caller must ensure `slot_index` is within valid bounds.
    pub fn read_timestamp(&self, slot_index: u32) -> u64 {
        self.view().read_timestamp(slot_index)
    }

    /// Writes a value to the specified slot and series column.
    ///
    /// # Arguments
    ///
    /// * `slot_index` - Ring buffer slot index
    /// * `series_column` - Series column index
    /// * `value` - The f64 value to write
    ///
    /// # Safety
    ///
    /// The caller must ensure both `slot_index` and `series_column` are
    /// within valid bounds. This is not checked for performance on the hot path.
    pub fn write_value(&mut self, slot_index: u32, series_column: u32, value: f64) {
        let offset =
            self.layout.value_column_offset(series_column) + (slot_index as usize * VALUE_SIZE);
        // SAFETY: The caller guarantees both indices are in bounds, so the
        // offset is an entry of a value column. The mapping is writable.
        unsafe { data_cell(self.mmap.as_mut_ptr(), offset) }
            .store(value.to_bits(), Ordering::Relaxed);
    }

    /// Reads a value from the specified slot and series column.
    ///
    /// # Arguments
    ///
    /// * `slot_index` - Ring buffer slot index
    /// * `series_column` - Series column index
    ///
    /// # Returns
    ///
    /// The f64 value, or NaN if the slot is uninitialized.
    ///
    /// # Safety
    ///
    /// The caller must ensure both indices are within valid bounds.
    pub fn read_value(&self, slot_index: u32, series_column: u32) -> f64 {
        self.view().read_value(slot_index, series_column)
    }

    /// Resets the first `columns` value columns of a slot to NaN.
    ///
    /// A ring buffer calls this when a slot is reused for a new interval, so
    /// that a series which is not written this time does not keep the value
    /// it held one lap earlier.
    ///
    /// # Safety
    ///
    /// The caller must ensure `slot_index` is within valid bounds and
    /// `columns` is at most `max_series`.
    pub fn clear_slot(&mut self, slot_index: u32, columns: u32) {
        for series_column in 0..columns {
            self.write_value(slot_index, series_column, f64::NAN);
        }
    }

    /// Gets the column offset for a series from the series directory.
    ///
    /// # Arguments
    ///
    /// * `series_id` - The series ID to look up
    ///
    /// # Returns
    ///
    /// The column offset, or `None` if the series is not registered.
    pub fn get_series_column(&self, series_id: u32) -> Option<u32> {
        if series_id >= self.max_series() {
            return None;
        }

        let offset = self.layout.series_dir_offset + (series_id as usize * SERIES_DIR_ENTRY_SIZE);
        // SAFETY: The offset is computed from validated layout parameters
        // and series_id was bounds-checked above.
        let ptr = unsafe { self.mmap.as_ptr().add(offset) as *const u32 };
        // SAFETY: The pointer is valid and points to a properly aligned u32
        // within the series directory region.
        let column = unsafe { ptr::read(ptr) };

        if column == u32::MAX {
            None
        } else {
            Some(column)
        }
    }

    /// Sets the column offset for a series in the series directory.
    ///
    /// # Arguments
    ///
    /// * `series_id` - The series ID to register
    /// * `column` - The column offset to assign
    ///
    /// # Safety
    ///
    /// The caller must ensure `series_id` is within bounds.
    pub fn set_series_column(&mut self, series_id: u32, column: u32) {
        let offset = self.layout.series_dir_offset + (series_id as usize * SERIES_DIR_ENTRY_SIZE);
        // SAFETY: The offset is computed from validated layout parameters
        // and the caller guarantees series_id is in bounds.
        let ptr = unsafe { self.mmap.as_mut_ptr().add(offset) as *mut u32 };
        // SAFETY: The pointer is valid and points to a properly aligned u32
        // within the series directory region.
        unsafe {
            ptr::write(ptr, column);
        }
    }

    /// Syncs the memory mapping to disk.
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

    /// Returns the path to this slab file.
    pub fn path(&self) -> &str {
        &self.path
    }
}

impl Drop for Slab {
    fn drop(&mut self) {
        // Memory mapping is automatically unmapped by memmap2
        // No additional cleanup needed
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

    const VERSION_OFFSET: usize = std::mem::offset_of!(SlabHeader, version);
    const WRITE_SEQ_OFFSET: usize = std::mem::offset_of!(SlabHeader, write_seq);

    #[test]
    fn test_header_layout_is_stable() {
        // These offsets are the file format.
        assert_eq!(VERSION_OFFSET, 4);
        assert_eq!(std::mem::offset_of!(SlabHeader, write_cursor), 32);
        assert_eq!(std::mem::offset_of!(SlabHeader, series_count), 36);
        assert_eq!(WRITE_SEQ_OFFSET, 40);
        assert!(std::mem::size_of::<SlabHeader>() <= HEADER_SIZE);
    }

    #[test]
    fn test_write_seq_is_odd_only_inside_a_write() {
        let temp_dir = tempfile::tempdir().unwrap();
        let path = temp_dir.path().join("seq.slab");
        let mut slab = Slab::create(&path, 1, 10, 4, 1_000_000_000).unwrap();
        let view = SlabView::open(&path).unwrap();
        let seq = |view: &SlabView| view.view().write_seq().load(Ordering::Relaxed);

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
        assert_eq!(slab.view().write_seq().load(Ordering::Relaxed), 2);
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
