use anyhow::{anyhow, bail, Context, Result};
use arrow::array::{
    Array, ArrayRef, BinaryArray, Float64Array, GenericBinaryArray, LargeBinaryArray,
    LargeStringArray, ListArray, OffsetSizeTrait, RecordBatch, StringArray, StructArray,
};
use arrow::compute::{cast, concat, interleave, rank, SortOptions};
use arrow::datatypes::{DataType, Field, FieldRef, Fields, Schema};
use arrow_buffer::{NullBuffer, OffsetBuffer};
use arrow_ipc::reader::StreamReader;
use arrow_ipc::writer::StreamWriter;
use clap::Args;
use parquet::arrow::arrow_reader::{
    ArrowReaderMetadata, ArrowReaderOptions, ParquetRecordBatchReaderBuilder,
};
use parquet::arrow::{parquet_to_arrow_schema, ArrowWriter, ProjectionMask};
use parquet::basic::ZstdLevel;
use parquet::basic::{Compression, Encoding};
use parquet::file::metadata::KeyValue;
use parquet::file::properties::{EnabledStatistics, WriterProperties};
use parquet::schema::types::ColumnPath;
use rayon::prelude::*;
use std::cmp::Reverse;
use std::collections::VecDeque;
use std::collections::{BTreeMap, HashMap};
use std::fs::File;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{sync_channel, Receiver, SyncSender};
use std::sync::Arc;
use std::thread;
use tempfile::NamedTempFile;

use crate::geoarrow_wkb;
use crate::meta::{
    ensure_planar_geometry, geometry_family, BboxCovering, Covering, GeoMeta, GeometryFamily,
    Level, LodMeta, OverviewLod, OverviewsMeta, GEOARROW_ENCODING, GEO_METADATA_KEY, LOD_VERSION,
    OVERVIEWS_COLUMN, PROGRESSIVE_ENCODING,
};
use crate::parallel_writer::ParallelWriter;
use crate::wkb_bbox::{bounds_from_wkb, kind_from_wkb, Bbox, Bounds, GeomKind};

use crate::wkb_simplify::{
    first_viable_level, overview_scale, progressive_overview, quantized_overview_with_fallback,
    OverviewParams, ProgressiveOverview, ProgressivePart, QuantizedOverview,
};

#[derive(Args)]
pub struct ConvertArgs {
    /// Input GeoParquet 1.x or 2.0 file with planar geometry edges
    pub input: PathBuf,
    /// Output COGP file
    pub output: PathBuf,
    /// Comma-separated rendering resolutions in primary geometry CRS units, coarse to fine.
    /// For geographic coordinates use degrees; for projected coordinates use their horizontal units.
    /// If omitted, resolutions are auto-derived
    /// from --webmerc-minzoom..=--webmerc-maxzoom assuming a Web Mercator tile
    /// pyramid (see --webmerc-minzoom/--webmerc-maxzoom).
    /// Pass --resolution directly if you target a non-Web-Mercator renderer.
    #[arg(long, value_delimiter = ',', num_args = 1.., conflicts_with_all = ["webmerc_minzoom", "webmerc_maxzoom"])]
    pub resolution: Vec<f64>,
    /// Coarsest Web Mercator zoom level for Resolution auto-derivation. Used only
    /// when --resolution is omitted. Zoom `z` uses 512-pixel tiles, as in
    /// MapLibre GL JS and deck.gl, and its Resolution is one pixel:
    /// `40_075_016.68557849 / (512 · 2^z)` meters at the equator. For other
    /// projections, supply --resolution.
    #[arg(long, default_value_t = 0)]
    pub webmerc_minzoom: u32,
    /// Finest Web Mercator zoom level for Resolution auto-derivation. Used only
    /// when --resolution is omitted. Same 512-pixel tile zoom as --webmerc-minzoom.
    #[arg(long, default_value_t = 17)]
    pub webmerc_maxzoom: u32,
    /// Minimum cumulative feature count for the coarsest output level.
    /// Sparse coarse levels are folded into the first level reaching this count.
    /// If the entire input is smaller, all rows use the finest requested level.
    /// Set to 1 to retain the first occupied level.
    #[arg(long, default_value_t = 2048)]
    pub min_root_features: usize,
    /// Maximum Parquet row group size in rows.
    #[arg(long, default_value_t = 262_144)]
    pub row_group_size: usize,
    /// ZSTD compression level for output columns (1..=22). Lower levels
    /// usually write faster at the cost of a larger file.
    #[arg(long, default_value_t = 9, value_parser = clap::value_parser!(i32).range(1..=22))]
    pub zstd_level: i32,
    /// Simplification tolerance in multiples of the CRS-unit resolution.
    #[arg(long, default_value_t = 0.25)]
    pub simplification_tolerance_factor: f64,
    /// Minimum overview part size in multiples of the CRS-unit resolution.
    /// Polygon parts and holes with a smaller area than this length squared,
    /// and line parts shorter than it, are omitted from an LoD while a larger
    /// part of the same feature remains. Set to 0 to keep every part.
    #[arg(long, default_value_t = 1.0)]
    pub min_part_size_factor: f64,
    /// How overviews are stored. `quantized` writes one complete geometry per
    /// level. `progressive` writes each level as the vertices it adds to the
    /// level before it, on the grid of the finest level, so no vertex is
    /// stored twice; a reader combines the levels up to the one it wants.
    #[arg(long, default_value = "quantized")]
    pub overview_encoding: OverviewEncoding,
    /// Maximum top-level rows per data page. Page indexes and spatial page
    /// packing are always enabled; smaller pages permit finer spatial pruning.
    #[arg(long, default_value_t = 1024)]
    pub page_row_count: usize,
    /// Best-effort maximum encoded data-page size in bytes, before compression.
    /// Pages can exceed this when a single value or write batch is larger.
    #[arg(long, default_value_t = 256 * 1024)]
    pub page_size_limit: usize,
    /// Point-like features (WKB Point / MultiPoint) use a thinning grid this
    /// many times the level resolution per axis, yielding ~factor² fewer points
    /// per level than a factor of 1 (one winner per resolution-sized cell).
    #[arg(long, default_value_t = 4.0)]
    pub point_thinning_factor: f64,
    /// Minimum line bbox diagonal in resolution units. The default uses the
    /// same four-unit visibility scale as points and polygons; this is a
    /// rendering heuristic, not a guarantee of equal perceived size.
    #[arg(long, default_value_t = 4.0)]
    pub line_visibility_factor: f64,
    /// Minimum polygon bbox diagonal in resolution units. Larger factors defer
    /// smaller polygons to finer levels without changing their geometries.
    #[arg(long, default_value_t = 4.0)]
    pub polygon_visibility_factor: f64,
    /// Density limit for lines: on average at most one line per factor²
    /// resolution units, pooled over cells of 16·factor units that hold 256
    /// lines each, counting those of coarser levels. Lines over the limit are
    /// deferred to finer levels, lowest priority first. Set to 0 for no limit.
    #[arg(long, default_value_t = 4.0)]
    pub line_thinning_factor: f64,
    /// Density limit for polygons, as --line-thinning-factor.
    #[arg(long, default_value_t = 4.0)]
    pub polygon_thinning_factor: f64,
    /// Attribute column deciding which feature wins when several contend for the
    /// same thinning cell. When set it is the primary criterion: the
    /// higher-ranked feature survives to coarser levels, so the more important
    /// one is kept instead of an arbitrary one. Bbox size only breaks ties
    /// between equal-valued features, then a deterministic row-index hash.
    /// Lines and polygons compete only where they exceed their density limit;
    /// raise their thinning factor to make this column decide more of their
    /// levels. The
    /// column must be rank-able: numeric, boolean, or string. Rows whose value
    /// is null always lose the tie.
    #[arg(long)]
    pub priority_column: Option<String>,
    /// Direction for --priority-column: `desc` (default) keeps the feature with the
    /// largest value, `asc` keeps the smallest. Ignored when --priority-column is unset.
    #[arg(long, default_value = "desc")]
    pub priority_column_order: PriorityColumnOrder,
    /// GeoParquet version of the output, whatever the input's version. `2.0` writes
    /// native Parquet GEOMETRY columns with geospatial statistics, converting
    /// GeoArrow-encoded columns to WKB; `1.1` writes plain WKB BYTE_ARRAY columns for
    /// readers without native geometry support.
    #[arg(long, default_value = "2.0")]
    pub geoparquet_version: GeoParquetVersion,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, clap::ValueEnum)]
pub enum OverviewEncoding {
    /// `quantized_geoarrow`: independent geometries.
    Quantized,
    /// `progressive_geoarrow`: one nested vertex hierarchy.
    Progressive,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, clap::ValueEnum)]
pub enum GeoParquetVersion {
    /// Native Parquet GEOMETRY columns.
    #[value(name = "2.0")]
    V2_0,
    /// Plain WKB BYTE_ARRAY columns.
    #[value(name = "1.1")]
    V1_1,
}

impl GeoParquetVersion {
    fn as_str(self) -> &'static str {
        match self {
            Self::V2_0 => "2.0.0",
            Self::V1_1 => "1.1.0",
        }
    }
}

#[derive(Clone, Copy, Debug, clap::ValueEnum)]
pub enum PriorityColumnOrder {
    /// Largest --priority-column value wins the cell.
    Desc,
    /// Smallest --priority-column value wins the cell.
    Asc,
}

/// Write without allowing an input batch to push a row group beyond the
/// public row-count limit. Levels explicitly flush at their boundaries.
///
/// A column writer closes a data page only after a whole write mini-batch, so
/// a batch that ends mid-page would let the next batch overfill that page and
/// shift every later page off the `page_rows` intervals `str_pack_pages`
/// packed. Completing the open page with its own write keeps physical pages
/// on those intervals regardless of gather and segment boundaries when the
/// byte-size limit has not already closed a page.
fn write_with_row_group_limit<W: Write + Send>(
    writer: &mut ParallelWriter<W>,
    batch: &RecordBatch,
    max_rows: usize,
    page_rows: usize,
) -> Result<()> {
    let mut offset = 0;
    while offset < batch.num_rows() {
        if writer.in_progress_rows() >= max_rows {
            writer.flush()?;
        }
        let capacity = max_rows - writer.in_progress_rows();
        let open_page = writer.in_progress_rows() % page_rows;
        let capacity = if open_page == 0 {
            capacity
        } else {
            capacity.min(page_rows - open_page)
        };
        let rows = (batch.num_rows() - offset).min(capacity);
        writer.write(&batch.slice(offset, rows))?;
        offset += rows;
    }
    Ok(())
}

fn flushed_row_group_end<W: Write + Send>(writer: &ParallelWriter<W>) -> Result<i64> {
    let count = writer.flushed_row_groups().len();
    if count == 0 {
        bail!("internal error: level ended before any row group was written");
    }
    Ok((count as i64) - 1)
}

struct WritePlan {
    gather_rows: usize,
    workers: usize,
}

/// Drain only the oldest gather result, preserving sorted output while other
/// workers continue. False means the writer has stopped receiving.
fn forward_gathered_chunk(
    pending: &mut VecDeque<(usize, Receiver<Result<Vec<RecordBatch>>>)>,
    writer: &SyncSender<(usize, RecordBatch)>,
) -> Result<bool> {
    let (level, receiver) = pending.pop_front().expect("pending gather missing");
    let batches = receiver
        .recv()
        .map_err(|_| anyhow!("gather worker exited without a result"))??;
    for batch in batches {
        if writer.send((level, batch)).is_err() {
            return Ok(false);
        }
    }
    Ok(true)
}

/// Parquet's uncompressed row-group sizes give a cheap payload estimate before
/// gathering. Keep gather tasks small without changing the requested row-group
/// boundary; encoded columns are written from a temporary row-group spool.
fn write_plan(meta: &ArrowReaderMetadata, requested_rows: usize) -> WritePlan {
    // This is a pipeline-sizing heuristic, not a total process memory limit.
    let budget = 512usize << 20;
    let bytes_per_row = meta
        .metadata()
        .row_groups()
        .iter()
        .filter(|rg| rg.num_rows() > 0)
        .map(|rg| (rg.total_byte_size().max(0) as usize).div_ceil(rg.num_rows() as usize))
        .max()
        .unwrap_or(1)
        .max(1);
    let gather_bytes = (budget / 16).min(32 << 20);
    let gather_rows = requested_rows.min(gather_bytes / bytes_per_row).max(1);
    let workers = rayon::current_num_threads()
        .min(budget / gather_bytes.saturating_mul(4))
        .max(1);
    WritePlan {
        gather_rows,
        workers,
    }
}

/// Convert equatorial meter hints to horizontal CRS units; never guess that
/// every projected CRS uses meters, or that explicit null means CRS84.
fn auto_resolution_scale(geo: Option<&serde_json::Value>, column: &str) -> Result<f64> {
    let Some(mut crs) = geo.and_then(|g| g["columns"][column].get("crs")) else {
        return Ok(1.0 / 111_320.0); // GeoParquet's absent CRS is CRS84.
    };
    if crs["type"] == "BoundCRS" {
        crs = &crs["source_crs"];
    }
    let unit = &crs["coordinate_system"]["axis"][0]["unit"];
    let factor = match unit.as_str() {
        Some("metre" | "meter") => Some(1.0),
        Some("degree") => Some(111_320.0),
        Some("foot") => Some(0.3048),
        Some("US survey foot") => Some(1200.0 / 3937.0),
        _ if unit["type"] == "LinearUnit" => unit["conversion_factor"].as_f64(),
        _ if unit["type"] == "AngularUnit" => unit["conversion_factor"]
            .as_f64()
            .map(|f| f * 180.0 / std::f64::consts::PI * 111_320.0),
        _ => None,
    };
    let factor = factor
        .filter(|v| v.is_finite() && *v > 0.0)
        .ok_or_else(|| anyhow!("unknown CRS units: provide --resolution in coordinate units"))?;
    Ok(1.0 / factor)
}

/// Web Mercator equatorial circumference, used as `2π · 6_378_137 m`.
const WEB_MERCATOR_CIRCUMFERENCE_M: f64 = 40_075_016.685_578_49;

/// Pixels per side of a Web Mercator tile at zoom `z`, as in MapLibre GL JS
/// and deck.gl. Each auto-derived level resolution is one pixel at its zoom.
const WEB_MERCATOR_TILE_PIXELS: f64 = 512.0;

fn web_mercator_resolutions(webmerc_minzoom: u32, webmerc_maxzoom: u32) -> Vec<f64> {
    let z0 = WEB_MERCATOR_CIRCUMFERENCE_M / WEB_MERCATOR_TILE_PIXELS;
    (webmerc_minzoom..=webmerc_maxzoom)
        .map(|z| z0 / (1u64 << z) as f64)
        .collect()
}

