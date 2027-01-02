//! The slab and ring code, run over plain memory instead of a mapped file.
//!
//! These tests exist for Miri (`just miri`), which checks every load and
//! store for alignment, bounds, initialization and pointer validity, and
//! which cannot map a file. The slab's bytes are in a `Vec<u64>`; everything
//! else is the code a real store runs: the same layout arithmetic, the same
//! loads and atomic stores, the same write protocol and the same recovery.
//!
//! They also run in the ordinary test suite, where they are just tests.
//!
//! What they cannot show is two processes. A load in one process while
//! another stores is outside what Miri models; see "How the bytes are
//! accessed" in [`crate::slab`].

use crate::error::{RondoError, SlabIoError};
use crate::ring::{RingBuffer, RingIterator};
use crate::slab::{Geometry, Slab, SlotRead};

const SECOND: u64 = 1_000_000_000;
const BASE: u64 = 1_640_000_000 * SECOND;

fn shape(slot_count: u32, max_series: u32) -> Geometry {
    Geometry {
        schema_hash: 0x5eed,
        slot_count,
        max_series,
        interval_ns: SECOND,
    }
}

fn reopen(slab: &Slab) -> Slab {
    Slab::memory_open(slab.memory_words(), &mut || true).unwrap()
}

/// A value that says which slot and column it belongs to.
fn marker(slot: u32, column: u32) -> f64 {
    f64::from(slot * 100 + column)
}

/// Every cell of every shape, through every way of reaching it. Odd column
/// counts are the ones whose series directory needs padding to keep the
/// data 8-byte aligned.
#[test]
fn every_cell_of_every_shape_is_stored_and_loaded_in_place() {
    for slot_count in [1, 2, 3, 8] {
        for max_series in 1..=9 {
            let mut slab = Slab::memory_create(shape(slot_count, max_series)).unwrap();
            assert_eq!(slab.geometry(), shape(slot_count, max_series));
            assert_eq!(slab.view().pending_slot(), u32::MAX);

            // New: no timestamps, every value NaN, an empty directory.
            for slot in 0..slot_count {
                assert_eq!(slab.read_timestamp(slot), 0);
                for column in 0..max_series {
                    assert!(slab.read_value(slot, column).is_nan());
                }
            }
            for series_id in 0..=max_series {
                assert_eq!(slab.get_series_column(series_id), None);
            }

            // The directory, whole.
            let columns: Vec<u32> = (0..max_series).rev().collect();
            slab.set_series_directory(&columns).unwrap();
            assert_eq!(slab.series_count(), max_series);
            for series_id in 0..max_series {
                assert_eq!(
                    slab.view().series_column(series_id),
                    Some(max_series - 1 - series_id)
                );
            }

            // Every cell, the last slot and the last column included. Each
            // row in the slot its interval belongs in.
            let lap = u64::from(slot_count) * SECOND;
            let at = |slot: u32| BASE / lap * lap + u64::from(slot) * SECOND;
            for slot in 0..slot_count {
                let mut writer = slab.begin_write(slot).unwrap();
                writer.clear(max_series);
                writer.set_timestamp(at(slot));
                for column in 0..max_series {
                    writer.set_value(column, marker(slot, column));
                }
                writer.make_newest();
                writer.commit();
            }
            assert_eq!(slab.write_cursor(), slot_count - 1);

            let check = |slab: &Slab| {
                let view = slab.view();
                assert_eq!(view.write_seq(), u64::from(slot_count) * 2);
                view.check_live("(memory)").unwrap();
                for slot in 0..slot_count {
                    assert_eq!(view.read_timestamp(slot), at(slot));
                    for column in 0..max_series {
                        let expected = marker(slot, column);
                        assert_eq!(view.read_value(slot, column).to_bits(), expected.to_bits());
                        assert_eq!(
                            view.read_slot(slot, column),
                            SlotRead::Value(at(slot), expected)
                        );
                    }
                }
                assert_eq!(view.newest_timestamp(), Some(at(slot_count - 1)));
                assert_eq!(view.oldest_timestamp(), Some(at(0)));
                assert_eq!(view.high_water(), at(slot_count - 1));
            };
            check(&slab);
            // The same bytes, taken for a slab again.
            check(&reopen(&slab));
        }
    }
}

