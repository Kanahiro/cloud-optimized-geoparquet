use anyhow::Context;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

pub const GEO_METADATA_KEY: &str = "geo";
pub const GEOPARQUET_VERSION: &str = "1.1.0";
/// Default overview column name used by the converter; readers use `overviews.column`.
pub const OVERVIEWS_COLUMN: &str = "overviews";
pub const GEOARROW_ENCODING: &str = "quantized_geoarrow";
pub const PROGRESSIVE_ENCODING: &str = "progressive_geoarrow";
/// Version of the LoD extension this crate writes, recorded in `geo.lod.version`.
pub const LOD_VERSION: &str = "3.0.0";

/// The layout and rendering code interpret every geometry edge in XY.
pub(crate) fn ensure_planar_geometry(
    schema: &parquet::schema::types::SchemaDescriptor,
    geo: &serde_json::Value,
) -> anyhow::Result<()> {
    use parquet::basic::LogicalType;

    for column in schema.columns() {
        anyhow::ensure!(
            !matches!(column.logical_type_ref(), Some(LogicalType::Geography(_))),
            "Parquet GEOGRAPHY is unsupported (column `{}`)",
            column.path().string()
        );
    }
    if let Some(columns) = geo["columns"].as_object() {
        for (name, column) in columns {
            if let Some(edges) = column.get("edges") {
                anyhow::ensure!(
                    edges == "planar",
                    "non-planar edges {edges} are unsupported (column `{name}`)"
                );
            }
        }
    }
    Ok(())
}

/// The `geo.lod` object: feature-selection levels plus optional overviews.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LodMeta {
    /// Absent in files written before 3.0.0, the first version with the field.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    pub levels: Vec<Level>,
    #[serde(
        default,
        deserialize_with = "present_overviews",
        skip_serializing_if = "Option::is_none"
    )]
    pub overviews: Option<OverviewsMeta>,
}

impl LodMeta {
    /// Validate the layout and optional rendering contract before interpreting row ranges.
    /// Physical schema and per-row values are checked separately by the validator.
    pub fn validate(&self, num_row_groups: usize) -> anyhow::Result<()> {
        use anyhow::ensure;
        if let Some(version) = &self.version {
            // A later major version may change what the levels mean.
            let supported = LOD_VERSION.split('.').next();
            let parts: Vec<_> = version.split('.').collect();
            ensure!(
                parts.len() == 3 && parts.iter().all(|part| part.parse::<u32>().is_ok()),
                "geo.lod.version `{version}` is not MAJOR.MINOR.PATCH"
            );
            ensure!(
                parts.first().copied() == supported,
                "geo.lod.version `{version}` is unsupported (this reader implements {LOD_VERSION})"
            );
        }
        ensure!(!self.levels.is_empty(), "geo.lod.levels must be non-empty");
        ensure!(num_row_groups > 0, "file has zero row groups");
        let mut previous_end = -1;
        let mut previous_resolution = f64::INFINITY;
        for (index, level) in self.levels.iter().enumerate() {
            ensure!(
                level.row_group_end >= 0 && (level.row_group_end as u64) < num_row_groups as u64,
                "geo.lod.levels[{index}].row_group_end out of range"
            );
            ensure!(
                level.row_group_end >= previous_end,
                "geo.lod.levels[{index}].row_group_end must be non-decreasing"
            );
            ensure!(
                level.resolution.is_finite()
                    && level.resolution > 0.0
                    && level.resolution < previous_resolution,
                "geo.lod.levels[{index}].resolution must be positive, finite and strictly decreasing"
            );
            previous_end = level.row_group_end;
            previous_resolution = level.resolution;
        }
        ensure!(
            previous_end as u64 == num_row_groups as u64 - 1,
            "final geo.lod row_group_end must equal num_row_groups-1"
        );
        if let Some(overviews) = &self.overviews {
            ensure!(
                !overviews.encoding.is_empty(),
                "geo.lod.overviews.encoding must be non-empty"
            );
            ensure!(
                !overviews.column.is_empty(),
                "geo.lod.overviews.column must be non-empty"
            );
            ensure!(
                !overviews.lods.is_empty(),
                "geo.lod.overviews.lods must be non-empty"
            );
            let mut assigned = vec![false; self.levels.len()];
            for (lod, metadata) in &overviews.lods {
                ensure!(!lod.is_empty(), "invalid overview LoD name `{lod}`");
                if overviews.is_supported() || overviews.is_progressive() {
                    let quantization = metadata
                        .quantization()
                        .map_err(|error| anyhow::anyhow!("overview `{lod}`: {error}"))?;
                    ensure!(
                        quantization.list_depth().is_some(),
                        "overview `{lod}` has invalid geometry_type"
                    );
                    ensure!(
                        quantization.scale.iter().all(|v| v.is_finite() && *v > 0.0),
                        "overview `{lod}` scale must be positive and finite"
                    );
                    ensure!(
                        quantization.offset.iter().all(|v| v.is_finite()),
                        "overview `{lod}` offset must be finite"
                    );
                    if overviews.is_progressive() {
                        ensure!(
                            quantization.geometry_type.starts_with("Multi"),
                            "overview `{lod}` geometry_type must be a Multi type"
                        );
                        // A chain shares one grid, and ends: no LoD refines itself.
                        let mut base = metadata;
                        for _ in 0..overviews.lods.len() {
                            let Some(name) = base.properties.get("base") else {
                                break;
                            };
                            base = name
                                .as_str()
                                .and_then(|name| overviews.lods.get(name))
                                .with_context(|| {
                                    format!("overview `{lod}` base {name} is not a LoD")
                                })?;
                            let grid = base.quantization().ok();
                            ensure!(
                                grid.is_some_and(|grid| grid.geometry_type
                                    == quantization.geometry_type
                                    && grid.scale == quantization.scale
                                    && grid.offset == quantization.offset),
                                "overview `{lod}` must share its base's geometry_type, scale and offset"
                            );
                        }
                        ensure!(
                            !base.properties.contains_key("base"),
                            "overview `{lod}` base chain does not end"
                        );
                    }
                }
                ensure!(
                    !metadata.level_indices.is_empty(),
                    "overview `{lod}` level_indices must be non-empty"
                );
                for &index in &metadata.level_indices {
                    ensure!(
                        index < assigned.len(),
                        "overview `{lod}` level_indices index {index} out of range"
                    );
                    ensure!(!assigned[index], "level {index} is assigned more than once");
                    assigned[index] = true;
                }
            }
            ensure!(
                assigned.iter().all(|value| *value),
                "every level must be assigned to an overview"
            );
        }
        Ok(())
    }