pub fn run(args: ConvertArgs) -> Result<()> {
    let mut resolutions: Vec<f64> = if !args.resolution.is_empty() {
        args.resolution.clone()
    } else {
        if args.webmerc_minzoom > args.webmerc_maxzoom {
            bail!(
                "--webmerc-minzoom ({}) must be <= --webmerc-maxzoom ({})",
                args.webmerc_minzoom,
                args.webmerc_maxzoom
            );
        }
        if args.webmerc_maxzoom > 30 {
            bail!(
                "--webmerc-maxzoom must be <= 30 (got {})",
                args.webmerc_maxzoom
            );
        }
        let derived = web_mercator_resolutions(args.webmerc_minzoom, args.webmerc_maxzoom);
        eprintln!(
            "      auto-derived {} level(s) from Web Mercator z{}..=z{}",
            derived.len(),
            args.webmerc_minzoom,
            args.webmerc_maxzoom,
        );
        derived
    };
    // `partial_cmp` rather than `<=` / `<` so NaN values also fail the check
    // (NaN compares as `None`, which is not `Some(Greater)`).
    for w in resolutions.windows(2) {
        if w[0].partial_cmp(&w[1]) != Some(std::cmp::Ordering::Greater) {
            bail!(
                "Resolution values must be strictly decreasing, got {:?}",
                resolutions
            );
        }
    }
    for g in &resolutions {
        if !g.is_finite() || g.partial_cmp(&0.0) != Some(std::cmp::Ordering::Greater) {
            bail!("Resolution values must be positive, got {:?}", resolutions);
        }
    }
    anyhow::ensure!(
        resolutions.len() <= u16::MAX as usize,
        "too many resolution levels"
    );
    if args.min_root_features == 0 {
        bail!("--min-root-features must be >= 1");
    }
    for (name, value) in [
        ("--point-thinning-factor", args.point_thinning_factor),
        ("--line-visibility-factor", args.line_visibility_factor),
        (
            "--polygon-visibility-factor",
            args.polygon_visibility_factor,
        ),
    ] {
        if !(value.is_finite() && value > 0.0) {
            bail!("{name} must be positive and finite (got {value})");
        }
    }
    for (name, value) in [
        ("--line-thinning-factor", args.line_thinning_factor),
        ("--polygon-thinning-factor", args.polygon_thinning_factor),
    ] {
        if !(value.is_finite() && value >= 0.0) {
            bail!("{name} must be non-negative and finite (got {value})");
        }
    }
    if args.row_group_size == 0 {
        bail!("--row-group-size must be >= 1");
    }
    anyhow::ensure!(
        args.simplification_tolerance_factor.is_finite()
            && args.simplification_tolerance_factor > 0.0,
        "simplification tolerance factor must be positive and finite"
    );
    anyhow::ensure!(
        args.min_part_size_factor.is_finite() && args.min_part_size_factor >= 0.0,
        "--min-part-size-factor must be non-negative and finite"
    );
    if args.page_row_count == 0 {
        bail!("--page-row-count must be >= 1");
    }
    if args.page_size_limit == 0 {
        bail!("--page-size-limit must be >= 1");
    }
    eprintln!("[1/4] Reading input metadata: {}", args.input.display());
    let file =
        File::open(&args.input).with_context(|| format!("opening {}", args.input.display()))?;
    // Footer parsed once; both streaming passes below reuse it via
    // `new_with_metadata`, and each pass opens its own file handle.
    let arrow_meta = ArrowReaderMetadata::load(&file, Default::default())?;
    drop(file);

    let input_kv = arrow_meta
        .metadata()
        .file_metadata()
        .key_value_metadata()
        .cloned()
        .unwrap_or_default();
    let input_geo_json: Option<serde_json::Value> = input_kv
        .iter()
        .find(|kv| kv.key == GEO_METADATA_KEY)
        .and_then(|kv| kv.value.as_ref())
        .map(|v| serde_json::from_str(v))
        .transpose()
        .context("invalid geo metadata")?;
    ensure_planar_geometry(
        arrow_meta.metadata().file_metadata().schema_descr(),
        input_geo_json.as_ref().unwrap_or(&serde_json::Value::Null),
    )?;
    let (arrow_meta, input_schema, wkb_columns) = with_geometry_types(
        arrow_meta,
        args.geoparquet_version,
        input_geo_json.as_ref().unwrap_or(&serde_json::Value::Null),
    )?;
    // Columns re-encoded as WKB declare it.
    let input_geo_json = input_geo_json.map(|mut geo| {
        for name in wkb_columns.0.keys() {
            geo["columns"][name]["encoding"] = "WKB".into();
        }
        geo
    });
    let input_geo: Option<GeoMeta> = input_geo_json
        .clone()
        .map(serde_json::from_value)
        .transpose()
        .context("invalid geo metadata fields")?;

    let geom_col_name = input_geo
        .as_ref()
        .ok_or_else(|| anyhow!("input requires GeoParquet geo metadata with primary_column"))?
        .primary_column
        .clone();
    let geom_col_idx = input_schema
        .index_of(&geom_col_name)
        .with_context(|| format!("geometry column `{geom_col_name}` not found"))?;
    eprintln!("      geometry column: {geom_col_name}");

    let n_rows = usize::try_from(arrow_meta.metadata().file_metadata().num_rows())
        .context("input has a negative or unrepresentable row count")?;
    anyhow::ensure!(n_rows <= u32::MAX as usize, "more than u32::MAX input rows");
    if n_rows == 0 {
        let mut geo = input_geo_json
            .clone()
            .ok_or_else(|| anyhow!("empty input requires geo metadata"))?;
        geo.as_object_mut().unwrap().remove("lod");
        geo["version"] = serde_json::json!(args.geoparquet_version.as_str());
        let props = WriterProperties::builder()
            .set_dictionary_enabled(false)
            .set_key_value_metadata(Some(output_metadata(input_kv, &geo)?))
            .build();
        ArrowWriter::try_new(
            File::create(&args.output)?,
            input_schema.clone(),
            Some(props),
        )?
        .close()?;
        return Ok(());
    }
    // Explicit resolutions are already in coordinate units. Only auto zoom
    // hints need conversion; unknown CRS units require an explicit resolution.
    if args.resolution.is_empty() {
        let scale = auto_resolution_scale(input_geo_json.as_ref(), &geom_col_name)?;
        for value in &mut resolutions {
            *value *= scale;
            anyhow::ensure!(
                value.is_finite() && *value > 0.0,
                "auto-derived resolution is out of range"
            );
        }
    }

    eprintln!("      features: {n_rows}");
    let write_plan = write_plan(&arrow_meta, args.row_group_size);
    eprintln!(
        "      write plan: {} rows/row group, {} rows/gather, {} workers",
        args.row_group_size, write_plan.gather_rows, write_plan.workers
    );

    let priority_column_idx = match &args.priority_column {
        Some(name) => Some(
            input_schema
                .index_of(name)
                .with_context(|| format!("--priority-column column `{name}` not found"))?,
        ),
        None => None,
    };

    let covering = covering_plan(&input_schema, input_geo.as_ref(), &geom_col_name)?;
    match &covering {
        Some(p) => eprintln!(
            "[2/4] Scanning geometry (reusing existing bbox column `{}`)",
            p.bbox.xmin.join(".")
        ),
        None => eprintln!("[2/4] Scanning geometry (computing per-feature bbox from WKB)"),
    }
    // Pass 1: stream only the geometry (+ covering bbox / priority-column) columns.
    // Everything retained per row is O(1)-sized (bbox, kind, rank), so memory
    // stays bounded by the row count, not by the file's attribute payload.
    let input_bbox = input_geo
        .as_ref()
        .and_then(|g| g.columns.get(&geom_col_name))
        .and_then(|column| column.bbox.as_ref());
    let ScanResult {
        bboxes,
        z_ranges,
        bounds,
        kinds,
        priority_column,
    } = scan_input(
        &args.input,
        &arrow_meta,
        &wkb_columns,
        geom_col_idx,
        covering.as_ref(),
        input_bbox.is_none(),
        priority_column_idx,
    )?;
    let file_bbox = input_bbox.cloned().or_else(|| bounds.geoparquet_bbox());

    let sort_ranks = match &priority_column {
        Some(col) => {
            compute_sort_ranks(col.as_ref(), args.priority_column_order).with_context(|| {
                format!(
                    "ranking --priority-column column `{:?}`",
                    args.priority_column
                )
            })?
        }
        None => Vec::new(),
    };
    drop(priority_column);
    if let Some(col) = &args.priority_column {
        eprintln!(
            "      tie-break sort key: {col} ({})",
            match args.priority_column_order {
                PriorityColumnOrder::Desc => "desc, largest wins",
                PriorityColumnOrder::Asc => "asc, smallest wins",
            }
        );
    }

    eprintln!("[3/4] Assigning features to {} level(s)", resolutions.len());
    let mut assignment = assign_levels(
        &bboxes,
        &kinds,
        &resolutions,
        args.point_thinning_factor,
        VisibilityFactors {
            line: args.line_visibility_factor,
            polygon: args.polygon_visibility_factor,
        },
        &sort_ranks,
    )?;
    let family = input_geo
        .as_ref()
        .and_then(|g| g.columns.get(&geom_col_name))
        .and_then(|c| geometry_family(&c.geometry_types));
    let with_overviews = matches!(family, Some(GeometryFamily::Line | GeometryFamily::Polygon));
    let mut overview_column = OVERVIEWS_COLUMN.to_string();
    while input_schema.index_of(&overview_column).is_ok() {
        overview_column.push('_');
    }
    if with_overviews {
        // A feature enters only once its derived representation survives. This
        // changes ordering only: the primary geometry and every attribute stay intact.
        let level_params: Vec<_> = resolutions
            .iter()
            .map(|resolution| overview_params(&args, *resolution))
            .collect();
        let reader = ParquetRecordBatchReaderBuilder::new_with_metadata(
            File::open(&args.input)?,
            arrow_meta.clone(),
        )
        .with_projection(ProjectionMask::roots(
            arrow_meta.metadata().file_metadata().schema_descr(),
            [geom_col_idx],
        ))
        .build()?;
        let mut row = 0;
        for batch in reader {
            let batch = wkb_columns.apply(batch?)?;
            let geometry = batch.column(0);
            let visible = &assignment[row..row + batch.num_rows()];
            let minimum: Vec<usize> = (0..batch.num_rows())
                .into_par_iter()
                .map(|i| {
                    // Levels coarser than the visibility threshold cannot
                    // admit the feature, so their overviews are not built.
                    let start = visible[i] as usize;
                    if geometry.is_null(i) {
                        return Ok(start);
                    }
                    let bytes = if let Some(a) = geometry.as_any().downcast_ref::<BinaryArray>() {
                        a.value(i)
                    } else {
                        geometry
                            .as_any()
                            .downcast_ref::<LargeBinaryArray>()
                            .unwrap()
                            .value(i)
                    };
                    first_viable_level(bytes, &level_params[start..])
                        .map(|level| start + level)
                        .with_context(|| {
                            format!("checking overview viability for input row {}", row + i)
                        })
                })
                .collect::<Result<_>>()?;
            for viable in minimum {
                assignment[row] = viable as u16;
                row += 1;
            }
        }
    }
    // Density competes only among features that can already be drawn, so it
    // follows the overview viability pass.
    for (kind, factor) in [
        (GeomKind::Line, args.line_thinning_factor),
        (GeomKind::Polygon, args.polygon_thinning_factor),
    ] {
        if factor > 0.0 {
            assignment = thin_cells(
                &bboxes,
                &kinds,
                |k| k == kind,
                &resolutions,
                factor * (EXTENDED_CELL_CAPACITY as f64).sqrt(),
                EXTENDED_CELL_CAPACITY,
                &sort_ranks,
                assignment,
                TARGET_ROWS_PER_PARTITION,
            );
        }
    }
    drop(kinds);
    drop(sort_ranks);
    // Keep each feature's rendering entry level: root consolidation changes
    // physical placement, but not when its geometry becomes displayable.
    let overview_entry_levels = if with_overviews {
        assignment.clone()
    } else {
        Vec::new()
    };
    // Count only after overview viability has deferred collapsed geometries;
    // otherwise the selected root can fall below the requested minimum.
    consolidate_sparse_root(&mut assignment, resolutions.len(), args.min_root_features);
    let occupied = occupied_level_candidates(&assignment, resolutions.len())?;
    let first_occupied_level = occupied[0];
    let selected = if with_overviews {
        // An empty feature tier can still refine the shared row-group prefix.
        (0..resolutions.len()).collect()
    } else {
        occupied
    };
    let mut per_level = remap_levels(&assignment, &selected)?;
    drop(assignment);
    let resolutions: Vec<_> = selected.iter().map(|i| resolutions[*i]).collect();
    for (i, rows) in per_level.iter().enumerate() {
        eprintln!(
            "      level {i} (resolution={:>10.6} CRS units): {:>9} features",
            resolutions[i],
            rows.len()
        );
    }

    for (level_idx, rows) in per_level.iter_mut().enumerate() {
        str_pack(rows, &bboxes, args.row_group_size, level_idx);
        str_pack_pages(
            rows,
            &bboxes,
            args.row_group_size,
            args.page_row_count,
            level_idx,
        );
    }

    let progressive = args.overview_encoding == OverviewEncoding::Progressive;
    let overview_plan: Vec<OverviewPlan> = if !with_overviews {
        Vec::new()
    } else {
        resolutions
            .iter()
            .enumerate()
            .map(|(level, resolution)| {
                let params = overview_params(&args, *resolution);
                // Progressive levels refine one another on the finest grid.
                let scale = overview_scale(if progressive {
                    overview_params(&args, *resolutions.last().unwrap()).tolerance
                } else {
                    params.tolerance
                })?;
                let center = [bounds.xy.cx(), bounds.xy.cy()];
                Ok(OverviewPlan {
                    id: format!("l{level}"),
                    polygon: matches!(family, Some(GeometryFamily::Polygon)),
                    progressive,
                    level,
                    params,
                    scale: [scale, scale],
                    offset: [
                        (center[0] / scale).round() * scale,
                        (center[1] / scale).round() * scale,
                    ],
                })
            })
            .collect::<Result<_>>()?
    };

    eprintln!("[4/4] Writing COGP file: {}", args.output.display());
    // Existing covering metadata is authoritative; column names have no semantics.
    let mut output_fields = input_schema.fields().to_vec();
    let keep_col_indices: Vec<usize> = (0..output_fields.len()).collect();
    let (output_covering, append_bbox) = if let Some(plan) = &covering {
        (
            Covering {
                bbox: plan.bbox.clone(),
            },
            false,
        )
    } else {
        let mut name = "bbox".to_string();
        while input_schema.index_of(&name).is_ok() {
            name.push('_');
        }
        output_fields.push(Arc::new(Field::new(
            &name,
            DataType::Struct(bbox_child_fields(!z_ranges.is_empty())),
            input_schema.field(geom_col_idx).is_nullable(),
        )));
        (default_covering(&name), true)
    };
    if !overview_plan.is_empty() {
        output_fields.push(Arc::new(
            overviews_struct_field(&overview_plan).with_name(&overview_column),
        ));
    }
    let output_schema = Arc::new(Schema::new(output_fields));

    // ZSTD 9 reduced representative Range payloads without the decode cost
    // observed with Brotli 6, so retain it as the default.
    // Selective page reads should not require a column-chunk-wide dictionary.
    // Keep dictionaries disabled for every leaf, including nested attributes.
    // Physical-type transforms can worsen ZSTD compression on arbitrary attributes.
    // Use PLAIN by default and specialize only the generated overview integers.
    let mut props_builder = WriterProperties::builder()
        .set_dictionary_enabled(false)
        .set_encoding(Encoding::PLAIN)
        .set_compression(Compression::ZSTD(ZstdLevel::try_new(args.zstd_level)?))
        .set_max_row_group_row_count(Some(args.row_group_size))
        .set_statistics_enabled(EnabledStatistics::Chunk)
        // Min/max of WKB bytes are useless. A native geometry column instead
        // records its bounding box and geometry types per row group.
        .set_column_statistics_enabled(
            ColumnPath::from(geom_col_name.as_str()),
            if is_native_geometry(input_schema.field(geom_col_idx)) {
                EnabledStatistics::Chunk
            } else {
                EnabledStatistics::None
            },
        );
    let bbox_paths = [
        &output_covering.bbox.xmin,
        &output_covering.bbox.ymin,
        &output_covering.bbox.xmax,
        &output_covering.bbox.ymax,
    ];
    // Nested topology is encoded by Parquet LIST levels; only XY leaves need
    // delta encoding. Normalize each family to its Multi layout so repairs and
    // mixed singular/multi source rows share one schema without a pre-scan.
    for overview in &overview_plan {
        // Quantized coordinates are a walk, which delta encoding shortens.
        // Progressive values are small integers of both signs, whose high
        // bytes compress best apart from the low ones.
        let (leaves, encoding): (&[&str], _) = if overview.progressive {
            (&[], Encoding::BYTE_STREAM_SPLIT)
        } else {
            (&["x", "y"], Encoding::DELTA_BINARY_PACKED)
        };
        let mut element = vec![overview_column.clone(), overview.id.clone()];
        for _ in 0..if overview.polygon { 3 } else { 2 } {
            element.extend(["list".to_string(), "element".to_string()]);
        }
        // A progressive vertex is the list element itself.
        for leaf in leaves
            .iter()
            .map(Some)
            .chain(leaves.is_empty().then_some(None))
        {
            let mut path = element.clone();
            path.extend(leaf.map(|leaf| leaf.to_string()));
            props_builder = props_builder.set_column_encoding(ColumnPath::from(path), encoding);
        }
    }
    for parts in bbox_paths {
        let path = ColumnPath::from(parts.clone());
        props_builder = props_builder.set_column_statistics_enabled(path, EnabledStatistics::Page);
    }
    // Keep bbox page statistics and offsets for all projected columns.
    props_builder = props_builder
        .set_data_page_row_count_limit(args.page_row_count)
        .set_data_page_size_limit(args.page_size_limit)
        // Parquet checks both page limits after each mini-batch. A single-row
        // batch prevents many wide values from overshooting the byte limit.
        .set_write_batch_size(1);
    let props = props_builder.build();
    let output_dir = args
        .output
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."))
        .to_path_buf();
    let out_file = File::create(&args.output)
        .with_context(|| format!("creating {}", args.output.display()))?;
    let mut writer =
        ParallelWriter::try_new(out_file, output_schema.clone(), Some(props), &output_dir)?;

    // Gather tasks run ahead of the writer in a bounded window. Each has its
    // own result slot, so completion order does not affect physical row order;
    // the oldest result can be written while later gathers are still running.
    let (tx, rx) = sync_channel::<(usize, RecordBatch)>(0);
    let producer_schema = output_schema.clone();
    let producer_bboxes = Arc::new(bboxes);
    let producer_meta = arrow_meta.clone();
    let producer_wkb_columns = wkb_columns;
    let producer_input = args.input.clone();
    let producer_output_dir = output_dir;
    let producer_keep = keep_col_indices;
    let producer_append_bbox = append_bbox;
    let producer_geom_col = geom_col_idx;
    let producer_overview_plan = overview_plan.clone();
    let producer_overview_entry_levels = overview_entry_levels;
    let producer_per_level = per_level;
    let producer_gather_rows = write_plan.gather_rows;
    let producer_workers = write_plan.workers;
    let producer = thread::spawn(move || -> Result<()> {
        let chunks: Vec<(usize, &[u32])> = producer_per_level
            .iter()
            .enumerate()
            .flat_map(|(level_i, rows)| {
                rows.chunks(producer_gather_rows)
                    .map(move |chunk| (level_i, chunk))
            })
            .collect();
        eprintln!("      gathering source attributes in one pass");
        // The source is decoded once in input order. The temporary spool
        // holds only projected source columns; gather workers read its output
        // partitions instead of repeatedly seeking across the source file.
        let (spool, records) = spool_input(
            &producer_input,
            &producer_meta,
            &producer_wkb_columns,
            &producer_keep,
            &chunks,
            producer_gather_rows,
            &producer_output_dir,
        )?;
        eprintln!(
            "      temporary gather spool: {} MiB",
            spool.as_file().metadata()?.len().div_ceil(1 << 20)
        );
        // The producer waits for ordered gather results below. Keep that
        // blocking wait on this thread so it cannot occupy a Rayon worker
        // needed to run the gather tasks.
        rayon::in_place_scope(|scope| -> Result<()> {
            let mut pending = VecDeque::new();
            for (chunk_i, (level_i, chunk)) in chunks.into_iter().enumerate() {
                let (task_tx, task_rx) = sync_channel(1);
                let schema = &producer_schema;
                let bboxes = &producer_bboxes;
                let z_ranges = &z_ranges;
                let spool_path = spool.path();
                let chunk_records = &records[chunk_i];
                let overview_plan = &producer_overview_plan;
                let entry_levels = &producer_overview_entry_levels;
                scope.spawn(move |_| {
                    let result = gather_chunk(
                        spool_path,
                        chunk_records,
                        chunk,
                        bboxes,
                        &GatherLayout {
                            output_schema: schema,
                            append_bbox: producer_append_bbox,
                            z_ranges,
                            geometry_col: producer_geom_col,
                            first_covered_level: if level_i == first_occupied_level {
                                0
                            } else {
                                level_i
                            },
                            overview_plan,
                            overview_entry_levels: entry_levels,
                        },
                    );
                    let _ = task_tx.send(result);
                });
                pending.push_back((level_i, task_rx));
                if pending.len() >= producer_workers && !forward_gathered_chunk(&mut pending, &tx)?
                {
                    return Ok(());
                }
            }
            while !pending.is_empty() {
                if !forward_gathered_chunk(&mut pending, &tx)? {
                    break;
                }
            }
            Ok(())
        })
    });

    let mut last_level: Option<usize> = None;
    let mut levels_meta: Vec<Level> = Vec::with_capacity(resolutions.len());
    while let Ok((level_i, batch)) = rx.recv() {
        if let Some(prev) = last_level {
            if prev != level_i {
                writer.flush()?;
                let boundary = flushed_row_group_end(&writer)?;
                for &resolution in resolutions.iter().take(level_i).skip(levels_meta.len()) {
                    levels_meta.push(Level {
                        row_group_end: boundary,
                        resolution,
                    });
                }
            }
        }
        write_with_row_group_limit(
            &mut writer,
            &batch,
            args.row_group_size,
            args.page_row_count,
        )?;
        last_level = Some(level_i);
    }
    if last_level.is_some() {
        writer.flush()?;
        let boundary = flushed_row_group_end(&writer)?;
        for &resolution in resolutions.iter().skip(levels_meta.len()) {
            levels_meta.push(Level {
                row_group_end: boundary,
                resolution,
            });
        }
    }
    producer
        .join()
        .map_err(|e| anyhow!("batch producer panicked: {:?}", e))??;

    let lod_meta = LodMeta {
        version: Some(LOD_VERSION.to_string()),
        levels: levels_meta,
        overviews: (!overview_plan.is_empty()).then(|| OverviewsMeta {
            column: overview_column,
            encoding: if progressive {
                PROGRESSIVE_ENCODING
            } else {
                GEOARROW_ENCODING
            }
            .to_string(),
            lods: overview_plan
                .iter()
                .enumerate()
                .map(|(index, overview)| {
                    let base = (progressive && index > 0)
                        .then(|| ("base".into(), overview_plan[index - 1].id.clone().into()));
                    (
                        overview.id.clone(),
                        OverviewLod {
                            level_indices: vec![index],
                            properties: BTreeMap::from_iter(base.into_iter().chain([
                                (
                                    "geometry_type".into(),
                                    serde_json::json!(if overview.polygon {
                                        "MultiPolygon"
                                    } else {
                                        "MultiLineString"
                                    }),
                                ),
                                ("scale".into(), serde_json::json!(overview.scale)),
                                ("offset".into(), serde_json::json!(overview.offset)),
                            ])),
                        },
                    )
                })
                .collect(),
        }),
    };

    // Keep GeoParquet metadata we do not interpret, including explicitly null CRS.
    let mut output_geo = input_geo_json.context("input requires GeoParquet geo metadata")?;
    output_geo["version"] = args.geoparquet_version.as_str().into();
    output_geo["lod"] = serde_json::to_value(&lod_meta)?;
    let column = &mut output_geo["columns"][&geom_col_name];
    if column.is_null() {
        *column = serde_json::json!({"encoding": "WKB", "geometry_types": []});
    }
    if append_bbox {
        column["covering"] = serde_json::to_value(&output_covering)?;
    }
    if let Some(bbox) = file_bbox {
        column["bbox"] = serde_json::to_value(bbox)?;
    } else {
        column.as_object_mut().unwrap().remove("bbox");
    }
    for entry in output_metadata(input_kv, &output_geo)? {
        writer.append_key_value_metadata(entry);
    }
    writer.close()?;

    let row_group_count = lod_meta
        .levels
        .last()
        .map(|level| level.row_group_end + 1)
        .unwrap_or(0);
    eprintln!(
        "      wrote {} row group(s) across {} level(s)",
        row_group_count,
        lod_meta.levels.len()
    );
    Ok(())
}

