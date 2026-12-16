//! Re-encode the GeoArrow geometry encodings of GeoParquet 1.1 as ISO WKB,
//! the only encoding GeoParquet 2.0 allows.

use anyhow::{ensure, Result};
use arrow::array::{Array, AsArray, BinaryArray, BinaryBuilder, Float64Array};
use arrow::datatypes::{DataType, Float64Type};
use std::ops::Range;

/// ISO WKB type code of a GeoParquet 1.1 GeoArrow `encoding` stored as `data_type`:
/// nested lists of a struct of `x`, `y` and optional `z`, `m` doubles. `None` when
/// the encoding is unknown or the column does not have that layout.
pub fn wkb_type(encoding: &str, data_type: &DataType) -> Option<u32> {
    let (code, depth) = match encoding {
        "point" => (1, 0),
        "linestring" => (2, 1),
        "polygon" => (3, 2),
        "multipoint" => (4, 1),
        "multilinestring" => (5, 2),
        "multipolygon" => (6, 3),
        _ => return None,
    };
    let mut coordinates = data_type;
    for _ in 0..depth {
        let DataType::List(item) = coordinates else {
            return None;
        };
        coordinates = item.data_type();
    }
    let DataType::Struct(fields) = coordinates else {
        return None;
    };
    if fields.iter().any(|f| f.data_type() != &DataType::Float64) {
        return None;
    }
    let names: Vec<&str> = fields.iter().map(|f| f.name().as_str()).collect();
    let dimensions = match names.as_slice() {
        ["x", "y"] => 0,
        ["x", "y", "z"] => 1000,
        ["x", "y", "m"] => 2000,
        ["x", "y", "z", "m"] => 3000,
        _ => return None,
    };
    Some(code + dimensions)
}

/// Encode every row of a GeoArrow array whose layout gave `code` in [`wkb_type`].
pub fn to_wkb(array: &dyn Array, code: u32) -> Result<BinaryArray> {
    let mut builder = BinaryBuilder::new();
    let mut wkb = Vec::new();
    let mut total = 0;
    for index in 0..array.len() {
        if array.is_null(index) {
            builder.append_null();
            continue;
        }
        wkb.clear();
        push_wkb(&mut wkb, array, index, code)?;
        total += wkb.len();
        ensure!(
            total <= i32::MAX as usize,
            "more than 2 GiB of WKB in one batch"
        );
        builder.append_value(&wkb);
    }
    Ok(builder.finish())
}

fn push_wkb(out: &mut Vec<u8>, array: &dyn Array, index: usize, code: u32) -> Result<()> {
    ensure!(!array.is_null(index), "GeoArrow geometry part is null");
    out.push(1); // little-endian
    out.extend_from_slice(&code.to_le_bytes());
    match code % 1000 {
        1 => push_coordinates(out, array, index..index + 1)?,
        2 => {
            let (coordinates, range) = children(out, array, index)?;
            push_coordinates(out, coordinates, range)?;
        }
        3 => {
            let (rings, range) = children(out, array, index)?;
            for ring in range {
                let (coordinates, range) = children(out, rings, ring)?;
                push_coordinates(out, coordinates, range)?;
            }
        }
        // A Multi geometry holds complete geometries of its singular type.
        _ => {
            let (parts, range) = children(out, array, index)?;
            for part in range {
                push_wkb(out, parts, part, code - 3)?;
            }
        }
    }
    Ok(())
}

/// The child values of one list row, after writing how many there are.
fn children<'a>(
    out: &mut Vec<u8>,
    array: &'a dyn Array,
    index: usize,
) -> Result<(&'a dyn Array, Range<usize>)> {
    ensure!(!array.is_null(index), "GeoArrow child list is null");
    let list = array.as_list::<i32>();
    let offsets = list.value_offsets();
    let range = offsets[index] as usize..offsets[index + 1] as usize;
    out.extend_from_slice(&(range.len() as u32).to_le_bytes());
    Ok((list.values().as_ref(), range))
}

