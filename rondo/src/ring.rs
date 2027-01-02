//! Ring buffer implementation for Rondo time-series storage.
//!
//! This module provides a higher-level ring buffer interface over the low-level
//! slab operations. It implements circular buffer semantics with automatic
//! slot computation from timestamps and efficient read/write operations.
//!
//! # Key Features
//!
//! - Zero-allocation write path using memory-mapped storage
//! - Automatic slot computation from timestamps
//! - Wraparound detection and handling for both reads and writes
//! - Lazy iterators for efficient range queries
//! - NaN sentinel values for unwritten slots
//!
//! # Design
//!
//! The ring buffer is a thin wrapper around a `Slab` that adds ring semantics:
//! - Slot computation: `slot_index = (timestamp_ns / interval_ns) % slot_count`
//! - Write cursor tracks the newest written slot
//! - Wraparound detection enables proper read ordering
//! - NaN values indicate unwritten or missing data

use crate::error::{QueryError, RecordError, Result};
use crate::slab::{Slab, SlabRef, SlotRead};

/// A ring buffer wrapper around a slab that provides time-series semantics.
///
/// The ring buffer automatically maps timestamps to slot indices and handles
/// circular buffer wraparound for both reads and writes. It owns the underlying
/// slab for the single-writer design.
///
/// # Thread Safety
///
/// RingBuffer is designed for single-writer, multiple-reader patterns.
/// The underlying slab provides the necessary memory safety guarantees.
#[derive(Debug)]
pub struct RingBuffer {
    /// The underlying memory-mapped slab.
    slab: Slab,
    /// Start of the interval retention is decided by: the latest interval
    /// ever committed, or 0 before any write. A write more than a lap
    /// before it is refused.
    newest_interval_start_ns: u64,
    /// Start of the interval of the row at the cursor, or 0 if there is
    /// none. A write at or after it becomes the row the cursor names; an
    /// earlier one fills in an older slot and leaves the cursor where it is.
    /// The same as `newest_interval_start_ns` except after a recovery that
    /// emptied the newest row.
    cursor_interval_start_ns: u64,
    /// Timestamp of the last write, or 0 before any write. A write with the
    /// same timestamp knows its slot is already prepared without reading it.
    prepared_timestamp_ns: u64,
}

impl RingBuffer {
    /// Creates a new ring buffer by taking ownership of a slab.
    ///
    /// # Arguments
    ///
    /// * `slab` - The slab to wrap with ring buffer semantics
    ///
    /// # Examples
    ///
    /// ```rust,no_run
    /// use rondo::slab::Slab;
    /// use rondo::ring::RingBuffer;
    ///
    /// # fn main() -> Result<(), Box<dyn std::error::Error>> {
    /// let lease = rondo::lease::WriterLease::acquire(".")?;
    /// let slab = Slab::create("data.slab", &lease, 0x1234, 3600, 100, 1_000_000_000)?;
    /// let ring = RingBuffer::new(slab);
    /// # Ok(())
    /// # }
    /// ```
    pub fn new(slab: Slab) -> Self {
        // Taken from the slab, which is all that is known of a ring that
        // was written before this process opened it.
        let interval_ns = slab.interval_ns();
        let view = slab.view();
        let newest_interval_start_ns = view.retention_newest() / interval_ns * interval_ns;
        let cursor_interval_start_ns =
            view.read_timestamp(view.cursor()) / interval_ns * interval_ns;

        Self {
            slab,
            newest_interval_start_ns,
            cursor_interval_start_ns,
            prepared_timestamp_ns: 0,
        }
    }

    /// Returns the underlying slab.
    pub fn slab(&self) -> &Slab {
        &self.slab
    }

    /// Returns a mutable reference to the underlying slab.
    pub fn slab_mut(&mut self) -> &mut Slab {
        &mut self.slab
    }

    /// Consumes the ring buffer and returns the underlying slab.
    pub fn into_slab(self) -> Slab {
        self.slab
    }

    /// Whether a write at `timestamp_ns` would be accepted as far as the
    /// ring's retention goes, without writing anything.
    ///
    /// [`RingBuffer::write`] and [`RingBuffer::write_batch`] make this same
    /// check. It is public so that a caller about to write to several rings
    /// can ask all of them first, and write to none if one refuses.
    ///
    /// # Errors
    ///
    /// Returns [`RecordError::Expired`] if the timestamp's interval is older
    /// than the ring keeps.
    #[inline]
    pub fn check_write(&self, timestamp_ns: u64) -> Result<()> {
        let (_, interval_start_ns) = self.locate(timestamp_ns);
        self.check_retained(timestamp_ns, interval_start_ns)
    }