fn output_metadata(mut input: Vec<KeyValue>, geo: &serde_json::Value) -> Result<Vec<KeyValue>> {
    // The writer emits a fresh Arrow schema. Other keys can be referenced by
    // the output logical types, even when the file has no rows.
    input.retain(|entry| !matches!(entry.key.as_str(), GEO_METADATA_KEY | "ARROW:schema"));
    input.push(KeyValue::new(
        GEO_METADATA_KEY.into(),
        serde_json::to_string(geo)?,
    ));
    Ok(input)
}

fn is_native_geometry(field: &Field) -> bool {
    field.extension_type_name() == Some("geoarrow.wkb")
}

/// GeoArrow-encoded columns to re-encode as WKB while reading: their WKB type
/// code and output field, by name.
#[derive(Default)]
struct WkbColumns(HashMap<String, (u32, FieldRef)>);

impl WkbColumns {
    fn apply(&self, batch: RecordBatch) -> Result<RecordBatch> {
        if self.0.is_empty() {
            return Ok(batch);
        }
        let schema = batch.schema();
        let mut fields = schema.fields().to_vec();
        let mut columns = batch.columns().to_vec();
        for (index, field) in schema.fields().iter().enumerate() {
            if let Some((code, output)) = self.0.get(field.name()) {
                columns[index] = Arc::new(geoarrow_wkb::to_wkb(&columns[index], *code)?);
                fields[index] = output.clone();
            }
        }
        Ok(RecordBatch::try_new(
            Arc::new(Schema::new(fields)),
            columns,
        )?)
    }
}

/// Give geometry columns the Parquet type of the output GeoParquet version:
/// native `GEOMETRY` for 2.0, plain WKB `BYTE_ARRAY` for 1.1.
/// arrow-rs writes the native type for `geoarrow.wkb` fields. It reads that
/// annotation from an embedded Arrow schema when there is one, which need not
/// match the Parquet type, so an already native column takes it from the
/// Parquet type and any other from its `geo` column metadata.
///
/// GeoParquet 2.0 allows only WKB, so its GeoArrow-encoded columns are
/// re-encoded. Returns the metadata to read with, the schema of the batches
/// after [`WkbColumns::apply`], and those columns.
fn with_geometry_types(
    meta: ArrowReaderMetadata,
    version: GeoParquetVersion,
    geo: &serde_json::Value,
) -> Result<(ArrowReaderMetadata, Arc<Schema>, WkbColumns)> {
    const NAME: &str = "ARROW:extension:name";
    const METADATA: &str = "ARROW:extension:metadata";
    let parquet_schema =
        parquet_to_arrow_schema(meta.metadata().file_metadata().schema_descr(), None)?;
    let mut read_fields = Vec::new();
    let mut output_fields = Vec::new();
    let mut wkb_columns = WkbColumns::default();
    for (field, parquet_field) in meta.schema().fields().iter().zip(parquet_schema.fields()) {
        let name = field.name();
        let column = &geo["columns"][name];
        let native = is_native_geometry(parquet_field);
        // Request offsets for WKB so every pass uses the same binary representation.
        // Use 64-bit offsets because a view batch can refer to multiple buffers.
        let data_type = if (native || column["encoding"] == "WKB")
            && field.data_type() == &DataType::BinaryView
        {
            &DataType::LargeBinary
        } else {
            field.data_type()
        };
        let mut geoarrow = None;
        let extension = match version {
            GeoParquetVersion::V1_1 => None,
            GeoParquetVersion::V2_0 if native => parquet_field.metadata().get(METADATA).cloned(),
            GeoParquetVersion::V2_0 if column.is_object() => {
                let encoding = column["encoding"].as_str().unwrap_or_default();
                let binary = matches!(data_type, DataType::Binary | DataType::LargeBinary);
                if !(encoding == "WKB" && binary) {
                    let code = geoarrow_wkb::wkb_type(encoding, data_type);
                    geoarrow = Some(code.with_context(|| {
                        format!("geometry column `{name}` is neither WKB nor a GeoArrow encoding")
                    })?);
                }
                Some(wkb_extension_metadata(column))
            }
            GeoParquetVersion::V2_0 => None,
        };
        // The annotation of the input says nothing about the output.
        let mut metadata = field.metadata().clone();
        if is_native_geometry(field) || geoarrow.is_some() {
            metadata.remove(NAME);
            metadata.remove(METADATA);
        }
        let mut read_field = field
            .as_ref()
            .clone()
            .with_data_type(data_type.clone())
            .with_metadata(metadata.clone());
        if let Some(extension) = extension {
            metadata.insert(NAME.to_string(), "geoarrow.wkb".to_string());
            metadata.insert(METADATA.to_string(), extension);
        }
        let output_field = match geoarrow {
            Some(code) => {
                let output = Field::new(name, DataType::Binary, field.is_nullable());
                let output = Arc::new(output.with_metadata(metadata));
                wkb_columns.0.insert(name.clone(), (code, output.clone()));
                output
            }
            None => {
                read_field.set_metadata(metadata);
                Arc::new(read_field.clone())
            }
        };
        read_fields.push(read_field);
        output_fields.push(output_field);
    }
    let schema_metadata = meta.schema().metadata().clone();
    let read_schema = Schema::new_with_metadata(read_fields, schema_metadata.clone());
    Ok((
        ArrowReaderMetadata::try_new(
            meta.metadata().clone(),
            ArrowReaderOptions::new().with_schema(Arc::new(read_schema)),
        )?,
        Arc::new(Schema::new_with_metadata(output_fields, schema_metadata)),
        wkb_columns,
    ))
}

/// `geoarrow.wkb` metadata for a GeoParquet column. A missing `crs` means
/// OGC:CRS84 in GeoParquet but an unknown CRS in GeoArrow, and the reverse for null.
fn wkb_extension_metadata(column: &serde_json::Value) -> String {
    let mut metadata = serde_json::Map::new();
    match column.get("crs") {
        None => drop(metadata.insert("crs".into(), "OGC:CRS84".into())),
        Some(serde_json::Value::Null) => {}
        Some(crs) => drop(metadata.insert("crs".into(), crs.clone())),
    }
    serde_json::Value::Object(metadata).to_string()
}

#[derive(Clone, Debug)]
struct OverviewPlan {
    id: String,
    polygon: bool,
    /// Whether the LoD holds only what it adds to the level before it.
    progressive: bool,
    level: usize,
    params: OverviewParams,
    scale: [f64; 2],
    offset: [f64; 2],
}

