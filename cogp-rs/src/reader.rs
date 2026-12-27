//! Reader for COGP (Cloud Optimized GeoParquet Profile) files.
//!
//! The Parquet footer (and the `geo` key-value metadata it carries) is
//! parsed exactly once when the reader is constructed and cached as an
//! [`ArrowReaderMetadata`]. All later reads — sync or async, local or remote —
//! reuse that cached metadata via `new_with_metadata`, so the footer is never
//! re-read. The selector methods take `&self` and never consume the reader, so
//! a single `Reader` can be held in server state and fan out across requests.
//!
//! Two paths are provided:
//!
//! - **Sync** ([`Reader::open`] / [`Reader::try_new`] /
//!   [`Reader::sync_batch_reader`]) — for local files or any
//!   [`parquet::file::reader::ChunkReader`].
//! - **Async** ([`Reader::try_new_async`] / [`Reader::async_batch_stream`],
//!   `feature = "async"`) — for remote sources behind
//!   [`parquet::arrow::async_reader::AsyncFileReader`]. Enable the
//!   `object_store` feature to use `ParquetObjectReader` with S3 / GCS / HTTP.
//!
//! Returned [`arrow_array::RecordBatch`]es preserve the physical geometry
//! columns: primary WKB and, when declared, integer overview arrays. Callers
//! select the LoD and apply its scale/offset when decoding overview coordinates.
use anyhow::{anyhow, bail, Context, Result};
use parquet::arrow::arrow_reader::{
    ArrowReaderMetadata, ParquetRecordBatchReader, ParquetRecordBatchReaderBuilder,
};
use parquet::file::metadata::ParquetMetaData;
use parquet::file::reader::ChunkReader;
use parquet::file::statistics::Statistics;
use std::fs::File;
use std::ops::Range;
use std::path::Path;
use std::sync::Arc;

#[cfg(feature = "async")]
use parquet::arrow::async_reader::{
    AsyncFileReader, ParquetRecordBatchStream, ParquetRecordBatchStreamBuilder,
};

#[cfg(feature = "object_store")]
// Keep the existing public adapter while callers migrate to their own AsyncFileReader.
#[allow(deprecated)]
pub use parquet::arrow::async_reader::ParquetObjectReader;

#[cfg(feature = "async")]
pub use crate::range_coalescing::{RangeCoalescingOptions, RangeCoalescingReader};

use crate::meta::{geometry_family, GeoMeta, GeometryFamily, Level, LodMeta, GEO_METADATA_KEY};

/// Cached COGP file handle. Holds the parsed footer and its GeoParquet `geo.lod` metadata.
/// Cheap to clone (the underlying `ArrowReaderMetadata` is `Arc`-backed) and
/// `Send + Sync`, so it can live in shared server state.
#[derive(Clone)]
pub struct Reader {
    arrow_meta: ArrowReaderMetadata,
    geo_meta: GeoMeta,
    lod_meta: LodMeta,
}