#[test]
fn a_ring_writes_wraps_clears_and_reads_within_its_slab() {
    for max_series in [1, 2, 3, 5] {
        let slab = Slab::memory_create(shape(4, max_series)).unwrap();
        let mut ring = RingBuffer::new(slab);
        let last = max_series - 1;

        // Three laps with every column, one write at a time and as batches.
        for i in 0..12u32 {
            let at = BASE + u64::from(i) * SECOND;
            if i % 2 == 0 {
                for column in 0..max_series {
                    ring.write(column, marker(i, column), at).unwrap();
                }
            } else {
                let entries: Vec<_> = (0..max_series).map(|c| (c, marker(i, c))).collect();
                ring.write_batch(&entries, at).unwrap();
            }
        }
        // Rows 8..12 are in slots 0..4, in order: gone round three times,
        // and not wrapped round the end as it lies.
        assert!(!ring.has_wrapped());
        assert_eq!(ring.slots_used(), 4);
        for column in 0..max_series {
            let points: Vec<_> = ring.read(column, 1, u64::MAX).unwrap().collect();
            let expected: Vec<_> = (8..12u32)
                .map(|i| (BASE + u64::from(i) * SECOND, marker(i, column)))
                .collect();
            assert_eq!(points, expected);

            // As a reader in another process would go over it.
            let live = RingIterator::live(ring.slab().view(), column, 1, u64::MAX).unwrap();
            assert_eq!(live.collect::<Vec<_>>(), expected);
        }

        // A lap with the first column alone clears the rest of each slot.
        for i in 12..16u32 {
            ring.write(0, 1.0, BASE + u64::from(i) * SECOND).unwrap();
        }
        assert_eq!(ring.read(0, 1, u64::MAX).unwrap().count(), 4);
        if last > 0 {
            assert_eq!(ring.read(last, 1, u64::MAX).unwrap().count(), 0);
        }

        // One past the last column, and the largest there is.
        let before = ring.slab().memory_words();
        for column in [max_series, u32::MAX] {
            let at = BASE + 16 * SECOND;
            assert!(ring.write(column, 1.0, at).is_err());
            assert!(ring.write_batch(&[(0, 1.0), (column, 2.0)], at).is_err());
            assert!(ring.read(column, 1, u64::MAX).is_err());
            assert!(RingIterator::live(ring.slab().view(), column, 1, u64::MAX).is_err());
        }
        assert_eq!(
            ring.slab().memory_words(),
            before,
            "a refused write stores nothing"
        );
    }
}

#[test]
fn a_ring_of_one_slot_holds_the_newest_row() {
    let mut ring = RingBuffer::new(Slab::memory_create(shape(1, 3)).unwrap());
    for i in 0..5u32 {
        let entries = [(0, marker(i, 0)), (2, marker(i, 2))];
        ring.write_batch(&entries, BASE + u64::from(i) * SECOND)
            .unwrap();
    }
    let at = BASE + 4 * SECOND;
    assert_eq!(
        ring.read(0, 1, u64::MAX).unwrap().collect::<Vec<_>>(),
        vec![(at, marker(4, 0))]
    );
    assert_eq!(ring.read(1, 1, u64::MAX).unwrap().count(), 0);
    assert_eq!(ring.oldest_timestamp(), Some(at));
    assert_eq!(ring.newest_timestamp(), Some(at));
}

/// A writer thread and a reader thread on the same bytes, with nothing
/// between them but the slab's own protocol. Under Miri this is the check
/// that no access is a data race: every load and store is atomic, so the
/// threads may overlap freely. It also runs the write sequence under Miri's
/// weak-memory emulation.
#[test]
fn a_reader_thread_and_a_writer_thread_share_the_bytes_without_a_data_race() {
    let writes: u32 = if cfg!(miri) { 300 } else { 200_000 };
    let mut ring = RingBuffer::new(Slab::memory_create(shape(4, 3)).unwrap());
    // SAFETY: The ring, and with it the slab, outlives the scope below.
    let view = unsafe { ring.slab().detached_view() };
    let done = std::sync::atomic::AtomicBool::new(false);

    let (checked, wrong) = std::thread::scope(|scope| {
        let reader = scope.spawn(|| {
            let (mut checked, mut wrong) = (0u64, 0u64);
            while !done.load(std::sync::atomic::Ordering::Acquire) {
                for slot in 0..4 {
                    for column in 0..3 {
                        let SlotRead::Value(timestamp, value) = view.read_slot(slot, column) else {
                            continue;
                        };
                        if timestamp == 0 {
                            continue;
                        }
                        // Every column of a row holds the row's own number.
                        let row = u32::try_from((timestamp - BASE) / SECOND).unwrap();
                        checked += 1;
                        if value.to_bits() != f64::from(row).to_bits() {
                            wrong += 1;
                        }
                    }
                }
                let _ = view.newest_timestamp();
                let _ = view.series_count();
            }
            (checked, wrong)
        });

        for row in 0..writes {
            let value = f64::from(row);
            ring.write_batch(
                &[(0, value), (1, value), (2, value)],
                BASE + u64::from(row) * SECOND,
            )
            .unwrap();
        }
        done.store(true, std::sync::atomic::Ordering::Release);
        reader.join().unwrap()
    });

    assert_eq!(wrong, 0, "of {checked} points read");
}