fn overview_params(args: &ConvertArgs, resolution: f64) -> OverviewParams {
    OverviewParams {
        tolerance: resolution * args.simplification_tolerance_factor,
        min_part_size: resolution * args.min_part_size_factor,
    }
}

fn coordinate_fields() -> Fields {
    Fields::from(vec![
        Field::new("x", DataType::Int32, false),
        Field::new("y", DataType::Int32, false),
    ])
}

/// A vertex a progressive level adds, as little-endian gap, zigzag x and
/// zigzag y: `gap` vertices of the level before it lie between the previous
/// added vertex of the part and this one. One leaf keeps a row's vertices on one run of pages and stores the list
/// levels once; byte stream split still compresses each byte of each field apart.
const ADDED_VERTEX: DataType = DataType::FixedSizeBinary(12);

fn list_type(element: DataType) -> DataType {
    DataType::List(Arc::new(Field::new("element", element, false)))
}

fn overviews_struct_field(plan: &[OverviewPlan]) -> Field {
    let children: Vec<_> = plan
        .iter()
        .map(|overview| {
            let mut data_type = list_type(list_type(if overview.progressive {
                ADDED_VERTEX
            } else {
                DataType::Struct(coordinate_fields())
            }));
            if overview.polygon {
                data_type = list_type(data_type);
            }
            Field::new(&overview.id, data_type, true)
        })
        .collect();
    Field::new(OVERVIEWS_COLUMN, DataType::Struct(children.into()), false)
}

fn default_covering(name: &str) -> Covering {
    Covering {
        bbox: BboxCovering {
            xmin: vec![name.into(), "xmin".into()],
            ymin: vec![name.into(), "ymin".into()],
            xmax: vec![name.into(), "xmax".into()],
            ymax: vec![name.into(), "ymax".into()],
        },
    }
}

fn bbox_child_fields(with_z: bool) -> Fields {
    let names: &[_] = if with_z {
        &["xmin", "ymin", "zmin", "xmax", "ymax", "zmax"]
    } else {
        &["xmin", "ymin", "xmax", "ymax"]
    };
    names
        .iter()
        .map(|&name| Field::new(name, DataType::Float64, true))
        .collect()
}

fn build_bbox_struct(
    rows: &[u32],
    bboxes: &[Bbox],
    z_ranges: &[Option<[f64; 2]>],
    nulls: Option<NullBuffer>,
) -> Result<StructArray> {
    let with_z = !z_ranges.is_empty();
    let xy = |coordinate: fn(&Bbox) -> f64| -> ArrayRef {
        Arc::new(Float64Array::from_iter(rows.iter().map(|&row| {
            let bbox = &bboxes[row as usize];
            (!bbox.is_empty()).then(|| coordinate(bbox))
        })))
    };
    let z = |axis| -> ArrayRef {
        Arc::new(Float64Array::from_iter(
            rows.iter()
                .map(|&row| z_ranges[row as usize].map(|z| z[axis])),
        ))
    };
    let mut columns = vec![xy(|b| b.xmin), xy(|b| b.ymin)];
    if with_z {
        columns.push(z(0));
    }
    columns.extend([xy(|b| b.xmax), xy(|b| b.ymax)]);
    if with_z {
        columns.push(z(1));
    }
    // Empty WKB still has a valid parent struct. Only a null geometry lacks one.
    Ok(StructArray::try_new(
        bbox_child_fields(with_z),
        columns,
        nulls,
    )?)
}

/// Resolve covering paths independently of root names or nesting depth.
struct CoveringPlan {
    bbox: BboxCovering,
    roots: Vec<usize>,
}

fn covering_plan(
    schema: &Schema,
    input_geo: Option<&GeoMeta>,
    geom_col: &str,
) -> Result<Option<CoveringPlan>> {
    let Some(covering) = input_geo
        .and_then(|g| g.columns.get(geom_col))
        .and_then(|c| c.covering.as_ref())
    else {
        return Ok(None);
    };
    let bbox = covering.bbox.clone();
    let roots = [&bbox.xmin, &bbox.ymin, &bbox.xmax, &bbox.ymax]
        .iter()
        .map(|path| {
            let name = path
                .first()
                .ok_or_else(|| anyhow!("empty covering bbox path"))?;
            schema
                .index_of(name)
                .with_context(|| format!("covering column `{name}` not found"))
        })
        .collect::<Result<Vec<_>>>()?;
    Ok(Some(CoveringPlan { bbox, roots }))
}

struct CoverCoordinate<'a> {
    array: &'a dyn Array,
    parents: Vec<&'a StructArray>,
}

impl<'a> CoverCoordinate<'a> {
    fn from_batch(batch: &'a RecordBatch, path: &[String]) -> Result<Self> {
        let mut array = batch
            .column_by_name(&path[0])
            .ok_or_else(|| anyhow!("missing covering column"))?
            .as_ref();
        let mut parents = Vec::new();
        for part in &path[1..] {
            let parent = array
                .as_any()
                .downcast_ref::<StructArray>()
                .ok_or_else(|| anyhow!("covering path must traverse structs"))?;
            parents.push(parent);
            array = parent
                .column_by_name(part)
                .ok_or_else(|| anyhow!("missing covering child `{part}`"))?
                .as_ref();
        }
        anyhow::ensure!(
            matches!(array.data_type(), DataType::Float32 | DataType::Float64),
            "covering coordinate must be Float32 or Float64"
        );
        Ok(Self { array, parents })
    }

    fn value(&self, row: usize) -> Option<f64> {
        if self.array.is_null(row) || self.parents.iter().any(|p| p.is_null(row)) {
            return None;
        }
        if let Some(a) = self.array.as_any().downcast_ref::<Float64Array>() {
            Some(a.value(row))
        } else {
            Some(
                self.array
                    .as_any()
                    .downcast_ref::<arrow_array::Float32Array>()
                    .unwrap()
                    .value(row) as f64,
            )
        }
    }
}

struct CoverCols<'a> {
    coordinates: [CoverCoordinate<'a>; 4],
}

impl<'a> CoverCols<'a> {
    fn from_batch(batch: &'a RecordBatch, plan: &CoveringPlan) -> Result<Self> {
        let b = &plan.bbox;
        Ok(Self {
            coordinates: [
                CoverCoordinate::from_batch(batch, &b.xmin)?,
                CoverCoordinate::from_batch(batch, &b.ymin)?,
                CoverCoordinate::from_batch(batch, &b.xmax)?,
                CoverCoordinate::from_batch(batch, &b.ymax)?,
            ],
        })
    }
    fn value(&self, row: usize) -> Option<Bbox> {
        Some(Bbox {
            xmin: self.coordinates[0].value(row)?,
            ymin: self.coordinates[1].value(row)?,
            xmax: self.coordinates[2].value(row)?,
            ymax: self.coordinates[3].value(row)?,
        })
    }
}

struct ScanResult {
    bboxes: Vec<Bbox>,
    z_ranges: Vec<Option<[f64; 2]>>,
    bounds: Bounds,
    kinds: Vec<GeomKind>,
    /// The fully materialized `--priority-column` column, when one was requested —
    /// the only column the convert still holds in memory in its entirety.
    priority_column: Option<ArrayRef>,
}

/// Pass 1: stream the file reading only the geometry column (plus, when
/// present, the covering bbox column and the `--priority-column` column) and reduce
/// each row to its bbox + geometry kind. Batches are dropped as soon as they
/// are consumed, so peak memory is one batch plus the per-row outputs.
fn scan_input(
    input: &Path,
    meta: &ArrowReaderMetadata,
    wkb_columns: &WkbColumns,
    geom_col_idx: usize,
    covering: Option<&CoveringPlan>,
    calculate_file_bbox: bool,
    priority_column_idx: Option<usize>,
) -> Result<ScanResult> {
    let mut roots: Vec<usize> = vec![geom_col_idx];
    if let Some(p) = covering {
        roots.extend_from_slice(&p.roots);
    }
    if let Some(i) = priority_column_idx {
        roots.push(i);
    }
    roots.sort_unstable();
    roots.dedup();
    // Projected batches keep the schema's field order, so a column's index in
    // the batch is its rank within the sorted projection roots.
    let proj_idx = |orig: usize| roots.iter().position(|r| *r == orig).unwrap();

    let file = File::open(input).with_context(|| format!("opening {}", input.display()))?;
    let mask = ProjectionMask::roots(
        meta.metadata().file_metadata().schema_descr(),
        roots.iter().copied(),
    );
    // Only 1-3 narrow columns are projected, so large batches are cheap and
    // keep the per-batch rayon fan-out (WKB parsing) coarse enough that
    // fork/join overhead stays negligible next to the parse work.
    const SCAN_BATCH_ROWS: usize = 64 * 1024;
    let reader = ParquetRecordBatchReaderBuilder::new_with_metadata(file, meta.clone())
        .with_projection(mask)
        .with_batch_size(SCAN_BATCH_ROWS)
        .build()?;

    let n_rows = meta.metadata().file_metadata().num_rows() as usize;
    let mut bboxes: Vec<Bbox> = Vec::with_capacity(n_rows);
    let mut z_ranges = Vec::new();
    let mut bounds = Bounds::from_xy(Bbox::empty());
    let mut kinds: Vec<GeomKind> = Vec::with_capacity(n_rows);
    let mut priority_column_parts: Vec<ArrayRef> = Vec::new();
    for batch in reader {
        let batch = wkb_columns.apply(batch?)?;
        let cover = match covering {
            Some(p) => Some(CoverCols::from_batch(&batch, p)?),
            None => None,
        };
        let pairs = scan_geometry_batch(
            batch.column(proj_idx(geom_col_idx)).as_ref(),
            cover.as_ref(),
            calculate_file_bbox,
        )?;
        for (row_bounds, k) in pairs {
            // Most inputs are XY. Allocate per-row Z ranges only if they are
            // needed by a generated covering and at least one geometry has Z.
            if covering.is_none() && (row_bounds.z.is_some() || !z_ranges.is_empty()) {
                z_ranges.resize(bboxes.len(), None);
                z_ranges.push(row_bounds.z);
            }
            bounds.merge(&row_bounds);
            bboxes.push(row_bounds.xy);
            kinds.push(k);
        }
        if let Some(i) = priority_column_idx {
            priority_column_parts.push(batch.column(proj_idx(i)).clone());
        }
    }
    let priority_column = match priority_column_idx {
        Some(_) => Some(concat_priority_column(&priority_column_parts)?),
        None => None,
    };
    Ok(ScanResult {
        bboxes,
        z_ranges,
        bounds,
        kinds,
        priority_column,
    })
}

fn scan_geometry_batch(
    geom: &dyn Array,
    cover: Option<&CoverCols>,
    calculate_file_bbox: bool,
) -> Result<Vec<(Bounds, GeomKind)>> {
    if let Some(arr) = geom.as_any().downcast_ref::<BinaryArray>() {
        scan_wkb_rows(arr, cover, calculate_file_bbox)
    } else if let Some(arr) = geom.as_any().downcast_ref::<LargeBinaryArray>() {
        scan_wkb_rows(arr, cover, calculate_file_bbox)
    } else {
        bail!(
            "geometry column has unsupported type `{:?}`; only WKB Binary/LargeBinary is supported \
             (--geoparquet-version 2.0 converts GeoArrow encodings to WKB)",
            geom.data_type()
        );
    }
}

fn scan_wkb_rows<O: OffsetSizeTrait>(
    arr: &GenericBinaryArray<O>,
    cover: Option<&CoverCols>,
    calculate_file_bbox: bool,
) -> Result<Vec<(Bounds, GeomKind)>> {
    (0..arr.len())
        .into_par_iter()
        .map(|i| {
            if arr.is_null(i) {
                return Ok((Bounds::from_xy(Bbox::empty()), GeomKind::Point));
            }
            let wkb = arr.value(i);
            if let Some(c) = cover {
                let xy = c.value(i).unwrap_or_else(Bbox::empty);
                if !calculate_file_bbox {
                    return Ok((Bounds::from_xy(xy), kind_from_wkb(wkb)?));
                }
                let (mut bounds, kind) = bounds_from_wkb(wkb)?;
                bounds.xy = xy;
                return Ok((bounds, kind));
            }
            bounds_from_wkb(wkb)
        })
        .collect()
}

/// Concatenate the per-batch priority-column arrays into one column for `rank`.
/// A variable-width column whose accumulated bytes would overflow i32 offsets
/// (arrow panics past ~2 GiB) is upcast to its Large counterpart first; the
/// 1 GiB threshold leaves headroom and keeps small columns on the i32 path.
fn concat_priority_column(parts: &[ArrayRef]) -> Result<ArrayRef> {
    const PROMOTE_THRESHOLD: usize = 1 << 30;
    match parts {
        [] => bail!("internal: priority-column scan produced no batches"),
        [only] => return Ok(only.clone()),
        _ => {}
    }
    let large = match parts[0].data_type() {
        DataType::Binary => Some(DataType::LargeBinary),
        DataType::Utf8 => Some(DataType::LargeUtf8),
        _ => None,
    };
    let total: usize = parts.iter().map(|p| var_width_total(p.as_ref())).sum();
    let parts: Vec<ArrayRef> = match large {
        Some(large) if total >= PROMOTE_THRESHOLD => parts
            .iter()
            .map(|p| Ok(cast(p.as_ref(), &large)?))
            .collect::<Result<_>>()?,
        _ => parts.to_vec(),
    };
    let refs: Vec<&dyn Array> = parts.iter().map(|p| p.as_ref()).collect();
    Ok(concat(&refs)?)
}

fn var_width_total(arr: &dyn Array) -> usize {
    match arr.data_type() {
        DataType::Binary => arr
            .as_any()
            .downcast_ref::<BinaryArray>()
            .map(|a| a.value_data().len()),
        DataType::LargeBinary => arr
            .as_any()
            .downcast_ref::<LargeBinaryArray>()
            .map(|a| a.value_data().len()),
        DataType::Utf8 => arr
            .as_any()
            .downcast_ref::<StringArray>()
            .map(|a| a.value_data().len()),
        DataType::LargeUtf8 => arr
            .as_any()
            .downcast_ref::<LargeStringArray>()
            .map(|a| a.value_data().len()),
        _ => None,
    }
    .unwrap_or(0)
}

/// Per-row byte contribution to variable-width output arrays; used to split a
/// gathered chunk so no interleaved output column can overflow i32 offsets.
fn var_width_bytes_at(arr: &dyn Array, i: usize) -> usize {
    match arr.data_type() {
        DataType::Binary => arr
            .as_any()
            .downcast_ref::<BinaryArray>()
            .map(|a| a.value_length(i) as usize),
        DataType::LargeBinary => arr
            .as_any()
            .downcast_ref::<LargeBinaryArray>()
            .map(|a| a.value_length(i) as usize),
        DataType::Utf8 => arr
            .as_any()
            .downcast_ref::<StringArray>()
            .map(|a| a.value_length(i) as usize),
        DataType::LargeUtf8 => arr
            .as_any()
            .downcast_ref::<LargeStringArray>()
            .map(|a| a.value_length(i) as usize),
        _ => None,
    }
    .unwrap_or(0)
}

/// Cap on the summed variable-width bytes per interleaved output batch. The
/// sum across columns bounds each single column, so staying under 1 GiB keeps
/// every i32-offset column comfortably below arrow's ~2 GiB overflow point.
const SEGMENT_MAX_BYTES: usize = 1 << 30;

/// One independently decodable IPC batch in the temporary source spool.
#[derive(Clone, Copy)]
struct SpoolRecord {
    offset: u64,
    len: u64,
}