    /// Resolve rendering independently of the feature-selection level structure.
    pub fn lod_for_level(&self, index: usize) -> Option<&str> {
        self.overviews
            .as_ref()?
            .lods
            .iter()
            .find(|(_, metadata)| metadata.level_indices.contains(&index))
            .map(|(name, _)| name.as_str())
    }

    /// The shared LoD is present through the largest prefix that selects it.
    pub fn lod_row_group_end(&self, lod: &str) -> Option<i64> {
        self.overviews
            .as_ref()?
            .lods
            .get(lod)?
            .level_indices
            .iter()
            .filter_map(|&index| self.levels.get(index))
            .map(|level| level.row_group_end)
            .max()
    }
}

/// `overviews` may be omitted, but an explicit `null` is invalid metadata.
fn present_overviews<'de, D>(deserializer: D) -> Result<Option<OverviewsMeta>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    OverviewsMeta::deserialize(deserializer).map(Some)
}

/// JSON does not distinguish `2` from `2.0`; accept any integral safe integer.
fn integer<'de, D, T>(deserializer: D) -> Result<T, D::Error>
where
    D: serde::Deserializer<'de>,
    T: TryFrom<i64>,
{
    let number = serde_json::Number::deserialize(deserializer)?;
    let value = number
        .as_i64()
        .or_else(|| {
            number
                .as_f64()
                .filter(|v| v.fract() == 0.0 && v.abs() <= 9_007_199_254_740_991.0)
                .map(|v| v as i64)
        })
        .ok_or_else(|| serde::de::Error::custom(format!("expected an integer, got {number}")))?;
    T::try_from(value)
        .map_err(|_| serde::de::Error::custom(format!("integer {value} out of range")))
}

