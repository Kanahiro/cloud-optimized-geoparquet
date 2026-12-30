# cogp

Rust reference CLI and reader library for the [Cloud Optimized GeoParquet Profile (COGP)](https://github.com/Kanahiro/cloud-optimized-geoparquet).

`convert` reorders the features of a GeoParquet file across row groups using
point-grid density thinning, extent-based line/polygon visibility, and
Sort-Tile-Recursive (STR) bbox packing inside each level. `validate` checks the
structural rules and any declared rendering overviews in [SPEC.md](https://github.com/Kanahiro/cloud-optimized-geoparquet/blob/spec-v3.1.0/SPEC.md).

Implements spec `spec-v3.1.0`, written to `geo.lod.version`. Files without a version predate it and are still read.

## Install

Pre-built binaries for Linux / macOS / Windows are attached to each
`cogp-rs-v*` [GitHub release](https://github.com/Kanahiro/cloud-optimized-geoparquet/releases).

Or build from source:

```
cargo build --release -p cogp
# binary at target/release/cogp
```

## Quickstart

```
cogp convert input.parquet output.cogp.parquet
cogp validate output.cogp.parquet
```

The output COGP file itself is projection-agnostic — it can be consumed by
any renderer regardless of projection. The defaults simply pick Resolutions tuned
for a Web Mercator z0..=z17 pyramid of 512-pixel tiles (18 levels), as in
MapLibre GL JS and deck.gl, since that's the most common viewer target. Pass `--resolution` to optimize for a different renderer.
Supports GeoParquet 1.x and 2.0 with point, line, or polygon geometries, including Multi variants,
in WKB or, when writing GeoParquet 2.0, a GeoParquet 1.1 GeoArrow encoding.
The converter, validator, and reader require planar edges. They reject Parquet
`GEOGRAPHY` columns and non-planar GeoParquet `edges`.

## Rendering overviews

The writer produces the optional [quantized rendering geometries](https://github.com/Kanahiro/cloud-optimized-geoparquet/blob/spec-v3.1.0/SPEC.md#geometry-representation).
The base layout remains `geo.lod`, without an independent version. Eligible
line/polygon tables receive nested `quantized_geoarrow` int32 XY overviews; the primary geometry
and source attributes remain unchanged. Null or empty geometries, and features
too small to draw at a level, receive empty overview values that render nothing. Mixed-family tables use the base layout.
Existing `overviews` attributes are preserved; generated overviews use
a distinct column name recorded in the metadata.

The validator reads all overview values to check decoded coordinate finiteness,
part boundaries, ring closure, geometry family, and polygon topology. It does
not read primary WKB for these checks. Overviews in an encoding other than
`quantized_geoarrow` do not make a file invalid: the validator still checks the
level metadata and the overview column reference, then reports that the overview
representation was not validated. The `Reader` opens such files, and
`has_overviews()` returns `false` so callers render primary WKB.

`--simplification-tolerance-factor` defaults to 0.25 and multiplies each CRS-unit
resolution. Lower values retain more detail and use a finer quantization grid,
at the cost of larger overviews. Polygons are valid by construction: they are
snapped to the grid and made valid first, then simplified only where removing a
vertex keeps the geometry valid.
Line and polygon features are deferred until both their visibility
threshold and overview viability are met. Polygons below the visibility
threshold are the exception: some enter earlier, drawn as squares that together
cover about the area of all of them, so that dense areas of small polygons do
not look empty from afar. Later levels can refine geometry without adding rows. ZSTD 9, delta encoding of overview integers, and omission
of primary WKB statistics are internal writer choices.

## convert

```
cogp convert <INPUT> <OUTPUT> [OPTIONS]
```

Examples:

```
# Narrow the zoom range and use smaller row groups for a small dataset.
cogp convert input.parquet output.cogp.parquet \
    --webmerc-minzoom 4 --webmerc-maxzoom 12 --row-group-size 20000

# Optimize for a renderer other than Web Mercator: pass Resolutions directly
# (primary geometry CRS units, coarse to fine). The defaults still produce a valid COGP file for
# any consumer — use this only when you want level Resolutions tuned to a specific
# pyramid.
cogp convert input.parquet output.cogp.parquet \
    --resolution 1000,500,100,50

# Point dataset already in a projected CRS; thin points more aggressively.
cogp convert points.parquet points.cogp.parquet \
    --point-thinning-factor 8
```

Level selection (mutually exclusive). These only choose the per-level Resolutions
used during conversion; the resulting COGP file is projection-agnostic and
readable by any renderer regardless of which path you pick.

- `--resolution 1000,500,100,50` — explicit rendering resolutions in **primary geometry CRS units**,
  strictly decreasing. Use this to tune levels for a specific renderer (any
  projection — not just non-Web-Mercator).
- `--webmerc-minzoom` / `--webmerc-maxzoom` (default `0` / `17`) — derive
  Resolutions from a Web Mercator pyramid of 512-pixel tiles, one pixel per level:
  `resolution(z) = 40_075_016.68557849 / (512 · 2^z)` equatorial meters,
  converted to the primary CRS units (degrees use 111,320 m/degree). Zoom `z`
  matches MapLibre GL JS and deck.gl zoom; a 256-pixel tile pyramid at zoom `z`
  uses the level for `z - 1`. This is the default
  because Web Mercator is the most common viewer target, not because the
  output is restricted to it. Levels that add no features are dropped, except
  when overviews are written: those levels are kept because they refine the
  geometry of existing features.

Other options:

- `--min-root-features` (default `2048`) — minimum cumulative feature count for
  the root (coarsest output level), across the whole dataset. After assigning
  features (including overview viability checks when overviews are generated),
  the writer folds sparse leading levels into the first level whose cumulative
  count meets the minimum. With rendering overviews, every requested resolution
  at which some feature can be drawn remains in `geo.lod` and gets an overview;
  leading levels share the root's row-group prefix, and features too small for a
  level have empty overviews there. Coarser resolutions, which would draw
  nothing, are not emitted. Without overviews, folded resolutions are not emitted.
  If the entire dataset has fewer rows, all rows are stored in the finest
  requested tier. Applies to all geometry families and both resolution options;
  later tiers have no minimum. Set to `1` to disable folding.
  This counts stored features, not pixels or visible features in a viewport;
  it does not guarantee spatial coverage. Geometry and attributes are preserved.

- `--row-group-size` (default `262144`) — max Parquet row group size in rows.
  Features are assigned to resolution levels first; each occupied level is then
  split at this limit. Gather batches are sized independently, and a temporary
  spool keeps the writer from holding every encoded column in memory.
- `--zstd-level` (default `9`, range `1..=22`) — output compression level.
  Lower levels can speed up conversion, with a larger output file. Use the
  default when transfer size and selective reads matter more than write time.
- `--simplification-tolerance-factor` (default `0.25`) — overview simplification
  tolerance and quantization grid, in multiples of each level's resolution.
- `--min-part-size-factor` (default `1`) — minimum overview part size, in
  multiples of each level's resolution. Polygon parts and holes whose area is
  below this length squared, and line parts shorter than it, are omitted from
  that LoD while a larger part of the same feature remains; finer LoDs bring
  them back. It never changes the level at which a feature first appears.
  Set to `0` to keep every part.
- `--page-row-count` (default `1024`) — maximum top-level rows per data page.
  Page Indexes and spatial page packing are always enabled. Row Groups never
  mix levels; the bbox leaves get ColumnIndexes and every leaf gets an OffsetIndex.
- `--page-size-limit` (default `262144`, 256 KiB) — best-effort maximum encoded data-page
  size in bytes before compression. The writer checks this after each write
  batch, so a page can exceed the limit, especially for a large single value.
  This limit applies per column; a page is not a whole-row byte budget.

The writer always disables dictionary encoding for all columns, including nested
attributes, so selective reads do not need column-chunk-wide dictionaries. ZSTD
compression and the delta encoding of overview coordinates remain enabled.
All attribute leaves, including nested attributes, use `PLAIN` encoding followed
by ZSTD compression. Physical-type-specific transforms can worsen the final
compressed size, so only generated overview coordinates use explicit delta
encoding. Topology is represented by nested lists. Logical types and attribute
values are preserved.

The primary geometry column comes from `geo.primary_column`. Auto-derived
resolutions use its CRS horizontal units; absent CRS means CRS84. Null or
unrecognized units require explicit `--resolution` values in coordinate units.
No coordinate reprojection is performed.

The point and line factors default to **4** resolution units and the polygon
visibility factor to **1.5**. These are rendering heuristics: a point grid width
and a geometry bbox diagonal are different measures, so the same factor does not
guarantee equal visual density.
Factors accept any positive number. Halving every resolution-relative factor
(including `--simplification-tolerance-factor` and `--min-part-size-factor`)
gives each level roughly the detail of the next finer one.

- `--point-thinning-factor` (default `4`) — point-like features (WKB
  `Point` / `MultiPoint`) thin on a grid this many times coarser per axis
  than the level Resolution, yielding approximately `factor²` fewer points than a
  factor of `1`, which keeps one winner per Resolution-sized cell. One winner
  per cell applies only to points: a bbox center cannot represent an extended
  geometry's footprint, so lines and polygons enter at their visibility
  threshold and are limited only by the pooled density below.
- `--line-visibility-factor` (default `4`) — coarsest level at which a
  LineString is considered independently meaningful: its bbox diagonal must
  reach `factor · Resolution` of that level. Lines are 1D so a diagonal equal to
  one Resolution is only a hairline. This is a hard cutoff: a line shorter than the
  threshold is excluded from that level and deferred to a finer one, so a
  coarse-zoom read never fetches sub-resolution lines.
- `--polygon-visibility-factor` (default `1.5`) — coarsest level at which a
  Polygon is considered independently meaningful: its bbox diagonal must
  reach `factor · Resolution` of that level. A polygon below the threshold is
  deferred to a finer level. With rendering overviews, a few of them still enter
  to represent the rest: the areas of the hidden polygons are summed in spatial
  order, and each time the sum reaches the area of the smallest square that
  meets the threshold, the highest-priority polygon among them (see
  `--priority-column`) enters and is drawn as that square. At finer levels its
  square shrinks until its own shape is large enough. Primary geometries are
  unaffected. A square is `factor / √2` Resolutions wide, about one pixel by
  default; larger factors make coarse tiles smaller but the squares visible.
- `--no-representative-squares` — defer every polygon below the visibility
  threshold instead. Tiles get smaller where small polygons are dense, but such
  areas look empty at coarser levels. Combine it with
  `--polygon-visibility-factor 4` for the smallest tiles at middle zooms.
- `--line-thinning-factor` / `--polygon-thinning-factor` (default `4`) — density
  limit for lines and polygons that already meet their visibility threshold.
  The limit averages one feature per `factor²` resolution units, the density
  the point grid allows, but is pooled: a cell `16 · factor` units wide holds
  256 features, counted by bbox center and including those of coarser levels.
  Neighbors therefore do not knock each other out; only a cell over its
  capacity defers features, lowest priority first, to the next level, where
  cells are smaller. The defaults leave typical data unchanged and bound the
  rows a viewport can match in very dense or heavily overlapping data, such as
  stacked GPS traces. Raise a factor to thin earlier; `0` removes the limit.
  As with point thinning, features are counted where their bbox center lies.
- `--priority-column` — attribute column that decides which feature wins when several
  contend for the same thinning cell. When set it is the primary criterion: the
  higher-ranked feature survives to coarser levels, so the more important one is
  kept (e.g. keep the higher-population city, or the higher road class). Bbox size
  only breaks ties between equal-valued features — and then a deterministic
  row-index hash. Points always compete; lines and polygons compete only in
  cells over their density limit, so raise `--line-thinning-factor` or
  `--polygon-thinning-factor` to let this column decide more of their levels.
  It never admits a line or polygon below its visibility threshold. The column
  must be rank-able (numeric, boolean, or string); rows whose value is null always
  lose the tie.
- `--priority-column-order` (default `desc`) — direction for `--priority-column`: `desc` keeps
  the largest value, `asc` keeps the smallest. Ignored when `--priority-column` is
  unset.
- `--geoparquet-version` (default `2.0`) — GeoParquet version of the output, whatever the
  input's version. `2.0` writes geometry as native Parquet `GEOMETRY` columns
  with geospatial statistics for each row group. Geometry columns in
  a GeoParquet 1.1 GeoArrow encoding (`point`, `linestring`, `polygon` and their Multi
  variants) are converted to WKB, the only encoding 2.0 allows. `1.1` writes plain WKB
  `BYTE_ARRAY` columns, for readers without native geometry support; it leaves GeoArrow
  columns as they are and requires a WKB primary geometry.

The output file:

- preserves every original column and value, including null/empty geometries and duplicate rows;
- declares the GeoParquet version chosen with `--geoparquet-version` and stores geometry
  columns in that version's Parquet type;
- trusts and preserves an existing `covering.bbox`, regardless of column name;
- if no covering exists, appends one with a collision-free name (`bbox`, `bbox_`, ...)
  and Z bounds when coordinates have Z values; its bounds are `FLOAT`, rounded outward
  so that pruning never drops a feature;
- preserves the file-level bbox when supplied and includes Z bounds when it computes one;
- emits one or more row groups per level, written in coarse-to-fine order;
- writes `geo.lod` metadata listing the `row_group_end` and `resolution` of each level,
  plus `geo.lod.overviews` when rendering overviews are generated.

## Library use — reading COGP files

The crate also exposes a `Reader` for reading COGP files from Rust. The
Parquet footer (and the `geo` / `geo.lod` metadata it carries) is parsed
**once** at construction; selectors take `&self` and never consume the
reader, so a single `Reader` can sit in shared server state and fan out
across requests. Geometries stay in their on-disk WKB form in the
returned `RecordBatch`es — downstream users plug in
[`geozero`](https://crates.io/crates/geozero) (or any other WKB consumer)
to convert into GeoJSON / WKT / `geo-types` / FlatGeobuf / etc.

### Local files (sync)

```toml
[dependencies]
cogp = "2.1"
geozero = { version = "0.14", features = ["with-wkb"] }
arrow-array = "56"
```

```rust
use std::fs::File;
use arrow_array::{Array, BinaryArray, LargeBinaryArray};
use cogp::reader::Reader;
use geozero::wkb::Wkb;
use geozero::ToJson;

// The footer is parsed here and cached. Hold this in app state.
let reader = Reader::open("data.cogp.parquet")?;
let primary = reader.primary_column().to_string();

// Pre-filter row groups using bbox stats + a target Resolution/zoom — these
// only read the cached footer, no Parquet IO.
let by_bbox = reader.row_groups_intersecting_bbox([139.0, 35.0, 140.0, 36.0]);
let by_level = reader.row_groups_up_to_level(8);
let rgs: Vec<usize> = by_bbox.into_iter().filter(|i| by_level.contains(i)).collect();

// Per request: prune Row Groups, then lazily read bbox PageIndexes and skip
// non-intersecting Pages. Test each returned feature bbox for an exact filter.
let file = File::open("data.cogp.parquet")?;
let batches = reader.sync_batch_reader_with_bbox(
    file,
    &rgs,
    [139.0, 35.0, 140.0, 36.0],
)?;

for batch in batches {
    let batch = batch?;
    let geom = batch.column_by_name(&primary).unwrap();
    if let Some(arr) = geom.as_any().downcast_ref::<BinaryArray>() {
        for i in 0..arr.len() {
            println!("{}", Wkb(arr.value(i).to_vec()).to_json()?);
        }
    } else if let Some(arr) = geom.as_any().downcast_ref::<LargeBinaryArray>() {
        for i in 0..arr.len() {
            println!("{}", Wkb(arr.value(i).to_vec()).to_json()?);
        }
    }
}
# Ok::<(), anyhow::Error>(())
```

### Remote files (async, S3 / GCS / HTTP)

Enable the `object_store` feature to pull only the row groups the request
actually needs over HTTP range requests:

```toml
[dependencies]
cogp = { version = "2.1", features = ["object_store"] }
object_store = "0.12"
geozero = { version = "0.14", features = ["with-wkb"] }
tokio = { version = "1", features = ["full"] }
futures = "0.3"
```

```rust,no_run
# async fn run() -> anyhow::Result<()> {
use std::sync::Arc;
use cogp::reader::{
    ParquetObjectReader, RangeCoalescingOptions, RangeCoalescingReader, Reader,
};
use futures::StreamExt;
use object_store::{aws::AmazonS3Builder, path::Path as ObjPath, ObjectStore};

let store: Arc<dyn ObjectStore> =
    Arc::new(AmazonS3Builder::from_env().with_bucket_name("my-bucket").build()?);
let path = ObjPath::from("layers/admin.cogp.parquet");
let head = store.head(&path).await?;

// Load and cache the footer for the lifetime of the server.
let mut footer_reader = ParquetObjectReader::new(store.clone(), path.clone())
    .with_file_size(head.size);
let reader = Reader::try_new_async(&mut footer_reader).await?;
let primary = reader.primary_column().to_string();

// Per request: filter row groups (footer-only, no IO), then stream just
// the bytes for those row groups. Both bbox and Resolution/zoom are honored.
let rgs: Vec<usize> = {
    let by_bbox = reader.row_groups_intersecting_bbox([139.0, 35.0, 140.0, 36.0]);
    let by_resolution = reader.row_groups_up_to_resolution(500.0);
    by_bbox.into_iter().filter(|i| by_resolution.contains(i)).collect()
};
let per_request_reader = RangeCoalescingReader::try_new(
    ParquetObjectReader::new(store.clone(), path.clone()).with_file_size(head.size),
    RangeCoalescingOptions::default()
        .with_max_gap_bytes(16 * 1024)
        .with_max_extra_bytes(64 * 1024)
        .with_max_request_bytes(2 * 1024 * 1024),
)?;
let mut stream = reader
    .async_batch_stream_with_bbox(
        per_request_reader,
        &rgs,
        [139.0, 35.0, 140.0, 36.0],
    )
    .await?;

while let Some(batch) = stream.next().await {
    let _batch = batch?;
    // ... feed WKB column to geozero exactly as in the sync example.
    let _ = &primary;
}
# Ok(()) }
```

### Reader API at a glance

Construction (parses and caches the footer):

- `Reader::open(path)` — local file.
- `Reader::try_new(reader)` — any `parquet::file::reader::ChunkReader`.
- `Reader::try_new_async(reader)` — any
  `parquet::arrow::async_reader::AsyncFileReader` (`feature = "async"`).
- `Reader::from_arrow_metadata(meta)` — bring your own cached
  `ArrowReaderMetadata`.

Remote range coalescing (`feature = "async"`):

- `RangeCoalescingReader::new(reader)` — wrap a cloneable `AsyncFileReader`
  using the defaults: a 32 KiB maximum gap, 128 KiB cumulative extra bytes,
  and a 2 MiB maximum merged request.
- `RangeCoalescingReader::try_new(reader, options)` — configure
  `max_gap_bytes`, `max_extra_bytes`, and `max_request_bytes`. All constraints
  must permit a merge; overlapping ranges always merge. This adapter bypasses
  `object_store`'s fixed one-megabyte `get_ranges` coalescing policy.

Selectors (`&self`, no IO — they only consult the cached footer):

- `levels()`, `lod_meta()`, `geo_meta()`, `primary_column()`,
  `num_row_groups()`, `parquet_metadata()`, `arrow_metadata()`.
- `has_overviews()` — whether the file declares overviews in an encoding this
  crate can decode (`quantized_geoarrow`).
- `lod_for_resolution(target_resolution)` — the overview LoD name for the level
  selected by a target resolution, or `None` without overviews.
- `row_groups_in_level(i)` — one level.
- `row_groups_up_to_level(i)` — every level up to and including `i`.
- `row_groups_up_to_resolution(target_resolution)` — the finest prefix whose resolution is `>= target_resolution`,
  clamped to the first level for coarser targets. Values use primary CRS units.
- `row_groups_intersecting_bbox([xmin, ymin, xmax, ymax])` — row groups whose
  covering-bbox envelope intersects the query, via Parquet column statistics.

Per-request reads (hand in a fresh sync / async reader; footer is reused):

- `sync_batch_reader(reader, &row_groups)` — `ParquetRecordBatchReader`.
- `sync_batch_reader_with_bbox(reader, &row_groups, bbox)` — lazily fetches
  bbox PageIndexes and applies a conservative Page-level `RowSelection`.
- `async_batch_stream(reader, &row_groups)` — `ParquetRecordBatchStream`
  (`feature = "async"`).
- `async_batch_stream_with_bbox(reader, &row_groups, bbox)` — asynchronous
  PageIndex pruning (`feature = "async"`).

The bbox methods fall back to complete candidate Row Groups when PageIndexes
are absent. Page pruning is conservative; callers must still perform exact
per-feature bbox intersection checks.

## validate

```
cogp validate <FILE>
```

Checks that the file is a COGP file: GeoParquet with `geo.lod` metadata. A file
without `geo.lod` may be valid GeoParquet, but fails this check.

- `geo` metadata has `version`, `primary_column`, and `columns`, each column
  declaring `encoding` and `geometry_types`, and the primary column is present;
- in GeoParquet 2.x, every geometry column is a Parquet `GEOMETRY` column;
- covering paths, when declared, refer to actual columns (missing statistics produce warnings);
- `geo.lod` metadata is present with a non-empty `levels` array;
- `geo.lod.version`, when present, has a supported major number (a missing
  version produces a warning);
- `row_group_end` values are non-decreasing and end at `num_row_groups - 1`;
- `resolution` values are positive, finite, and strictly decreasing;
- when overviews are declared: the column exists and differs from the primary
  geometry, and every level is assigned to exactly one LoD;
- for `quantized_geoarrow` overviews: per-LoD metadata, the physical schema
  (standard Parquet LISTs, no `geoarrow.*` extension names), non-null coverage
  through each LoD's effective boundary, every overview geometry, and that no
  row is empty at a level finer than one at which it is drawn. Leading levels
  that draw nothing are reported as a warning.

Overviews in other encodings are reported as not validated without failing the
file. Exits non-zero on failure.

## Benchmarks

`cogp-rs/tools/bench_cogp.py` compares two `cogp` binaries on the same input
GeoParquet file. It measures conversion time, output size, row-group bbox
area/aspect ratio, bbox-query hit row groups, compressed bytes selected, and
row-group index continuity.

Install the Python analysis dependency:

```
python3 -m pip install -r cogp-rs/tools/requirements-bench.txt
```

Example comparing a `main` worktree binary with the current branch:

```
cogp-rs/tools/bench_cogp.py \
  --input building.parquet \
  --baseline-bin /tmp/cogp-rs-main-bench/target/release/cogp \
  --candidate-bin target/release/cogp \
  --baseline-label main \
  --candidate-label current \
  --json-out /tmp/cogp-bench/building.json \
  --markdown-out /tmp/cogp-bench/building.md
```

Use `--reuse-outputs` with `--baseline-output` / `--candidate-output` to
reanalyze existing converted files without rerunning `convert`.
