//! Decode only overview columns for structural and topology validation.
use crate::geometry_validation::{multipolygon_valid, polygon_valid};
use crate::meta::{GeometryFamily, QuantizationMeta};
use anyhow::{ensure, Context, Result};
use arrow::array::{Array, ArrayRef, Int32Array, ListArray, StructArray};
use geo::{Coord, LineString, Polygon};

fn structure(array: &dyn Array) -> Result<&StructArray> {
    array
        .as_any()
        .downcast_ref()
        .context("expected overview struct")
}
fn child<'a>(array: &'a StructArray, name: &str) -> Result<&'a dyn Array> {
    Ok(array
        .column_by_name(name)
        .with_context(|| format!("missing overview {name}"))?
        .as_ref())
}
fn list(array: &dyn Array, row: usize) -> Result<ArrayRef> {
    ensure!(!array.is_null(row), "null overview part");
    Ok(array
        .as_any()
        .downcast_ref::<ListArray>()
        .context("expected overview list")?
        .value(row))
}
fn integers(array: &dyn Array) -> Result<&Int32Array> {
    ensure!(array.null_count() == 0, "null overview integer");
    array
        .as_any()
        .downcast_ref()
        .context("expected int32 overview values")
}
fn points(array: &dyn Array, transform: &QuantizationMeta) -> Result<Vec<Coord<f64>>> {
    ensure!(array.null_count() == 0, "null overview coordinate");
    let coords = structure(array)?;
    let xs = integers(child(coords, "x")?)?;
    let ys = integers(child(coords, "y")?)?;
    (0..coords.len())
        .map(|i| {
            let x = transform.offset[0] + transform.scale[0] * f64::from(xs.value(i));
            let y = transform.offset[1] + transform.scale[1] * f64::from(ys.value(i));
            ensure!(
                x.is_finite() && y.is_finite(),
                "non-finite decoded overview coordinate"
            );
            Ok(Coord { x, y })
        })
        .collect()
}
pub(crate) fn validate_value(
    array: &dyn Array,
    row: usize,
    kind: i8,
    transform: &QuantizationMeta,
    family: GeometryFamily,
) -> Result<()> {
    ensure!(
        matches!(kind, 2 | 3 | 5 | 6),
        "unsupported overview geometry_type {kind}"
    );
    ensure!(
        (matches!(kind, 2 | 5) && family == GeometryFamily::Line)
            || (matches!(kind, 3 | 6) && family == GeometryFamily::Polygon),
        "overview geometry_type must match primary geometry family"
    );
    let mut coordinates = Vec::new();
    let mut part_ends = Vec::new();
    let mut polygon_ends = Vec::new();
    let value = list(array, row)?;
    if value.is_empty() {
        // Covers a null or empty primary geometry; only the outermost list may be empty.
        return Ok(());
    }
    match kind {
        2 => coordinates = points(value.as_ref(), transform)?,
        3 | 5 => {
            for i in 0..value.len() {
                coordinates.extend(points(list(value.as_ref(), i)?.as_ref(), transform)?);
                part_ends.push(coordinates.len());
            }
        }
        6 => {
            for i in 0..value.len() {
                let polygon = list(value.as_ref(), i)?;
                ensure!(!polygon.is_empty(), "empty overview polygon");
                for j in 0..polygon.len() {
                    coordinates.extend(points(list(polygon.as_ref(), j)?.as_ref(), transform)?);
                    part_ends.push(coordinates.len());
                }
                polygon_ends.push(part_ends.len());
            }
        }
        _ => unreachable!(),
    }
    validate_parts(kind, coordinates, part_ends, polygon_ends)
}

/// One row of a `progressive_geoarrow` chain in integer cells: polygons, their
/// rings, and the vertices of each ring. Lines are the parts of one member.
pub(crate) type ProgressiveRow = Vec<Vec<Vec<[i64; 2]>>>;

/// Refine `geometry`, the row as its base LoD decodes it, with the row's value
/// in the next LoD of the chain. Returns whether the value changed anything.
pub(crate) fn refine_progressive(
    geometry: &mut ProgressiveRow,
    array: &dyn Array,
    row: usize,
    polygon: bool,
) -> Result<bool> {
    let value = list(array, row)?;
    if value.is_empty() {
        return Ok(false);
    }
    let members: Vec<ArrayRef> = if polygon {
        (0..value.len())
            .map(|index| list(value.as_ref(), index))
            .collect::<Result<_>>()?
    } else {
        vec![value]
    };
    ensure!(
        members.len() >= geometry.len(),
        "progressive overview drops a polygon"
    );
    geometry.resize(members.len(), Vec::new());
    let mut previous = [0i64; 2];
    for (parts, member) in geometry.iter_mut().zip(&members) {
        ensure!(
            member.len() >= parts.len().max(1),
            "progressive overview drops a part"
        );
        parts.resize(member.len(), Vec::new());
        for (index, part) in parts.iter_mut().enumerate() {
            let added = list(member.as_ref(), index)?;
            ensure!(added.null_count() == 0, "null overview vertex");
            let added = added
                .as_any()
                .downcast_ref::<arrow::array::FixedSizeBinaryArray>()
                .filter(|added| added.value_length() == 12)
                .context("progressive overview vertices must be 12-byte values")?;
            let field = |vertex: usize, field: usize| {
                let bytes = &added.value(vertex)[field * 4..field * 4 + 4];
                i32::from_le_bytes(bytes.try_into().unwrap())
            };
            let existing = std::mem::take(part);
            ensure!(
                !existing.is_empty() || !added.is_empty(),
                "empty progressive overview part"
            );
            let mut kept = existing.iter();
            for vertex in 0..added.len() {
                let gap = usize::try_from(field(vertex, 0))
                    .ok()
                    .filter(|gap| *gap <= kept.len())
                    .context("progressive overview gap exceeds the existing vertices")?;
                for point in kept.by_ref().take(gap) {
                    previous = *point;
                    part.push(*point);
                }
                let unzigzag = |z: i32| i64::from(((z as u32) >> 1) as i32 ^ -(z & 1));
                previous = [
                    previous[0] + unzigzag(field(vertex, 1)),
                    previous[1] + unzigzag(field(vertex, 2)),
                ];
                ensure!(
                    previous.iter().all(|cell| i32::try_from(*cell).is_ok()),
                    "progressive overview coordinate exceeds the signed 32-bit range"
                );
                part.push(previous);
            }
            for point in kept {
                previous = *point;
                part.push(*point);
            }
        }
    }
    Ok(true)
}