/// Read source attributes once and distribute rows to their output chunks.
/// A single append-only file keeps descriptor use independent of chunk count;
/// the record index lets ordered gather workers find their own batches.
fn spool_input(
    input: &Path,
    meta: &ArrowReaderMetadata,
    wkb_columns: &WkbColumns,
    keep_cols: &[usize],
    chunks: &[(usize, &[u32])],
    batch_rows: usize,
    spool_dir: &Path,
) -> Result<(NamedTempFile, Vec<Vec<SpoolRecord>>)> {
    let n_rows = usize::try_from(meta.metadata().file_metadata().num_rows())?;
    let mut destinations = vec![u32::MAX; n_rows];
    for (chunk_i, (_, rows)) in chunks.iter().enumerate() {
        let chunk_i = u32::try_from(chunk_i)?;
        for &row in *rows {
            let slot = destinations
                .get_mut(row as usize)
                .ok_or_else(|| anyhow!("internal: output row beyond input"))?;
            anyhow::ensure!(*slot == u32::MAX, "internal: duplicate output row {row}");
            *slot = chunk_i;
        }
    }
    anyhow::ensure!(
        destinations.iter().all(|&d| d != u32::MAX),
        "internal: output omits input rows"
    );

    let mask = ProjectionMask::roots(
        meta.metadata().file_metadata().schema_descr(),
        keep_cols.iter().copied(),
    );
    let reader =
        ParquetRecordBatchReaderBuilder::new_with_metadata(File::open(input)?, meta.clone())
            .with_projection(mask)
            .with_batch_size(batch_rows.clamp(1, 65_536))
            .build()?;
    let mut spool = NamedTempFile::new_in(spool_dir)
        .with_context(|| format!("creating temporary gather spool in {}", spool_dir.display()))?;
    let mut records = vec![Vec::new(); chunks.len()];
    let mut row_base = 0usize;
    let mut offset = 0u64;
    for batch in reader {
        let batch = wkb_columns.apply(batch?)?;
        let mut groups: HashMap<usize, Vec<(usize, usize)>> = HashMap::new();
        for local_row in 0..batch.num_rows() {
            groups
                .entry(destinations[row_base + local_row] as usize)
                .or_default()
                .push((0, local_row));
        }
        for (chunk_i, indices) in groups {
            let columns = batch
                .columns()
                .iter()
                .map(|col| interleave(&[col.as_ref()], &indices))
                .collect::<std::result::Result<Vec<_>, _>>()?;
            let selected = RecordBatch::try_new(batch.schema(), columns)?;
            let mut encoded = Vec::new();
            {
                let mut writer = StreamWriter::try_new(&mut encoded, selected.schema().as_ref())?;
                writer.write(&selected)?;
                writer.finish()?;
            }
            spool.as_file_mut().write_all(&encoded)?;
            let len = encoded.len() as u64;
            records[chunk_i].push(SpoolRecord { offset, len });
            offset += len;
        }
        row_base += batch.num_rows();
    }
    anyhow::ensure!(row_base == n_rows, "internal: source row count changed");
    spool.as_file_mut().flush()?;
    Ok((spool, records))
}

/// Pass 2 gather: read `chunk` from the temporary spool, interleave it into
/// the chunk's (STR-packed) output order, and append the bbox struct.
/// Returns one batch normally; the chunk is split into several whenever its
/// variable-width payload approaches the i32 offset budget (see
/// `SEGMENT_MAX_BYTES`), so arbitrarily fat rows cannot overflow.
struct GatherLayout<'a> {
    output_schema: &'a Arc<Schema>,
    append_bbox: bool,
    z_ranges: &'a [Option<[f64; 2]>],
    geometry_col: usize,
    first_covered_level: usize,
    overview_plan: &'a [OverviewPlan],
    overview_entry_levels: &'a [u16],
}

fn gather_chunk(
    spool_path: &Path,
    records: &[SpoolRecord],
    chunk: &[u32],
    bboxes: &[Bbox],
    layout: &GatherLayout<'_>,
) -> Result<Vec<RecordBatch>> {
    let mut sorted = chunk.to_vec();
    sorted.sort_unstable();

    let mut file = File::open(spool_path)?;
    let mut batches = Vec::with_capacity(records.len());
    for record in records {
        file.seek(SeekFrom::Start(record.offset))?;
        let len = usize::try_from(record.len)?;
        let mut bytes = vec![0; len];
        file.read_exact(&mut bytes)?;
        let mut reader = StreamReader::try_new(std::io::Cursor::new(bytes), None)?;
        let batch = reader
            .next()
            .ok_or_else(|| anyhow!("internal: empty gather spool record"))??;
        batches.push(batch);
    }
    let gathered: usize = batches.iter().map(|b| b.num_rows()).sum();
    if gathered != sorted.len() {
        bail!(
            "internal: row selection returned {gathered} rows, expected {}",
            sorted.len()
        );
    }

    // Selected rows arrive in ascending input-row order; map each output
    // position back to (batch, row-in-batch) through the sorted index list.
    let mut starts = Vec::with_capacity(batches.len());
    let mut acc = 0usize;
    for b in &batches {
        starts.push(acc);
        acc += b.num_rows();
    }
    let locs: Vec<(usize, usize)> = chunk
        .iter()
        .map(|r| {
            let p = sorted
                .binary_search(r)
                .expect("chunk row missing from its own sorted copy");
            let b = starts.partition_point(|s| *s <= p) - 1;
            (b, p - starts[b])
        })
        .collect();

    let n_cols = batches[0].num_columns();
    let col_refs: Vec<Vec<&dyn Array>> = (0..n_cols)
        .map(|c| batches.iter().map(|b| b.column(c).as_ref()).collect())
        .collect();
    let weights: Vec<usize> = locs
        .iter()
        .map(|(b, i)| {
            batches[*b]
                .columns()
                .iter()
                .map(|col| var_width_bytes_at(col.as_ref(), *i))
                .sum()
        })
        .collect();

    let mut out = Vec::new();
    let mut seg_start = 0usize;
    while seg_start < chunk.len() {
        let mut seg_end = seg_start + 1;
        let mut seg_bytes = weights[seg_start];
        while seg_end < chunk.len() && seg_bytes + weights[seg_end] <= SEGMENT_MAX_BYTES {
            seg_bytes += weights[seg_end];
            seg_end += 1;
        }
        let mut cols: Vec<ArrayRef> =
            Vec::with_capacity(n_cols + usize::from(!layout.overview_plan.is_empty()) + 1);
        for refs in &col_refs {
            cols.push(interleave(refs, &locs[seg_start..seg_end])?);
        }
        if layout.append_bbox {
            cols.push(Arc::new(build_bbox_struct(
                &chunk[seg_start..seg_end],
                bboxes,
                layout.z_ranges,
                cols[layout.geometry_col].nulls().cloned(),
            )?));
        }
        if !layout.overview_plan.is_empty() {
            let raw_geometry = cols[layout.geometry_col].clone();
            cols.push(Arc::new(build_overviews_array(
                raw_geometry.as_ref(),
                layout.first_covered_level,
                layout.overview_plan,
                &chunk[seg_start..seg_end],
                layout.overview_entry_levels,
            )?));
        }
        out.push(RecordBatch::try_new(layout.output_schema.clone(), cols)?);
        seg_start = seg_end;
    }
    Ok(out)
}

fn occupied_level_candidates(assignment: &[u16], candidate_count: usize) -> Result<Vec<usize>> {
    if assignment.is_empty() || candidate_count == 0 {
        bail!("internal: cannot build an empty level hierarchy");
    }
    let mut occupied = vec![false; candidate_count];
    for level in assignment {
        let level = *level as usize;
        if level >= candidate_count {
            bail!("internal: feature level {level} is outside the candidate ladder");
        }
        occupied[level] = true;
    }
    Ok(occupied
        .iter()
        .enumerate()
        .filter_map(|(level, occupied)| occupied.then_some(level))
        .collect())
}

fn remap_levels(assignment: &[u16], selected_candidates: &[usize]) -> Result<Vec<Vec<u32>>> {
    if selected_candidates.is_empty() {
        bail!("internal: no selected levels");
    }
    // Most point rows can land in one fine level. Count first so that its row
    // index vector does not temporarily double in capacity while growing.
    let mut counts = vec![0usize; selected_candidates.len()];
    for &source_level in assignment {
        let source_level = source_level as usize;
        let output_level = selected_candidates.partition_point(|level| *level < source_level);
        let count = counts.get_mut(output_level).ok_or_else(|| {
            anyhow!("internal: feature level {source_level} has no selected successor")
        })?;
        *count += 1;
    }
    let mut per_level: Vec<Vec<u32>> = counts.into_iter().map(Vec::with_capacity).collect();
    for (row, source_level) in assignment.iter().enumerate() {
        let output_level =
            selected_candidates.partition_point(|level| *level < *source_level as usize);
        per_level[output_level]
            .push(u32::try_from(row).map_err(|_| anyhow!("more than u32::MAX input rows"))?);
    }
    Ok(per_level)
}

fn build_overviews_array(
    array: &dyn Array,
    first_covered_level: usize,
    plan: &[OverviewPlan],
    source_rows: &[u32],
    entry_levels: &[u16],
) -> Result<StructArray> {
    if source_rows.len() != array.len() {
        bail!("internal: overview source-row mapping length mismatch");
    }
    let bytes_at = |index: usize| -> Option<&[u8]> {
        if let Some(values) = array.as_any().downcast_ref::<BinaryArray>() {
            (!values.is_null(index)).then(|| values.value(index))
        } else if let Some(values) = array.as_any().downcast_ref::<LargeBinaryArray>() {
            (!values.is_null(index)).then(|| values.value(index))
        } else {
            None
        }
    };
    if !matches!(array.data_type(), DataType::Binary | DataType::LargeBinary) {
        bail!("primary geometry is not a WKB Binary/LargeBinary column");
    }
    let fields = match overviews_struct_field(plan).data_type() {
        DataType::Struct(fields) => fields.clone(),
        _ => unreachable!(),
    };
    if plan.iter().any(|overview| overview.progressive) {
        let level_params: Vec<_> = plan.iter().map(|overview| overview.params).collect();
        let (overviews, starts): (Vec<_>, Vec<_>) = (0..array.len())
            .into_par_iter()
            .map(|index| {
                let row = source_rows[index] as usize;
                let entry_level = *entry_levels
                    .get(row)
                    .ok_or_else(|| anyhow!("internal: missing overview entry level"))?
                    as usize;
                let overview = bytes_at(index)
                    .map(|bytes| progressive_overview(bytes, &level_params))
                    .transpose()
                    .with_context(|| format!("building the overview of input row {row}"))?
                    .flatten();
                Ok((overview, entry_level.max(first_covered_level)))
            })
            .collect::<Result<Vec<_>>>()?
            .into_iter()
            .unzip();
        let lod_arrays = plan
            .par_iter()
            .map(|lod| {
                build_progressive_lod(&overviews, &starts, lod, first_covered_level <= lod.level)
            })
            .collect::<Result<Vec<_>>>()?;
        return Ok(StructArray::new(fields, lod_arrays, None));
    }
    let mut lod_arrays: Vec<ArrayRef> = Vec::with_capacity(plan.len());
    for overview in plan {
        let values: Vec<Option<QuantizedOverview>> = (0..array.len())
            .into_par_iter()
            .map(|index| {
                if first_covered_level > overview.level {
                    return Ok(None);
                }
                let entry_level = *entry_levels
                    .get(source_rows[index] as usize)
                    .ok_or_else(|| anyhow!("internal: missing overview entry level"))?
                    as usize;
                if entry_level > overview.level {
                    return Ok(Some(QuantizedOverview::empty(overview.polygon)));
                }
                let Some(bytes) = bytes_at(index) else {
                    return Ok(Some(QuantizedOverview::empty(overview.polygon)));
                };
                let fallback = &plan
                    .get(entry_level)
                    .ok_or_else(|| anyhow!("internal: overview entry level out of range"))?
                    .params;
                let value = quantized_overview_with_fallback(
                    bytes,
                    &overview.params,
                    fallback,
                    overview.offset,
                )
                .with_context(|| {
                    format!(
                        "building {} overview for input row {} (entry level {})",
                        overview.id, source_rows[index], entry_level
                    )
                })?;
                // Null and empty sources stay covered without a primary fallback.
                Ok(Some(value.unwrap_or_else(|| {
                    QuantizedOverview::empty(overview.polygon)
                })))
            })
            .collect::<Result<_>>()?;
        lod_arrays.push(build_lod_array(&values, overview.polygon)?);
    }

    Ok(StructArray::new(fields, lod_arrays, None))
}

/// One level of progressive overviews: for each row, the vertices that level
/// adds. `starts` gives the level each row's overview begins at, where it
/// holds everything up to that level. A row the level leaves unchanged, or
/// has not reached, is an empty list.
fn build_progressive_lod(
    overviews: &[Option<ProgressiveOverview>],
    starts: &[usize],
    lod: &OverviewPlan,
    covered: bool,
) -> Result<ArrayRef> {
    let shift = [0, 1].map(|axis| (lod.offset[axis] / lod.scale[axis]) as i64);
    let (mut vertices, mut count) = (Vec::<u8>::new(), 0usize);
    let mut parts = vec![0i32];
    let mut members = vec![0i32];
    let mut rows = vec![0i32];
    for (overview, &start) in overviews.iter().zip(starts) {
        let level_of = |level: usize| level.max(start);
        // Coordinates are differences from the previous vertex of the row.
        let mut previous = shift;
        if let Some(overview) = overview.as_ref().filter(|overview| {
            covered
                && overview
                    .members
                    .iter()
                    .flatten()
                    .flat_map(|part| &part.levels)
                    .any(|level| level_of(*level) == lod.level)
        }) {
            let present = |part: &&ProgressivePart| level_of(part.levels[0]) <= lod.level;
            for member in overview.members.iter().take_while(|m| present(&&m[0])) {
                for part in member.iter().take_while(present) {
                    let mut gap = 0;
                    for (point, level) in part.points.iter().zip(&part.levels) {
                        let order = level_of(*level).cmp(&lod.level);
                        let before = previous;
                        if order.is_le() {
                            previous = *point;
                        }
                        match order {
                            std::cmp::Ordering::Less => gap += 1,
                            std::cmp::Ordering::Equal => {
                                // Zigzag keeps the high bytes of small differences zero.
                                let cell = |axis: usize| {
                                    i32::try_from(point[axis] - before[axis])
                                        .map(|d| (d << 1) ^ (d >> 31))
                                        .map_err(|_| {
                                            anyhow!("overview coordinate exceeds the signed 32-bit range; use coarser resolutions")
                                        })
                                };
                                for value in [gap, cell(0)?, cell(1)?] {
                                    vertices.extend(value.to_le_bytes());
                                }
                                count += 1;
                                gap = 0;
                            }
                            std::cmp::Ordering::Greater => {}
                        }
                    }
                    parts.push(i32::try_from(count)?);
                }
                members.push(i32::try_from(parts.len() - 1)?);
            }
        }
        rows.push(i32::try_from(if lod.polygon {
            members.len() - 1
        } else {
            parts.len() - 1
        })?);
    }
    let vertices: ArrayRef = Arc::new(arrow::array::FixedSizeBinaryArray::try_new(
        12,
        vertices.into(),
        None,
    )?);
    let wrap = |offsets: Vec<i32>, child: ArrayRef, nulls| -> Result<ArrayRef> {
        Ok(Arc::new(ListArray::try_new(
            Arc::new(Field::new("element", child.data_type().clone(), false)),
            OffsetBuffer::new(offsets.into()),
            child,
            nulls,
        )?))
    };
    let parts = wrap(parts, vertices, None)?;
    let child = if lod.polygon {
        wrap(members, parts, None)?
    } else {
        parts
    };
    wrap(
        rows,
        child,
        (!covered).then(|| NullBuffer::new_null(overviews.len())),
    )
}

