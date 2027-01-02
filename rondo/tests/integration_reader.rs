//! Integration tests for reading a store that another handle owns.
//!
//! A `StoreReader` on the same directory as a `Store` stands in for a second
//! process: both map the same files, and neither shares state with the other.

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::time::Duration;

use rondo::schema::{LabelMatcher, SchemaConfig, TierConfig};
use rondo::{Store, StoreReader};
use tempfile::tempdir;

const SECOND: u64 = 1_000_000_000;
const BASE: u64 = 1_640_000_000 * SECOND;

/// One tier of ten 1s slots.
fn schemas() -> Vec<SchemaConfig> {
    vec![SchemaConfig {
        name: "vmm".to_string(),
        label_matcher: LabelMatcher::new([("kind", "vmm")]),
        tiers: vec![TierConfig {
            interval: Duration::from_secs(1),
            retention: Duration::from_secs(10),
            consolidation_fn: None,
        }],
        max_series: 8,
    }]
}

fn labels() -> [(String, String); 1] {
    [("kind".to_string(), "vmm".to_string())]
}

/// Sets the mode of every file and directory under `path`.
fn chmod_tree(path: &Path, file_mode: u32, dir_mode: u32) {
    if path.is_dir() {
        // Open the directory up first, so that its entries can be listed.
        fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
        for entry in fs::read_dir(path).unwrap() {
            chmod_tree(&entry.unwrap().path(), file_mode, dir_mode);
        }
        fs::set_permissions(path, fs::Permissions::from_mode(dir_mode)).unwrap();
    } else {
        fs::set_permissions(path, fs::Permissions::from_mode(file_mode)).unwrap();
    }
}

#[test]
fn reader_opens_a_store_it_cannot_write() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("store");
    let handle = {
        let mut store = Store::open(&path, schemas()).unwrap();
        let handle = store.register("uptime", &labels()).unwrap();
        store.record(handle, 7.0, BASE).unwrap();
        handle
    };

    chmod_tree(&path, 0o444, 0o555);

    let reader = StoreReader::open(&path).unwrap();
    assert_eq!(reader.handles(), vec![handle]);
    assert_eq!(
        reader.series_info(&handle).unwrap(),
        ("uptime", &labels()[..])
    );
    let points: Vec<_> = reader
        .query(handle, 0, BASE, BASE + SECOND)
        .unwrap()
        .collect();
    assert_eq!(points, vec![(BASE, 7.0)]);

    // The writer's way in needs write access. Root ignores file modes, so
    // this half only means something for an ordinary user.
    let is_root = fs::metadata("/proc/self").is_ok_and(|m| {
        use std::os::unix::fs::MetadataExt;
        m.uid() == 0
    });
    if !is_root {
        assert!(Store::open_existing(&path).is_err());
    }

    // Let the temporary directory be removed.
    chmod_tree(&path, 0o644, 0o755);
}

#[test]
fn reader_does_not_create_a_store() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("missing");
    assert!(StoreReader::open(&path).is_err());
    assert!(!path.exists());
}

#[test]
fn reader_sees_points_written_after_it_opened() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("store");
    let mut store = Store::open(&path, schemas()).unwrap();
    let handle = store.register("uptime", &labels()).unwrap();
    store.record(handle, 0.0, BASE).unwrap();

    // Opened while the ring holds one point and has not wrapped.
    let reader = StoreReader::open(&path).unwrap();
    assert_eq!(reader.query(handle, 0, 1, u64::MAX).unwrap().count(), 1);
    assert!(!reader.tier_info(0, 0).unwrap().has_wrapped);

    // The writer goes one and a half times round the ring.
    for i in 1..15u32 {
        store
            .record(handle, f64::from(i), BASE + u64::from(i) * SECOND)
            .unwrap();
    }

    let seen: Vec<_> = reader.query(handle, 0, 1, u64::MAX).unwrap().collect();
    let owned: Vec<_> = store.query(handle, 0, 1, u64::MAX).unwrap().collect();
    assert_eq!(seen.len(), 10, "a full ring of ten slots");
    assert_eq!(
        seen, owned,
        "the reader sees what the writer sees, in order"
    );

    let info = reader.tier_info(0, 0).unwrap();
    assert!(info.has_wrapped);
    assert_eq!(info.oldest_timestamp, Some(BASE + 5 * SECOND));
    assert_eq!(info.newest_timestamp, Some(BASE + 14 * SECOND));
}