    /// Refuses a timestamp from before the oldest interval the ring keeps.
    ///
    /// Its slot holds a newer row, possibly the newest. Writing it there
    /// would replace that row with an older one, and the cursor would no
    /// longer name the row with the latest interval, which is what readers
    /// and a reopened ring go by.
    #[inline]
    fn check_retained(&self, timestamp_ns: u64, interval_start_ns: u64) -> Result<()> {
        if interval_start_ns >= self.newest_interval_start_ns {
            return Ok(());
        }
        let behind = (self.newest_interval_start_ns - interval_start_ns) / self.slab.interval_ns();
        if behind < u64::from(self.slab.slot_count()) {
            return Ok(());
        }
        Err(RecordError::Expired {
            timestamp: timestamp_ns,
            newest_interval_start: self.newest_interval_start_ns,
            slot_count: self.slab.slot_count(),
        }
        .into())
    }

    /// Computes the slot for a timestamp, and the start of its interval.
    #[inline]
    #[allow(clippy::cast_possible_truncation)] // Result is bounded by slot_count (u32)
    fn locate(&self, timestamp_ns: u64) -> (u32, u64) {
        let interval_ns = self.slab.interval_ns();
        let interval_index = timestamp_ns / interval_ns;
        let slot_index = (interval_index % u64::from(self.slab.slot_count())) as u32;
        (slot_index, interval_index * interval_ns)
    }

    /// Refuses a column the slab does not have.
    #[inline]
    fn check_column(&self, series_column: u32) -> Result<()> {
        let max_series = self.slab.max_series();
        if series_column < max_series {
            Ok(())
        } else {
            Err(RecordError::InvalidColumn {
                column: series_column,
                max_series,
            }
            .into())
        }
    }

    /// How many columns of a slot have to be reset before a write at
    /// `timestamp_ns`, in the interval that starts at `interval_start_ns`.
    /// Zero if none.
    ///
    /// A slot is reused once per lap of the ring. If it still holds another
    /// interval's data, every series column is reset first; otherwise a series
    /// that is not written this lap would be read back with the value it had
    /// one lap earlier, under the new timestamp.
    ///
    /// The cost is one store per column, once per interval. A write with the
    /// timestamp of the write before it, which is how a set of series is
    /// recorded, pays one compare.
    #[inline]
    fn stale_columns(&mut self, slot_index: u32, timestamp_ns: u64, interval_start_ns: u64) -> u32 {
        if timestamp_ns == self.prepared_timestamp_ns {
            return 0;
        }
        self.prepared_timestamp_ns = timestamp_ns;

        let existing = self.slab.read_timestamp(slot_index);
        // Never written, or already holding this interval.
        if existing == 0 || existing.wrapping_sub(interval_start_ns) < self.slab.interval_ns() {
            return 0;
        }

        // Columns are handed out from 0 as series are registered. A slab
        // driven without a registry reports no series, so clear them all.
        // The count is only ever stored after it was checked against this
        // slab (Slab::set_series_directory); the bound here is for a file
        // that something else wrote to.
        let max_series = self.slab.max_series();
        let registered = self.slab.series_count();
        if registered == 0 || registered > max_series {
            max_series
        } else {
            registered
        }
    }