fn build_lod_array(values: &[Option<QuantizedOverview>], polygon: bool) -> Result<ArrayRef> {
    let mut xs = Vec::new();
    let mut ys = Vec::new();
    let mut parts = vec![0i32];
    let mut polygons = vec![0i32];
    let mut rows = vec![0i32];
    let mut valid = Vec::with_capacity(values.len());
    for value in values {
        valid.push(value.is_some());
        if let Some(value) = value {
            if value.x.len() != value.y.len()
                || !if polygon {
                    [3, 6].contains(&value.geometry_type)
                } else {
                    [2, 5].contains(&value.geometry_type)
                }
            {
                bail!("internal: invalid quantized overview family or coordinate lengths");
            }
            let coordinate_base = i32::try_from(xs.len())?;
            let part_base = i32::try_from(parts.len() - 1)?;
            xs.extend_from_slice(&value.x);
            ys.extend_from_slice(&value.y);
            if value.geometry_type == 2 {
                parts.push(i32::try_from(xs.len())?);
            }
            for end in &value.part_ends {
                parts.push(
                    coordinate_base
                        .checked_add(*end)
                        .ok_or_else(|| anyhow!("overview coordinate offset overflow"))?,
                );
            }
            if polygon {
                if value.geometry_type == 3 {
                    polygons.push(i32::try_from(parts.len() - 1)?);
                } else {
                    for end in &value.polygon_ends {
                        polygons.push(
                            part_base
                                .checked_add(*end)
                                .ok_or_else(|| anyhow!("overview polygon offset overflow"))?,
                        );
                    }
                }
            }
        }
        rows.push(i32::try_from(if polygon {
            polygons.len() - 1
        } else {
            parts.len() - 1
        })?);
    }
    let coordinates: ArrayRef = Arc::new(StructArray::new(
        coordinate_fields(),
        vec![
            Arc::new(arrow::array::Int32Array::from(xs)),
            Arc::new(arrow::array::Int32Array::from(ys)),
        ],
        None,
    ));
    let wrap = |offsets: Vec<i32>, child: ArrayRef, nulls| -> Result<ArrayRef> {
        Ok(Arc::new(ListArray::try_new(
            Arc::new(Field::new("element", child.data_type().clone(), false)),
            OffsetBuffer::new(offsets.into()),
            child,
            nulls,
        )?))
    };
    let parts = wrap(parts, coordinates, None)?;
    let child = if polygon {
        wrap(polygons, parts, None)?
    } else {
        parts
    };
    wrap(rows, child, Some(NullBuffer::from(valid)))
}

/// Fold sparse leading levels into the first cumulative prefix meeting the
/// root minimum. Keep later assignments intact: this is not a minimum for every
/// level. Falling back to the final candidate preserves all rows for small inputs.
fn consolidate_sparse_root(assignment: &mut [u16], level_count: usize, minimum: usize) {
    let mut counts = vec![0usize; level_count];
    for &level in assignment.iter() {
        counts[level as usize] += 1;
    }
    let mut cumulative = 0;
    let root = counts
        .iter()
        .position(|count| {
            cumulative += count;
            cumulative >= minimum
        })
        .unwrap_or(level_count - 1) as u16;
    for level in assignment {
        *level = (*level).max(root);
    }
}

/// Average competing rows per hash partition of the thinning grid, bounding
/// the rows sorted at once on large inputs.
const TARGET_ROWS_PER_PARTITION: usize = 1_000_000;

/// Per-kind multipliers on `prec` for the visibility (eligibility) threshold.
/// Points are excluded — they have no extent, so they are always eligible
/// from level 0 regardless of any factor.
#[derive(Clone, Copy)]
struct VisibilityFactors {
    line: f64,
    polygon: f64,
}

/// Per-row tie-break ranks derived from the `--priority-column` attribute column: a
/// larger rank means higher priority within a point-thinning cell (see `priority`).
/// Equal column values share a rank, so ties still fall through to the hashed
/// row index; null values rank below every non-null and so always lose.
fn compute_sort_ranks(col: &dyn Array, order: PriorityColumnOrder) -> Result<Vec<u64>> {
    // nulls_first keeps nulls at the lowest rank in both directions; `descending`
    // only flips which end of the value range earns the highest (winning) rank.
    let opts = SortOptions {
        descending: matches!(order, PriorityColumnOrder::Asc),
        nulls_first: true,
    };
    let ranks = rank(col, Some(opts))?;
    Ok(ranks.into_iter().map(u64::from).collect())
}

fn point_cell_key(bbox: &Bbox, pitch: f64) -> (i64, i64) {
    (
        (bbox.cx() / pitch).floor() as i64,
        (bbox.cy() / pitch).floor() as i64,
    )
}

/// Features kept per pooled density cell for lines and polygons. The cell is
/// `sqrt(capacity) · factor` resolution units wide, so the average density is
/// one feature per `factor²`, as on the point grid.
const EXTENDED_CELL_CAPACITY: usize = 256;

/// Cell competition for the rows whose kind satisfies `select`.
///
/// On entry `assigned[row]` is the coarsest level a row may enter. At each
/// level the rows entering there compete in grid cells keyed by bbox center.
/// A cell holds at most `capacity` rows, counting those already placed at
/// coarser levels; the highest-priority candidates take the free slots and
/// the rest are deferred one level. Everything left enters the last level.
///
/// Cells are hash-partitioned before choosing winners. The partition target
/// controls average row count, not a hard per-partition memory limit.
#[allow(clippy::too_many_arguments)]
fn thin_cells(
    bboxes: &[Bbox],
    kinds: &[GeomKind],
    select: impl Fn(GeomKind) -> bool + Sync,
    resolutions: &[f64],
    pitch_factor: f64,
    capacity: usize,
    sort_ranks: &[u64],
    mut assigned: Vec<u16>,
    target_rows_per_partition: usize,
) -> Vec<u16> {
    // Bound the rows sorted simultaneously, in units of the target.
    const TARGET_PARTITIONS_IN_FLIGHT: usize = 4;
    debug_assert!(target_rows_per_partition > 0 && capacity > 0);
    let last_level = resolutions.len() - 1;
    let competes = |row: usize| select(kinds[row]) && !bboxes[row].is_empty();
    let competing = (0..kinds.len())
        .into_par_iter()
        .filter(|row| competes(*row))
        .count();
    if competing == 0 {
        return assigned;
    }
    // Small inputs still get one partition per thread. Waves then hold about
    // `TARGET_PARTITIONS_IN_FLIGHT` partitions' worth of target rows at once.
    let partition_count = competing
        .div_ceil(target_rows_per_partition)
        .max(rayon::current_num_threads())
        .max(1)
        .next_power_of_two();
    let partitions_in_flight = (TARGET_PARTITIONS_IN_FLIGHT * target_rows_per_partition)
        .saturating_mul(partition_count)
        .div_ceil(competing)
        .clamp(1, partition_count);
    let mask = partition_count - 1;
    let partition = |(x, y): (i64, i64)| {
        let mut hash = (x as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15)
            ^ (y as u64)
                .wrapping_mul(0xC2B2_AE3D_27D4_EB4F)
                .rotate_left(32);
        hash ^= hash >> 33;
        hash = hash.wrapping_mul(0xFF51_AFD7_ED55_8CCD);
        (hash as usize) & mask
    };
    let mut partitions: Vec<Vec<u32>> = (0..partition_count).map(|_| Vec::new()).collect();

    for (level_i, prec) in resolutions.iter().enumerate().take(last_level) {
        let level = level_i as u16;
        // Rows deferred past this level cannot affect it.
        let involved = |row: usize| competes(row) && assigned[row] <= level;
        if !(0..kinds.len())
            .into_par_iter()
            .any(|row| competes(row) && assigned[row] == level)
        {
            continue;
        }
        let pitch = *prec * pitch_factor;
        let mut counts = vec![0usize; partition_count];
        for row in 0..kinds.len() {
            if involved(row) {
                counts[partition(point_cell_key(&bboxes[row], pitch))] += 1;
            }
        }
        for (rows, count) in partitions.iter_mut().zip(counts) {
            rows.clear();
            rows.reserve(count);
        }
        for row in 0..kinds.len() {
            if involved(row) {
                partitions[partition(point_cell_key(&bboxes[row], pitch))].push(row as u32);
            }
        }

        for wave in partitions.chunks(partitions_in_flight) {
            let deferred: Vec<Vec<u32>> = wave
                .par_iter()
                .map(|rows| {
                    // Within a cell: rows placed at coarser levels first, then
                    // this level's candidates from highest priority down.
                    let mut keyed: Vec<_> = rows
                        .iter()
                        .map(|&row| {
                            let i = row as usize;
                            let candidate = assigned[i] == level;
                            let rank = candidate.then(|| {
                                Reverse(priority(
                                    &bboxes[i],
                                    sort_ranks.get(i).copied().unwrap_or(0),
                                    row,
                                ))
                            });
                            (point_cell_key(&bboxes[i], pitch), rank, row)
                        })
                        .collect();
                    keyed.sort_unstable();
                    let mut losers = Vec::new();
                    let mut cell = None;
                    let mut held = 0;
                    for (key, rank, row) in keyed {
                        if cell != Some(key) {
                            cell = Some(key);
                            held = 0;
                        }
                        if rank.is_some() && held >= capacity {
                            losers.push(row);
                        } else {
                            held += 1;
                        }
                    }
                    losers
                })
                .collect();
            for row in deferred.into_iter().flatten() {
                assigned[row as usize] = level + 1;
            }
        }
    }
    assigned
}

/// Assign features to progressive levels, with grid thinning only for points.
///
/// At each level, eligible Point/MultiPoint features compete in grid cells;
/// cells occupied by coarser winners block finer candidates. Lines and polygons
/// are assigned once their bbox diagonal reaches the visibility threshold and
/// never compete in cells.
fn assign_levels(
    bboxes: &[Bbox],
    kinds: &[GeomKind],
    resolutions: &[f64],
    point_thinning_factor: f64,
    visibility: VisibilityFactors,
    sort_ranks: &[u64],
) -> Result<Vec<u16>> {
    let n = bboxes.len();
    anyhow::ensure!(
        sort_ranks.is_empty() || sort_ranks.len() == n,
        "internal: priority rank count mismatch"
    );
    anyhow::ensure!(n <= u32::MAX as usize, "more than u32::MAX input rows");
    let last_level = (resolutions.len() - 1) as u16;

    // Coarsest level at which each feature is independently meaningful: its bbox
    // diagonal ≥ `vis_factor · prec` for the feature's kind. Diagonal — rather
    // than max(w, h) — so a 45° line is rated by its actual length, not its
    // axis-aligned shadow. Compared in squared form to avoid a per-row sqrt.
    // Points have no extent so are eligible from level 0.
    let sq_line_vis: Vec<f64> = resolutions
        .iter()
        .map(|p| (p * visibility.line).powi(2))
        .collect();
    let sq_polygon_vis: Vec<f64> = resolutions
        .iter()
        .map(|p| (p * visibility.polygon).powi(2))
        .collect();
    let min_visible: Vec<u16> = bboxes
        .par_iter()
        .zip(kinds.par_iter())
        .map(|(b, k)| {
            if b.is_empty() {
                return last_level;
            }
            if *k == GeomKind::Point {
                return 0u16;
            }
            let sq_diag = b.width().powi(2) + b.height().powi(2);
            if sq_diag <= 0.0 {
                return 0u16;
            }
            let thresholds = match k {
                GeomKind::Line => &sq_line_vis,
                GeomKind::Polygon => &sq_polygon_vis,
                GeomKind::Point => unreachable!(),
            };
            for (i, sp) in thresholds.iter().enumerate() {
                if sq_diag >= *sp {
                    return i as u16;
                }
            }
            last_level
        })
        .collect();

    // Extended features never compete for a cell. Their visibility threshold
    // already is their final assignment, so avoid the point index entirely.
    if kinds.iter().all(|kind| *kind != GeomKind::Point) {
        return Ok(min_visible);
    }

    Ok(thin_cells(
        bboxes,
        kinds,
        |kind| kind == GeomKind::Point,
        resolutions,
        point_thinning_factor,
        1,
        sort_ranks,
        min_visible,
        TARGET_ROWS_PER_PARTITION,
    ))
}

/// Point-cell winner priority. The optional `--priority-column` rank leads, bbox
/// diagonal breaks ties for an extended MultiPoint, and a hashed row index gives
/// a deterministic final order. Ordinary Point bboxes have zero size.
fn priority(b: &Bbox, sort_rank: u64, row: u32) -> (u64, u64, u64) {
    let w = b.width().max(0.0);
    let h = b.height().max(0.0);
    let sq_diag = w * w + h * h;
    let sq_bits = if sq_diag.is_finite() && sq_diag >= 0.0 {
        sq_diag.to_bits()
    } else {
        0
    };
    let mut hash = row as u64;
    hash = hash.wrapping_mul(0x9E3779B97F4A7C15);
    hash ^= hash >> 30;
    (sort_rank, sq_bits, hash)
}

/// Per-axis sort direction inherited down the recursion tree.
#[derive(Clone, Copy)]
struct SortDir {
    rev_x: bool,
    rev_y: bool,
}

impl SortDir {
    /// Whether the sort along `axis` should be descending.
    fn reverse_on(self, split_x: bool) -> bool {
        if split_x {
            self.rev_x
        } else {
            self.rev_y
        }
    }

    /// Right-child direction: flip the *other* axis so the right subtree's
    /// next split along that axis runs in reverse, making the right
    /// subtree's first leaf land next to the left subtree's last leaf.
    fn flip_for_right_child(self, split_x: bool) -> Self {
        if split_x {
            Self {
                rev_x: self.rev_x,
                rev_y: !self.rev_y,
            }
        } else {
            Self {
                rev_x: !self.rev_x,
                rev_y: self.rev_y,
            }
        }
    }
}

/// Corner the snake traversal starts from at the root of a level.
#[derive(Clone, Copy)]
enum SnakeStart {
    /// (low x, high y) — even levels.
    TopLeft,
    /// (high x, low y) — odd levels; reverses the previous level's exit.
    BottomRight,
}

impl SnakeStart {
    fn for_level(level_idx: usize) -> Self {
        if level_idx.is_multiple_of(2) {
            Self::TopLeft
        } else {
            Self::BottomRight
        }
    }

    fn initial_dir(self) -> SortDir {
        match self {
            Self::TopLeft => SortDir {
                rev_x: false,
                rev_y: true,
            },
            Self::BottomRight => SortDir {
                rev_x: true,
                rev_y: false,
            },
        }
    }
}

/// STR bulk-loading into spatially compact row-group leaves.
fn str_pack(rows: &mut Vec<u32>, bboxes: &[Bbox], row_group_size: usize, level_idx: usize) {
    let dir = SnakeStart::for_level(level_idx).initial_dir();
    // Cached keys avoid repeated random bbox reads on normal levels. On very
    // large levels their 16-byte-per-row scratch array can exceed available
    // RAM; Rayon can sort row ids in place without allocating that array.
    const MAX_SORT_SCRATCH_BYTES: usize = 256 << 20;
    let mut scratch = (rows.len().saturating_mul(std::mem::size_of::<(f64, u32)>())
        <= MAX_SORT_SCRATCH_BYTES)
        .then(|| vec![(0.0, 0); rows.len()]);
    str_pack_rec(
        rows.as_mut_slice(),
        scratch.as_deref_mut(),
        bboxes,
        row_group_size,
        dir,
    );
}

