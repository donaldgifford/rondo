//! Series registration across schemas of unequal shape.
//!
//! Every tier of a schema carries that schema's series directory and series
//! count, and no other schema's. The count decides how many columns a reused
//! slot is cleared for, so a count that belongs to another schema either
//! leaves stale values or reaches outside the slab.

use std::path::Path;
use std::time::Duration;

use rondo::schema::{ConsolidationFn, LabelMatcher, SchemaConfig, TierConfig};
use rondo::slab::SlabView;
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

/// Schema A: 2 tiers, room for 5 series. Schema B: 3 tiers, room for 2.
fn schemas() -> Vec<SchemaConfig> {
    vec![
        SchemaConfig {
            name: "a".to_string(),
            label_matcher: LabelMatcher::new([("kind", "a")]),
            tiers: vec![tier(1, 10, false), tier(10, 100, true)],
            max_series: 5,
        },
        SchemaConfig {
            name: "b".to_string(),
            label_matcher: LabelMatcher::new([("kind", "b")]),
            tiers: vec![tier(1, 4, false), tier(2, 8, true), tier(4, 16, true)],
            max_series: 2,
        },
    ]
}

const TIERS: [usize; 2] = [2, 3];
const CAPACITY: [u32; 2] = [5, 2];

fn labels(kind: &str) -> [(String, String); 1] {
    [("kind".to_string(), kind.to_string())]
}

/// Checks the series count and the whole series directory of every slab.
fn assert_slabs(store_path: &Path, registered: [u32; 2]) {
    for schema_index in 0..2 {
        for tier_index in 0..TIERS[schema_index] {
            let path = store_path
                .join(format!("schema_{schema_index}"))
                .join(format!("tier_{tier_index}.slab"));
            let slab = SlabView::open(&path).unwrap();
            let view = slab.view();
            let place = format!("schema {schema_index} tier {tier_index}");

            assert_eq!(view.max_series(), CAPACITY[schema_index], "{place}");
            assert_eq!(view.series_count(), registered[schema_index], "{place}");
            for series_id in 0..CAPACITY[schema_index] {
                let expected = (series_id < registered[schema_index]).then_some(series_id);
                assert_eq!(view.series_column(series_id), expected, "{place}");
            }
            assert_eq!(view.series_column(CAPACITY[schema_index]), None, "{place}");
        }
    }
}

fn points(reader: &StoreReader, handle: SeriesHandle) -> Vec<(u64, f64)> {
    reader.query(handle, 0, 1, u64::MAX).unwrap().collect()
}

