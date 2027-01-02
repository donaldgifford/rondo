//! What a store does with input it cannot use: handles it did not issue,
//! batches that are wrong part of the way in, schemas no slab can hold, and
//! files that are not where their metadata says.
//!
//! In every case the answer is an error, not a panic, and nothing on disk
//! changes. CI runs these in a release build as well, where debug assertions
//! are off.

use std::collections::BTreeMap;
use std::path::Path;
use std::time::Duration;

use rondo::schema::{ConsolidationFn, LabelMatcher, SchemaConfig, TierConfig};
use rondo::{SeriesHandle, Store, StoreReader};
use tempfile::tempdir;

const SECOND: u64 = 1_000_000_000;
const BASE: u64 = 1_640_000_000 * SECOND;

fn tier(interval: u64, retention: u64, consolidated: bool) -> TierConfig {
    TierConfig {
        interval: Duration::from_secs(interval),
        retention: Duration::from_secs(retention),
        consolidation_fn: consolidated.then_some(ConsolidationFn::Average),
    }
}

fn schema(name: &str, tiers: Vec<TierConfig>, max_series: u32) -> SchemaConfig {
    SchemaConfig {
        name: name.to_string(),
        label_matcher: LabelMatcher::new([("kind", name)]),
        tiers,
        max_series,
    }
}

fn labels(kind: &str) -> [(String, String); 1] {
    [("kind".to_string(), kind.to_string())]
}

/// A value that says which write and which column it came from.
fn marker(write: u64, column: u32) -> f64 {
    f64::from(u32::try_from(write * 100).unwrap() + column)
}

/// Every file of a store, by relative path.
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

/// Two schemas: `a` with 3 columns and two series, `b` with 2 columns and
/// one series. A few points in each.
fn populated(path: &Path) -> (Store, [SeriesHandle; 3]) {
    let schemas = vec![
        schema("a", vec![tier(1, 10, false), tier(10, 100, true)], 3),
        schema("b", vec![tier(1, 4, false)], 2),
    ];
    let mut store = Store::open(path, schemas).unwrap();
    let a0 = store.register("a0", &labels("a")).unwrap();
    let a1 = store.register("a1", &labels("a")).unwrap();
    let b0 = store.register("b0", &labels("b")).unwrap();
    store
        .record_batch(&[(a0, 1.0), (a1, 2.0), (b0, 3.0)], BASE)
        .unwrap();
    (store, [a0, a1, b0])
}

/// Handles no store issued, starting with the first one past each limit.
fn invalid_handles() -> Vec<(&'static str, SeriesHandle)> {
    vec![
        ("first unregistered column of a", SeriesHandle::new(0, 2, 2)),
        ("first column past a's slab", SeriesHandle::new(0, 3, 3)),
        ("largest column", SeriesHandle::new(0, u32::MAX, u32::MAX)),
        ("first unregistered column of b", SeriesHandle::new(1, 1, 1)),
        ("a's column in b", SeriesHandle::new(1, 2, 2)),
        ("first schema past the end", SeriesHandle::new(2, 0, 0)),
        ("largest schema", SeriesHandle::new(usize::MAX, 0, 0)),
        (
            "column that is not the series' own",
            SeriesHandle::new(0, 0, 1),
        ),
        (
            "valid ID, column out of the slab",
            SeriesHandle::new(0, 1, 3),
        ),
        (
            "valid ID, largest column",
            SeriesHandle::new(0, 0, u32::MAX),
        ),
    ]
}

#[test]
fn invalid_handles_are_refused_everywhere_and_change_nothing() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("store");
    let (mut store, [a0, _, _]) = populated(&path);
    let reader = StoreReader::open(&path).unwrap();
    let before = snapshot(&path);

    for (what, handle) in invalid_handles() {
        assert!(
            store.record(handle, 1.0, BASE + SECOND).is_err(),
            "record: {what}"
        );
        assert!(
            store.record_batch(&[(handle, 1.0)], BASE + SECOND).is_err(),
            "record_batch: {what}"
        );
        assert!(
            store.query(handle, 0, 1, u64::MAX).is_err(),
            "query: {what}"
        );
        assert!(
            store.query_auto(handle, 1, u64::MAX).is_err(),
            "query_auto: {what}"
        );
        assert!(store.series_info(&handle).is_none(), "series_info: {what}");
        assert!(
            reader.query(handle, 0, 1, u64::MAX).is_err(),
            "reader query: {what}"
        );
        assert!(
            reader.query_auto(handle, 1, u64::MAX).is_err(),
            "reader query_auto: {what}"
        );
        assert!(
            reader.series_info(&handle).is_none(),
            "reader series_info: {what}"
        );
    }

    // Indices that are not handles.
    assert!(store.tier_info(2, 0).is_none());
    assert!(store.tier_info(0, 2).is_none());
    assert!(store.tier_info(usize::MAX, usize::MAX).is_none());
    assert!(reader.tier_info(2, 0).is_none());
    assert!(reader.tier_info(1, 1).is_none());
    assert_eq!(store.tier_count(usize::MAX), 0);
    assert_eq!(reader.tier_count(2), 0);
    assert_eq!(store.schema_series_count(usize::MAX), 0);
    assert!(store.query(a0, 2, 1, u64::MAX).is_err());
    assert!(store.query(a0, usize::MAX, 1, u64::MAX).is_err());
    assert!(reader.query(a0, 2, 1, u64::MAX).is_err());

    assert_eq!(snapshot(&path), before);
    assert_eq!(store.query(a0, 0, 1, u64::MAX).unwrap().count(), 1);
}