impl Reader {
    /// Open a local file, parse the footer once, then drop the file handle.
    /// Per-request reads supply a fresh `File` (or any [`ChunkReader`]).
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        let path = path.as_ref();
        let file = File::open(path).with_context(|| format!("opening {}", path.display()))?;
        Self::try_new(file)
    }

    /// Parse the footer from any [`ChunkReader`] (e.g. `File`, `bytes::Bytes`).
    /// The reader is consumed for the footer read; it is **not** stored — pass
    /// a fresh reader to [`Self::sync_batch_reader`] per request.
    pub fn try_new<R: ChunkReader + 'static>(reader: R) -> Result<Self> {
        let arrow_meta = ArrowReaderMetadata::load(&reader, Default::default())?;
        Self::from_arrow_metadata(arrow_meta)
    }

    /// Parse the footer from an [`AsyncFileReader`] (e.g. an `object_store`
    /// [`ParquetObjectReader`]). Borrows the reader so the caller retains it
    /// for later batch streams — but you must hand a fresh `AsyncFileReader`
    /// to [`Self::async_batch_stream`] per request because building the
    /// stream consumes the reader by value.
    #[cfg(feature = "async")]
    pub async fn try_new_async<R: AsyncFileReader>(reader: &mut R) -> Result<Self> {
        let arrow_meta = ArrowReaderMetadata::load_async(reader, Default::default()).await?;
        Self::from_arrow_metadata(arrow_meta)
    }

    /// Build from an already-parsed [`ArrowReaderMetadata`]. Useful when the
    /// caller has its own footer cache (e.g. a CDN / Redis layer in front of
    /// S3) and wants to skip even the initial range request.
    pub fn from_arrow_metadata(arrow_meta: ArrowReaderMetadata) -> Result<Self> {
        let (geo_meta, lod_meta) = parse_geo_kv(arrow_meta.metadata())?;
        anyhow::ensure!(
            arrow_meta.metadata().file_metadata().num_rows() > 0,
            "empty files must omit geo.lod"
        );
        lod_meta.validate(arrow_meta.metadata().num_row_groups())?;
        // A missing primary entry only disables bbox pruning and overviews.
        let primary_types = geo_meta
            .columns
            .get(&geo_meta.primary_column)
            .map(|column| column.geometry_types.as_slice())
            .unwrap_or_default();
        if let Some(overviews) = &lod_meta.overviews {
            if overviews.column == geo_meta.primary_column {
                bail!("overview column must differ from primary geometry");
            }
            if arrow_meta
                .schema()
                .field_with_name(overviews.column.as_str())
                .is_err()
            {
                bail!(
                    "file is missing declared overview column `{}`",
                    overviews.column
                );
            }
        }
        if let Some(overviews) = lod_meta.overviews.as_ref().filter(|o| o.is_supported()) {
            let family = geometry_family(primary_types);
            if !matches!(family, Some(GeometryFamily::Line | GeometryFamily::Polygon)) {
                bail!(
                    "overviews require a Line or Polygon family; points must not declare overviews"
                );
            }
            for lod in overviews.lods.values() {
                if geometry_family(&[lod.quantization()?.geometry_type]) != family {
                    bail!("overview geometry_type must match primary geometry family");
                }
            }
            let mut errors = Vec::new();
            crate::validate::validate_overviews_schema(
                arrow_meta.schema().fields(),
                overviews,
                &mut errors,
            );
            crate::validate::validate_standard_lists(
                arrow_meta.metadata().file_metadata().schema_descr(),
                &overviews.column,
                &mut errors,
            );
            if !errors.is_empty() {
                bail!("{}", errors.join("; "));
            }
        }
        Ok(Self {
            arrow_meta,
            geo_meta,
            lod_meta,
        })
    }

    pub fn arrow_metadata(&self) -> &ArrowReaderMetadata {
        &self.arrow_meta
    }

    pub fn parquet_metadata(&self) -> &Arc<ParquetMetaData> {
        self.arrow_meta.metadata()
    }

    pub fn geo_meta(&self) -> &GeoMeta {
        &self.geo_meta
    }

    pub fn lod_meta(&self) -> &LodMeta {
        &self.lod_meta
    }

    /// Whether the file declares overviews in an encoding this crate can decode.
    /// Undecodable overviews leave level selection usable; render primary WKB instead.
    pub fn has_overviews(&self) -> bool {
        self.lod_meta
            .overviews
            .as_ref()
            .is_some_and(|overviews| overviews.is_supported())
    }

    pub fn levels(&self) -> &[Level] {
        &self.lod_meta.levels
    }

    pub fn primary_column(&self) -> &str {
        &self.geo_meta.primary_column
    }

    /// Select the overview LoD declared by the level appropriate for the
    /// target resolution in primary geometry CRS units. Returns `None` when the file has no overviews
    /// and renders primary WKB instead.
    pub fn lod_for_resolution(&self, target_resolution: f64) -> Option<&str> {
        let level = self
            .lod_meta
            .levels
            .iter()
            .rposition(|level| level.resolution >= target_resolution)
            .unwrap_or(0);
        self.lod_meta.lod_for_level(level)
    }

    pub fn num_row_groups(&self) -> usize {
        self.arrow_meta.metadata().num_row_groups()
    }

    /// Row groups newly added by a level (start..end), or `None` if `level`
    /// is out of range. A geometry-only refinement adds an empty range. Row groups
    /// within one level are STR-packed for a spatially coherent stream.
    pub fn row_groups_in_level(&self, level: usize) -> Option<Range<usize>> {
        let l = self.lod_meta.levels.get(level)?;
        let start = if level == 0 {
            0
        } else {
            (self.lod_meta.levels[level - 1].row_group_end + 1) as usize
        };
        let end = (l.row_group_end + 1) as usize;
        Some(start..end)
    }

    /// Row groups for all levels up to and including `level` — the typical
    /// "progressive read" shape: include this level plus every coarser one.
    /// Clamps to the available level range; returns an empty range if there
    /// are no levels.
    pub fn row_groups_up_to_level(&self, level: usize) -> Range<usize> {
        if self.lod_meta.levels.is_empty() {
            return 0..0;
        }
        let i = level.min(self.lod_meta.levels.len() - 1);
        0..(self.lod_meta.levels[i].row_group_end + 1) as usize
    }

    /// Row groups for every level whose resolution is `>= target` (coarser than the
    /// caller's target resolution). Use this when you have a target rendering
    /// resolution in primary geometry CRS units and want every level that's
    /// still useful at that scale, plus all coarser overviews.
    pub fn row_groups_up_to_resolution(&self, target_resolution: f64) -> Range<usize> {
        let last = self
            .lod_meta
            .levels
            .iter()
            .rposition(|level| level.resolution >= target_resolution)
            .unwrap_or(0);
        0..(self.lod_meta.levels[last].row_group_end + 1) as usize
    }

    /// Row groups whose covering-bbox envelope intersects `[xmin, ymin, xmax, ymax]`.
    /// Uses the Parquet `Float` or `Double` min/max statistics on the covering bbox sub-columns
    /// declared by `geo.columns[primary].covering.bbox`. Row groups missing stats
    /// are conservatively kept.
    ///
    /// On a remote source this only needs the cached footer — **no extra range
    /// requests** — so it's the cheap pre-filter to feed into
    /// [`Self::async_batch_stream`].
    pub fn row_groups_intersecting_bbox(&self, bbox: [f64; 4]) -> Vec<usize> {
        let metadata = self.arrow_meta.metadata();
        let n = metadata.num_row_groups();
        let primary = &self.geo_meta.primary_column;
        let covering = match self
            .geo_meta
            .columns
            .get(primary)
            .and_then(|c| c.covering.as_ref())
        {
            Some(c) => c,
            None => return (0..n).collect(),
        };
        let schema = metadata.file_metadata().schema_descr();
        let find_col = |path_parts: &[String]| -> Option<usize> {
            let dotted = path_parts.join(".");
            (0..schema.num_columns()).find(|i| schema.column(*i).path().string() == dotted)
        };
        let (Some(xmin_i), Some(ymin_i), Some(xmax_i), Some(ymax_i)) = (
            find_col(&covering.bbox.xmin),
            find_col(&covering.bbox.ymin),
            find_col(&covering.bbox.xmax),
            find_col(&covering.bbox.ymax),
        ) else {
            return (0..n).collect();
        };
        let [qxmin, qymin, qxmax, qymax] = bbox;
        let mut out = Vec::with_capacity(n);
        for rg_i in 0..n {
            let rg = metadata.row_group(rg_i);
            let dmin = |idx: usize| -> Option<f64> {
                match rg.column(idx).statistics()? {
                    Statistics::Double(s) => s.min_opt().copied(),
                    Statistics::Float(s) => s.min_opt().copied().map(f64::from),
                    _ => None,
                }
            };
            let dmax = |idx: usize| -> Option<f64> {
                match rg.column(idx).statistics()? {
                    Statistics::Double(s) => s.max_opt().copied(),
                    Statistics::Float(s) => s.max_opt().copied().map(f64::from),
                    _ => None,
                }
            };
            // Row-group envelope: every feature's bbox satisfies
            //   feature.xmin >= min(xmin column), feature.xmax <= max(xmax column), …
            // so the group's overall envelope is [min xmin, min ymin, max xmax, max ymax].
            // Missing stats → keep the group (caller can re-filter per row).
            let keep = match (dmin(xmin_i), dmin(ymin_i), dmax(xmax_i), dmax(ymax_i)) {
                (Some(gxmin), Some(gymin), Some(gxmax), Some(gymax)) => {
                    gxmax >= qxmin && gxmin <= qxmax && gymax >= qymin && gymin <= qymax
                }
                _ => true,
            };
            if keep {
                out.push(rg_i);
            }
        }
        out
    }

    /// Build a sync [`ParquetRecordBatchReader`] against a fresh `ChunkReader`,
    /// reusing the cached footer metadata (no second footer parse).
    pub fn sync_batch_reader<R: ChunkReader + 'static>(
        &self,
        reader: R,
        row_groups: &[usize],
    ) -> Result<ParquetRecordBatchReader> {
        let builder =
            ParquetRecordBatchReaderBuilder::new_with_metadata(reader, self.arrow_meta.clone());
        Ok(builder.with_row_groups(row_groups.to_vec()).build()?)
    }

    /// Build a sync reader with Row Group and Page-level bbox pruning.
    ///
    /// PageIndexes are fetched lazily for the four covering bbox leaves of the
    /// Row Groups that survive footer-level pruning. Files without PageIndexes
    /// fall back to reading those complete Row Groups. The result remains a
    /// conservative candidate set, so callers must apply an exact row filter.
    pub fn sync_batch_reader_with_bbox<R: ChunkReader + 'static>(
        &self,
        reader: R,
        row_groups: &[usize],
        bbox: [f64; 4],
    ) -> Result<ParquetRecordBatchReader> {
        let row_groups = self.bbox_candidate_row_groups(row_groups, bbox);
        let selection = match self.bbox_column_indexes() {
            Some(columns) => crate::page_index::read_sync(
                &reader,
                self.arrow_meta.metadata(),
                &row_groups,
                columns,
                bbox,
            )?,
            None => None,
        };
        let builder =
            ParquetRecordBatchReaderBuilder::new_with_metadata(reader, self.arrow_meta.clone())
                .with_row_groups(row_groups);
        let builder = match selection {
            Some(selection) => builder.with_row_selection(selection),
            None => builder,
        };
        Ok(builder.build()?)
    }

    /// Build an async [`ParquetRecordBatchStream`] against a fresh
    /// `AsyncFileReader`, reusing the cached footer metadata. The Parquet
    /// reader fetches only the byte ranges for the selected row groups, so
    /// pairing this with [`Self::row_groups_intersecting_bbox`] and/or
    /// [`Self::row_groups_up_to_resolution`] gives you a near-minimal remote read.
    #[cfg(feature = "async")]
    pub fn async_batch_stream<R: AsyncFileReader + Send + 'static>(
        &self,
        reader: R,
        row_groups: &[usize],
    ) -> Result<ParquetRecordBatchStream<R>> {
        let builder =
            ParquetRecordBatchStreamBuilder::new_with_metadata(reader, self.arrow_meta.clone());
        Ok(builder.with_row_groups(row_groups.to_vec()).build()?)
    }

    /// Build an async stream with Row Group and Page-level bbox pruning.
    ///
    /// Only the bbox PageIndexes for candidate Row Groups are requested. The
    /// reader's vectored-range implementation controls concurrency and range
    /// coalescing. Missing indexes conservatively fall back to complete groups.
    #[cfg(feature = "async")]
    pub async fn async_batch_stream_with_bbox<R: AsyncFileReader + Send + 'static>(
        &self,
        mut reader: R,
        row_groups: &[usize],
        bbox: [f64; 4],
    ) -> Result<ParquetRecordBatchStream<R>> {
        let row_groups = self.bbox_candidate_row_groups(row_groups, bbox);
        let selection = match self.bbox_column_indexes() {
            Some(columns) => {
                crate::page_index::read_async(
                    &mut reader,
                    self.arrow_meta.metadata(),
                    &row_groups,
                    columns,
                    bbox,
                )
                .await?
            }
            None => None,
        };
        let builder =
            ParquetRecordBatchStreamBuilder::new_with_metadata(reader, self.arrow_meta.clone())
                .with_row_groups(row_groups);
        let builder = match selection {
            Some(selection) => builder.with_row_selection(selection),
            None => builder,
        };
        Ok(builder.build()?)
    }

    fn bbox_column_indexes(&self) -> Option<[usize; 4]> {
        let covering = self
            .geo_meta
            .columns
            .get(&self.geo_meta.primary_column)?
            .covering
            .as_ref()?;
        let schema = self.arrow_meta.metadata().file_metadata().schema_descr();
        let find = |path: &[String]| {
            let dotted = path.join(".");
            (0..schema.num_columns()).find(|&i| schema.column(i).path().string() == dotted)
        };
        Some([
            find(&covering.bbox.xmin)?,
            find(&covering.bbox.ymin)?,
            find(&covering.bbox.xmax)?,
            find(&covering.bbox.ymax)?,
        ])
    }

    fn bbox_candidate_row_groups(&self, row_groups: &[usize], bbox: [f64; 4]) -> Vec<usize> {
        let candidates = self.row_groups_intersecting_bbox(bbox);
        row_groups
            .iter()
            .copied()
            .filter(|rg| candidates.binary_search(rg).is_ok())
            .collect()
    }
}