#[test]
fn interleaved_registration_reaches_each_schemas_tiers_and_no_others() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("store");
    let mut store = Store::open(&path, schemas()).unwrap();
    let mut reader = StoreReader::open(&path).unwrap();
    assert_slabs(&path, [0, 0]);
    assert!(!reader.is_stale());

    // Three series of A and one of B, interleaved.
    let mut registered = [0u32; 2];
    let mut handles = Vec::new();
    for (name, kind) in [("a0", "a"), ("a1", "a"), ("b0", "b"), ("a2", "a")] {
        let handle = store.register(name, &labels(kind)).unwrap();
        let schema_index = usize::from(kind == "b");
        assert_eq!(handle.schema_index, schema_index);
        assert_eq!(handle.series_id, registered[schema_index]);
        assert_eq!(handle.column, registered[schema_index]);
        registered[schema_index] += 1;
        handles.push(handle);

        assert_slabs(&path, registered);
        assert_eq!(store.schema_series_count(0), registered[0]);
        assert_eq!(store.schema_series_count(1), registered[1]);

        // The reader notices through the slab of the right schema, and the
        // index is already there when it looks.
        assert!(reader.is_stale(), "after {name}");
        assert!(reader.refresh().unwrap(), "after {name}");
        assert!(!reader.is_stale(), "after {name}");
        assert_eq!(reader.series_info(&handle).unwrap().0, name);
    }
    assert_eq!(registered, [3, 1]);
    let (a0, a1, b0, a2) = (handles[0], handles[1], handles[2], handles[3]);

    // Registering what is registered changes nothing.
    assert_eq!(store.register("a1", &labels("a")).unwrap(), a1);
    assert_slabs(&path, [3, 1]);
    assert!(!reader.is_stale());

    // Sparse reuse in A: every series on the first lap, only a0 on the
    // second. a1 and a2 must not come back under the second lap's
    // timestamps.
    for i in 0..10u32 {
        let entries = [(a0, f64::from(i)), (a1, 100.0), (a2, 200.0)];
        store
            .record_batch(&entries, BASE + u64::from(i) * SECOND)
            .unwrap();
    }
    assert_eq!(points(&reader, a1).len(), 10);
    for i in 10..20u32 {
        store
            .record(a0, f64::from(i), BASE + u64::from(i) * SECOND)
            .unwrap();
    }
    assert_eq!(points(&reader, a0).len(), 10);
    assert_eq!(points(&reader, a0)[0], (BASE + 10 * SECOND, 10.0));
    assert!(points(&reader, a1).is_empty(), "a1 was cleared");
    assert!(points(&reader, a2).is_empty(), "a2 was cleared");

    // Reuse in B, whose tier 0 has 4 slots and room for 2 series, fewer
    // than A has registered. Clearing with A's count would reach outside
    // B's slab.
    for i in 0..9u32 {
        store
            .record(b0, f64::from(i), BASE + u64::from(i) * SECOND)
            .unwrap();
    }
    let seen = points(&reader, b0);
    assert_eq!(seen.len(), 4);
    assert_eq!(seen[0], (BASE + 5 * SECOND, 5.0));
    assert_eq!(seen[3], (BASE + 8 * SECOND, 8.0));
    assert_slabs(&path, [3, 1]);

    // B fills up; A is not affected by B being full.
    let b1 = store.register("b1", &labels("b")).unwrap();
    assert!(store.register("b2", &labels("b")).is_err());
    assert_slabs(&path, [3, 2]);
    // Sparse reuse in B with both columns registered.
    store
        .record_batch(&[(b0, 1.0), (b1, 2.0)], BASE + 9 * SECOND)
        .unwrap();
    store.record(b0, 3.0, BASE + 13 * SECOND).unwrap();
    assert!(reader.refresh().unwrap());
    assert_eq!(
        points(&reader, b1),
        vec![],
        "b1's slot was reused by b0 alone"
    );
    assert_eq!(points(&reader, b0).last(), Some(&(BASE + 13 * SECOND, 3.0)));

    // Reopen: the same counts and directories, and registration goes on
    // where it stopped.
    drop(store);
    let mut store = Store::open_existing(&path).unwrap();
    assert_slabs(&path, [3, 2]);
    assert!(!reader.is_stale());
    let mut reopened = store.handles();
    reopened.sort_by_key(|h| (h.schema_index, h.series_id));
    assert_eq!(reopened, vec![a0, a1, a2, b0, b1]);

    let a3 = store.register("a3", &labels("a")).unwrap();
    assert_eq!((a3.schema_index, a3.series_id, a3.column), (0, 3, 3));
    assert_slabs(&path, [4, 2]);
    assert!(reader.refresh().unwrap());
    assert_eq!(reader.handles().len(), 6);
    assert_eq!(points(&reader, a0).len(), 10, "data survives the reopen");
}

/// Sets the series count of one slab. Offset 36 is the series count.
fn set_count(store: &Path, slab: &str, count: u32) {
    let file = store.join(slab);
    let mut bytes = std::fs::read(&file).unwrap();
    bytes[36..40].copy_from_slice(&count.to_ne_bytes());
    std::fs::write(&file, bytes).unwrap();
}

#[test]
fn open_finishes_a_registration_that_did_not_reach_every_slab() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("store");
    {
        let mut store = Store::open(&path, schemas()).unwrap();
        store.register("a0", &labels("a")).unwrap();
        store.register("a1", &labels("a")).unwrap();
        store.register("b0", &labels("b")).unwrap();
    }
    assert_slabs(&path, [2, 1]);

    // A registration saves the index, then writes each slab's directory
    // entries and, last, its count. Stopped part of the way, some slabs
    // still have the count from before.
    set_count(&path, "schema_0/tier_1.slab", 1);
    set_count(&path, "schema_1/tier_2.slab", 0);

    // A reader is content with that: the slabs know of no series the index
    // lacks.
    StoreReader::open(&path).unwrap();
    drop(Store::open_existing(&path).unwrap());
    assert_slabs(&path, [2, 1]);
}