#[test]
fn a_batch_that_is_wrong_late_is_not_recorded_at_all() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("store");
    let (mut store, [a0, a1, b0]) = populated(&path);
    let before = snapshot(&path);
    let next = BASE + SECOND;

    // Valid entries first, in both schemas, then the one that is refused.
    for (what, handle) in invalid_handles() {
        let batch = [(a0, 10.0), (b0, 30.0), (a1, 20.0), (handle, 40.0)];
        assert!(store.record_batch(&batch, next).is_err(), "{what}");
        assert_eq!(snapshot(&path), before, "{what}");
    }

    for bad in [f64::INFINITY, f64::NEG_INFINITY] {
        let batch = [(a0, 10.0), (b0, 30.0), (a1, bad)];
        assert!(store.record_batch(&batch, next).is_err());
        assert_eq!(snapshot(&path), before);
    }

    let batch = [(a0, 10.0), (b0, 30.0), (a1, 20.0)];
    assert!(store.record_batch(&batch, 0).is_err(), "timestamp 0");
    assert_eq!(snapshot(&path), before);

    // The same batch without the fault goes in whole.
    store.record_batch(&batch, next).unwrap();
    for (handle, value) in batch {
        let points: Vec<_> = store.query(handle, 0, next, next + 1).unwrap().collect();
        assert_eq!(points, vec![(next, value)]);
    }
    // NaN is a value like any other to record, and reads back as no point.
    store
        .record_batch(&[(a0, f64::NAN)], next + SECOND)
        .unwrap();
}

#[test]
fn a_schema_no_slab_can_hold_is_refused_before_anything_is_created() {
    let dir = tempdir().unwrap();

    // A billion slots of four billion series: the size does not fit in 64
    // bits. Nothing is allocated to find that out.
    let cases = [
        (
            "overflows u64",
            schema("a", vec![tier(1, 1_000_000_000, false)], u32::MAX),
        ),
        (
            "fits u64, past the slab limit",
            schema("a", vec![tier(1, 1_000_000, false)], 1 << 20),
        ),
        (
            "second tier too large",
            schema(
                "a",
                vec![tier(1, 10, false), tier(2, 2_000_000, true)],
                1 << 20,
            ),
        ),
        (
            "more slots than a tier may have",
            schema("a", vec![tier(1, 5_000_000_000, false)], 1),
        ),
    ];
    for (what, bad) in cases {
        let path = dir.path().join("never");
        assert!(Store::open(&path, vec![bad]).is_err(), "{what}");
        assert!(!path.exists(), "{what}: nothing was created");
    }

    // Durations whose nanoseconds do not fit in 64 bits.
    let huge = TierConfig {
        interval: Duration::from_secs(u64::MAX),
        retention: Duration::MAX,
        consolidation_fn: None,
    };
    // Dividing them must not wrap: about 2^64 seconds over 2^64 seconds.
    assert_eq!(huge.slot_count(), 1);
    let path = dir.path().join("never");
    assert!(Store::open(&path, vec![schema("a", vec![huge], 1)]).is_err());
    assert!(!path.exists());

    // Zero anywhere.
    for bad in [
        schema("a", vec![tier(1, 10, false)], 0),
        schema("a", vec![tier(0, 10, false)], 1),
        schema("a", vec![tier(1, 0, false)], 1),
        schema("a", vec![], 1),
    ] {
        let path = dir.path().join("never");
        assert!(Store::open(&path, vec![bad]).is_err());
        assert!(!path.exists());
    }
}