#[test]
fn reader_picks_up_series_registered_after_it_opened() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("store");
    let mut store = Store::open(&path, schemas()).unwrap();
    let first = store.register("uptime", &labels()).unwrap();

    let mut reader = StoreReader::open(&path).unwrap();
    assert_eq!(reader.handles(), vec![first]);
    assert!(!reader.is_stale());
    assert!(!reader.refresh().unwrap());

    let second = store.register("exits", &labels()).unwrap();
    store.record(second, 3.0, BASE).unwrap();

    // Not listed until the reader looks again.
    assert_eq!(reader.series_count(), 1);
    assert!(reader.is_stale());
    assert!(reader.refresh().unwrap());
    assert!(!reader.is_stale());

    let mut handles = reader.handles();
    handles.sort_by_key(|handle| handle.column);
    assert_eq!(handles, vec![first, second]);
    assert_eq!(reader.series_info(&second).unwrap().0, "exits");
    let points: Vec<_> = reader.query(second, 0, 1, u64::MAX).unwrap().collect();
    assert_eq!(points, vec![(BASE, 3.0)]);
}

#[test]
fn reader_rejects_bad_tiers_and_ranges() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("store");
    let mut store = Store::open(&path, schemas()).unwrap();
    let handle = store.register("uptime", &labels()).unwrap();

    let reader = StoreReader::open(&path).unwrap();
    assert!(reader.query(handle, 1, 1, 2).is_err());
    assert!(reader.query(handle, 0, 2, 2).is_err());
    assert!(reader.query_auto(handle, 2, 1).is_err());
    assert_eq!(
        reader.query_auto(handle, 1, u64::MAX).unwrap().tier_used(),
        0
    );
}

/// A writer and a reader at full speed on the same store.
///
/// Every series of a batch is given the batch's index as its value, so a
/// point is right exactly when its value matches its timestamp. A reader that
/// paired a slot's new timestamp with a value from the lap before would show
/// a value ten too small.
///
/// Returns `(points_checked, wrong_points, contended_points)`.
fn race_reader_against_writer(batches: u32) -> (u64, u64, u64) {
    let dir = tempdir().unwrap();
    let path = dir.path().join("store");
    let mut store = Store::open(&path, schemas()).unwrap();
    let handles: Vec<_> = (0..8)
        .map(|i| store.register(&format!("series_{i}"), &labels()).unwrap())
        .collect();
    store
        .record_batch(&handles.iter().map(|h| (*h, 0.0)).collect::<Vec<_>>(), BASE)
        .unwrap();

    let reader = StoreReader::open(&path).unwrap();
    let done = std::sync::atomic::AtomicBool::new(false);

    std::thread::scope(|scope| {
        let checker = scope.spawn(|| {
            let (mut checked, mut wrong, mut contended) = (0u64, 0u64, 0u64);
            while !done.load(std::sync::atomic::Ordering::Relaxed) {
                for handle in &handles {
                    let mut result = reader.query(*handle, 0, 1, u64::MAX).unwrap();
                    for (timestamp, value) in result.by_ref() {
                        checked += 1;
                        #[allow(clippy::cast_precision_loss)]
                        let expected = ((timestamp - BASE) / SECOND) as f64;
                        if value.to_bits() != expected.to_bits() {
                            wrong += 1;
                        }
                    }
                    contended += u64::from(result.contended());
                }
            }
            (checked, wrong, contended)
        });

        let mut entries: Vec<_> = handles.iter().map(|h| (*h, 0.0)).collect();
        for i in 1..=batches {
            for entry in &mut entries {
                entry.1 = f64::from(i);
            }
            store
                .record_batch(&entries, BASE + u64::from(i) * SECOND)
                .unwrap();
        }
        done.store(true, std::sync::atomic::Ordering::Relaxed);
        checker.join().unwrap()
    })
}

// The writer and the reader here are two threads of this process, each with
// its own mapping of the files. That is a supported arrangement: every access
// to a shared field is atomic on both sides, so the threads may overlap. The
// same contract is checked under Miri in `rondo/src/pure_buffer.rs`, and
// between real processes in `integration_process.rs`.
#[test]
fn reader_never_pairs_a_timestamp_with_another_writes_value() {
    let (checked, wrong, _contended) = race_reader_against_writer(300_000);
    assert!(checked > 0);
    assert_eq!(wrong, 0, "of {checked} points read while the writer wrote");
}