    /// Writes a value for a specific series at the given timestamp.
    ///
    /// This is the hot path operation and performs zero allocations.
    /// It computes the slot index, writes the timestamp and value,
    /// and advances the write cursor if necessary.
    ///
    /// # Arguments
    ///
    /// * `series_column` - The series column index
    /// * `value` - The f64 value to write
    /// * `timestamp_ns` - Timestamp in nanoseconds
    ///
    /// # Errors
    ///
    /// Returns [`RecordError`] if the timestamp is invalid or causes buffer overflow.
    ///
    /// # Examples
    ///
    /// ```rust,no_run
    /// # use rondo::ring::RingBuffer;
    /// # use rondo::slab::Slab;
    /// # fn main() -> Result<(), Box<dyn std::error::Error>> {
    /// # let lease = rondo::lease::WriterLease::acquire(".")?;
    /// # let slab = Slab::create("test.slab", &lease, 0x1234, 100, 10, 1_000_000_000)?;
    /// let mut ring = RingBuffer::new(slab);
    ///
    /// // Write CPU usage at timestamp 1000000000ns (series column 0)
    /// ring.write(0, 85.5, 1000000000)?;
    /// # Ok(())
    /// # }
    /// ```
    pub fn write(&mut self, series_column: u32, value: f64, timestamp_ns: u64) -> Result<()> {
        // Validate inputs
        if value.is_infinite() {
            return Err(RecordError::InvalidValue {
                value,
                reason: "infinite values are not allowed".to_string(),
            }
            .into());
        }

        if timestamp_ns == 0 {
            return Err(RecordError::InvalidTimestamp {
                timestamp: timestamp_ns,
            }
            .into());
        }

        self.check_column(series_column)?;

        let (slot_index, interval_start_ns) = self.locate(timestamp_ns);
        self.check_retained(timestamp_ns, interval_start_ns)?;
        // The cursor names the row with the latest interval, not the one
        // written last.
        let newest = interval_start_ns >= self.cursor_interval_start_ns;
        let stale = self.stale_columns(slot_index, timestamp_ns, interval_start_ns);

        // Everything that can be refused has been. From here to the commit a
        // reader in another process sees none of it.
        let mut slot = self.slab.begin_write(slot_index)?;
        if stale != 0 {
            slot.clear(stale);
        }
        slot.set_timestamp(timestamp_ns);
        slot.set_value(series_column, value);
        if newest {
            slot.make_newest();
        }
        slot.commit();
        if newest {
            self.cursor_interval_start_ns = interval_start_ns;
            if interval_start_ns > self.newest_interval_start_ns {
                self.newest_interval_start_ns = interval_start_ns;
            }
        }

        Ok(())
    }

    /// Writes multiple series values at the same timestamp in a single operation.
    ///
    /// This is more efficient than multiple individual writes since it only
    /// advances the cursor once and writes the timestamp once.
    ///
    /// # Arguments
    ///
    /// * `entries` - Slice of (series_column, value) pairs
    /// * `timestamp_ns` - Timestamp in nanoseconds for all entries
    ///
    /// # Errors
    ///
    /// Returns [`RecordError`] if any value is invalid or timestamp causes overflow.
    ///
    /// # Examples
    ///
    /// ```rust,no_run
    /// # use rondo::ring::RingBuffer;
    /// # use rondo::slab::Slab;
    /// # fn main() -> Result<(), Box<dyn std::error::Error>> {
    /// # let lease = rondo::lease::WriterLease::acquire(".")?;
    /// # let slab = Slab::create("test.slab", &lease, 0x1234, 100, 10, 1_000_000_000)?;
    /// let mut ring = RingBuffer::new(slab);
    ///
    /// // Write CPU, memory, and disk usage all at once
    /// let entries = &[(0, 85.5), (1, 67.2), (2, 45.8)];
    /// ring.write_batch(entries, 1000000000)?;
    /// # Ok(())
    /// # }
    /// ```
    pub fn write_batch(&mut self, entries: &[(u32, f64)], timestamp_ns: u64) -> Result<()> {
        // Validate timestamp
        if timestamp_ns == 0 {
            return Err(RecordError::InvalidTimestamp {
                timestamp: timestamp_ns,
            }
            .into());
        }

        // Validate all values first
        for &(_, value) in entries {
            if value.is_infinite() {
                return Err(RecordError::InvalidValue {
                    value,
                    reason: "infinite values are not allowed".to_string(),
                }
                .into());
            }
        }

        // The whole batch is checked before any of it is written.
        for &(series_column, _) in entries {
            self.check_column(series_column)?;
        }

        let (slot_index, interval_start_ns) = self.locate(timestamp_ns);
        self.check_retained(timestamp_ns, interval_start_ns)?;
        let newest = interval_start_ns >= self.cursor_interval_start_ns;
        let stale = self.stale_columns(slot_index, timestamp_ns, interval_start_ns);

        // The whole batch was checked above. From here to the commit a
        // reader in another process sees none of it.
        let mut slot = self.slab.begin_write(slot_index)?;
        if stale != 0 {
            slot.clear(stale);
        }
        slot.set_timestamp(timestamp_ns);
        for &(series_column, value) in entries {
            slot.set_value(series_column, value);
        }
        if newest {
            slot.make_newest();
        }
        slot.commit();
        if newest {
            self.cursor_interval_start_ns = interval_start_ns;
            if interval_start_ns > self.newest_interval_start_ns {
                self.newest_interval_start_ns = interval_start_ns;
            }
        }

        Ok(())
    }