#[test]
fn open_refuses_slabs_that_hold_series_the_index_does_not() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("store");
    {
        let mut store = Store::open(&path, schemas()).unwrap();
        store.register("a0", &labels("a")).unwrap();
        store.register("b0", &labels("b")).unwrap();
    }

    // The other way round cannot come from a registration that stopped. A
    // slab that counts a series the index does not know has a column of
    // data nobody can name, and the next series registered would be given
    // it. Not repaired: refused, and left as it is.
    let slab = "schema_1/tier_1.slab";
    let good = std::fs::read(path.join(slab)).unwrap();
    set_count(&path, slab, 2);
    let tampered = std::fs::read(path.join(slab)).unwrap();

    assert!(Store::open_existing(&path).is_err());
    assert!(Store::open(&path, schemas()).is_err());
    assert!(StoreReader::open(&path).is_err());
    assert_eq!(std::fs::read(path.join(slab)).unwrap(), tampered);

    std::fs::write(path.join(slab), good).unwrap();
    drop(Store::open_existing(&path).unwrap());
    assert_slabs(&path, [1, 1]);
}

#[test]
fn open_refuses_a_series_index_the_slabs_cannot_hold() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("store");
    {
        let mut store = Store::open(&path, schemas()).unwrap();
        store.register("a0", &labels("a")).unwrap();
        store.register("b0", &labels("b")).unwrap();
        store.register("b1", &labels("b")).unwrap();
    }
    let index_path = path.join("series_index.bin");
    let good = std::fs::read_to_string(&index_path).unwrap();
    let index: serde_json::Value = serde_json::from_str(&good).unwrap();

    let series_of = |index: &mut serde_json::Value, name: &str| -> usize {
        index["series"]
            .as_array()
            .unwrap()
            .iter()
            .position(|s| s["name"] == name)
            .unwrap()
    };

    let mut cases: Vec<(&str, serde_json::Value)> = Vec::new();
    {
        // A column outside the schema's slab.
        let mut bad = index.clone();
        let i = series_of(&mut bad, "b1");
        bad["series"][i]["column"] = 7.into();
        cases.push(("column out of range", bad));
    }
    {
        // Two series on one column.
        let mut bad = index.clone();
        let i = series_of(&mut bad, "b1");
        bad["series"][i]["column"] = 0.into();
        cases.push(("column used twice", bad));
    }
    {
        // Two series with one ID.
        let mut bad = index.clone();
        let i = series_of(&mut bad, "b1");
        bad["series"][i]["series_id"] = 0.into();
        cases.push(("series ID used twice", bad));
    }
    {
        // More series counted than the schema allows.
        let mut bad = index.clone();
        bad["next_series_id"][1] = 3.into();
        bad["next_column"][1] = 3.into();
        cases.push(("count above capacity", bad));
    }
    {
        // A count that the listed series do not add up to.
        let mut bad = index.clone();
        bad["next_series_id"][0] = 2.into();
        bad["next_column"][0] = 2.into();
        cases.push(("count without series", bad));
    }
    {
        // A schema that does not exist.
        let mut bad = index.clone();
        let i = series_of(&mut bad, "a0");
        bad["series"][i]["schema_index"] = 9.into();
        cases.push(("schema out of range", bad));
    }
    {
        // The same series listed twice.
        let mut bad = index.clone();
        let i = series_of(&mut bad, "a0");
        let copy = bad["series"][i].clone();
        bad["series"].as_array_mut().unwrap().push(copy);
        cases.push(("series listed twice", bad));
    }

    for (what, bad) in cases {
        std::fs::write(&index_path, serde_json::to_string(&bad).unwrap()).unwrap();
        assert!(Store::open_existing(&path).is_err(), "writer: {what}");
        assert!(StoreReader::open(&path).is_err(), "reader: {what}");
        // The refused index changed no slab.
        assert_slabs(&path, [1, 2]);
    }

    std::fs::write(&index_path, good).unwrap();
    Store::open_existing(&path).unwrap();
}
