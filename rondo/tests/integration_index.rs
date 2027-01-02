//! A store whose series index is missing, unreadable or not an index.
//!
//! `series_index.bin` is the only record of which series owns which column.
//! A store that exists is not opened without it, by a writer or a reader,
//! and a failed open changes nothing: starting again from an empty index
//! would erase the slabs' series directories and give the next series
//! registered a column that still holds another series' data.

use std::collections::BTreeMap;
use std::path::Path;
use std::time::Duration;

use rondo::error::StoreError;
use rondo::lease::WriterLease;
use rondo::schema::{LabelMatcher, SchemaConfig, TierConfig};
use rondo::slab::{Slab, SlabView};
use rondo::{RondoError, SeriesHandle, Store, StoreReader};
use tempfile::tempdir;

const SECOND: u64 = 1_000_000_000;
const BASE: u64 = 1_640_000_000 * SECOND;
const INDEX: &str = "series_index.bin";

fn schemas() -> Vec<SchemaConfig> {
    vec![SchemaConfig {
        name: "cpu".to_string(),
        label_matcher: LabelMatcher::any(),
        tiers: vec![
            TierConfig {
                interval: Duration::from_secs(1),
                retention: Duration::from_secs(10),
                consolidation_fn: None,
            },
            TierConfig {
                interval: Duration::from_secs(10),
                retention: Duration::from_secs(100),
                consolidation_fn: Some(rondo::ConsolidationFn::Average),
            },
        ],
        max_series: 4,
    }]
}

/// Every file of a store, by relative path.
fn snapshot(store: &Path) -> BTreeMap<String, Vec<u8>> {
    fn walk(root: &Path, dir: &Path, files: &mut BTreeMap<String, Vec<u8>>) {
        for entry in std::fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                walk(root, &path, files);
            } else if let Ok(bytes) = std::fs::read(&path) {
                let name = path.strip_prefix(root).unwrap().display().to_string();
                files.insert(name, bytes);
            }
        }
    }
    let mut files = BTreeMap::new();
    walk(store, store, &mut files);
    files
}

/// Two series with three points each.
fn populated(path: &Path) -> [SeriesHandle; 2] {
    let mut store = Store::open(path, schemas()).unwrap();
    let user = store.register("cpu.user", &[]).unwrap();
    let system = store.register("cpu.system", &[]).unwrap();
    for i in 0..3u32 {
        let entries = [(user, f64::from(i)), (system, 100.0 + f64::from(i))];
        store
            .record_batch(&entries, BASE + u64::from(i) * SECOND)
            .unwrap();
    }
    [user, system]
}

fn points(reader: &StoreReader, handle: SeriesHandle) -> Vec<(u64, f64)> {
    reader.query(handle, 0, 1, u64::MAX).unwrap().collect()
}

/// Nobody opens the store, and nothing in it changes.
fn assert_unopenable(path: &Path, what: &str) {
    let before = snapshot(path);
    assert!(Store::open_existing(path).is_err(), "open_existing: {what}");
    assert!(Store::open(path, schemas()).is_err(), "open: {what}");
    assert!(StoreReader::open(path).is_err(), "reader: {what}");
    assert_eq!(
        snapshot(path),
        before,
        "{what}: a failed open changed the store"
    );
}