fn integers<'de, D>(deserializer: D) -> Result<Vec<usize>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    #[derive(Deserialize)]
    struct Index(#[serde(deserialize_with = "integer")] usize);
    Ok(Vec::<Index>::deserialize(deserializer)?
        .into_iter()
        .map(|Index(value)| value)
        .collect())
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Level {
    #[serde(deserialize_with = "integer")]
    pub row_group_end: i64,
    pub resolution: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OverviewsMeta {
    pub column: String,
    pub encoding: String,
    pub lods: BTreeMap<String, OverviewLod>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OverviewLod {
    #[serde(deserialize_with = "integers")]
    pub level_indices: Vec<usize>,
    // Only the encoding owns these fields. Unknown encodings remain opaque.
    #[serde(flatten)]
    pub properties: BTreeMap<String, serde_json::Value>,
}

impl OverviewLod {
    /// The LoD a `progressive_geoarrow` LoD refines.
    pub fn base(&self) -> Option<&str> {
        self.properties.get("base")?.as_str()
    }

    pub fn quantization(&self) -> anyhow::Result<QuantizationMeta> {
        Ok(serde_json::from_value(serde_json::to_value(
            &self.properties,
        )?)?)
    }
}

impl OverviewsMeta {
    /// Whether this implementation can decode the declared encoding.
    pub fn is_supported(&self) -> bool {
        self.encoding == GEOARROW_ENCODING
    }

    /// Whether the overviews are `progressive_geoarrow`, which the validator
    /// checks but [`crate::reader`] does not decode yet.
    pub fn is_progressive(&self) -> bool {
        self.encoding == PROGRESSIVE_ENCODING
    }

    /// The LoDs in an order that puts every `progressive_geoarrow` base
    /// before the LoDs refining it. Assumes validated metadata.
    pub fn chain_order(&self) -> Vec<&str> {
        let depth = |lod: &str| {
            let mut lod = &self.lods[lod];
            let mut depth = 0;
            while let Some(base) = lod.base().and_then(|base| self.lods.get(base)) {
                (lod, depth) = (base, depth + 1);
            }
            depth
        };
        let mut order: Vec<&str> = self.lods.keys().map(String::as_str).collect();
        order.sort_by_key(|lod| depth(lod));
        order
    }
}

/// Per-LoD fields defined by `quantized_geoarrow`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct QuantizationMeta {
    pub geometry_type: String,
    pub scale: [f64; 2],
    pub offset: [f64; 2],
}

impl QuantizationMeta {
    pub fn list_depth(&self) -> Option<usize> {
        match self.geometry_type.as_str() {
            "LineString" => Some(1),
            "MultiLineString" | "Polygon" => Some(2),
            "MultiPolygon" => Some(3),
            _ => None,
        }
    }
}

/// GeoParquet file metadata. Only `primary_column` and `columns` are required
/// to read a file; the validator checks the remaining GeoParquet fields.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GeoMeta {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lod: Option<LodMeta>,
    #[serde(default)]
    pub version: String,
    pub primary_column: String,
    pub columns: BTreeMap<String, GeoColumn>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GeoColumn {
    #[serde(default)]
    pub encoding: String,
    #[serde(default)]
    pub geometry_types: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub covering: Option<Covering>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bbox: Option<Vec<f64>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub crs: Option<serde_json::Value>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GeometryFamily {
    Point,
    Line,
    Polygon,
}

/// Rendering overviews use one topological geometry family. Singular and Multi
/// variants belong to the same family; dimensional suffixes such as `Z` and
/// `ZM` do not change it.
pub fn geometry_family(geometry_types: &[String]) -> Option<GeometryFamily> {
    fn one(geometry_type: &str) -> Option<GeometryFamily> {
        match geometry_type.split_ascii_whitespace().next()? {
            "Point" | "MultiPoint" => Some(GeometryFamily::Point),
            "LineString" | "MultiLineString" => Some(GeometryFamily::Line),
            "Polygon" | "MultiPolygon" => Some(GeometryFamily::Polygon),
            _ => None,
        }
    }

    let family = one(geometry_types.first()?)?;
    geometry_types
        .iter()
        .all(|geometry_type| one(geometry_type) == Some(family))
        .then_some(family)
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Covering {
    pub bbox: BboxCovering,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BboxCovering {
    pub xmin: Vec<String>,
    pub ymin: Vec<String>,
    pub xmax: Vec<String>,
    pub ymax: Vec<String>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn unknown_encoding_preserves_opaque_metadata_and_validates_assignments() {
        let value = json!({"levels":[{"row_group_end":0,"resolution":1.0}],
        "overviews":{"column":"future","encoding":"future_v3","lods":{
            "all":{"level_indices":[0],"scale":{"future":"format"},"geometry_type":42}
        }}});
        let metadata: LodMeta = serde_json::from_value(value.clone()).unwrap();
        metadata.validate(1).unwrap();
        assert_eq!(serde_json::to_value(&metadata).unwrap(), value);
        let mut broken = metadata;
        broken
            .overviews
            .as_mut()
            .unwrap()
            .lods
            .get_mut("all")
            .unwrap()
            .level_indices = vec![1];
        assert!(broken.validate(1).is_err());
    }

    #[test]
    fn progressive_bases_form_chains_on_one_grid() {
        let metadata = |edit: fn(&mut serde_json::Value)| {
            let lod = |level: usize| {
                json!({"level_indices":[level],
                "geometry_type":"MultiPolygon","scale":[0.5,0.5],"offset":[0.0,0.0]})
            };
            let mut lods = json!({"l0": lod(0), "l1": lod(1), "l2": lod(2)});
            lods["l1"]["base"] = json!("l0");
            lods["l2"]["base"] = json!("l1");
            edit(&mut lods);
            let levels: Vec<_> = [4.0, 2.0, 1.0]
                .map(|resolution| json!({"row_group_end":0,"resolution":resolution}))
                .into();
            serde_json::from_value::<LodMeta>(json!({"levels":levels,"overviews":{
                "column":"overviews","encoding":"progressive_geoarrow","lods":lods}}))
            .unwrap()
        };
        let valid = metadata(|_| ());
        valid.validate(1).unwrap();
        let overviews = valid.overviews.unwrap();
        assert!(overviews.is_progressive() && !overviews.is_supported());
        assert_eq!(overviews.chain_order(), ["l0", "l1", "l2"]);
        for broken in [
            metadata(|lods| lods["l0"]["base"] = json!("l2")),
            metadata(|lods| lods["l1"]["base"] = json!("l1")),
            metadata(|lods| lods["l1"]["base"] = json!("missing")),
            metadata(|lods| lods["l1"]["base"] = json!(0)),
            metadata(|lods| lods["l2"]["scale"] = json!([1.0, 1.0])),
            metadata(|lods| lods["l0"]["geometry_type"] = json!("Polygon")),
        ] {
            assert!(broken.validate(1).is_err());
        }
    }

    #[test]
    fn integral_json_numbers_are_integers_but_null_overviews_are_invalid() {
        let value = json!({"levels":[{"row_group_end":0.0,"resolution":1.0}],
        "overviews":{"column":"future","encoding":"future_v3","lods":{"all":{"level_indices":[0.0]}}}});
        let metadata: LodMeta = serde_json::from_value(value).unwrap();
        metadata.validate(1).unwrap();
        assert!(serde_json::from_value::<LodMeta>(
            json!({"levels":[{"row_group_end":0.5,"resolution":1.0}]})
        )
        .is_err());
        assert!(serde_json::from_value::<LodMeta>(
            json!({"levels":[{"row_group_end":0,"resolution":1.0}],"overviews":null})
        )
        .is_err());
    }

    #[test]
    fn geometry_family_accepts_singular_and_multi_but_rejects_mixed_dimensions() {
        assert_eq!(
            geometry_family(&["LineString".into(), "MultiLineString Z".into()]),
            Some(GeometryFamily::Line)
        );
        assert_eq!(
            geometry_family(&["LineString".into(), "Polygon".into()]),
            None
        );
        assert_eq!(geometry_family(&[]), None);
    }

    #[test]
    fn levels_are_independent_of_optional_overviews() {
        let metadata = LodMeta {
            version: None,
            levels: vec![Level {
                row_group_end: 0,
                resolution: 1000.0,
            }],
            overviews: None,
        };
        metadata.validate(1).unwrap();

        let serialized = serde_json::to_value(&metadata).unwrap();
        assert_eq!(
            serialized,
            json!({"levels": [{"row_group_end": 0, "resolution": 1000.0}]})
        );
    }

    #[test]
    fn version_gates_on_the_major_number() {
        let with = |version: Option<&str>| LodMeta {
            version: version.map(str::to_string),
            levels: vec![Level {
                row_group_end: 0,
                resolution: 1.0,
            }],
            overviews: None,
        };
        // Absent in files that predate the field; later minors only add fields.
        for version in [None, Some(LOD_VERSION), Some("3.0.1"), Some("3.99.0")] {
            with(version).validate(1).unwrap();
        }
        for version in ["4.0.0", "2.0.0", "3.1", "3.x.0", ""] {
            assert!(with(Some(version)).validate(1).is_err(), "{version}");
        }
        assert_eq!(
            serde_json::to_value(with(Some(LOD_VERSION))).unwrap()["version"],
            LOD_VERSION
        );
    }

    #[test]
    fn overview_assignments_are_complete_unique_and_in_range() {
        let fixture: serde_json::Value =
            serde_json::from_str(include_str!("../tests/fixtures/metadata-overviews.json"))
                .unwrap();
        for indices in [json!([]), json!([4]), json!([0, 0]), json!([1])] {
            let mut value = fixture.clone();
            value["overviews"]["lods"]["l0"]["level_indices"] = indices;
            let metadata: LodMeta = serde_json::from_value(value).unwrap();
            assert!(metadata.validate(4).is_err());
        }
        for indices in [
            json!(null),
            json!(-1),
            json!([-1]),
            json!([0.5]),
            json!("0"),
        ] {
            let mut value = fixture.clone();
            value["overviews"]["lods"]["l0"]["level_indices"] = indices;
            assert!(serde_json::from_value::<LodMeta>(value).is_err());
        }
        let mut missing = fixture.clone();
        missing["overviews"]["lods"]
            .as_object_mut()
            .unwrap()
            .remove("l0");
        assert!(serde_json::from_value::<LodMeta>(missing)
            .unwrap()
            .validate(4)
            .is_err());
        let mut old = fixture;
        old["overviews"]["lods"]["l0"]
            .as_object_mut()
            .unwrap()
            .remove("level_indices");
        assert!(serde_json::from_value::<LodMeta>(old).is_err());
    }

    #[test]
    fn shared_overviews_use_explicit_indices_and_maximum_coverage() {
        let mut metadata: LodMeta =
            serde_json::from_str(include_str!("../tests/fixtures/metadata-overviews.json"))
                .unwrap();
        metadata
            .overviews
            .as_mut()
            .unwrap()
            .lods
            .get_mut("l1")
            .unwrap()
            .level_indices = vec![2, 1];
        metadata.validate(4).unwrap();
        assert_eq!(metadata.lod_for_level(1), Some("l1"));
        assert_eq!(metadata.lod_for_level(2), Some("l1"));
        assert_eq!(metadata.lod_row_group_end("l1"), Some(3));
        assert_eq!(metadata.lod_for_level(4), None);
        assert_eq!(metadata.lod_row_group_end("missing"), None);
        // Shared levels need not be adjacent, nor their indices sorted.
        let lods = &mut metadata.overviews.as_mut().unwrap().lods;
        lods.get_mut("l0").unwrap().level_indices = vec![2, 0];
        lods.get_mut("l1").unwrap().level_indices = vec![1];
        metadata.validate(4).unwrap();
        assert_eq!(metadata.lod_row_group_end("l0"), Some(3));
        let with_overviews = serde_json::to_value(&metadata).unwrap();
        metadata.overviews = None;
        metadata.validate(4).unwrap();
        assert_eq!(
            with_overviews["levels"],
            serde_json::to_value(&metadata).unwrap()["levels"]
        );
        assert_eq!(metadata.lod_for_level(0), None);
    }

    #[test]
    fn geo_meta_minimum_required_fields() {
        // Mimics the minimum a real GeoParquet writer would emit.
        let v = json!({
            "version": "1.1.0",
            "primary_column": "geometry",
            "columns": {
                "geometry": {
                    "encoding": "WKB",
                    "geometry_types": ["Polygon"],
                    "covering": {
                        "bbox": {
                            "xmin": ["bbox", "xmin"],
                            "ymin": ["bbox", "ymin"],
                            "xmax": ["bbox", "xmax"],
                            "ymax": ["bbox", "ymax"],
                        }
                    }
                }
            }
        });
        let parsed: GeoMeta = serde_json::from_value(v).unwrap();
        assert_eq!(parsed.primary_column, "geometry");
        let col = parsed.columns.get("geometry").unwrap();
        assert_eq!(col.encoding, "WKB");
        assert!(col.covering.is_some());
        assert!(col.bbox.is_none());
        assert!(col.crs.is_none());
    }

    #[test]
    fn geo_meta_optional_fields_skipped_on_serialize() {
        let col = GeoColumn {
            encoding: "WKB".into(),
            geometry_types: vec!["Polygon".into()],
            covering: None,
            bbox: None,
            crs: None,
        };
        let s = serde_json::to_string(&col).unwrap();
        // None values must be omitted, not serialized as null.
        assert!(!s.contains("covering"));
        assert!(!s.contains("bbox"));
        assert!(!s.contains("crs"));
    }
}