    /// Reads values for a specific series within the given time range.
    ///
    /// Returns an iterator that yields `(timestamp, value)` pairs in chronological
    /// order (oldest to newest). NaN values are skipped automatically.
    ///
    /// # Arguments
    ///
    /// * `series_column` - The series column index to read
    /// * `start_ns` - Start timestamp in nanoseconds (inclusive)
    /// * `end_ns` - End timestamp in nanoseconds (exclusive)
    ///
    /// # Errors
    ///
    /// Returns [`QueryError`] if the time range is invalid.
    ///
    /// # Examples
    ///
    /// ```rust,no_run
    /// # use rondo::ring::RingBuffer;
    /// # use rondo::slab::Slab;
    /// # fn main() -> Result<(), Box<dyn std::error::Error>> {
    /// # let lease = rondo::lease::WriterLease::acquire(".")?;
    /// # let slab = Slab::create("test.slab", &lease, 0x1234, 100, 10, 1_000_000_000)?;
    /// let ring = RingBuffer::new(slab);
    ///
    /// // Read CPU usage from 1 second to 10 seconds
    /// for (timestamp, value) in ring.read(0, 1_000_000_000, 10_000_000_000)? {
    ///     println!("CPU at {}: {}%", timestamp, value);
    /// }
    /// # Ok(())
    /// # }
    /// ```
    pub fn read(&self, series_column: u32, start_ns: u64, end_ns: u64) -> Result<RingIterator<'_>> {
        if start_ns >= end_ns {
            return Err(QueryError::InvalidTimeRange {
                start: start_ns,
                end: end_ns,
            }
            .into());
        }

        let max_series = self.slab.max_series();
        if series_column >= max_series {
            return Err(QueryError::InvalidColumn {
                column: series_column,
                max_series,
            }
            .into());
        }

        Ok(RingIterator::new(self, series_column, start_ns, end_ns))
    }

    /// Returns the timestamp of the oldest data in the ring buffer.
    ///
    /// This is the data that will be overwritten next if the buffer is full.
    ///
    /// # Returns
    ///
    /// The oldest timestamp, or `None` if the buffer is empty.
    pub fn oldest_timestamp(&self) -> Option<u64> {
        // From the slot after the newest row, going round: oldest first,
        // whether or not the ring has wrapped and however sparse it is.
        self.slab.view().oldest_timestamp()
    }

    /// Returns the timestamp of the newest data in the ring buffer.
    ///
    /// # Returns
    ///
    /// The newest timestamp, or `None` if the buffer is empty.
    pub fn newest_timestamp(&self) -> Option<u64> {
        if self.is_empty() {
            return None;
        }

        self.slab.view().newest_timestamp()
    }

    /// Returns whether the ring buffer is empty.
    ///
    /// # Returns
    ///
    /// `true` if no writes have been performed yet.
    pub fn is_empty(&self) -> bool {
        self.slab.view().is_empty()
    }

    /// Returns whether the ring buffer has wrapped around.
    ///
    /// # Returns
    ///
    /// `true` if a retained row sits in a slot after the newest one's. Read
    /// from the slab each time, so it is the same before and after a
    /// reopen.
    pub fn has_wrapped(&self) -> bool {
        self.slab.view().has_wrapped()
    }

    /// Returns the number of slots that hold a retained row.
    ///
    /// # Returns
    ///
    /// The count of slots whose row is within one lap of the newest. Slots
    /// that were never written, or not since an earlier lap, do not count.
    pub fn slots_used(&self) -> u32 {
        let view = self.slab.view();
        let newest = view.retention_newest();
        let used = (0..view.slot_count())
            .filter(|&slot| view.is_retained(view.read_timestamp(slot), newest))
            .count();
        // At most slot_count, which is a u32.
        u32::try_from(used).unwrap_or(u32::MAX)
    }
}

/// Iterator for reading time-series data from a ring buffer.
///
/// This iterator handles wraparound automatically and returns data in
/// chronological order (oldest to newest). It skips slots with NaN values.
#[derive(Debug)]
pub struct RingIterator<'a> {
    slab: SlabRef<'a>,
    series_column: u32,
    start_ns: u64,
    end_ns: u64,
    current_slot: u32,
    slots_remaining: u32,
    /// Whether another process may be writing while this iterates.
    live: bool,
    /// The newest row's timestamp when the iterator was made. Decides which
    /// rows are retained when nothing else can write (`live` is false).
    newest_ns: u64,
    contended: u32,
}