/// Validate a decoded `progressive_geoarrow` row. A row that no LoD of the
/// chain has given a part yet renders nothing and is valid.
pub(crate) fn validate_progressive(
    geometry: &ProgressiveRow,
    polygon: bool,
    transform: &QuantizationMeta,
) -> Result<()> {
    if geometry.is_empty() {
        return Ok(());
    }
    let mut coordinates = Vec::new();
    let mut part_ends = Vec::new();
    let mut polygon_ends = Vec::new();
    for member in geometry {
        for part in member {
            // Rings are stored open; lines as they are.
            for point in part.iter().chain(part.first().filter(|_| polygon)) {
                let x = transform.offset[0] + transform.scale[0] * point[0] as f64;
                let y = transform.offset[1] + transform.scale[1] * point[1] as f64;
                ensure!(
                    x.is_finite() && y.is_finite(),
                    "non-finite decoded overview coordinate"
                );
                coordinates.push(Coord { x, y });
            }
            part_ends.push(coordinates.len());
        }
        if polygon {
            polygon_ends.push(part_ends.len());
        }
    }
    validate_parts(
        if polygon { 6 } else { 5 },
        coordinates,
        part_ends,
        polygon_ends,
    )
}

/// The structural rules shared by every encoding, on a decoded geometry.
fn validate_parts(
    kind: i8,
    coordinates: Vec<Coord<f64>>,
    mut part_ends: Vec<usize>,
    mut polygon_ends: Vec<usize>,
) -> Result<()> {
    ensure!(!coordinates.is_empty(), "empty overview geometry");
    if kind == 2 {
        ensure!(
            part_ends.is_empty() && polygon_ends.is_empty(),
            "unexpected LineString part ends"
        );
        part_ends.push(coordinates.len());
    } else {
        ensure!(
            !part_ends.is_empty() && part_ends.last() == Some(&coordinates.len()),
            "missing overview parts"
        );
    }
    if kind != 6 {
        ensure!(polygon_ends.is_empty(), "unexpected polygon ends");
    }
    let mut parts = Vec::new();
    let mut start = 0;
    for end in part_ends {
        let part = &coordinates[start..end];
        ensure!(
            part.len() >= 2 && part.windows(2).any(|p| p[0] != p[1]),
            "degenerate overview part"
        );
        if matches!(kind, 3 | 6) {
            ensure!(
                part.len() >= 4 && part.first() == part.last(),
                "overview ring must be closed with at least four coordinates"
            );
        }
        parts.push(LineString(part.to_vec()));
        start = end;
    }
    if kind == 3 {
        polygon_ends.push(parts.len());
    }
    if matches!(kind, 3 | 6) {
        ensure!(
            !polygon_ends.is_empty() && polygon_ends.last() == Some(&parts.len()),
            "missing overview polygons"
        );
        let mut polygons = Vec::new();
        let mut start = 0;
        for end in polygon_ends {
            ensure!(end > start, "empty overview polygon");
            polygons.push(Polygon::new(
                parts[start].clone(),
                parts[start + 1..end].to_vec(),
            ));
            start = end;
        }
        ensure!(
            if kind == 3 {
                polygon_valid(&polygons[0])
            } else {
                multipolygon_valid(&polygons)
            },
            "invalid overview polygon topology"
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use arrow::datatypes::{DataType, Field, Fields};
    use arrow_buffer::OffsetBuffer;
    use std::sync::Arc;

    fn list(values: ArrayRef, offsets: Vec<i32>) -> ArrayRef {
        let field = Arc::new(Field::new("element", values.data_type().clone(), false));
        Arc::new(ListArray::new(
            field,
            OffsetBuffer::new(offsets.into()),
            values,
            None,
        ))
    }

    #[test]
    fn only_the_outermost_list_may_be_empty() {
        let coordinates: ArrayRef = Arc::new(StructArray::new(
            Fields::from(vec![
                Field::new("x", DataType::Int32, false),
                Field::new("y", DataType::Int32, false),
            ]),
            vec![
                Arc::new(Int32Array::from(Vec::<i32>::new())),
                Arc::new(Int32Array::from(Vec::<i32>::new())),
            ],
            None,
        ));
        // Row 0 has no polygons; row 1 has one polygon without rings.
        let rings = list(coordinates, vec![0]);
        let polygons = list(rings, vec![0, 0]);
        let rows = list(polygons, vec![0, 0, 1]);
        let transform = QuantizationMeta {
            geometry_type: "MultiPolygon".into(),
            scale: [1.0, 1.0],
            offset: [0.0, 0.0],
        };
        validate_value(rows.as_ref(), 0, 6, &transform, GeometryFamily::Polygon).unwrap();
        assert!(validate_value(rows.as_ref(), 1, 6, &transform, GeometryFamily::Polygon).is_err());
    }
}