/// Preserve row-group membership while recursively packing each row group's
/// page-sized intervals. Page indexes describe row intervals, so locality must
/// hold at this nested physical unit rather than only at the row-group level.
fn str_pack_pages(
    rows: &mut [u32],
    bboxes: &[Bbox],
    row_group_size: usize,
    page_row_count: usize,
    level_idx: usize,
) {
    rows.chunks_mut(row_group_size)
        .enumerate()
        .for_each(|(row_group_idx, row_group)| {
            let mut scratch = vec![(0.0, 0); row_group.len()];
            let dir = SnakeStart::for_level(level_idx + row_group_idx).initial_dir();
            str_pack_rec(row_group, Some(&mut scratch), bboxes, page_row_count, dir);
        });
}

fn str_pack_rec(
    rows: &mut [u32],
    scratch: Option<&mut [(f64, u32)]>,
    bboxes: &[Bbox],
    m: usize,
    dir: SortDir,
) {
    let n = rows.len();
    if n <= m {
        return;
    }
    let extent = rows
        .par_iter()
        .fold(Bbox::empty, |mut acc, i| {
            acc.merge(&bboxes[*i as usize]);
            acc
        })
        .reduce(Bbox::empty, |mut a, b| {
            a.merge(&b);
            a
        });
    let split_x = extent.width() >= extent.height();
    let reverse = dir.reverse_on(split_x);

    // Split on the physical-unit boundary; only the last leaf may be partial.
    let split_at = (n.div_ceil(m) / 2).max(1) * m;
    let (left_scratch, right_scratch) = match scratch {
        Some(scratch) => {
            // Cache keys to avoid random bbox reads inside the comparator.
            debug_assert_eq!(scratch.len(), rows.len());
            scratch
                .par_iter_mut()
                .zip(rows.par_iter())
                .for_each(|(slot, i)| {
                    let b = &bboxes[*i as usize];
                    let key = if split_x { b.cx() } else { b.cy() };
                    *slot = (key, *i);
                });
            scratch.par_sort_unstable_by(|a, b| {
                let ord = a.0.partial_cmp(&b.0).unwrap_or(std::cmp::Ordering::Equal);
                if reverse {
                    ord.reverse()
                } else {
                    ord
                }
            });
            rows.par_iter_mut()
                .zip(scratch.par_iter())
                .for_each(|(r, (_, i))| *r = *i);
            let (left_scratch, right_scratch) = scratch.split_at_mut(split_at);
            (Some(left_scratch), Some(right_scratch))
        }
        None => {
            rows.par_sort_unstable_by(|a, b| {
                let a = if split_x {
                    bboxes[*a as usize].cx()
                } else {
                    bboxes[*a as usize].cy()
                };
                let b = if split_x {
                    bboxes[*b as usize].cx()
                } else {
                    bboxes[*b as usize].cy()
                };
                let ord = a.partial_cmp(&b).unwrap_or(std::cmp::Ordering::Equal);
                if reverse {
                    ord.reverse()
                } else {
                    ord
                }
            });
            (None, None)
        }
    };
    let (left_rows, right_rows) = rows.split_at_mut(split_at);
    let right_dir = dir.flip_for_right_child(split_x);
    rayon::join(
        || str_pack_rec(left_rows, left_scratch, bboxes, m, dir),
        || str_pack_rec(right_rows, right_scratch, bboxes, m, right_dir),
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn progressive_lods_decode_to_every_level_of_the_hierarchy() {
        use crate::overview_validation::{refine_progressive, ProgressiveRow};

        let polygon = |ring: Vec<[f64; 2]>| {
            let mut wkb = vec![1, 3, 0, 0, 0, 1, 0, 0, 0];
            wkb.extend((ring.len() as u32 + 1).to_le_bytes());
            for point in ring.iter().chain(&ring[..1]) {
                wkb.extend(point.iter().flat_map(|value| value.to_le_bytes()));
            }
            wkb
        };
        let wavy = (0..360).map(|step| {
            let angle = f64::from(step).to_radians();
            let radius = 1000.0 + 100.0 * (angle * 9.0).sin() + 10.0 * (angle * 61.0).sin();
            [
                (radius * angle.cos()).round(),
                (radius * angle.sin()).round(),
            ]
        });
        let square = [[3000., 0.], [3020., 0.], [3020., 20.], [3000., 20.]];
        let sources = [
            Some(polygon(wavy.collect())),
            None,
            Some(polygon(square.into())),
        ];
        let array = BinaryArray::from_iter(sources.iter().map(|wkb| wkb.as_deref()));
        let plan: Vec<OverviewPlan> = [64., 16., 4., 1.]
            .into_iter()
            .enumerate()
            .map(|(level, tolerance)| OverviewPlan {
                id: format!("l{level}"),
                polygon: true,
                progressive: true,
                level,
                params: OverviewParams {
                    tolerance,
                    min_part_size: 0.0,
                },
                scale: [1.0, 1.0],
                offset: [-512.0, 256.0],
            })
            .collect();
        let params: Vec<_> = plan.iter().map(|lod| lod.params).collect();
        // The row group is first read at level 1; the square enters at level 2.
        let entry_levels = [0, 0, 2];
        let lods = build_overviews_array(&array, 1, &plan, &[0, 1, 2], &entry_levels).unwrap();
        assert_eq!(lods.column(0).null_count(), 3);

        for (row, source) in sources.iter().enumerate() {
            let hierarchy = source
                .as_ref()
                .and_then(|wkb| progressive_overview(wkb, &params).unwrap());
            let start = (entry_levels[row] as usize).max(1);
            let mut decoded = ProgressiveRow::new();
            let mut counts = Vec::new();
            for level in 1..plan.len() {
                refine_progressive(&mut decoded, lods.column(level), row, true).unwrap();
                let expected: ProgressiveRow = hierarchy
                    .iter()
                    .flat_map(|hierarchy| &hierarchy.members)
                    .filter(|_| level >= start)
                    .map(|rings| {
                        let kept = rings.iter().filter(|ring| ring.levels[0] <= level);
                        kept.map(|ring| {
                            let points = ring.points.iter().zip(&ring.levels);
                            points
                                .filter(|(_, at)| **at <= level)
                                .map(|(point, _)| [point[0] + 512, point[1] - 256])
                                .collect()
                        })
                        .collect()
                    })
                    .collect();
                assert_eq!(decoded, expected, "row {row}, level {level}");
                counts.push(decoded.iter().flatten().flatten().count());
            }
            match row {
                0 => assert!(counts[0] < counts[1] && counts[1] < counts[2], "{counts:?}"),
                1 => assert_eq!(counts, [0, 0, 0]),
                _ => assert_eq!(counts, [0, 4, 4]),
            }
        }
    }

    #[test]
    fn spooled_gather_preserves_output_order_across_source_batches() {
        use arrow::array::Int32Array;

        let input = NamedTempFile::new().unwrap();
        let schema = Arc::new(Schema::new(vec![Field::new("id", DataType::Int32, false)]));
        let mut writer =
            ArrowWriter::try_new(input.reopen().unwrap(), schema.clone(), None).unwrap();
        for pair in 0..3 {
            let batch = RecordBatch::try_new(
                schema.clone(),
                vec![Arc::new(Int32Array::from(vec![pair * 2, pair * 2 + 1]))],
            )
            .unwrap();
            writer.write(&batch).unwrap();
            writer.flush().unwrap();
        }
        writer.close().unwrap();
        let meta =
            ArrowReaderMetadata::load(&File::open(input.path()).unwrap(), Default::default())
                .unwrap();
        let first = vec![5, 0, 3];
        let second = vec![4, 1, 2];
        let chunks = vec![(0, first.as_slice()), (0, second.as_slice())];
        let (spool, records) = spool_input(
            input.path(),
            &meta,
            &WkbColumns::default(),
            &[0],
            &chunks,
            2,
            input.path().parent().unwrap(),
        )
        .unwrap();
        let layout = GatherLayout {
            output_schema: &schema,
            append_bbox: false,
            z_ranges: &[],
            geometry_col: 0,
            first_covered_level: 0,
            overview_plan: &[],
            overview_entry_levels: &[],
        };
        for (chunk, records, expected) in [
            (&first, &records[0], &[5, 0, 3][..]),
            (&second, &records[1], &[4, 1, 2][..]),
        ] {
            let batches = gather_chunk(spool.path(), records, chunk, &[], &layout).unwrap();
            let ids = batches[0]
                .column(0)
                .as_any()
                .downcast_ref::<Int32Array>()
                .unwrap();
            assert_eq!(ids.values().as_ref(), expected);
        }
    }

    #[test]
    fn cli_visibility_defaults_and_priority_options() {
        use clap::Parser;
        #[derive(Parser)]
        struct Cli {
            #[command(flatten)]
            args: ConvertArgs,
        }
        let cli = Cli::try_parse_from([
            "cogp",
            "input",
            "output",
            "--priority-column",
            "population",
            "--priority-column-order",
            "asc",
        ])
        .unwrap();
        assert_eq!(cli.args.min_root_features, 2048);
        assert_eq!(cli.args.point_thinning_factor, 4.0);
        assert_eq!(cli.args.line_visibility_factor, 4.0);
        assert_eq!(cli.args.polygon_visibility_factor, 4.0);
        assert_eq!(cli.args.line_thinning_factor, 4.0);
        assert_eq!(cli.args.polygon_thinning_factor, 4.0);
        assert_eq!(cli.args.row_group_size, 262_144);
        assert_eq!(cli.args.zstd_level, 9);
        assert_eq!(cli.args.page_row_count, 1024);
        assert_eq!(cli.args.page_size_limit, 256 * 1024);
        assert_eq!(cli.args.simplification_tolerance_factor, 0.25);
        assert_eq!(cli.args.min_part_size_factor, 1.0);
        assert_eq!(cli.args.priority_column.as_deref(), Some("population"));
        assert!(matches!(
            cli.args.priority_column_order,
            PriorityColumnOrder::Asc
        ));

        let custom =
            Cli::try_parse_from(["cogp", "input", "output", "--page-size-limit", "4096"]).unwrap();
        assert_eq!(custom.args.page_size_limit, 4096);
        assert_eq!(custom.args.geoparquet_version, GeoParquetVersion::V2_0);
        let legacy =
            Cli::try_parse_from(["cogp", "input", "output", "--geoparquet-version", "1.1"])
                .unwrap();
        assert_eq!(legacy.args.geoparquet_version, GeoParquetVersion::V1_1);
    }

    #[test]
    fn sparse_root_uses_cumulative_count_and_preserves_finer_levels() {
        let mut levels = vec![0, 0, 2, 2, 3, 4];
        consolidate_sparse_root(&mut levels, 5, 4);
        assert_eq!(levels, vec![2, 2, 2, 2, 3, 4]);
    }

    #[test]
    fn nested_polygon_overviews_preserve_holes_parts_and_null_rows() {
        // Two polygons: the first has a hole, the second does not. Null LoDs
        // must not consume any coordinates or shift the next row's topology.
        let value = QuantizedOverview {
            geometry_type: 6,
            x: vec![0, 8, 8, 0, 0, 1, 1, 2, 2, 1, 10, 12, 12, 10, 10],
            y: vec![0, 0, 8, 8, 0, 1, 2, 2, 1, 1, 0, 0, 2, 2, 0],
            part_ends: vec![5, 10, 15],
            polygon_ends: vec![2, 3],
        };
        let result = build_lod_array(
            &[None, Some(value.clone()), None, Some(value.clone())],
            true,
        )
        .unwrap();
        let rows = result.as_any().downcast_ref::<ListArray>().unwrap();
        assert_eq!(rows.value_offsets(), &[0, 0, 2, 2, 4]);
        assert!(rows.is_null(0) && rows.is_null(2));
        let polygons = rows.values().as_any().downcast_ref::<ListArray>().unwrap();
        assert_eq!(polygons.value_offsets(), &[0, 2, 3, 5, 6]);
        assert_eq!(polygons.null_count(), 0);
        let rings = polygons
            .values()
            .as_any()
            .downcast_ref::<ListArray>()
            .unwrap();
        assert_eq!(rings.value_offsets(), &[0, 5, 10, 15, 20, 25, 30]);
        assert_eq!(rings.null_count(), 0);
        let coordinates = rings
            .values()
            .as_any()
            .downcast_ref::<StructArray>()
            .unwrap();
        for (axis, expected) in [("x", &value.x), ("y", &value.y)] {
            let values = coordinates
                .column_by_name(axis)
                .unwrap()
                .as_any()
                .downcast_ref::<arrow::array::Int32Array>()
                .unwrap();
            assert_eq!(values.values().as_ref(), expected.repeat(2));
        }
    }

    #[test]
    fn sparse_root_handles_exact_threshold_small_inputs_and_opt_out() {
        let mut exact = vec![0; 2048];
        exact.push(1);
        let expected = exact.clone();
        consolidate_sparse_root(&mut exact, 3, 2048);
        assert_eq!(exact, expected);
        let mut small = vec![0, 1, 1];
        consolidate_sparse_root(&mut small, 5, 2048);
        assert_eq!(small, vec![4; 3]);
        let mut single_level = vec![0; 3];
        consolidate_sparse_root(&mut single_level, 1, 2048);
        assert_eq!(single_level, vec![0; 3]);
        let mut unchanged = vec![1, 1, 3];
        consolidate_sparse_root(&mut unchanged, 5, 1);
        assert_eq!(unchanged, vec![1, 1, 3]);
    }

    fn bb(xmin: f64, ymin: f64, xmax: f64, ymax: f64) -> Bbox {
        Bbox {
            xmin,
            ymin,
            xmax,
            ymax,
        }
    }

    #[test]
    fn wkb_extension_metadata_translates_crs_defaults() {
        use serde_json::json;
        for (column, expected) in [
            (json!({}), json!({"crs": "OGC:CRS84"})),
            (json!({"crs": null, "edges": "planar"}), json!({})),
            (
                json!({"crs": {"id": {"authority": "EPSG", "code": 3857}}}),
                json!({"crs": {"id": {"authority": "EPSG", "code": 3857}}}),
            ),
        ] {
            let metadata: serde_json::Value =
                serde_json::from_str(&wkb_extension_metadata(&column)).unwrap();
            assert_eq!(metadata, expected);
        }
    }

    #[test]
    fn web_mercator_resolutions_monotonic_and_halving() {
        let g = web_mercator_resolutions(0, 4);
        assert_eq!(g.len(), 5);
        for w in g.windows(2) {
            assert!(
                (w[0] / 2.0 - w[1]).abs() < 1e-6,
                "expected halving, got {w:?}"
            );
        }
        // One pixel of a 512-pixel tile at z0.
        assert!((g[0] - WEB_MERCATOR_CIRCUMFERENCE_M / 512.0).abs() < 1e-6);
    }

    #[test]
    fn auto_hints_respect_crs_units_and_unknown_crs() {
        use serde_json::json;
        assert_eq!(
            auto_resolution_scale(None, "geom").unwrap(),
            1.0 / 111_320.0
        );
        for (unit, expected) in [
            (json!("metre"), 1.0),
            (json!("degree"), 1.0 / 111_320.0),
            (
                json!({"type":"LinearUnit", "conversion_factor":0.3048}),
                1.0 / 0.3048,
            ),
        ] {
            let geo = json!({"columns":{"geom":{"crs":{"type":"ProjectedCRS","coordinate_system":{"axis":[{"unit":unit}]}}}}});
            assert_eq!(auto_resolution_scale(Some(&geo), "geom").unwrap(), expected);
        }
        let unknown = json!({"columns":{"geom":{"crs":null}}});
        assert!(auto_resolution_scale(Some(&unknown), "geom").is_err());
    }

    #[test]
    fn priority_orders_by_sort_rank_then_diagonal_then_hash() {
        // Higher sort rank wins even against a much larger MultiPoint bbox.
        let big_low_rank = priority(&bb(0.0, 0.0, 10.0, 10.0), 1, 0);
        let small_high_rank = priority(&bb(0.0, 0.0, 1.0, 1.0), 2, 0);
        assert!(small_high_rank > big_low_rank);

        // Equal sort rank → larger diagonal wins.
        let small = priority(&bb(0.0, 0.0, 1.0, 1.0), 5, 0);
        let large = priority(&bb(0.0, 0.0, 10.0, 10.0), 5, 0);
        assert!(large > small);

        // Equal sort rank and diagonal, different row → deterministic but
        // distinguishable via the hashed tertiary key.
        let a = priority(&bb(0.0, 0.0, 1.0, 1.0), 0, 0);
        let b = priority(&bb(0.0, 0.0, 1.0, 1.0), 0, 1);
        assert_eq!((a.0, a.1), (b.0, b.1));
        assert_ne!(a.2, b.2);
    }

    #[test]
    fn assign_levels_points_always_eligible_from_level_zero() {
        // Two coarse points, far apart → both should land on level 0.
        let bboxes = vec![bb(0.0, 0.0, 0.0, 0.0), bb(1000.0, 1000.0, 1000.0, 1000.0)];
        let kinds = vec![GeomKind::Point, GeomKind::Point];
        let resolutions = vec![100.0, 50.0];
        let out = assign_levels(
            &bboxes,
            &kinds,
            &resolutions,
            1.0,
            VisibilityFactors {
                line: 1.0,
                polygon: 1.0,
            },
            &[0, 0],
        )
        .unwrap();
        assert_eq!(out, vec![0, 0]);
    }

    #[test]
    fn assign_levels_thins_dense_points_to_finer_levels() {
        // Two points falling into the same level-0 grid cell (`prec=100`):
        // one wins level 0, the other gets deferred. With point_thin=1
        // they're both in cell `(0, 0)` at the coarse level.
        let bboxes = vec![bb(10.0, 10.0, 10.0, 10.0), bb(20.0, 20.0, 20.0, 20.0)];
        let kinds = vec![GeomKind::Point, GeomKind::Point];
        let resolutions = vec![100.0, 10.0];
        let out = assign_levels(
            &bboxes,
            &kinds,
            &resolutions,
            1.0,
            VisibilityFactors {
                line: 1.0,
                polygon: 1.0,
            },
            &[0, 0],
        )
        .unwrap();
        let mut sorted = out.clone();
        sorted.sort();
        assert_eq!(sorted, vec![0, 1]);
    }

    #[test]
    fn assign_levels_sort_rank_picks_cell_winner() {
        // Same dense-cluster setup as above (both points share level-0 cell
        // (0,0)), but a higher sort rank on row 1 forces it to win level 0,
        // overriding the otherwise-arbitrary hashed tie-break.
        let bboxes = vec![bb(10.0, 10.0, 10.0, 10.0), bb(20.0, 20.0, 20.0, 20.0)];
        let kinds = vec![GeomKind::Point, GeomKind::Point];
        let resolutions = vec![100.0, 10.0];
        let out = assign_levels(
            &bboxes,
            &kinds,
            &resolutions,
            1.0,
            VisibilityFactors {
                line: 1.0,
                polygon: 1.0,
            },
            &[1, 5],
        )
        .unwrap();
        assert_eq!(out, vec![1, 0]);
    }

    #[test]
    fn point_assignment_is_independent_of_partition_count() {
        let mut bboxes: Vec<_> = (0..257)
            .map(|row| {
                let x = ((row * 37) % 512) as f64 / 3.0;
                let y = ((row * 71) % 512) as f64 / 3.0;
                bb(x, y, x, y)
            })
            .collect();
        bboxes.push(bb(10.0, 10.0, 12.0, 12.0)); // MultiPoint
        bboxes.push(Bbox::empty());
        bboxes.push(bb(0.0, 0.0, 40.0, 0.0)); // Line
        let mut kinds = vec![GeomKind::Point; bboxes.len()];
        *kinds.last_mut().unwrap() = GeomKind::Line;
        let ranks: Vec<_> = (0..bboxes.len())
            .map(|row| ((row * 17) % 23) as u64)
            .collect();
        let resolutions = [100.0, 25.0, 5.0, 1.0];
        let expected = assign_levels(
            &bboxes,
            &kinds,
            &resolutions,
            1.0,
            VisibilityFactors {
                line: 1.0,
                polygon: 1.0,
            },
            &ranks,
        )
        .unwrap();
        // Entry levels as `assign_levels` derives them: points from level 0,
        // the empty row and the short line at their visibility level.
        let mut initial = vec![0; bboxes.len()];
        initial[bboxes.len() - 2..].copy_from_slice(&expected[bboxes.len() - 2..]);
        let actual = thin_cells(
            &bboxes,
            &kinds,
            |kind| kind == GeomKind::Point,
            &resolutions,
            1.0,
            1,
            &ranks,
            initial,
            8,
        );
        assert_eq!(actual, expected);
    }

    #[test]
    fn large_point_assignment_handles_many_distinct_cells() {
        let n = 2_000_001;
        let bboxes: Vec<_> = (0..n)
            .map(|row| {
                let x = row as f64 * 100.0;
                bb(x, 0.0, x, 0.0)
            })
            .collect();
        let kinds = vec![GeomKind::Point; n];
        let assigned = assign_levels(
            &bboxes,
            &kinds,
            &[100.0, 10.0],
            1.0,
            VisibilityFactors {
                line: 1.0,
                polygon: 1.0,
            },
            &[],
        )
        .unwrap();
        assert!(assigned.iter().all(|level| *level == 0));
    }

    #[test]
    fn compute_sort_ranks_orders_by_value_and_sinks_nulls() {
        use arrow::array::Int32Array;
        let col = Int32Array::from(vec![Some(10), None, Some(30), Some(20)]);

        // desc → largest value gets the highest rank, null the lowest.
        let desc = compute_sort_ranks(&col, PriorityColumnOrder::Desc).unwrap();
        assert!(desc[2] > desc[3] && desc[3] > desc[0] && desc[0] > desc[1]);

        // asc → smallest value gets the highest rank, null still lowest.
        let asc = compute_sort_ranks(&col, PriorityColumnOrder::Asc).unwrap();
        assert!(asc[0] > asc[3] && asc[3] > asc[2] && asc[2] > asc[1]);
    }

    #[test]
    fn assign_levels_subthreshold_feature_deferred_to_finer_level() {
        // A lone polygon below the visibility threshold (diagonal² ≈ 2 vs the
        // level-0 threshold² of (10·4)² = 1600) is excluded from the coarse
        // level by the hard gate even though its cell is otherwise empty, and
        // deferred to the finest level. This is what bounds a coarse-zoom read
        // by screen density instead of total dataset size.
        let bboxes = vec![bb(0.0, 0.0, 1.0, 1.0)];
        let kinds = vec![GeomKind::Polygon];
        let resolutions = vec![10.0, 0.5];
        let out = assign_levels(
            &bboxes,
            &kinds,
            &resolutions,
            1.0,
            VisibilityFactors {
                line: 2.0,
                polygon: 4.0,
            },
            &[0],
        )
        .unwrap();
        assert_eq!(out, vec![1]);
    }

    #[test]
    fn assign_levels_visible_feature_beats_subthreshold_in_same_cell() {
        // Two polygons in the same level-0 cell (pitch 10): the visible one
        // (diagonal² = 3200 ≥ 1600) takes level 0; the sub-threshold one
        // (diagonal² = 2) is gated out of level 0 and deferred to a finer
        // level, not dropped.
        let big = bb(-15.0, -15.0, 25.0, 25.0); // center (5,5)
        let small = bb(1.0, 1.0, 2.0, 2.0); // center (1.5,1.5)
        let bboxes = vec![big, small];
        let kinds = vec![GeomKind::Polygon, GeomKind::Polygon];
        let resolutions = vec![10.0, 0.5];
        let out = assign_levels(
            &bboxes,
            &kinds,
            &resolutions,
            1.0,
            VisibilityFactors {
                line: 2.0,
                polygon: 4.0,
            },
            &[0, 0],
        )
        .unwrap();
        assert_eq!(out, vec![0, 1]);
    }

    #[test]
    fn assign_levels_does_not_thin_visible_extended_features() {
        // Each pair has the same bbox center and passes the coarse-level
        // visibility threshold. A center-cell grid would retain only one line
        // and one polygon; extended geometries must all enter the first
        // eligible level.
        let bboxes = vec![
            bb(-30.0, -10.0, 30.0, 10.0),
            bb(-10.0, -30.0, 10.0, 30.0),
            bb(-30.0, -10.0, 30.0, 10.0),
            bb(-10.0, -30.0, 10.0, 30.0),
        ];
        let kinds = vec![
            GeomKind::Line,
            GeomKind::Line,
            GeomKind::Polygon,
            GeomKind::Polygon,
        ];
        let resolutions = vec![10.0, 1.0];
        let out = assign_levels(
            &bboxes,
            &kinds,
            &resolutions,
            1.0,
            VisibilityFactors {
                line: 2.0,
                polygon: 4.0,
            },
            &[0, 0, 0, 0],
        )
        .unwrap();
        assert_eq!(out, vec![0, 0, 0, 0]);
    }

    #[test]
    fn thin_cells_defers_lowest_priority_beyond_cell_capacity() {
        // Five polygons, growing left to right, in one level-0 cell that holds
        // two: the two largest stay. Level 1 splits the cell at x = 50. The
        // left half takes both of its candidates; the right half is already
        // full with the level-0 pair, so its third polygon waits for level 2.
        let bboxes: Vec<_> = (1..=5)
            .map(|size| {
                let x = size as f64 * 20.0 - 10.0;
                bb(x - size as f64, 50.0, x + size as f64, 50.0)
            })
            .collect();
        let kinds = vec![GeomKind::Polygon; 5];
        let thin = |ranks: &[u64]| {
            thin_cells(
                &bboxes,
                &kinds,
                |kind| kind == GeomKind::Polygon,
                &[100.0, 50.0, 1.0],
                1.0,
                2,
                ranks,
                vec![0; 5],
                8,
            )
        };
        assert_eq!(thin(&[]), vec![1, 1, 2, 0, 0]);
        // A priority column outranks size.
        assert_eq!(thin(&[9, 8, 1, 1, 1]), vec![0, 0, 2, 1, 1]);
        // Rows of other kinds neither compete nor occupy slots.
        let lines = vec![GeomKind::Line; 5];
        let untouched = thin_cells(
            &bboxes,
            &lines,
            |kind| kind == GeomKind::Polygon,
            &[100.0, 1.0],
            1.0,
            2,
            &[],
            vec![0; 5],
            8,
        );
        assert_eq!(untouched, vec![0; 5]);
    }

    #[test]
    fn str_pack_preserves_set_and_uses_full_leaves() {
        // 17 features in row groups of 10 → never drops a row.
        let mut bboxes = Vec::new();
        for i in 0..17 {
            let x = (i % 5) as f64;
            let y = (i / 5) as f64;
            bboxes.push(bb(x, y, x + 0.1, y + 0.1));
        }
        let mut rows: Vec<u32> = (0..17u32).collect();
        str_pack(&mut rows, &bboxes, 10, 0);
        let mut sorted = rows.clone();
        sorted.sort();
        let expected: Vec<u32> = (0..17u32).collect();
        assert_eq!(sorted, expected, "str_pack must preserve the row set");
    }

    #[test]
    fn in_place_spatial_pack_matches_cached_key_pack() {
        let bboxes: Vec<_> = (0..128)
            .map(|i| {
                let x = i as f64;
                let y = ((i * 37) % 128) as f64;
                bb(x, y, x + 0.1, y + 0.1)
            })
            .collect();
        let mut cached: Vec<u32> = (0..128).collect();
        let mut in_place = cached.clone();
        let mut scratch = vec![(0.0, 0); cached.len()];
        let dir = SnakeStart::for_level(0).initial_dir();
        str_pack_rec(&mut cached, Some(&mut scratch), &bboxes, 10, dir);
        str_pack_rec(&mut in_place, None, &bboxes, 10, dir);
        assert_eq!(in_place, cached);
    }

    #[test]
    fn batches_ending_mid_page_keep_pages_on_packed_intervals() {
        use arrow::array::Int64Array;
        use arrow::datatypes::{DataType, Field, Schema};
        use parquet::file::properties::WriterProperties;

        let schema = Arc::new(Schema::new(vec![Field::new("v", DataType::Int64, false)]));
        let props = WriterProperties::builder()
            .set_data_page_row_count_limit(4)
            .set_write_batch_size(4)
            .build();
        let file = tempfile::NamedTempFile::new().unwrap();
        let mut writer = ParallelWriter::try_new(
            file.reopen().unwrap(),
            schema.clone(),
            Some(props),
            std::env::temp_dir().as_path(),
        )
        .unwrap();
        // Batches of 3 rows end mid-page; row groups of 10 end on a partial page.
        for start in (0..30).step_by(3) {
            let values = Int64Array::from_iter_values(start..start + 3);
            let batch = RecordBatch::try_new(schema.clone(), vec![Arc::new(values)]).unwrap();
            write_with_row_group_limit(&mut writer, &batch, 10, 4).unwrap();
        }
        writer.close().unwrap();

        let meta = ArrowReaderMetadata::load(
            &file.reopen().unwrap(),
            parquet::arrow::arrow_reader::ArrowReaderOptions::new()
                .with_page_index_policy(parquet::file::metadata::PageIndexPolicy::Required),
        )
        .unwrap();
        let index = meta.metadata().page_index().unwrap();
        for rg in 0..meta.metadata().num_row_groups() {
            let starts: Vec<i64> = index
                .offset_index(rg, 0)
                .unwrap()
                .page_locations()
                .iter()
                .map(|p| p.first_row_index)
                .collect();
            assert_eq!(starts, vec![0, 4, 8], "row group {rg}");
        }
    }

    #[test]
    fn flushed_row_group_end_errors_on_empty() {
        // The shim error path is hard to hit in real code (there's always
        // ≥1 row group), but the helper must refuse to lie.
        let buf = Vec::new();
        let schema = Arc::new(Schema::new(vec![Field::new("a", DataType::Int32, false)]));
        let writer =
            ParallelWriter::try_new(buf, schema, None, std::env::temp_dir().as_path()).unwrap();
        assert!(flushed_row_group_end(&writer).is_err());
    }

    #[test]
    fn snake_start_alternates_per_level() {
        // Even levels start top-left, odd levels bottom-right. The first
        // axis direction flips so the snake's exit on level N lines up
        // with the entry on level N+1.
        let d0 = SnakeStart::for_level(0).initial_dir();
        let d1 = SnakeStart::for_level(1).initial_dir();
        assert!(!d0.rev_x && d0.rev_y);
        assert!(d1.rev_x && !d1.rev_y);
    }
}