impl<'a> RingIterator<'a> {
    /// Creates an iterator for the process that owns the ring.
    fn new(ring: &'a RingBuffer, series_column: u32, start_ns: u64, end_ns: u64) -> Self {
        let slab = ring.slab.view();
        let newest_ns = slab.retention_newest();

        // Every slot, starting after the one the newest interval belongs in. For the rows of one
        // lap that is oldest first, with or without wrapping and with any
        // gaps. What a slot holds is decided row by row in `next`: nothing is
        // concluded from the slots around it.
        let (current_slot, slots_remaining) = if newest_ns == 0 {
            (0, 0)
        } else {
            (slab.slot_after(slab.slot_of(newest_ns)), slab.slot_count())
        };

        Self {
            slab,
            series_column,
            start_ns,
            end_ns,
            current_slot,
            slots_remaining,
            live: false,
            newest_ns,
            contended: 0,
        }
    }

    /// Creates an iterator over a slab that another process may be writing.
    ///
    /// Nothing is assumed from an earlier look at the slab: every slot is
    /// visited, starting after the newest, which is chronological whether or
    /// not the ring has wrapped. Each slot is read with
    /// [`SlabRef::read_slot`], so a timestamp is never paired with a value
    /// from another write.
    ///
    /// # Errors
    ///
    /// Returns [`QueryError::InvalidColumn`] if the slab has no such column.
    pub fn live(slab: SlabRef<'a>, series_column: u32, start_ns: u64, end_ns: u64) -> Result<Self> {
        let max_series = slab.max_series();
        if series_column >= max_series {
            return Err(QueryError::InvalidColumn {
                column: series_column,
                max_series,
            }
            .into());
        }

        Ok(Self {
            slab,
            series_column,
            start_ns,
            end_ns,
            // Where the oldest row is as this is made. The writer may have
            // moved on by the time the slots are read: see
            // `StoreReader::query` on the order of a live result.
            current_slot: slab.slot_after(slab.slot_of(slab.retention_newest())),
            slots_remaining: slab.slot_count(),
            live: true,
            newest_ns: 0,
            contended: 0,
        })
    }

    /// How many slots were left out so far because the writer kept changing
    /// them while they were read. Always zero for the ring's own process.
    #[must_use]
    pub fn contended(&self) -> u32 {
        self.contended
    }
}

