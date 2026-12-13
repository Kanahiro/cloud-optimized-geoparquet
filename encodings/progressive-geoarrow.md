# Progressive GeoArrow encoding

The `progressive_geoarrow` identifier defines a rendering geometry encoding for
[SPEC.md](../SPEC.md). A LoD stores only the vertices it adds to the LoD it
refines, so the levels of a file share their coordinates instead of repeating
them. It uses the nested list structure of
[GeoArrow native geometry layouts](https://geoarrow.org/format.html) with signed
32-bit integer XY coordinates, as
[`quantized_geoarrow`](quantized-geoarrow.md) does.

The geometry of a LoD is that of its base with vertices inserted, and parts
appended. Its vertices are therefore a subset of those of every LoD refining
it. A reader that holds a coarse LoD of a row fetches only the additions to
show a finer one; a reader without it fetches the whole chain.

This is not a standard GeoArrow extension type. Integer arrays MUST NOT be
labelled with standard `geoarrow.*` extension type names.

The key words "MUST", "MUST NOT", "SHOULD", "SHOULD NOT", and "MAY" in this
document are to be interpreted as described in
[RFC 2119](https://www.ietf.org/rfc/rfc2119.txt).

## Metadata

`geo.lod.overviews.encoding` MUST equal `progressive_geoarrow`. The column named
by `geo.lod.overviews.column` contains the representations described below; no
column name is reserved.

In addition to the `level_indices` required by SPEC.md, each entry in
`geo.lod.overviews.lods` contains:

| Field | Type | Description |
| --- | --- | --- |
| `geometry_type` | string | **REQUIRED.** `MultiLineString` or `MultiPolygon`. Determines the nested structure. |
| `scale` | array of numbers | **REQUIRED.** Exactly two positive finite values, ordered X, Y. |
| `offset` | array of numbers | **REQUIRED.** Exactly two finite values, ordered X, Y. |
| `base` | string | **OPTIONAL.** Name of the LoD this one refines. A LoD without `base` starts a chain. |

`base` MUST name another entry of `geo.lod.overviews.lods`, and following `base`
from any LoD MUST reach a LoD without one. A LoD and its base MUST declare the
same `geometry_type`, `scale` and `offset`: a chain has one integer grid. A file
MAY hold several chains.

The geometry type MUST belong to the same line or polygon family as the primary
geometry. Point-family geometries and GeometryCollection are not supported.
Only XY is represented.

## Physical representation

The referenced top-level column MUST be a required struct. Each key in
`overviews.lods` MUST name exactly one nullable child of that struct, and every
child MUST have a corresponding metadata entry.

```text
Vertex = required fixed_len_byte_array(12)

MultiLineString = list<list<Vertex>>
MultiPolygon    = list<list<list<Vertex>>>

<column>: required struct<
  <lod>: nullable <type selected by geometry_type>,
  ...
>
```

Lists MUST use the standard Parquet LIST logical representation. Only each LoD
child's outermost list may be null. Nested lists and vertices MUST be non-null.

A vertex holds three little-endian 32-bit integers, `gap`, `x` and `y`, in
that order. Storing them in one Parquet leaf keeps the vertices of a row on a
single run of pages and stores the list levels once.

For MultiLineString, the outermost list contains lines, each a list of
vertices. For MultiPolygon, it contains polygons, each a non-empty list of
rings. A polygon's first ring is its exterior; subsequent rings are holes.
Rings are stored without a closing vertex: the last vertex of a ring connects
to its first.

## Decoding

The value of a row in a LoD refines the geometry the row decodes to in the
LoD's base. Where there is no base, or the base is null for the row, that
geometry is empty.

An empty outermost list adds nothing: the row decodes to its base geometry.
Any other value lists every polygon and every part of the result, in order:

- Polygons and parts keep their position. The value MUST hold at least as many
  polygons as the base geometry, and each of those at least as many rings as it
  has in the base; a MultiLineString at least as many lines. Further polygons
  and parts are new.
- The vertex list of a part that exists in the base holds the vertices
  inserted into it, and is empty when there are none. `gap` is the number of
  base vertices of the part between this vertex and the previous inserted
  vertex, or the start of the part. The gaps of a part MUST NOT sum to more
  than its base vertex count. Base vertices after the last insertion follow it
  unchanged.
- The vertex list of a new part holds all its vertices. It MUST NOT be empty,
  and every `gap` MUST be `0`.

`gap` MUST NOT be negative.

`x` and `y` are differences from the previous vertex of the decoded row, in
polygon, part and vertex order, whether that vertex comes from the base or from
this value. The first vertex of a row is relative to `(0, 0)`. Every decoded
integer coordinate MUST lie in the signed 32-bit range.

Each difference `d` is stored zigzag-encoded, as the 32 bits of
`(d << 1) ^ (d >> 31)`, so that small differences of either sign have zero
high bytes. A reader decodes a stored `z` as `(z >>> 1) ^ -(z & 1)`.

```text
previous = (0, 0)
for each part, in polygon and part order:
    base = vertices of this part in the base geometry, or none
    for each (gap, x, y) of the part:
        repeat gap times: previous = next vertex of base; emit previous
        previous = previous + (unzigzag(x), unzigzag(y)); emit previous
    for each remaining vertex of base: previous = it; emit previous
```

Decoding the finest LoD of a chain from nothing therefore applies every LoD of
the chain in turn, starting from the one without `base`.

Readers convert integer coordinates as `quantized_geoarrow` does:

```text
x_decoded = offset[0] + scale[0] * x_integer
y_decoded = offset[1] + scale[1] * y_integer
```

Producers quantize with `round((coordinate - offset[axis]) / scale[axis])`,
ties rounding away from zero.

## Coverage and geometry generation

The row alignment and non-null coverage rules in
[SPEC.md](../SPEC.md#boundaries) apply to each LoD unchanged: a LoD MUST be
non-null for every row through its effective boundary and MUST be null in later
row groups. A base MAY end before the LoD that refines it; rows past the end of
the base start from an empty geometry.

A row whose primary geometry is null or empty MUST have an empty value in
every LoD. Another row MAY decode to an empty geometry only at LoDs coarser
than those the producer renders it at, and from the first LoD that gives it a
part it MUST decode to a valid geometry at every LoD of the chain that covers
it: lines of at least two vertices that are not all equal, and valid polygons
whose rings have at least three vertices.

Because every LoD of a chain shares one grid, producers SHOULD derive `scale`
from the finest `resolution` among the levels the chain serves. The vertices of
a LoD SHOULD be those a simplification at the finest `resolution` among its
`level_indices` keeps, measured against the primary geometry rather than
against the previous LoD, so that error does not accumulate along the chain.
Parts too small to render at a LoD MAY be left to a later one, which appends
them; producers order polygons, and the rings of each polygon, by the LoD that
introduces them.

The encoding does not prescribe a Parquet value encoding or compression codec.
The three fields are small non-negative integers, which suit
`BYTE_STREAM_SPLIT` with a general-purpose codec: it stores each of the twelve
bytes of the vertices of a page as its own stream.

## Reader behavior

To render a level, a reader selects the LoD whose `level_indices` contains it,
as for any encoding, and reads that LoD together with every LoD reachable from
it through `base`. A LoD that is null for a row group, because the row group
lies past its effective boundary, contributes nothing and need not be fetched
there.

A reader that kept the decoded geometry of a LoD can refine it by fetching
only the LoDs between it and the wanted one. The number of non-null values of
a LoD in the footer is the number of vertices it adds, so the vertex
count of each level is known before any geometry is fetched.

## Validation

Validate the declared geometry types, transforms, `base` references, and the
one-to-one mapping between LoD names and struct children. Check the physical
types and nullability at each nesting level, the rules for polygon, part and
gap counts, the coordinate range, and the structure and validity of the
geometry each row decodes to at each LoD. Validate row coverage against each
LoD's effective boundary as defined in [SPEC.md](../SPEC.md#boundaries).
Structural validation does not establish visual quality or a bound on
simplification error.

## License

This document is licensed under [CC BY 4.0](../LICENSE-SPEC).