/// Rows in slots 0, 1 and 2 of ten; four columns.
fn three_rows() -> Slab {
    let mut slab = Slab::memory_create(shape(10, 4)).unwrap();
    slab.set_series_directory(&[0, 1, 2]).unwrap();
    for slot in 0..3 {
        let mut writer = slab.begin_write(slot).unwrap();
        writer.set_timestamp(BASE + u64::from(slot) * SECOND);
        for column in 0..3 {
            writer.set_value(column, marker(slot, column));
        }
        writer.make_newest();
        writer.commit();
    }
    slab
}

/// The words of a slab without its sequence and pending slot (bytes 40 to
/// 52): the part a finished write to another slot leaves alone.
fn settled(mut words: Vec<u64>) -> Vec<u64> {
    words[5] = 0;
    words[6] &= if cfg!(target_endian = "little") {
        0xffff_ffff_0000_0000
    } else {
        0x0000_0000_ffff_ffff
    };
    words
}

/// The bytes a process leaves if it stops with a row to `slot` half stored.
fn stopped_in(slab: &mut Slab, slot: u32) -> Vec<u64> {
    let mut writer = slab.begin_write(slot).unwrap();
    writer.clear(3);
    writer.set_timestamp(BASE + u64::from(slot) * SECOND);
    writer.set_value(0, 70.0);
    // A process that stops runs no destructor.
    std::mem::forget(writer);
    slab.memory_words()
}

#[test]
fn an_abandoned_write_is_undone_in_place() {
    let mut slab = three_rows();
    let before = settled(slab.memory_words());

    let mut writer = slab.begin_write(7).unwrap();
    writer.clear(3);
    writer.set_timestamp(BASE + 7 * SECOND);
    writer.set_value(1, 71.0);
    assert_eq!(writer.slot_index(), 7);
    drop(writer);

    assert_eq!(slab.view().write_seq() & 1, 0);
    assert_eq!(slab.write_cursor(), 2);
    assert_eq!(settled(slab.memory_words()), before);
}

#[test]
fn recovery_undoes_the_pending_slot_wherever_it_is_stopped() {
    for pending in [7, 0, 2, 9] {
        let mut slab = three_rows();
        let interrupted = stopped_in(&mut slab, pending);

        // What a whole recovery leaves.
        let recovered = Slab::memory_open(interrupted.clone(), &mut || true).unwrap();
        assert_eq!(recovered.view().write_seq() & 1, 0);
        assert_eq!(recovered.read_timestamp(pending), 0);
        for column in 0..4 {
            assert!(recovered.read_value(pending, column).is_nan());
        }
        // The cursor is the newest row that is left: slot 2, or slot 1 if
        // slot 2 is the one that was lost.
        assert_eq!(recovered.write_cursor(), if pending == 2 { 1 } else { 2 });
        let expected = recovered.memory_words();

        // Stopped before each of its stores in turn, then run again.
        let mut stops = 0;
        for stop_at in 0.. {
            let mut stores = 0;
            let mut gate = || {
                stores += 1;
                stores <= stop_at
            };
            let (partial, finished) = Slab::memory_recover(interrupted.clone(), &mut gate);
            if finished {
                assert_eq!(partial, expected);
                break;
            }
            stops += 1;
            // Still an open write to the same slot, and not a slab that
            // anything hands out for writing.
            assert_eq!(partial[5] & 1, 1, "stopped at store {stop_at}");
            assert!(Slab::memory_open(partial.clone(), &mut gate).is_err());
            let again = Slab::memory_open(partial, &mut || true).unwrap();
            assert_eq!(again.memory_words(), expected, "stopped at store {stop_at}");
        }
        assert!(stops >= 6, "a timestamp, four values, the cursor: {stops}");
    }
}

