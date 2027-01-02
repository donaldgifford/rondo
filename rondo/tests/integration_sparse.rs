//! A tier whose rows do not fill consecutive slots.
//!
//! A slot is chosen by the row's interval, so a series that is not recorded
//! every interval leaves empty slots between its rows, and once the ring has
//! gone round the slot after the newest row can be one of them. Nothing
//! about which rows a tier holds may depend on that slot, or on anything a
//! process remembers from before it opened the store.

use std::path::Path;
use std::time::Duration;

use rondo::error::RecordError;
use rondo::lease::WriterLease;
use rondo::schema::{LabelMatcher, SchemaConfig, TierConfig};
use rondo::slab::Slab;
use rondo::{RondoError, SeriesHandle, Store, StoreReader};
use tempfile::tempdir;

const SECOND: u64 = 1_000_000_000;
/// A multiple of ten seconds, so interval `n` is in slot `n % 10`.
const BASE: u64 = 1_640_000_000 * SECOND;

/// One tier of ten one-second slots.
fn schemas() -> Vec<SchemaConfig> {
    vec![SchemaConfig {
        name: "sparse".to_string(),
        label_matcher: LabelMatcher::any(),
        tiers: vec![TierConfig {
            interval: Duration::from_secs(1),
            retention: Duration::from_secs(10),
            consolidation_fn: None,
        }],
        max_series: 2,
    }]
}

fn at(interval: u64) -> u64 {
    BASE + interval * SECOND
}

fn rows(intervals: &[u64]) -> Vec<(u64, f64)> {
    #[allow(clippy::cast_precision_loss)]
    intervals.iter().map(|&i| (at(i), i as f64)).collect()
}

/// Intervals 8, 9, 10 and 12: slots 8, 9, 0 and 2. Slot 3, after the newest
/// row, is empty.
fn sparse(path: &Path) -> (Store, SeriesHandle) {
    let mut store = Store::open(path, schemas()).unwrap();
    let handle = store.register("gauge", &[]).unwrap();
    for (timestamp, value) in rows(&[8, 9, 10, 12]) {
        store.record(handle, value, timestamp).unwrap();
    }
    (store, handle)
}

/// The writer and a reader in agreement on what the tier holds.
fn assert_holds(store: &Store, path: &Path, handle: SeriesHandle, intervals: &[u64], what: &str) {
    let expected = rows(intervals);
    let reader = StoreReader::open(path).unwrap();

    let by_writer: Vec<_> = store.query(handle, 0, 0, u64::MAX).unwrap().collect();
    let by_reader: Vec<_> = reader.query(handle, 0, 0, u64::MAX).unwrap().collect();
    assert_eq!(by_writer, expected, "{what}: Store::query");
    assert_eq!(by_reader, expected, "{what}: StoreReader::query");

    // A range inside it, from both.
    if expected.len() > 2 {
        let (start, end) = (expected[1].0, expected[expected.len() - 1].0);
        let inner = &expected[1..expected.len() - 1];
        let by_writer: Vec<_> = store.query(handle, 0, start, end).unwrap().collect();
        let by_reader: Vec<_> = reader.query(handle, 0, start, end).unwrap().collect();
        assert_eq!(by_writer, inner, "{what}: Store::query, a range");
        assert_eq!(by_reader, inner, "{what}: StoreReader::query, a range");
    }

    let ours = store.tier_info(0, 0).unwrap();
    let theirs = reader.tier_info(0, 0).unwrap();
    for (who, info) in [("Store", &ours), ("StoreReader", &theirs)] {
        assert_eq!(
            info.oldest_timestamp,
            expected.first().map(|row| row.0),
            "{what}: {who} oldest"
        );
        assert_eq!(
            info.newest_timestamp,
            expected.last().map(|row| row.0),
            "{what}: {who} newest"
        );
    }
    assert_eq!(ours.has_wrapped, theirs.has_wrapped, "{what}: wrapped");
    assert_eq!(ours.is_empty, theirs.is_empty, "{what}: empty");
}

