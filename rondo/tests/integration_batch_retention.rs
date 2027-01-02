//! A batch across schemas whose timestamp one of them no longer retains.
//!
//! `Store::record_batch` records a batch whole or not at all when what is
//! wrong with it can be known beforehand. Whether a timestamp is older than
//! a tier retains is known beforehand, for every schema the batch touches.

use std::collections::BTreeMap;
use std::path::Path;
use std::time::Duration;

use rondo::error::RecordError;
use rondo::schema::{LabelMatcher, SchemaConfig, TierConfig};
use rondo::{RondoError, SeriesHandle, Store, StoreReader};
use tempfile::tempdir;

const SECOND: u64 = 1_000_000_000;
/// A multiple of ten seconds, so interval `n` is in slot `n % 10`.
const BASE: u64 = 1_640_000_000 * SECOND;

/// Two schemas, each one tier of ten one-second slots.
fn schemas() -> Vec<SchemaConfig> {
    ["a", "b"]
        .into_iter()
        .map(|kind| SchemaConfig {
            name: kind.to_string(),
            label_matcher: LabelMatcher::new([("kind", kind)]),
            tiers: vec![TierConfig {
                interval: Duration::from_secs(1),
                retention: Duration::from_secs(10),
                consolidation_fn: None,
            }],
            max_series: 2,
        })
        .collect()
}

fn at(interval: u64) -> u64 {
    BASE + interval * SECOND
}

/// Every file of a store, by relative path: slabs with their cursors and
/// sequences, and the index.
fn snapshot(store: &Path) -> BTreeMap<String, Vec<u8>> {
    fn walk(root: &Path, dir: &Path, files: &mut BTreeMap<String, Vec<u8>>) {
        for entry in std::fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                walk(root, &path, files);
            } else {
                let name = path.strip_prefix(root).unwrap().display().to_string();
                files.insert(name, std::fs::read(&path).unwrap());
            }
        }
    }
    let mut files = BTreeMap::new();
    walk(store, store, &mut files);
    files
}

/// A store whose schema `a` has its newest row at interval `newest_a` and
/// whose schema `b` at `newest_b`.
fn store(path: &Path, newest_a: u64, newest_b: u64) -> (Store, [SeriesHandle; 2]) {
    let mut store = Store::open(path, schemas()).unwrap();
    let a = store
        .register("gauge", &[("kind".to_string(), "a".to_string())])
        .unwrap();
    let b = store
        .register("gauge", &[("kind".to_string(), "b".to_string())])
        .unwrap();
    assert_eq!((a.schema_index, b.schema_index), (0, 1));
    store.record(a, 1.0, at(newest_a)).unwrap();
    store.record(b, 1.0, at(newest_b)).unwrap();
    (store, [a, b])
}

fn points(store: &Store, handle: SeriesHandle) -> Vec<(u64, f64)> {
    store.query(handle, 0, 0, u64::MAX).unwrap().collect()
}

#[test]
fn a_batch_one_schema_no_longer_retains_changes_no_schema() {
    let dir = tempdir().unwrap();

    // Interval 18 is inside what a ring at 20 keeps (11..=20) and long gone
    // from one at 100 (91..=100). Once with the second schema the one that
    // refuses and once with the first, so that whichever schema's group is
    // written first, one of the two has the valid group in front.
    for (name, newest_a, newest_b) in [("b-expired", 20, 100), ("a-expired", 100, 20)] {
        let path = dir.path().join(name);
        let (mut store, [a, b]) = store(&path, newest_a, newest_b);
        let before = snapshot(&path);

        // Both orders of the entries, too.
        for entries in [[(a, 7.0), (b, 8.0)], [(b, 8.0), (a, 7.0)]] {
            let error = store.record_batch(&entries, at(18)).unwrap_err();
            assert!(
                matches!(error, RondoError::Record(RecordError::Expired { .. })),
                "{name}: {error}"
            );
            assert_eq!(
                snapshot(&path),
                before,
                "{name}: a refused batch changed a slab"
            );
        }
        assert_eq!(points(&store, a), [(at(newest_a), 1.0)], "{name}");
        assert_eq!(points(&store, b), [(at(newest_b), 1.0)], "{name}");
    }
}

#[test]
fn a_batch_every_schema_retains_is_recorded_in_all_of_them() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("store");
    let (mut store, [a, b]) = store(&path, 20, 25);

    // Interval 18 is late for both and inside both laps.
    store.record_batch(&[(a, 7.0), (b, 8.0)], at(18)).unwrap();
    // And a new interval for both.
    store.record_batch(&[(b, 9.0), (a, 6.0)], at(26)).unwrap();

    let expected_a = [(at(18), 7.0), (at(20), 1.0), (at(26), 6.0)];
    let expected_b = [(at(18), 8.0), (at(25), 1.0), (at(26), 9.0)];
    assert_eq!(points(&store, a), expected_a);
    assert_eq!(points(&store, b), expected_b);

    let reader = StoreReader::open(&path).unwrap();
    let read = |handle| -> Vec<_> { reader.query(handle, 0, 0, u64::MAX).unwrap().collect() };
    assert_eq!(read(a), expected_a);
    assert_eq!(read(b), expected_b);
}