/// A writer that stops after each of its stores in turn: the pending slot,
/// the odd sequence, the clearing, the timestamp, each value, the cursor.
/// Whatever it got to, the next open leaves the committed rows as they were
/// and slot 7 either untouched or empty.
#[test]
fn a_write_stopped_at_any_store_is_undone_or_was_never_begun() {
    let committed = settled(three_rows().memory_words());

    // Stopped after the pending slot was stored and before the sequence was
    // made odd. Nothing to undo: the sequence is even, and the pending slot
    // is not looked at.
    let mut words = three_rows().memory_words();
    let mut bytes = words[6].to_ne_bytes();
    bytes[..4].copy_from_slice(&7u32.to_ne_bytes());
    words[6] = u64::from_ne_bytes(bytes);
    let opened = Slab::memory_open(words.clone(), &mut || true).unwrap();
    assert_eq!(opened.memory_words(), words, "nothing was changed");
    assert_eq!(opened.view().pending_slot(), 7);
    assert_eq!(opened.write_cursor(), 2);

    // Stopped after 0, 1, 2, ... of the stores that follow the odd sequence.
    for stores in 0..=7 {
        let mut slab = three_rows();
        let mut writer = slab.begin_write(7).unwrap();
        let steps: [&dyn Fn(&mut crate::slab::SlotWriter<'_>); 7] = [
            &|w| w.clear(3),
            &|w| w.set_timestamp(BASE + 7 * SECOND),
            &|w| w.set_value(0, 70.0),
            &|w| w.set_value(1, 71.0),
            &|w| w.set_value(2, 72.0),
            &|w| w.set_value(3, 73.0),
            &|w| w.make_newest(),
        ];
        for step in &steps[..stores] {
            step(&mut writer);
        }
        std::mem::forget(writer);
        let stopped = slab.memory_words();
        assert_eq!(stopped[5] & 1, 1);

        let recovered = Slab::memory_open(stopped, &mut || true).unwrap();
        assert_eq!(recovered.view().write_seq() & 1, 0);
        assert_eq!(recovered.write_cursor(), 2, "after {stores} stores");
        assert_eq!(
            settled(recovered.memory_words()),
            committed,
            "after {stores} stores"
        );
    }
}

#[test]
fn a_forgotten_write_refuses_the_next_one_without_storing() {
    let mut slab = three_rows();
    let open = stopped_in(&mut slab, 7);

    for slot in [7, 0, 9] {
        let error = slab.begin_write(slot).unwrap_err();
        assert!(
            matches!(
                error,
                RondoError::SlabIo(SlabIoError::RecoveryRequired { .. })
            ),
            "{error}"
        );
    }
    assert_eq!(slab.memory_words(), open);
    assert_eq!(slab.view().pending_slot(), 7);

    // A ring over such a slab refuses to record, and stores nothing.
    let mut ring = RingBuffer::new(slab);
    assert!(ring.write(0, 1.0, BASE + 3 * SECOND).is_err());
    assert!(ring.write_batch(&[(0, 1.0)], BASE + 3 * SECOND).is_err());
    assert_eq!(ring.slab().memory_words(), open);
}

#[test]
fn recovery_refuses_a_pending_slot_that_is_not_one() {
    let mut slab = three_rows();
    let mut interrupted = stopped_in(&mut slab, 7);
    // Bytes 48 to 52: the pending slot.
    let mut bytes = interrupted[6].to_ne_bytes();
    for bad in [10u32, u32::MAX] {
        bytes[..4].copy_from_slice(&bad.to_ne_bytes());
        interrupted[6] = u64::from_ne_bytes(bytes);
        let error = Slab::memory_open(interrupted.clone(), &mut || true).unwrap_err();
        assert!(
            matches!(
                error,
                RondoError::SlabIo(SlabIoError::RecoveryRequired { .. })
            ),
            "{bad}: {error}"
        );
    }
}

#[test]
fn bytes_that_are_not_a_slab_are_refused_without_reading_past_them() {
    let good = three_rows().memory_words();
    let open = |words: Vec<u64>| Slab::memory_open(words, &mut || true);
    open(good.clone()).unwrap();

    // Too short to hold a header, down to nothing at all.
    for words in 0..8 {
        assert!(open(good[..words].to_vec()).is_err(), "{words} words");
    }
    // A header that promises more than is there, and less.
    assert!(open(good[..good.len() - 1].to_vec()).is_err());
    let mut longer = good.clone();
    longer.push(0);
    assert!(open(longer).is_err());

    // Header fields that point outside the slab. Byte offsets: slot count
    // 16, column count 20, interval 24, cursor 32, series count 36.
    let patched = |offset: usize, value: u32| {
        let mut words = good.clone();
        let mut bytes = words[offset / 8].to_ne_bytes();
        bytes[offset % 8..offset % 8 + 4].copy_from_slice(&value.to_ne_bytes());
        words[offset / 8] = u64::from_ne_bytes(bytes);
        words
    };
    for (offset, value) in [
        (0, 0),
        (4, 1),
        (16, 0),
        (16, 11),
        (16, u32::MAX),
        (20, 0),
        (20, 5),
        (20, u32::MAX),
        (32, 10),
        (32, u32::MAX),
        (36, 5),
        (36, u32::MAX),
    ] {
        assert!(open(patched(offset, value)).is_err(), "{value} at {offset}");
    }
    let mut no_interval = good.clone();
    no_interval[3] = 0;
    assert!(open(no_interval).is_err());

    // A directory entry that names no column reads as empty.
    let entry = patched(64, 4);
    let slab = open(entry).unwrap();
    assert_eq!(slab.get_series_column(0), None);
    assert_eq!(slab.get_series_column(1), Some(1));
}

#[test]
fn an_index_outside_the_slab_panics_before_it_is_used() {
    use std::panic::{AssertUnwindSafe, catch_unwind};

    let mut slab = three_rows();
    let before = settled(slab.memory_words());
    {
        let view = slab.view();
        for (slot, column) in [(10, 0), (u32::MAX, 0), (0, 4), (0, u32::MAX)] {
            assert!(catch_unwind(|| view.read_value(slot, column)).is_err());
            assert!(catch_unwind(|| view.read_slot(slot, column)).is_err());
        }
        for slot in [10, u32::MAX] {
            assert!(catch_unwind(|| view.read_timestamp(slot)).is_err());
        }
    }
    for slot in [10, u32::MAX] {
        assert!(slab.begin_write(slot).is_err());
    }
    for column in [4, u32::MAX] {
        let stored = catch_unwind(AssertUnwindSafe(|| {
            let mut writer = slab.begin_write(5).unwrap();
            writer.set_value(column, 1.0);
            writer.commit();
        }));
        assert!(stored.is_err());
        let cleared = catch_unwind(AssertUnwindSafe(|| {
            let mut writer = slab.begin_write(5).unwrap();
            writer.clear(column.saturating_add(1));
            writer.commit();
        }));
        assert!(cleared.is_err());
    }
    assert!(slab.set_series_directory(&[0, 4]).is_err());
    assert!(slab.set_series_directory(&[0, 1, 2, 3, 4]).is_err());
    assert_eq!(settled(slab.memory_words()), before);
}

/// Ten slots and rows for intervals 8, 9, 10 and 12, which land in slots 8,
/// 9, 0 and 2. The slot after the newest row's is empty, in a ring that has
/// gone round.
fn sparse() -> RingBuffer {
    let mut ring = RingBuffer::new(Slab::memory_create(shape(10, 2)).unwrap());
    for i in [8, 9, 10, 12u32] {
        ring.write(0, marker(i, 0), BASE + u64::from(i) * SECOND)
            .unwrap();
    }
    ring
}

fn rows(intervals: &[u32]) -> Vec<(u64, f64)> {
    intervals
        .iter()
        .map(|&i| (BASE + u64::from(i) * SECOND, marker(i, 0)))
        .collect()
}

/// What the writer's iterator, a reader's and the summary say of a ring.
fn assert_holds(ring: &RingBuffer, intervals: &[u32], what: &str) {
    let expected = rows(intervals);
    let read: Vec<_> = ring.read(0, 1, u64::MAX).unwrap().collect();
    assert_eq!(read, expected, "{what}: writer");
    let live = RingIterator::live(ring.slab().view(), 0, 1, u64::MAX).unwrap();
    assert_eq!(live.collect::<Vec<_>>(), expected, "{what}: reader");
    assert_eq!(
        ring.oldest_timestamp(),
        expected.first().map(|row| row.0),
        "{what}"
    );
    assert_eq!(
        ring.newest_timestamp(),
        expected.last().map(|row| row.0),
        "{what}"
    );
    assert_eq!(ring.slots_used() as usize, expected.len(), "{what}");
}

#[test]
fn a_sparse_ring_reads_the_same_after_it_is_reopened() {
    let ring = sparse();
    assert_eq!(ring.slab().write_cursor(), 2);
    assert_eq!(
        ring.slab().read_timestamp(3),
        0,
        "the slot after the newest"
    );
    assert_holds(&ring, &[8, 9, 10, 12], "as written");
    assert!(ring.has_wrapped());

    let mut reopened = RingBuffer::new(reopen(ring.slab()));
    assert_holds(&reopened, &[8, 9, 10, 12], "reopened");
    assert!(reopened.has_wrapped());

    // And goes on as the first would have: a late point fills its slot and
    // leaves the newest row the newest, a new one moves on.
    reopened
        .write(0, marker(11, 0), BASE + 11 * SECOND)
        .unwrap();
    assert_eq!(reopened.slab().write_cursor(), 2);
    assert_holds(&reopened, &[8, 9, 10, 11, 12], "a late point");
    reopened
        .write(0, marker(13, 0), BASE + 13 * SECOND)
        .unwrap();
    assert_eq!(reopened.slab().write_cursor(), 3);
    assert_holds(&reopened, &[8, 9, 10, 11, 12, 13], "a new point");
}

#[test]
fn rows_left_from_an_earlier_lap_are_not_read() {
    // A full lap, and then nothing for a while.
    let mut ring = RingBuffer::new(Slab::memory_create(shape(10, 2)).unwrap());
    for i in 0..10u32 {
        ring.write(0, marker(i, 0), BASE + u64::from(i) * SECOND)
            .unwrap();
    }
    assert_holds(&ring, &[0, 1, 2, 3, 4, 5, 6, 7, 8, 9], "one lap");
    assert!(!ring.has_wrapped());

    // Interval 14 keeps 5..=14. Rows 0..=3 are still in their slots and are
    // no longer part of the ring.
    ring.write(0, marker(14, 0), BASE + 14 * SECOND).unwrap();
    assert_holds(&ring, &[5, 6, 7, 8, 9, 14], "after a gap");
    assert_holds(
        &RingBuffer::new(reopen(ring.slab())),
        &[5, 6, 7, 8, 9, 14],
        "after a gap, reopened",
    );

    // Interval 25 keeps 16..=25: everything before it is gone.
    ring.write(0, marker(25, 0), BASE + 25 * SECOND).unwrap();
    assert_holds(&ring, &[25], "after a longer gap");
    assert!(!ring.has_wrapped());

    // A point that is late and still inside the lap has a slot. One from
    // before the lap does not: its slot belongs to a newer row, here the
    // newest. It is refused and nothing is stored.
    ring.write(0, marker(17, 0), BASE + 17 * SECOND).unwrap();
    let before = ring.slab().memory_words();
    for i in [15u32, 5, 0] {
        let error = ring
            .write(0, 1.0, BASE + u64::from(i) * SECOND)
            .unwrap_err();
        assert!(
            matches!(
                error,
                RondoError::Record(crate::error::RecordError::Expired { .. })
            ),
            "{error}"
        );
        assert!(
            ring.write_batch(&[(0, 1.0), (1, 2.0)], BASE + u64::from(i) * SECOND)
                .is_err()
        );
    }
    assert_eq!(ring.slab().memory_words(), before);
    assert_holds(&ring, &[17, 25], "a late point");
    assert!(ring.has_wrapped());
    assert_holds(
        &RingBuffer::new(reopen(ring.slab())),
        &[17, 25],
        "a late point, reopened",
    );
}

/// A write to `slot` of a two-column slab that a process stopped inside.
fn stop_write(slab: &mut Slab, slot: u32) {
    let mut writer = slab.begin_write(slot).unwrap();
    writer.clear(2);
    writer.set_timestamp(BASE + (20 + u64::from(slot)) * SECOND);
    // A process that stops runs no destructor.
    std::mem::forget(writer);
}

#[test]
fn a_sparse_ring_reads_what_is_left_after_a_recovery() {
    // A write of a new row, interval 13 in slot 3, that stopped: undone, and
    // the four rows are as they were.
    let mut slab = sparse().into_slab();
    stop_write(&mut slab, 3);
    let ring = RingBuffer::new(reopen(&slab));
    assert_eq!(ring.slab().write_cursor(), 2);
    assert_holds(&ring, &[8, 9, 10, 12], "a new row undone");

    // A write to the newest row, in slot 2, that stopped: that row is lost.
    // The newest left is interval 10 in slot 0, with empty slots on both
    // sides of it and the older rows at the far end of the slab.
    let mut slab = sparse().into_slab();
    stop_write(&mut slab, 2);
    let mut ring = RingBuffer::new(reopen(&slab));
    assert_eq!(ring.slab().write_cursor(), 0);
    assert_holds(&ring, &[8, 9, 10], "the newest row lost");
    assert!(ring.has_wrapped());

    // A write to a row in the middle, interval 9 in slot 9, that stopped.
    let mut slab = sparse().into_slab();
    stop_write(&mut slab, 9);
    assert_holds(
        &RingBuffer::new(reopen(&slab)),
        &[8, 10, 12],
        "a middle row lost",
    );

    // The ring that lost its newest row takes interval 12 again.
    ring.write(0, marker(12, 0), BASE + 12 * SECOND).unwrap();
    assert_holds(&ring, &[8, 9, 10, 12], "written again");
}

/// One lap, intervals 1 to 10, then whatever `then` are.
fn lap_and(then: &[u32]) -> RingBuffer {
    let mut ring = RingBuffer::new(Slab::memory_create(shape(10, 2)).unwrap());
    for i in (1..=10u32).chain(then.iter().copied()) {
        ring.write(0, marker(i, 0), BASE + u64::from(i) * SECOND)
            .unwrap();
    }
    ring
}

fn assert_expired(ring: &mut RingBuffer, interval: u32) {
    let error = ring
        .write(0, 1.0, BASE + u64::from(interval) * SECOND)
        .unwrap_err();
    assert!(
        matches!(
            error,
            RondoError::Record(crate::error::RecordError::Expired { .. })
        ),
        "interval {interval}: {error}"
    );
}

/// Word 7 of the header is the retention high-water mark.
const HIGH_WATER_WORD: usize = 7;

/// Interval 25 was committed and let the lap before it go. A second write to
/// it stops, and the recovery, stopped before each of its own stores and run
/// again, empties the row. The lap before stays gone.
#[test]
fn expiry_survives_losing_the_row_that_caused_it() {
    let committed = lap_and(&[25]);
    assert_holds(&committed, &[25], "committed");
    assert_eq!(
        committed.slab().view().high_water(),
        BASE + 25 * SECOND,
        "stored with the commit"
    );

    let mut slab = committed.into_slab();
    stop_write(&mut slab, 5);
    let interrupted = slab.memory_words();

    let check = |words: Vec<u64>, what: &str| {
        let slab = Slab::memory_open(words, &mut || true).unwrap();
        // Interval 10 is the largest timestamp left in the slab, and the
        // cursor names it. It is not what retention goes by.
        assert_eq!(slab.read_timestamp(slab.write_cursor()), BASE + 10 * SECOND);
        assert_eq!(slab.view().high_water(), BASE + 25 * SECOND, "{what}");
        assert_eq!(slab.view().retention_newest(), BASE + 25 * SECOND);

        let mut ring = RingBuffer::new(slab);
        assert_holds(&ring, &[], what);
        assert!(ring.is_empty() && !ring.has_wrapped(), "{what}");
        for interval in [10, 15, 1] {
            assert_expired(&mut ring, interval);
        }
        // Late and inside 16..=25: it has a slot, and the cursor moves to
        // it, being the newest row there is.
        ring.write(0, marker(20, 0), BASE + 20 * SECOND).unwrap();
        assert_holds(&ring, &[20], what);
        assert_expired(&mut ring, 15);
        ring.write(0, marker(17, 0), BASE + 17 * SECOND).unwrap();
        assert_holds(&ring, &[17, 20], what);

        // And once more from the bytes.
        let mut ring = RingBuffer::new(reopen(ring.slab()));
        assert_holds(&ring, &[17, 20], what);
        assert_expired(&mut ring, 15);
        ring.write(0, marker(26, 0), BASE + 26 * SECOND).unwrap();
        assert_holds(&ring, &[17, 20, 26], what);
    };
    check(interrupted.clone(), "recovered");

    // The recovery itself stopped before each of its stores.
    let mut stops = 0;
    for stop_at in 0.. {
        let mut stores = 0;
        let mut gate = || {
            stores += 1;
            stores <= stop_at
        };
        let (partial, finished) = Slab::memory_recover(interrupted.clone(), &mut gate);
        assert_eq!(
            partial[HIGH_WATER_WORD],
            BASE + 25 * SECOND,
            "a recovery does not move the mark"
        );
        if finished {
            break;
        }
        stops += 1;
        check(partial, &format!("recovery stopped at store {stop_at}"));
    }
    assert!(stops >= 3, "{stops}");
}

/// The first write to interval 25 stops, after each of its stores in turn.
/// It was never committed, so nothing expired: undoing it leaves the lap.
/// And the one point where it was committed and the mark not yet stored.
#[test]
fn a_write_that_was_never_committed_expires_nothing() {
    let mark_before = lap_and(&[]).slab().view().high_water();
    assert_eq!(mark_before, BASE + 10 * SECOND);

    for stores in 0..=4 {
        let mut slab = lap_and(&[]).into_slab();
        let mut writer = slab.begin_write(5).unwrap();
        let steps: [&dyn Fn(&mut crate::slab::SlotWriter<'_>); 4] = [
            &|w| w.clear(2),
            &|w| w.set_timestamp(BASE + 25 * SECOND),
            &|w| w.set_value(0, marker(25, 0)),
            &|w| w.make_newest(),
        ];
        for step in &steps[..stores] {
            step(&mut writer);
        }
        std::mem::forget(writer);
        let stopped = slab.memory_words();
        assert_eq!(stopped[HIGH_WATER_WORD], mark_before, "not before a commit");

        let mut ring = RingBuffer::new(Slab::memory_open(stopped, &mut || true).unwrap());
        // Interval 5 was in the slot and is the row lost.
        assert_holds(&ring, &[1, 2, 3, 4, 6, 7, 8, 9, 10], "undone");
        assert_eq!(ring.slab().view().high_water(), mark_before);
        ring.write(0, marker(1, 0), BASE + SECOND).unwrap();
        ring.write(0, marker(5, 0), BASE + 5 * SECOND).unwrap();
        assert_holds(&ring, &[1, 2, 3, 4, 5, 6, 7, 8, 9, 10], "written again");
    }

    // Published, and stopped before the mark was stored: the sequence is
    // even, the row is there, and the mark is one commit behind.
    let mut words = lap_and(&[25]).slab().memory_words();
    assert_eq!(words[HIGH_WATER_WORD], BASE + 25 * SECOND);
    words[HIGH_WATER_WORD] = mark_before;
    let slab = Slab::memory_open(words, &mut || true).unwrap();
    assert_eq!(
        slab.view().high_water(),
        BASE + 25 * SECOND,
        "settled on open"
    );
    let mut ring = RingBuffer::new(slab);
    assert_holds(&ring, &[25], "committed");
    assert_expired(&mut ring, 10);
}

/// A slab with a write open whose mark is behind a row that was committed
/// before that write began. The protocol cannot leave that, and there is no
/// telling what such a slab had let expire: it is not recovered.
#[test]
fn recovery_refuses_a_mark_that_is_behind_a_committed_row() {
    let mut slab = lap_and(&[25]).into_slab();
    stop_write(&mut slab, 3);
    let interrupted = slab.memory_words();

    for mark in [0, BASE + 10 * SECOND, BASE + 25 * SECOND - 1] {
        let mut words = interrupted.clone();
        words[HIGH_WATER_WORD] = mark;
        let mut asked = false;
        let mut gate = || {
            asked = true;
            true
        };
        let error = Slab::memory_open(words.clone(), &mut gate).err().unwrap();
        assert!(
            matches!(
                error,
                RondoError::SlabIo(SlabIoError::RecoveryRequired { .. })
            ),
            "{error}"
        );
        assert!(!asked, "refused before any store");
        let (after, finished) = Slab::memory_recover(words.clone(), &mut || true);
        assert!(!finished);
        assert_eq!(after, words, "nothing was changed");
    }

    // With the mark it had, it is recovered: the row in slot 3 is lost,
    // interval 25 is kept.
    let ring = RingBuffer::new(Slab::memory_open(interrupted, &mut || true).unwrap());
    assert_holds(&ring, &[25], "recovered");
}