impl Iterator for RingIterator<'_> {
    type Item = (u64, f64);

    fn next(&mut self) -> Option<Self::Item> {
        while self.slots_remaining > 0 {
            let slot = self.current_slot;
            self.current_slot = self.slab.slot_after(slot);
            self.slots_remaining -= 1;

            let (timestamp, value) = if self.live {
                // The writer may move the newest row while this iterates, so
                // whether a row is retained is decided together with
                // reading it.
                match self.slab.read_retained_slot(slot, self.series_column) {
                    SlotRead::Value(timestamp, value) => (timestamp, value),
                    SlotRead::Contended => {
                        self.contended += 1;
                        continue;
                    }
                }
            } else {
                let timestamp = self.slab.read_timestamp(slot);
                if !self.slab.is_retained(timestamp, self.newest_ns) {
                    continue;
                }
                (timestamp, self.slab.read_value(slot, self.series_column))
            };

            // Check if timestamp is within range and value is valid
            if timestamp != 0
                && timestamp >= self.start_ns
                && timestamp < self.end_ns
                && !value.is_nan()
            {
                return Some((timestamp, value));
            }
        }

        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    fn create_test_ring(slot_count: u32, interval_ns: u64) -> RingBuffer {
        let temp_dir = tempdir().unwrap();
        let slab_path = temp_dir.path().join("test.slab");
        let slab = crate::slab::testing::create(
            slab_path,
            0x1234567890abcdef,
            slot_count,
            10,
            interval_ns,
        )
        .unwrap();
        RingBuffer::new(slab)
    }

    #[test]
    fn test_empty_buffer() {
        let ring = create_test_ring(10, 1_000_000_000);

        assert!(ring.is_empty());
        assert!(!ring.has_wrapped());
        assert_eq!(ring.slots_used(), 0);
        assert_eq!(ring.oldest_timestamp(), None);
        assert_eq!(ring.newest_timestamp(), None);
    }

    #[test]
    fn test_single_write() {
        let mut ring = create_test_ring(10, 1_000_000_000);

        ring.write(0, 42.5, 1_000_000_000).unwrap();

        assert!(!ring.is_empty());
        assert!(!ring.has_wrapped());
        assert_eq!(ring.slots_used(), 1);
        assert_eq!(ring.oldest_timestamp(), Some(1_000_000_000));
        assert_eq!(ring.newest_timestamp(), Some(1_000_000_000));
        assert_eq!(ring.slab.write_cursor(), 1); // slot 1 for timestamp 1s at 1s interval
    }

    #[test]
    fn test_slot_computation() {
        let ring = create_test_ring(10, 1_000_000_000);

        // 1 second interval, so timestamp 0 -> slot 0, timestamp 1s -> slot 1, etc.
        assert_eq!(ring.locate(0).0, 0);
        assert_eq!(ring.locate(1_000_000_000).0, 1);
        assert_eq!(ring.locate(2_000_000_000).0, 2);
        assert_eq!(ring.locate(9_000_000_000).0, 9);
        assert_eq!(ring.locate(10_000_000_000).0, 0); // wraps around
        assert_eq!(ring.locate(11_000_000_000).0, 1);
    }

    #[test]
    fn test_multiple_writes() {
        let mut ring = create_test_ring(10, 1_000_000_000);

        // Write some data points
        ring.write(0, 10.0, 1_000_000_000).unwrap();
        ring.write(0, 20.0, 2_000_000_000).unwrap();
        ring.write(0, 30.0, 3_000_000_000).unwrap();

        assert!(!ring.is_empty());
        assert!(!ring.has_wrapped());
        assert_eq!(ring.slots_used(), 3); // slots 1, 2, 3 (cursor at 3)
        assert_eq!(ring.oldest_timestamp(), Some(1_000_000_000));
        assert_eq!(ring.newest_timestamp(), Some(3_000_000_000));
    }

    #[test]
    fn test_batch_write() {
        let mut ring = create_test_ring(10, 1_000_000_000);

        let entries = &[(0, 10.0), (1, 20.0), (2, 30.0)];
        ring.write_batch(entries, 1_000_000_000).unwrap();

        // Check that all series were written at the same slot
        let slot = ring.locate(1_000_000_000).0;
        assert_eq!(ring.slab.read_timestamp(slot), 1_000_000_000);
        assert_eq!(ring.slab.read_value(slot, 0), 10.0);
        assert_eq!(ring.slab.read_value(slot, 1), 20.0);
        assert_eq!(ring.slab.read_value(slot, 2), 30.0);
    }

    #[test]
    fn test_wraparound() {
        let mut ring = create_test_ring(3, 1_000_000_000);

        // Fill the buffer
        ring.write(0, 10.0, 1_000_000_000).unwrap(); // slot 1
        ring.write(0, 20.0, 2_000_000_000).unwrap(); // slot 2
        ring.write(0, 30.0, 3_000_000_000).unwrap(); // slot 0 (wraps)

        assert!(ring.has_wrapped());
        assert_eq!(ring.slots_used(), 3);

        // Write one more to overwrite the oldest
        ring.write(0, 40.0, 4_000_000_000).unwrap(); // slot 1 (overwrites first write)

        assert_eq!(ring.oldest_timestamp(), Some(2_000_000_000));
        assert_eq!(ring.newest_timestamp(), Some(4_000_000_000));
    }

    #[test]
    fn test_read_empty() {
        let ring = create_test_ring(10, 1_000_000_000);

        let mut iter = ring.read(0, 0, 10_000_000_000).unwrap();
        assert!(iter.next().is_none());
    }

    #[test]
    fn test_read_basic() {
        let mut ring = create_test_ring(10, 1_000_000_000);

        ring.write(0, 10.0, 1_000_000_000).unwrap();
        ring.write(0, 20.0, 3_000_000_000).unwrap();
        ring.write(0, 30.0, 5_000_000_000).unwrap();

        let data: Vec<_> = ring.read(0, 0, 10_000_000_000).unwrap().collect();
        assert_eq!(
            data,
            vec![
                (1_000_000_000, 10.0),
                (3_000_000_000, 20.0),
                (5_000_000_000, 30.0),
            ]
        );
    }

    #[test]
    fn test_read_time_range() {
        let mut ring = create_test_ring(10, 1_000_000_000);

        ring.write(0, 10.0, 1_000_000_000).unwrap();
        ring.write(0, 20.0, 3_000_000_000).unwrap();
        ring.write(0, 30.0, 5_000_000_000).unwrap();
        ring.write(0, 40.0, 7_000_000_000).unwrap();

        // Read from 2s to 6s (should get entries at 3s and 5s)
        let data: Vec<_> = ring
            .read(0, 2_000_000_000, 6_000_000_000)
            .unwrap()
            .collect();
        assert_eq!(data, vec![(3_000_000_000, 20.0), (5_000_000_000, 30.0),]);
    }

    #[test]
    fn test_read_with_wraparound() {
        let mut ring = create_test_ring(3, 1_000_000_000);

        // Fill the buffer and cause wraparound
        ring.write(0, 10.0, 1_000_000_000).unwrap(); // slot 1
        ring.write(0, 20.0, 2_000_000_000).unwrap(); // slot 2
        ring.write(0, 30.0, 3_000_000_000).unwrap(); // slot 0
        ring.write(0, 40.0, 4_000_000_000).unwrap(); // slot 1 (overwrites first)

        // Read all data - should be in chronological order
        let data: Vec<_> = ring.read(0, 0, 10_000_000_000).unwrap().collect();
        assert_eq!(
            data,
            vec![
                (2_000_000_000, 20.0),
                (3_000_000_000, 30.0),
                (4_000_000_000, 40.0),
            ]
        );
    }

    #[test]
    fn test_read_skips_nan() {
        let mut ring = create_test_ring(10, 1_000_000_000);

        ring.write(0, 10.0, 1_000_000_000).unwrap();
        ring.write(1, 20.0, 3_000_000_000).unwrap(); // different series
        ring.write(0, 30.0, 5_000_000_000).unwrap();

        // Read series 0 - should skip the slot with only series 1 data
        let data: Vec<_> = ring.read(0, 0, 10_000_000_000).unwrap().collect();
        assert_eq!(data, vec![(1_000_000_000, 10.0), (5_000_000_000, 30.0),]);
    }

    #[test]
    fn test_invalid_value_errors() {
        let mut ring = create_test_ring(10, 1_000_000_000);

        // Infinite values should be rejected
        assert!(ring.write(0, f64::INFINITY, 1_000_000_000).is_err());
        assert!(ring.write(0, f64::NEG_INFINITY, 1_000_000_000).is_err());

        // NaN is allowed for writes (it's the sentinel value)
        assert!(ring.write(0, f64::NAN, 1_000_000_000).is_ok());
    }

    #[test]
    fn test_invalid_timestamp_errors() {
        let mut ring = create_test_ring(10, 1_000_000_000);

        // Timestamp 0 should be rejected
        assert!(ring.write(0, 10.0, 0).is_err());
    }

    #[test]
    fn test_invalid_time_range_error() {
        let ring = create_test_ring(10, 1_000_000_000);

        // start >= end should error
        assert!(ring.read(0, 5_000_000_000, 5_000_000_000).is_err());
        assert!(ring.read(0, 10_000_000_000, 5_000_000_000).is_err());
    }

    #[test]
    fn test_multiple_series() {
        let mut ring = create_test_ring(10, 1_000_000_000);

        ring.write(0, 10.0, 1_000_000_000).unwrap();
        ring.write(1, 20.0, 1_000_000_000).unwrap();
        ring.write(2, 30.0, 1_000_000_000).unwrap();

        // Each series should have its own data at the same timestamp
        let data0: Vec<_> = ring.read(0, 0, 10_000_000_000).unwrap().collect();
        let data1: Vec<_> = ring.read(1, 0, 10_000_000_000).unwrap().collect();
        let data2: Vec<_> = ring.read(2, 0, 10_000_000_000).unwrap().collect();

        assert_eq!(data0, vec![(1_000_000_000, 10.0)]);
        assert_eq!(data1, vec![(1_000_000_000, 20.0)]);
        assert_eq!(data2, vec![(1_000_000_000, 30.0)]);
    }

    #[test]
    fn test_batch_error_on_invalid_values() {
        let mut ring = create_test_ring(10, 1_000_000_000);

        let entries = &[(0, 10.0), (1, f64::INFINITY), (2, 30.0)];
        assert!(ring.write_batch(entries, 1_000_000_000).is_err());

        // Verify no data was written
        assert!(ring.is_empty());
    }

    #[test]
    fn test_batch_error_on_invalid_timestamp() {
        let mut ring = create_test_ring(10, 1_000_000_000);

        let entries = &[(0, 10.0), (1, 20.0)];
        assert!(ring.write_batch(entries, 0).is_err());

        // Verify no data was written
        assert!(ring.is_empty());
    }

    #[test]
    fn test_reused_slot_drops_last_laps_values() {
        // 10 slots of 1s. Series 1 is written on the first lap only.
        let mut ring = create_test_ring(10, 1_000_000_000);
        let base = 1_000_000_000_000u64;
        for i in 0..10u64 {
            ring.write(0, 1.0, base + i * 1_000_000_000).unwrap();
            ring.write(1, 111.0, base + i * 1_000_000_000).unwrap();
        }
        for i in 10..15u64 {
            ring.write(0, 2.0, base + i * 1_000_000_000).unwrap();
        }

        let lap2 = (base + 10_000_000_000, base + 20_000_000_000);
        let stale: Vec<_> = ring.read(1, lap2.0, lap2.1).unwrap().collect();
        assert!(
            stale.is_empty(),
            "series 1 was not written on lap 2: {stale:?}"
        );
        assert_eq!(ring.read(0, lap2.0, lap2.1).unwrap().count(), 5);
        // The part of lap 1 that has not been overwritten is still there.
        assert_eq!(ring.read(1, base, lap2.0).unwrap().count(), 5);
    }

    #[test]
    fn test_reused_slot_keeps_values_of_the_same_interval() {
        // Two series written one after the other in the same interval, on a
        // reused slot: the second write must not clear the first.
        let mut ring = create_test_ring(10, 1_000_000_000);
        let base = 1_000_000_000_000u64;
        ring.write(0, 1.0, base).unwrap();
        let next_lap = base + 10_000_000_000;
        ring.write(0, 2.0, next_lap).unwrap();
        ring.write(1, 3.0, next_lap + 500_000_000).unwrap();

        let end = next_lap + 1_000_000_000;
        assert_eq!(
            ring.read(0, next_lap, end)
                .unwrap()
                .map(|(_, v)| v)
                .collect::<Vec<_>>(),
            [2.0]
        );
        assert_eq!(
            ring.read(1, next_lap, end)
                .unwrap()
                .map(|(_, v)| v)
                .collect::<Vec<_>>(),
            [3.0]
        );
    }

    #[test]
    fn test_batch_on_reused_slot_drops_last_laps_values() {
        let mut ring = create_test_ring(10, 1_000_000_000);
        let base = 1_000_000_000_000u64;
        ring.write_batch(&[(0, 1.0), (1, 111.0)], base).unwrap();
        let next_lap = base + 10_000_000_000;
        ring.write_batch(&[(0, 2.0)], next_lap).unwrap();

        let end = next_lap + 1_000_000_000;
        assert_eq!(ring.read(1, next_lap, end).unwrap().count(), 0);
        assert_eq!(ring.read(0, next_lap, end).unwrap().count(), 1);
    }

    #[test]
    fn test_state_persistence() {
        let temp_dir = tempdir().unwrap();
        let slab_path = temp_dir.path().join("persist.slab");

        // Create ring buffer and write some data
        {
            let slab =
                crate::slab::testing::create(&slab_path, 0x1234, 10, 5, 1_000_000_000).unwrap();
            let mut ring = RingBuffer::new(slab);

            ring.write(0, 10.0, 1_000_000_000).unwrap();
            ring.write(0, 20.0, 3_000_000_000).unwrap();
        }

        // Reopen and verify data
        {
            let slab = crate::slab::testing::open(&slab_path).unwrap();
            let ring = RingBuffer::new(slab);

            let data: Vec<_> = ring.read(0, 0, 10_000_000_000).unwrap().collect();
            assert_eq!(data, vec![(1_000_000_000, 10.0), (3_000_000_000, 20.0),]);

            assert_eq!(ring.oldest_timestamp(), Some(1_000_000_000));
            assert_eq!(ring.newest_timestamp(), Some(3_000_000_000));
        }
    }

    #[test]
    fn test_wraparound_state_detection() {
        let temp_dir = tempdir().unwrap();
        let slab_path = temp_dir.path().join("wrap.slab");

        // Create ring buffer and cause wraparound
        {
            let slab =
                crate::slab::testing::create(&slab_path, 0x1234, 3, 5, 1_000_000_000).unwrap();
            let mut ring = RingBuffer::new(slab);

            ring.write(0, 10.0, 1_000_000_000).unwrap(); // slot 1
            ring.write(0, 20.0, 2_000_000_000).unwrap(); // slot 2
            ring.write(0, 30.0, 3_000_000_000).unwrap(); // slot 0
            ring.write(0, 40.0, 4_000_000_000).unwrap(); // slot 1

            assert!(ring.has_wrapped());
        }

        // Reopen and verify wrap detection works
        {
            let slab = crate::slab::testing::open(&slab_path).unwrap();
            let ring = RingBuffer::new(slab);

            assert!(ring.has_wrapped());
            assert_eq!(ring.oldest_timestamp(), Some(2_000_000_000));
            assert_eq!(ring.newest_timestamp(), Some(4_000_000_000));
        }
    }
}