#[test]
fn a_sparse_tier_reads_the_same_before_and_after_a_reopen() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("store");

    let (store, handle) = sparse(&path);
    assert_holds(&store, &path, handle, &[8, 9, 10, 12], "as written");
    assert!(store.tier_info(0, 0).unwrap().has_wrapped);
    drop(store);

    let mut store = Store::open_existing(&path).unwrap();
    assert_holds(&store, &path, handle, &[8, 9, 10, 12], "reopened");
    assert!(store.tier_info(0, 0).unwrap().has_wrapped);

    // It goes on where the first writer stopped. A point for interval 11 is
    // late: it has a slot, and the newest row stays the newest.
    store.record(handle, 11.0, at(11)).unwrap();
    assert_holds(&store, &path, handle, &[8, 9, 10, 11, 12], "a late point");
    store.record(handle, 13.0, at(13)).unwrap();
    assert_holds(
        &store,
        &path,
        handle,
        &[8, 9, 10, 11, 12, 13],
        "a new point",
    );
    drop(store);

    let store = Store::open_existing(&path).unwrap();
    assert_holds(&store, &path, handle, &[8, 9, 10, 11, 12, 13], "again");
}

#[test]
fn a_tier_does_not_return_rows_from_an_earlier_lap() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("store");
    let (mut store, handle) = sparse(&path);

    // Interval 21 keeps 12..=21. Rows 8, 9 and 10 are still in slots 8, 9
    // and 0, and are older than anything the tier keeps.
    store.record(handle, 21.0, at(21)).unwrap();
    assert_holds(&store, &path, handle, &[12, 21], "after a gap");

    // A point from before that has no slot of its own. Interval 11 maps to
    // slot 1, which holds the newest row.
    for interval in [11, 10, 0] {
        let error = store.record(handle, 1.0, at(interval)).unwrap_err();
        assert!(
            matches!(error, RondoError::Record(RecordError::Expired { .. })),
            "{error}"
        );
        assert!(store.record_batch(&[(handle, 1.0)], at(interval)).is_err());
    }
    assert_holds(&store, &path, handle, &[12, 21], "after refused points");
    drop(store);

    let store = Store::open_existing(&path).unwrap();
    assert_holds(&store, &path, handle, &[12, 21], "reopened");
}

/// A write to `slot` of the tier's slab that a process stopped inside.
fn stop_write(path: &Path, slot: u32) {
    let lease = WriterLease::acquire(path).unwrap();
    let mut slab = Slab::open(path.join("schema_0").join("tier_0.slab"), &lease).unwrap();
    let mut writer = slab.begin_write(slot).unwrap();
    writer.clear(2);
    writer.set_timestamp(at(20 + u64::from(slot)));
    // A process that stops runs no destructor.
    std::mem::forget(writer);
}

#[test]
fn a_sparse_tier_reads_what_a_recovery_leaves() {
    let dir = tempdir().unwrap();

    // The newest row, in slot 2, was being written. It is lost; the newest
    // left is interval 10 in slot 0, with empty slots either side and the
    // older rows at the far end of the slab.
    let path = dir.path().join("newest");
    let (store, handle) = sparse(&path);
    drop(store);
    stop_write(&path, 2);
    // A reader that gets there before the writer returns no row of a slab
    // with a write open, and says how many it could not read.
    {
        let reader = StoreReader::open(&path).unwrap();
        let pending = reader.query(handle, 0, 0, u64::MAX).unwrap();
        assert_eq!(pending.count(), 0);
    }
    let mut store = Store::open_existing(&path).unwrap();
    assert_holds(&store, &path, handle, &[8, 9, 10], "the newest row lost");
    assert!(store.tier_info(0, 0).unwrap().has_wrapped);
    store.record(handle, 12.0, at(12)).unwrap();
    assert_holds(&store, &path, handle, &[8, 9, 10, 12], "written again");

    // A row in the middle, interval 9 in slot 9.
    let path = dir.path().join("middle");
    let (store, handle) = sparse(&path);
    drop(store);
    stop_write(&path, 9);
    let store = Store::open_existing(&path).unwrap();
    assert_holds(&store, &path, handle, &[8, 10, 12], "a middle row lost");

    // A row that was new, interval 13 in slot 3: nothing is lost.
    let path = dir.path().join("new");
    let (store, handle) = sparse(&path);
    drop(store);
    stop_write(&path, 3);
    let store = Store::open_existing(&path).unwrap();
    assert_holds(&store, &path, handle, &[8, 9, 10, 12], "a new row undone");
}
