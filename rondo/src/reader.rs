//! A read-only handle on a store that another process owns.
//!
//! [`Store`] is the writer: it maps the slab files
//! read-write and there must be one of it. [`StoreReader`] is for everything
//! else. It opens the files without write access, so it needs only read
//! permission and cannot change the store, and it has no way to record,
//! register or consolidate.
//!
//! # Staying current
//!
//! The slab files are shared mappings, so points the writer records are
//! visible to the next query with nothing to do. A query reads the write
//! cursor and the slots as they are at that moment and remembers nothing
//! between queries.
//!
//! Series are different: their names and labels live in a separate index
//! file. [`StoreReader::refresh`] loads it again when the writer has
//! registered series since the last look. Call it before listing series,
//! or whenever a series you expect is not there yet.
//!
//! # While the writer writes
//!
//! A write changes a slot in several steps. Each slot is read under the
//! slab's write sequence (see [`SlabRef::read_slot`]), so a query never
//! pairs a timestamp with a value from another write. If the writer keeps
//! changing slots for as long as a slot is retried, that point is left out
//! of the result and counted in [`QueryResult::contended`].
//!
//! # Examples
//!
//! ```rust,no_run
//! use rondo::StoreReader;
//!
//! # fn main() -> Result<(), Box<dyn std::error::Error>> {
//! let mut reader = StoreReader::open("./vmm_metrics")?;
//! reader.refresh()?;
//! for handle in reader.handles() {
//!     let (name, _labels) = reader.series_info(&handle).unwrap();
//!     let points = reader.query(handle, 0, 1, u64::MAX)?.count();
//!     println!("{name}: {points} points");
//! }
//! # Ok(())
//! # }
//! ```

use std::path::{Path, PathBuf};

use crate::error::{QueryError, Result};
use crate::query::{QueryResult, analyze_coverage, select_tier};
use crate::ring::RingIterator;
use crate::schema::SchemaConfig;
use crate::series::{SeriesHandle, SeriesRegistry};
use crate::slab::{SlabRef, SlabView};
use crate::store::{
    SERIES_INDEX_FILE, Store, TierInfo, check_tier_geometry, handle_id, tier_geometry,
};

/// A read-only handle on a store. See the [module documentation](self).
#[derive(Debug)]
pub struct StoreReader {
    /// Path to the store directory.
    path: PathBuf,
    /// The schemas the store records.
    schemas: Vec<SchemaConfig>,
    /// The series index as of the last load.
    registry: SeriesRegistry,
    /// Read-only slabs indexed by `[schema_index][tier_index]`.
    slabs: Vec<Vec<SlabView>>,
}

impl StoreReader {
    /// Opens an existing store read-only, with the schemas recorded in it.
    ///
    /// Nothing is created or changed, and no file is opened for writing.
    ///
    /// # Errors
    ///
    /// Returns an error if there is no store at `path`, if its metadata
    /// cannot be read or has an unsupported version, or if a slab file is
    /// missing, corrupted, or was made for a different schema.
    pub fn open<P: AsRef<Path>>(path: P) -> Result<Self> {
        let path = path.as_ref().to_path_buf();
        let (schemas, hashes) = Store::read_schemas(&path)?;

        let mut slabs = Vec::with_capacity(schemas.len());
        for (schema_index, schema) in schemas.iter().enumerate() {
            let mut schema_slabs = Vec::with_capacity(schema.tiers.len());
            for tier_index in 0..schema.tiers.len() {
                let slab_path = path
                    .join(format!("schema_{schema_index}"))
                    .join(format!("tier_{tier_index}.slab"));
                let expected = tier_geometry(schema, hashes[schema_index], tier_index)?;
                let slab = SlabView::open(&slab_path)?;
                check_tier_geometry(&slab_path, slab.view().geometry(), expected)?;
                schema_slabs.push(slab);
            }
            slabs.push(schema_slabs);
        }

        let registry = Self::load_registry(&path, &schemas)?;
        for (schema_index, tiers) in slabs.iter().enumerate() {
            for slab in tiers {
                registry.check_slab(schema_index, slab.view(), slab.path())?;
            }
        }

        Ok(Self {
            path,
            schemas,
            registry,
            slabs,
        })
    }

    /// Loads the series index, or an empty one if the store has none yet.
    fn load_registry(path: &Path, schemas: &[SchemaConfig]) -> Result<SeriesRegistry> {
        // A store always has a series index: it is written when the store is
        // created. Without it there is no telling which series a column
        // belongs to, so there is nothing to read.
        SeriesRegistry::load(path.join(SERIES_INDEX_FILE), schemas.to_vec())
    }

    /// Whether the writer has registered series this reader has not loaded.
    ///
    /// Cheap: it compares the count each schema's slab carries with the
    /// count in the index this reader holds.
    #[must_use]
    pub fn is_stale(&self) -> bool {
        self.slabs.iter().enumerate().any(|(schema_index, tiers)| {
            tiers.first().is_some_and(|slab| {
                slab.view().series_count() != self.registry.series_count(schema_index)
            })
        })
    }

    /// Loads the series index again if the writer has registered series
    /// since the last load. Returns whether it changed.
    ///
    /// The writer updates the slabs before it saves the index, so there is
    /// a moment when the count has moved and the index has not. Then this
    /// returns `Ok(false)` and the next call picks the series up.
    ///
    /// # Errors
    ///
    /// Returns an error if the index cannot be read. The series loaded
    /// before are kept.
    pub fn refresh(&mut self) -> Result<bool> {
        if !self.is_stale() {
            return Ok(false);
        }
        // Loaded and checked before it replaces the one in use, so that a
        // failed refresh leaves this reader as it was.
        let registry = Self::load_registry(&self.path, &self.schemas)?;
        for (schema_index, tiers) in self.slabs.iter().enumerate() {
            for slab in tiers {
                registry.check_slab(schema_index, slab.view(), slab.path())?;
            }
        }
        let changed = registry.total_series_count() != self.registry.total_series_count();
        self.registry = registry;
        Ok(changed)
    }