#[test]
fn a_store_is_not_opened_without_its_series_index() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("store");
    let [user, system] = populated(&path);
    let index = path.join(INDEX);
    let good = std::fs::read(&index).unwrap();

    // Missing.
    std::fs::remove_file(&index).unwrap();
    assert_unopenable(&path, "missing");
    assert!(!index.exists(), "no empty index was put in its place");
    for result in [
        Store::open_existing(&path).map(drop),
        StoreReader::open(&path).map(drop),
    ] {
        assert!(
            matches!(
                result,
                Err(RondoError::Store(StoreError::SeriesIndexMissing { .. }))
            ),
            "missing is reported as missing"
        );
    }

    // Not an index: empty, cut short, not JSON, JSON of another shape.
    let half = &good[..good.len() / 2];
    for (what, bytes) in [
        ("empty", &b""[..]),
        ("cut short", half),
        ("not JSON", &b"\x00\x01\x02 not an index"[..]),
        ("another shape", &br#"{"series": "none"}"#[..]),
    ] {
        std::fs::write(&index, bytes).unwrap();
        assert_unopenable(&path, what);
        let error = Store::open_existing(&path).unwrap_err();
        assert!(
            matches!(
                error,
                RondoError::Store(StoreError::CorruptedMetadata { .. })
            ),
            "{what}: {error}"
        );
    }

    // A valid index of an empty store, in the place of this one's. The
    // slabs hold two series it does not know.
    let blank = dir.path().join("blank");
    drop(Store::open(&blank, schemas()).unwrap());
    std::fs::copy(blank.join(INDEX), &index).unwrap();
    assert_unopenable(&path, "an empty index");

    // An index that has lost its second series.
    let one = dir.path().join("one");
    {
        let mut store = Store::open(&one, schemas()).unwrap();
        store.register("cpu.user", &[]).unwrap();
    }
    std::fs::copy(one.join(INDEX), &index).unwrap();
    assert_unopenable(&path, "an index with a series missing");

    // Unreadable. (A process that may read anything, as root may, cannot
    // make this case.)
    std::fs::write(&index, &good).unwrap();
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&index, std::fs::Permissions::from_mode(0o000)).unwrap();
        if std::fs::read(&index).is_err() {
            assert!(Store::open_existing(&path).is_err(), "unreadable");
            assert!(StoreReader::open(&path).is_err(), "unreadable");
            let error = Store::open(&path, schemas()).unwrap_err();
            assert!(
                matches!(error, RondoError::Store(StoreError::DirectoryAccess { .. })),
                "unreadable is an I/O error, not a missing index: {error}"
            );
        }
        std::fs::set_permissions(&index, std::fs::Permissions::from_mode(0o644)).unwrap();
    }

    // With the index back, the series are who they were and hold what they
    // held.
    assert_eq!(std::fs::read(&index).unwrap(), good);
    let reader = StoreReader::open(&path).unwrap();
    let mut store = Store::open_existing(&path).unwrap();
    assert_eq!(store.register("cpu.user", &[]).unwrap(), user);
    assert_eq!(store.register("cpu.system", &[]).unwrap(), system);
    assert_eq!(reader.series_info(&user).unwrap().0, "cpu.user");
    assert_eq!(points(&reader, user).len(), 3);
    assert_eq!(points(&reader, system)[2], (BASE + 2 * SECOND, 102.0));

    // A new series gets a column of its own, not one of theirs.
    let idle = store.register("cpu.idle", &[]).unwrap();
    assert_eq!(idle.column, 2);
}

#[test]
fn a_missing_index_stops_the_open_before_an_interrupted_write_is_undone() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("store");
    populated(&path);
    let slab_path = path.join("schema_0").join("tier_0.slab");

    // A write to slot 7 that never finishes.
    {
        let lease = WriterLease::acquire(&path).unwrap();
        let mut slab = Slab::open(&slab_path, &lease).unwrap();
        let mut slot = slab.begin_write(7).unwrap();
        slot.set_timestamp(BASE + 7 * SECOND);
        slot.set_value(0, 70.0);
        std::mem::forget(slot);
    }
    let interrupted = std::fs::read(&slab_path).unwrap();
    assert_eq!(
        SlabView::open(&slab_path).unwrap().view().write_seq() & 1,
        1
    );

    // Without the index the open stops before it touches a slab: the
    // interrupted write is still there, byte for byte.
    let index = path.join(INDEX);
    let good = std::fs::read(&index).unwrap();
    std::fs::remove_file(&index).unwrap();
    assert!(Store::open_existing(&path).is_err());
    assert_eq!(std::fs::read(&slab_path).unwrap(), interrupted);

    // With it, the open recovers.
    std::fs::write(&index, good).unwrap();
    drop(Store::open_existing(&path).unwrap());
    let view = SlabView::open(&slab_path).unwrap();
    assert_eq!(view.view().write_seq() & 1, 0);
    assert_eq!(view.view().read_timestamp(7), 0);
}

#[test]
fn a_reader_that_cannot_refresh_keeps_what_it_had() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("store");
    let [user, _] = populated(&path);
    let mut reader = StoreReader::open(&path).unwrap();

    // The writer registers another series, and then the index goes missing.
    let mut store = Store::open_existing(&path).unwrap();
    store.register("cpu.idle", &[]).unwrap();
    assert!(reader.is_stale());
    let index = path.join(INDEX);
    let good = std::fs::read(&index).unwrap();
    std::fs::remove_file(&index).unwrap();

    assert!(reader.refresh().is_err());
    assert_eq!(reader.handles().len(), 2, "the old index is still in use");
    assert_eq!(points(&reader, user).len(), 3);

    std::fs::write(&index, good).unwrap();
    assert!(reader.refresh().unwrap());
    assert_eq!(reader.handles().len(), 3);
}