/// One slot, one column: the smallest ring there is. Then odd and even
/// column counts around the 8-byte padding, and rings of 2 and 3 slots.
#[test]
fn every_small_shape_records_wraps_and_reopens() {
    for slots in [1u64, 2, 3, 8] {
        for columns in [1u32, 2, 3, 4, 7, 8] {
            let dir = tempdir().unwrap();
            let path = dir.path().join("store");
            let shape = format!("{slots} slots, {columns} columns");
            let schemas = vec![schema("a", vec![tier(1, slots, false)], columns)];

            let mut store = Store::open(&path, schemas).unwrap();
            let handles: Vec<_> = (0..columns)
                .map(|i| store.register(&format!("s{i}"), &labels("a")).unwrap())
                .collect();
            assert!(
                store.register("one_too_many", &labels("a")).is_err(),
                "{shape}"
            );
            let reader = StoreReader::open(&path).unwrap();

            // Three laps, every series each time; the value says which.
            let laps = slots * 3;
            for i in 0..laps {
                let entries: Vec<_> = handles.iter().map(|h| (*h, marker(i, h.column))).collect();
                store.record_batch(&entries, BASE + i * SECOND).unwrap();
            }

            let check = |seen: Vec<(u64, f64)>, column: u32, who: &str| {
                assert_eq!(seen.len() as u64, slots, "{shape}, {who}");
                for (n, (timestamp, value)) in seen.into_iter().enumerate() {
                    let i = laps - slots + n as u64;
                    assert_eq!(timestamp, BASE + i * SECOND, "{shape}, {who}");
                    assert_eq!(value, marker(i, column), "{shape}, {who}");
                }
            };
            for handle in &handles {
                let owned = store.query(*handle, 0, 1, u64::MAX).unwrap().collect();
                check(owned, handle.column, "writer");
                let seen = reader.query(*handle, 0, 1, u64::MAX).unwrap().collect();
                check(seen, handle.column, "reader");
            }

            // One more lap with the first series alone: the others read as
            // nothing, in every shape.
            for i in laps..laps + slots {
                store.record(handles[0], 1.0, BASE + i * SECOND).unwrap();
            }
            for handle in &handles[1..] {
                assert_eq!(
                    reader.query(*handle, 0, 1, u64::MAX).unwrap().count(),
                    0,
                    "{shape}"
                );
            }

            drop(store);
            let store = Store::open_existing(&path).unwrap();
            assert_eq!(
                store.query(handles[0], 0, 1, u64::MAX).unwrap().count() as u64,
                slots,
                "{shape}, reopened"
            );
            let info = store.tier_info(0, 0).unwrap();
            assert_eq!(u64::from(info.slot_count), slots);
            assert_eq!(
                info.newest_timestamp,
                Some(BASE + (laps + slots - 1) * SECOND)
            );
        }
    }
}

#[test]
fn slabs_in_each_others_place_are_refused() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("store");

    // Two tiers of one schema: the same schema hash in both slabs. Only
    // their shape tells them apart.
    let schemas = vec![schema(
        "a",
        vec![tier(1, 10, false), tier(2, 20, true), tier(10, 100, true)],
        3,
    )];
    drop(Store::open(&path, schemas.clone()).unwrap());
    let slab = |tier: usize| path.join("schema_0").join(format!("tier_{tier}.slab"));
    let swap = |x: usize, y: usize| {
        let spare = path.join("spare");
        std::fs::rename(slab(x), &spare).unwrap();
        std::fs::rename(slab(y), slab(x)).unwrap();
        std::fs::rename(&spare, slab(y)).unwrap();
    };

    // All three have 10 slots of 3 columns, so the files are the same size
    // and each is a valid slab. Only the interval says which tier it is.
    for (x, y) in [(0, 1), (1, 2), (0, 2)] {
        swap(x, y);
        assert!(Store::open_existing(&path).is_err(), "writer: {x} and {y}");
        assert!(
            Store::open(&path, schemas.clone()).is_err(),
            "writer: {x} and {y}"
        );
        assert!(StoreReader::open(&path).is_err(), "reader: {x} and {y}");
        swap(x, y);
    }
    Store::open_existing(&path).unwrap();
    StoreReader::open(&path).unwrap();

    // Tiers that differ in slot count as well.
    let sized = dir.path().join("sized");
    let schemas = vec![schema("a", vec![tier(1, 10, false), tier(2, 40, true)], 3)];
    drop(Store::open(&sized, schemas).unwrap());
    let tier_file = |tier: usize| sized.join("schema_0").join(format!("tier_{tier}.slab"));
    assert_ne!(
        std::fs::metadata(tier_file(0)).unwrap().len(),
        std::fs::metadata(tier_file(1)).unwrap().len()
    );
    let spare = sized.join("spare");
    std::fs::rename(tier_file(0), &spare).unwrap();
    std::fs::rename(tier_file(1), tier_file(0)).unwrap();
    std::fs::rename(&spare, tier_file(1)).unwrap();
    assert!(Store::open_existing(&sized).is_err());
    assert!(StoreReader::open(&sized).is_err());
}

#[test]
fn metadata_that_was_edited_is_refused() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("store");
    drop(populated(&path));
    let meta_path = path.join("meta.json");
    let good = std::fs::read_to_string(&meta_path).unwrap();
    let meta: serde_json::Value = serde_json::from_str(&good).unwrap();

    // A schema changed without its hash: the hash no longer matches.
    let mut bad = meta.clone();
    bad["schemas"][0]["max_series"] = 4.into();
    // A hash changed without its schema.
    let mut rehashed = meta.clone();
    rehashed["schemas"][1]["hash"] = 12345.into();
    // A schema that validation refuses.
    let mut invalid = meta.clone();
    invalid["schemas"][0]["max_series"] = 0.into();

    for (what, bad) in [
        ("edited", bad),
        ("rehashed", rehashed),
        ("invalid", invalid),
    ] {
        std::fs::write(&meta_path, serde_json::to_string(&bad).unwrap()).unwrap();
        assert!(Store::open_existing(&path).is_err(), "writer: {what}");
        assert!(StoreReader::open(&path).is_err(), "reader: {what}");
    }

    std::fs::write(&meta_path, good).unwrap();
    Store::open_existing(&path).unwrap();
}