    /// Returns the schemas the store records.
    #[must_use]
    pub fn schemas(&self) -> &[SchemaConfig] {
        &self.schemas
    }

    /// Returns the path to the store directory.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Returns the number of series loaded, across all schemas.
    #[must_use]
    pub fn series_count(&self) -> usize {
        self.registry.total_series_count()
    }

    /// Returns the handles of the series loaded. See [`StoreReader::refresh`].
    #[must_use]
    pub fn handles(&self) -> Vec<SeriesHandle> {
        self.registry.handles()
    }

    /// Returns the name and labels of a series.
    #[must_use]
    pub fn series_info(&self, handle: &SeriesHandle) -> Option<(&str, &[(String, String)])> {
        let info = self.registry.series_info(handle)?;
        Some((info.name.as_str(), info.labels.as_slice()))
    }

    /// Returns the number of tiers of a schema.
    #[must_use]
    pub fn tier_count(&self, schema_index: usize) -> usize {
        self.slabs.get(schema_index).map_or(0, Vec::len)
    }

    /// Returns a tier's size and what it holds right now.
    #[must_use]
    pub fn tier_info(&self, schema_index: usize, tier_index: usize) -> Option<TierInfo> {
        let slab = self.slabs.get(schema_index)?.get(tier_index)?.view();
        Some(TierInfo {
            slot_count: slab.slot_count(),
            interval_ns: slab.interval_ns(),
            oldest_timestamp: slab.oldest_timestamp(),
            newest_timestamp: slab.newest_timestamp(),
            is_empty: slab.is_empty(),
            has_wrapped: slab.has_wrapped(),
        })
    }

    /// Refuses a handle this reader has not loaded.
    ///
    /// A handle's column indexes straight into a slab, and a handle can be
    /// built by hand, so it is checked against the series index first. A
    /// handle the writer issued after this reader last looked is refused
    /// too, until [`StoreReader::refresh`] loads it.
    fn check_handle(&self, handle: SeriesHandle) -> Result<()> {
        if self.registry.contains(handle) {
            Ok(())
        } else {
            Err(QueryError::InvalidSeriesHandle {
                handle: handle_id(handle),
            }
            .into())
        }
    }

    /// The slab of a handle's schema at `tier`, checked for a query.
    fn slab(&self, handle: SeriesHandle, tier: usize) -> Result<SlabRef<'_>> {
        let tiers = self
            .slabs
            .get(handle.schema_index)
            .map_or(&[][..], Vec::as_slice);
        let slab = tiers.get(tier).ok_or(QueryError::InvalidTier {
            tier,
            max_tiers: tiers.len(),
        })?;
        slab.view().check_live(slab.path())?;
        Ok(slab.view())
    }

    /// Queries a series from one tier.
    ///
    /// Yields `(timestamp, value)` pairs for timestamps from `start_ns`
    /// (inclusive) to `end_ns` (exclusive).
    ///
    /// Each pair is one committed row's timestamp and value. The result as
    /// a whole is not a snapshot: it is read slot by slot while the writer
    /// may be writing.
    ///
    /// # Order
    ///
    /// The pairs are in chronological order if nothing was committed to the
    /// tier while the result was being read. The slots are gone over
    /// starting after the newest interval's, as it was when the query was
    /// made. A writer that commits new intervals meanwhile can put a new
    /// row in a slot not yet reached, ahead of older rows in the slots that
    /// follow, so such a result can be out of order. Sort by timestamp if
    /// the order matters and the writer may be running.
    ///
    /// # Errors
    ///
    /// Returns an error if the tier does not exist or the range is empty.
    pub fn query(
        &self,
        handle: SeriesHandle,
        tier: usize,
        start_ns: u64,
        end_ns: u64,
    ) -> Result<QueryResult<'_>> {
        self.check_handle(handle)?;
        let slab = self.slab(handle, tier)?;
        if start_ns >= end_ns {
            return Err(QueryError::InvalidTimeRange {
                start: start_ns,
                end: end_ns,
            }
            .into());
        }

        let oldest = slab.oldest_timestamp();
        let newest = slab.newest_timestamp();
        let (_, may_be_incomplete) = analyze_coverage(oldest, newest, start_ns, end_ns);

        Ok(QueryResult::new(
            RingIterator::live(slab, handle.column, start_ns, end_ns)?,
            tier,
            (oldest, newest),
            (start_ns, end_ns),
            may_be_incomplete,
        ))
    }

    /// Queries a series from the tier that best covers the range: the
    /// highest resolution that holds all of it, or failing that the last
    /// tier that holds any data.
    ///
    /// # Errors
    ///
    /// Returns an error if the schema has no tiers or the range is empty.
    pub fn query_auto(
        &self,
        handle: SeriesHandle,
        start_ns: u64,
        end_ns: u64,
    ) -> Result<QueryResult<'_>> {
        if start_ns >= end_ns {
            return Err(QueryError::InvalidTimeRange {
                start: start_ns,
                end: end_ns,
            }
            .into());
        }

        self.check_handle(handle)?;
        let tiers = self
            .slabs
            .get(handle.schema_index)
            .map_or(&[][..], Vec::as_slice);
        let selected = select_tier(
            tiers.iter().map(|slab| {
                let slab = slab.view();
                (slab.oldest_timestamp(), slab.newest_timestamp())
            }),
            start_ns,
            end_ns,
        );

        self.query(handle, selected, start_ns, end_ns)
    }
}