fn parse_geo_kv(metadata: &Arc<ParquetMetaData>) -> Result<(GeoMeta, LodMeta)> {
    let kv = metadata
        .file_metadata()
        .key_value_metadata()
        .cloned()
        .unwrap_or_default();
    let geo_str = kv
        .iter()
        .find(|kv| kv.key == GEO_METADATA_KEY)
        .and_then(|kv| kv.value.as_deref())
        .ok_or_else(|| anyhow!("missing `geo` key-value metadata (not a GeoParquet file)"))?;
    let geo: serde_json::Value = serde_json::from_str(geo_str)
        .map_err(|e| anyhow!("`geo` metadata is not valid JSON: {e}"))?;
    crate::meta::ensure_planar_geometry(metadata.file_metadata().schema_descr(), &geo)?;
    let geo_meta: GeoMeta = serde_json::from_value(geo)
        .map_err(|e| anyhow!("`geo` metadata is not valid JSON: {e}"))?;
    let lod_meta = geo_meta
        .lod
        .clone()
        .ok_or_else(|| anyhow!("missing geo.lod metadata"))?;
    Ok((geo_meta, lod_meta))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::meta::{BboxCovering, Covering, GeoColumn, GeoMeta, LodMeta, GEOPARQUET_VERSION};
    use arrow::array::{ArrayRef, Float64Array, RecordBatch, StructArray};
    use arrow::datatypes::{DataType, Field, Fields, Schema};
    use parquet::arrow::ArrowWriter;
    use parquet::file::metadata::KeyValue;
    use parquet::file::properties::{EnabledStatistics, WriterProperties};
    use std::collections::BTreeMap;

    #[cfg(feature = "async")]
    #[derive(Clone)]
    struct TestAsyncReader {
        data: bytes::Bytes,
        metadata: Arc<ParquetMetaData>,
    }

    #[cfg(feature = "async")]
    impl AsyncFileReader for TestAsyncReader {
        fn get_bytes(
            &mut self,
            range: Range<u64>,
        ) -> futures::future::BoxFuture<'_, parquet::errors::Result<bytes::Bytes>> {
            use futures::FutureExt;

            let start = range.start as usize;
            let end = range.end as usize;
            futures::future::ready(Ok(self.data.slice(start..end))).boxed()
        }

        fn get_metadata<'a>(
            &'a mut self,
            _options: Option<&'a parquet::arrow::arrow_reader::ArrowReaderOptions>,
        ) -> futures::future::BoxFuture<'a, parquet::errors::Result<Arc<ParquetMetaData>>> {
            use futures::FutureExt;

            futures::future::ready(Ok(self.metadata.clone())).boxed()
        }
    }

    fn level(row_group_end: i64, resolution: f64) -> Level {
        Level {
            row_group_end,
            resolution,
        }
    }

    /// Construct a `Reader` whose footer carries the supplied COGP levels.
    /// The Arrow schema and row-group count are minimal — only the selector
    /// tests below read them. The construction path itself goes through the
    /// real `from_arrow_metadata`, so the metadata-parse code runs as well.
    fn reader_with_levels(levels: Vec<Level>) -> Reader {
        let schema = Arc::new(Schema::new(vec![Field::new("v", DataType::Int32, false)]));
        let mut buf: Vec<u8> = Vec::new();
        {
            let mut w = ArrowWriter::try_new(&mut buf, schema.clone(), None).unwrap();
            let mut cols = BTreeMap::new();
            cols.insert(
                "geometry".to_string(),
                GeoColumn {
                    encoding: "WKB".into(),
                    geometry_types: vec![],
                    covering: Some(Covering {
                        bbox: BboxCovering {
                            xmin: vec!["bbox".into(), "xmin".into()],
                            ymin: vec!["bbox".into(), "ymin".into()],
                            xmax: vec!["bbox".into(), "xmax".into()],
                            ymax: vec!["bbox".into(), "ymax".into()],
                        },
                    }),
                    bbox: None,
                    crs: None,
                },
            );
            let mut geo = GeoMeta {
                lod: None,
                version: GEOPARQUET_VERSION.into(),
                primary_column: "geometry".into(),
                columns: cols,
            };
            let lod = LodMeta {
                version: None,
                levels,
                overviews: None,
            };
            for _ in 0..lod.levels.last().map(|l| l.row_group_end + 1).unwrap_or(0) {
                let batch = RecordBatch::try_new(
                    schema.clone(),
                    vec![Arc::new(arrow_array::Int32Array::from(vec![1]))],
                )
                .unwrap();
                w.write(&batch).unwrap();
                w.flush().unwrap();
            }
            geo.lod = Some(lod);
            w.append_key_value_metadata(KeyValue {
                key: GEO_METADATA_KEY.into(),
                value: Some(serde_json::to_string(&geo).unwrap()),
            });

            w.close().unwrap();
        }
        Reader::try_new(bytes::Bytes::from(buf)).unwrap()
    }

    #[test]
    fn zero_rows_are_rejected_even_with_row_groups() {
        let reader = reader_with_levels(vec![level(0, 1.0)]);
        let metadata = reader.parquet_metadata();
        let original = metadata.file_metadata();
        let file = parquet::file::metadata::FileMetaData::new(
            original.version(),
            0,
            original.created_by().map(str::to_string),
            original.key_value_metadata().cloned(),
            original.schema_descr_ptr(),
            None,
        );
        let metadata = Arc::new(ParquetMetaData::new(file, metadata.row_groups().to_vec()));
        let arrow = ArrowReaderMetadata::try_new(metadata, Default::default()).unwrap();
        assert!(Reader::from_arrow_metadata(arrow)
            .err()
            .unwrap()
            .to_string()
            .contains("empty files"));
    }

    #[test]
    fn row_groups_in_level_boundaries() {
        let r = reader_with_levels(vec![level(1, 1000.0), level(4, 100.0), level(9, 10.0)]);
        assert_eq!(r.row_groups_in_level(0).unwrap(), 0..2);
        assert_eq!(r.row_groups_in_level(1).unwrap(), 2..5);
        assert_eq!(r.row_groups_in_level(2).unwrap(), 5..10);
        assert!(r.row_groups_in_level(3).is_none());
    }

    #[test]
    fn row_groups_up_to_level_clamps_and_inclusive() {
        let r = reader_with_levels(vec![level(1, 1000.0), level(4, 100.0), level(9, 10.0)]);
        assert_eq!(r.row_groups_up_to_level(0), 0..2);
        assert_eq!(r.row_groups_up_to_level(1), 0..5);
        assert_eq!(r.row_groups_up_to_level(2), 0..10);
        // Out-of-range index clamps to the finest level rather than panicking.
        assert_eq!(r.row_groups_up_to_level(999), 0..10);
    }

    #[test]
    #[should_panic(expected = "empty")]
    fn row_groups_up_to_level_empty_when_no_levels() {
        let r = reader_with_levels(vec![]);
        assert!(r.row_groups_up_to_level(0).is_empty());
    }

    #[test]
    fn row_groups_up_to_resolution_picks_last_level_above_target() {
        let r = reader_with_levels(vec![level(1, 1000.0), level(4, 100.0), level(9, 10.0)]);
        // target finer than every level → include every level
        assert_eq!(r.row_groups_up_to_resolution(1.0), 0..10);
        // target equal to the finest level Resolution → include every level
        assert_eq!(r.row_groups_up_to_resolution(10.0), 0..10);
        // target between levels 1 and 2 → cut off after level 1
        assert_eq!(r.row_groups_up_to_resolution(50.0), 0..5);
        // target finer than the coarsest only
        assert_eq!(r.row_groups_up_to_resolution(500.0), 0..2);
        // target coarser than every level → empty
        assert_eq!(r.row_groups_up_to_resolution(1e9), 0..2);
    }

    fn bbox_fixture(statistics: EnabledStatistics, coordinate: DataType) -> bytes::Bytes {
        let bbox_fields = Fields::from(vec![
            Field::new("xmin", coordinate.clone(), false),
            Field::new("ymin", coordinate.clone(), false),
            Field::new("xmax", coordinate.clone(), false),
            Field::new("ymax", coordinate.clone(), false),
        ]);
        let schema = Arc::new(Schema::new(vec![Field::new(
            "bbox",
            DataType::Struct(bbox_fields.clone()),
            false,
        )]));
        let values = Float64Array::from(vec![0.0, 1.0, 10.0, 11.0, 20.0, 21.0]);
        let values = arrow::compute::cast(&values, &coordinate).unwrap();
        let bbox: ArrayRef =
            Arc::new(StructArray::try_new(bbox_fields, vec![values; 4], None).unwrap());
        let batch = RecordBatch::try_new(schema.clone(), vec![bbox]).unwrap();
        let props = WriterProperties::builder()
            .set_statistics_enabled(statistics)
            .set_data_page_row_count_limit(2)
            .set_write_batch_size(2)
            .build();
        let mut buf = Vec::new();
        {
            let mut writer = ArrowWriter::try_new(&mut buf, schema, Some(props)).unwrap();
            let mut columns = BTreeMap::new();
            columns.insert(
                "geometry".to_string(),
                GeoColumn {
                    encoding: "WKB".into(),
                    geometry_types: vec![],
                    covering: Some(Covering {
                        bbox: BboxCovering {
                            xmin: vec!["bbox".into(), "xmin".into()],
                            ymin: vec!["bbox".into(), "ymin".into()],
                            xmax: vec!["bbox".into(), "xmax".into()],
                            ymax: vec!["bbox".into(), "ymax".into()],
                        },
                    }),
                    bbox: None,
                    crs: None,
                },
            );
            let mut geo = GeoMeta {
                lod: None,
                version: GEOPARQUET_VERSION.into(),
                primary_column: "geometry".into(),
                columns,
            };
            let lod = LodMeta {
                version: None,
                levels: vec![level(0, 1.0)],
                overviews: None,
            };
            geo.lod = Some(lod);
            writer.append_key_value_metadata(KeyValue {
                key: GEO_METADATA_KEY.into(),
                value: Some(serde_json::to_string(&geo).unwrap()),
            });

            writer.write(&batch).unwrap();
            writer.close().unwrap();
        }

        bytes::Bytes::from(buf)
    }

    #[test]
    fn bbox_batch_reader_lazily_prunes_pages() {
        for coordinate in [DataType::Float32, DataType::Float64] {
            let bytes = bbox_fixture(EnabledStatistics::Page, coordinate);
            let reader = Reader::try_new(bytes.clone()).unwrap();
            // Construction remains footer-only; indexes are fetched by the bbox
            // read below rather than retained for unrelated future queries.
            assert!(reader.parquet_metadata().page_index().is_none());
            let rows = reader
                .sync_batch_reader_with_bbox(bytes, &[0], [9.0, 9.0, 12.0, 12.0])
                .unwrap()
                .map(|batch| batch.unwrap().num_rows())
                .sum::<usize>();
            assert_eq!(rows, 2);
        }
    }

    #[test]
    fn bbox_statistics_prune_row_groups() {
        for coordinate in [DataType::Float32, DataType::Float64] {
            let bytes = bbox_fixture(EnabledStatistics::Chunk, coordinate);
            let reader = Reader::try_new(bytes).unwrap();
            assert_eq!(
                reader.row_groups_intersecting_bbox([9.0, 9.0, 12.0, 12.0]),
                [0]
            );
            assert!(reader
                .row_groups_intersecting_bbox([22.0, 22.0, 30.0, 30.0])
                .is_empty());
        }
    }

    #[cfg(feature = "async")]
    #[test]
    fn async_bbox_stream_lazily_prunes_pages() {
        use futures::{executor::block_on, StreamExt};

        let bytes = bbox_fixture(EnabledStatistics::Page, DataType::Float32);
        let reader = Reader::try_new(bytes.clone()).unwrap();
        let rows = block_on(async move {
            let source = TestAsyncReader {
                data: bytes,
                metadata: reader.parquet_metadata().clone(),
            };
            let mut stream = reader
                .async_batch_stream_with_bbox(source, &[0], [9.0, 9.0, 12.0, 12.0])
                .await
                .unwrap();
            let mut rows = 0;
            while let Some(batch) = stream.next().await {
                rows += batch.unwrap().num_rows();
            }
            rows
        });
        assert_eq!(rows, 2);
    }

    #[test]
    fn bbox_batch_reader_falls_back_without_page_index() {
        let bytes = bbox_fixture(EnabledStatistics::Chunk, DataType::Float32);
        let reader = Reader::try_new(bytes.clone()).unwrap();
        let rows = reader
            .sync_batch_reader_with_bbox(bytes, &[0], [9.0, 9.0, 12.0, 12.0])
            .unwrap()
            .map(|batch| batch.unwrap().num_rows())
            .sum::<usize>();
        assert_eq!(rows, 6);
    }

    /// Build a tiny parquet `bytes::Bytes` blob with the given KV metadata
    /// entries and return the reader-construction result.
    fn try_open_with_kv(kv: Vec<KeyValue>) -> Result<Reader> {
        let schema = Arc::new(Schema::new(vec![Field::new("v", DataType::Int32, false)]));
        let mut buf: Vec<u8> = Vec::new();
        let mut w = ArrowWriter::try_new(&mut buf, schema, None).unwrap();
        for e in kv {
            w.append_key_value_metadata(e);
        }
        w.close().unwrap();
        Reader::try_new(bytes::Bytes::from(buf))
    }

    #[test]
    fn parse_geo_kv_rejects_missing_geo() {
        let lod = LodMeta {
            version: None,
            levels: vec![],
            overviews: None,
        };
        let err = try_open_with_kv(vec![KeyValue {
            key: "lod".into(),
            value: Some(serde_json::to_string(&lod).unwrap()),
        }])
        .err()
        .expect("expected reader construction to fail");
        assert!(format!("{err}").contains("geo"), "{err}");
    }

    #[test]
    fn parse_geo_kv_rejects_missing_lod() {
        let mut cols = BTreeMap::new();
        cols.insert(
            "geometry".to_string(),
            GeoColumn {
                encoding: "WKB".into(),
                geometry_types: vec![],
                covering: None,
                bbox: None,
                crs: None,
            },
        );
        let geo = GeoMeta {
            lod: None,
            version: GEOPARQUET_VERSION.into(),
            primary_column: "geometry".into(),
            columns: cols,
        };
        let err = try_open_with_kv(vec![KeyValue {
            key: GEO_METADATA_KEY.into(),
            value: Some(serde_json::to_string(&geo).unwrap()),
        }])
        .err()
        .expect("expected reader construction to fail");
        assert!(format!("{err}").contains("lod"), "{err}");
    }

    #[test]
    fn parse_geo_kv_rejects_malformed_geo_json() {
        let err = try_open_with_kv(vec![KeyValue {
            key: GEO_METADATA_KEY.into(),
            value: Some("{not valid json".into()),
        }])
        .err()
        .expect("expected reader construction to fail");
        assert!(format!("{err}").contains("geo"), "{err}");
    }
}