fn push_coordinates(out: &mut Vec<u8>, array: &dyn Array, range: Range<usize>) -> Result<()> {
    let coords = array.as_struct();
    let ordinates: Vec<&Float64Array> = coords
        .columns()
        .iter()
        .map(|column| column.as_primitive::<Float64Type>())
        .collect();
    for index in range {
        ensure!(!coords.is_null(index), "GeoArrow coordinate struct is null");
        for ordinate in &ordinates {
            ensure!(!ordinate.is_null(index), "GeoArrow ordinate is null");
            out.extend_from_slice(&ordinate.value(index).to_le_bytes());
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use arrow::array::{ArrayRef, ListArray, StructArray};
    use arrow::buffer::{NullBuffer, OffsetBuffer};
    use arrow::datatypes::Field;
    use std::sync::Arc;

    /// `count` coordinates whose ordinates are 0, 1, 2, ... in storage order.
    fn coordinates(names: &[&str], count: usize) -> ArrayRef {
        let width = names.len();
        let columns = names.iter().enumerate().map(|(d, name)| {
            let values: Vec<f64> = (0..count).map(|i| (i * width + d) as f64).collect();
            let field = Arc::new(Field::new(*name, DataType::Float64, false));
            (field, Arc::new(Float64Array::from(values)) as ArrayRef)
        });
        Arc::new(StructArray::from(columns.collect::<Vec<_>>()))
    }

    fn list(values: ArrayRef, lengths: &[usize], nulls: Option<Vec<bool>>) -> ArrayRef {
        Arc::new(ListArray::new(
            Arc::new(Field::new_list_field(values.data_type().clone(), true)),
            OffsetBuffer::from_lengths(lengths.iter().copied()),
            values,
            nulls.map(NullBuffer::from),
        ))
    }

    /// WKB from its integer fields followed by consecutive ordinates from `first`.
    fn wkb(parts: &[(&[u32], Range<usize>)]) -> Vec<u8> {
        let mut out = Vec::new();
        for (header, ordinates) in parts {
            for value in *header {
                if *value == u32::MAX {
                    out.push(1);
                } else {
                    out.extend_from_slice(&value.to_le_bytes());
                }
            }
            for ordinate in ordinates.clone() {
                out.extend_from_slice(&(ordinate as f64).to_le_bytes());
            }
        }
        out
    }
    const LE: u32 = u32::MAX; // stands for the byte-order byte

    fn encode(encoding: &str, array: &ArrayRef) -> Vec<Option<Vec<u8>>> {
        let code = wkb_type(encoding, array.data_type()).unwrap();
        let wkb = to_wkb(array, code).unwrap();
        wkb.iter().map(|value| value.map(<[u8]>::to_vec)).collect()
    }

    #[test]
    fn every_encoding_becomes_iso_wkb() {
        assert_eq!(
            encode("point", &coordinates(&["x", "y", "z"], 2)),
            [
                Some(wkb(&[(&[LE, 1001], 0..3)])),
                Some(wkb(&[(&[LE, 1001], 3..6)]))
            ]
        );
        // The second row is null and the third is an empty line.
        let lines = list(
            coordinates(&["x", "y"], 3),
            &[3, 0, 0],
            Some(vec![true, false, true]),
        );
        assert_eq!(
            encode("linestring", &lines),
            [
                Some(wkb(&[(&[LE, 2, 3], 0..6)])),
                None,
                Some(wkb(&[(&[LE, 2, 0], 0..0)]))
            ]
        );
        assert_eq!(
            encode(
                "multipoint",
                &list(coordinates(&["x", "y", "m"], 2), &[2], None)
            ),
            [Some(wkb(&[
                (&[LE, 2004, 2, LE, 2001], 0..3),
                (&[LE, 2001], 3..6)
            ]))]
        );
        // Two rings of 4 and 3 coordinates.
        let rings = list(coordinates(&["x", "y"], 7), &[4, 3], None);
        assert_eq!(
            encode("polygon", &list(rings.clone(), &[2], None)),
            [Some(wkb(&[(&[LE, 3, 2, 4], 0..8), (&[3], 8..14)]))]
        );
        assert_eq!(
            encode("multilinestring", &list(rings.clone(), &[2], None)),
            [Some(wkb(&[
                (&[LE, 5, 2, LE, 2, 4], 0..8),
                (&[LE, 2, 3], 8..14)
            ]))]
        );
        // One polygon per ring.
        let polygons = list(rings, &[1, 1], None);
        assert_eq!(
            encode("multipolygon", &list(polygons, &[2], None)),
            [Some(wkb(&[
                (&[LE, 6, 2, LE, 3, 1, 4], 0..8),
                (&[LE, 3, 1, 3], 8..14)
            ]))]
        );
    }

    #[test]
    fn other_layouts_are_not_geoarrow() {
        let point = coordinates(&["x", "y"], 1);
        assert_eq!(wkb_type("WKB", point.data_type()), None);
        assert_eq!(wkb_type("linestring", point.data_type()), None);
        assert_eq!(
            wkb_type("point", coordinates(&["lon", "lat"], 1).data_type()),
            None
        );
        assert_eq!(wkb_type("point", &DataType::Binary), None);
    }

    #[test]
    fn rejects_null_child_parts() {
        let coords = coordinates(&["x", "y"], 2);
        let null_ring = list(coords, &[2], Some(&[false]));
        let code = wkb_type("linestring", null_ring.data_type()).unwrap();
        assert!(to_wkb(&null_ring, code).is_err());
    }
}
