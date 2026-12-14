import assert from 'node:assert/strict';
import { readFile } from 'node:fs/promises';
import test from 'node:test';
import { CogpReader } from '../dist/index.js';
import { appendProgressiveLeaves, GeometryBuilder, vertexTriples } from '../dist/geometry.js';
import { readRecords } from './helpers.mjs';

// A column-view leaf for one row from per-page [values, definitionLevels, repetitionLevels].
function leaf(pages) {
  let event = 0, value = 0;
  const indexed = pages.map(([values, definitionLevels, repetitionLevels]) => {
    const page = { values: triples(values), definitionLevels, repetitionLevels,
      eventStart: event, eventEnd: event + repetitionLevels.length, valueStart: value };
    event = page.eventEnd; value += values.length;
    return page;
  });
  return { rowStart: 0, rowOffsets: [0, event], valueOffsets: [0, value], pages: indexed };
}
// Stored vertices: gap, zigzag x, zigzag y each.
const triples = vertices => Int32Array.from(vertices.flatMap(([gap, x, y]) => [gap, (x << 1) ^ (x >> 31), (y << 1) ^ (y >> 31)]));
// One LoD of a row: its vertices as [gap, x, y], with the levels of its events.
function lod(vertices, definitionLevels, repetitionLevels, maxDefinitionLevel) {
  return { vertices: leaf([[vertices, definitionLevels, repetitionLevels]]), maxDefinitionLevel };
}
function decode(type, depth, chain) {
  const builder = new GeometryBuilder(true);
  appendProgressiveLeaves(builder, type, depth, chain, 0);
  const g = builder.finish();
  const xy = Array.from(g.x, (x, i) => [x, g.y[i]]);
  return { xy, geometry: [...g.geometryOffsets], polygons: [...g.polygonOffsets], rings: [...g.ringOffsets] };
}

// MultiPolygon leaves have definition level 4 for a vertex, 3 for a ring
// without one, 1 for an empty value and 0 for null.
const triangle = lod([[0, 0, 0], [0, 10, 0], [0, 0, 10]], [], [0, 3, 3], 4);
const refined = lod(
  // Two vertices into the triangle, a hole of three, and a second polygon.
  [[1, 5, -3], [2, -10, 0], [0, 4, -6], [0, 2, 0], [0, 0, 2], [0, 14, -6], [0, 5, 0], [0, 0, 5]],
  [], [0, 3, 2, 3, 3, 1, 3, 3], 4);
// Only the hole gains a vertex; the other rings are listed without any.
const hole = lod([[3, -2, 0]], [3, 4, 3], [0, 2, 1], 4);
const absent = lod([], [0], [0], 4);
const unchanged = lod([], [1], [0], 4);

test('each LoD inserts its vertices into the geometry of its base', () => {
  assert.deepEqual(decode(6, 3, [triangle]), {
    xy: [[0, 0], [10, 0], [10, 10], [0, 0]], geometry: [0, 1], polygons: [0, 1], rings: [0, 4] });
  const expected = {
    xy: [[0, 0], [5, -3], [10, 0], [10, 10], [0, 10], [0, 0],
      [4, 4], [6, 4], [6, 6], [4, 6], [4, 4],
      [20, 0], [25, 0], [25, 5], [20, 0]],
    geometry: [0, 2], polygons: [0, 2, 3], rings: [0, 6, 11, 15] };
  assert.deepEqual(decode(6, 3, [triangle, refined, hole]), expected);
  // A null or empty value, and a LoD that was not read, change nothing.
  assert.deepEqual(decode(6, 3, [absent, triangle, unchanged, refined, undefined, hole, unchanged]), expected);
  assert.deepEqual(decode(6, 3, [absent, unchanged]), { xy: [], geometry: [0, 0], polygons: [0], rings: [0] });
});

test('a row continues across the pages of its leaf', () => {
  const values = [[1, 5, -3], [2, -10, 0], [0, 4, -6], [0, 2, 0], [0, 0, 2], [0, 14, -6], [0, 5, 0], [0, 0, 5]];
  const levels = [0, 3, 2, 3, 3, 1, 3, 3];
  for (const at of [1, 4, 7]) {
    const paged = { maxDefinitionLevel: 4, vertices: leaf([
      [values.slice(0, at), [], levels.slice(0, at)], [values.slice(at), [], levels.slice(at)]]) };
    assert.deepEqual(decode(6, 3, [triangle, paged, hole]), decode(6, 3, [triangle, refined, hole]));
  }
});

test('vertices are read from contiguous bytes or from one array per vertex', () => {
  const bytes = new Uint8Array(Int32Array.of(1, 10, 5, 0, 3, 4).buffer);
  const expected = [1, 10, 5, 0, 3, 4];
  assert.deepEqual([...vertexTriples(bytes)], expected);
  assert.deepEqual([...vertexTriples(new Uint8Array([0, ...bytes]).subarray(1))], expected);
  assert.deepEqual([...vertexTriples([bytes.subarray(0, 12), bytes.subarray(12)])], expected);
  assert.throws(() => vertexTriples(bytes.subarray(0, 11)), /12-byte/);
  assert.throws(() => vertexTriples([bytes.subarray(0, 11)]), /12-byte/);
});

test('lines are refined without closing them', () => {
  // MultiLineString leaves have definition level 3 for a vertex.
  const lines = lod([[0, 0, 0], [0, 10, 0]], [], [0, 2], 3);
  const more = lod([[1, 5, 5], [0, 0, 10], [0, 10, 0]], [], [0, 1, 2], 3);
  assert.deepEqual(decode(5, 2, [lines, more]), {
    xy: [[0, 0], [5, 5], [10, 0], [10, 10], [20, 10]], geometry: [0, 1], polygons: [0, 2], rings: [0, 3, 5] });
});

test('values that contradict their base are rejected', () => {
  for (const [name, bad] of Object.entries({
    'gap past the ring': lod([[4, 1, 1]], [], [0], 4),
    'negative gap': lod([[-1, 1, 1]], [], [0], 4),
    'new ring without vertices': lod([], [3, 3], [0, 2], 4),
    'polygon without rings': lod([], [2], [0], 4),
  })) {
    assert.throws(() => decode(6, 3, [triangle, bad]), /progressive_geoarrow/, name);
  }
  // The second polygon of the base is missing.
  assert.throws(() => decode(6, 3, [triangle, refined, lod([[1, 1, 1]], [], [0], 4)]), /drops a part/);
  // The hole of the first polygon is missing.
  assert.throws(() => decode(6, 3, [triangle, refined, lod([], [3, 3], [0, 1], 4)]), /drops a part/);
});

test('fixture: every level decodes from its chain, sharing the vertices of coarser levels', async () => {
  const data = await readFile(new URL('../../../../test-data/progressive-geoarrow.parquet', import.meta.url));
  const requests = [];
  const reader = await CogpReader.fromAsyncBuffer({ byteLength: data.length, slice(a, b = data.length) {
    requests.push([a, b]);
    return data.buffer.slice(data.byteOffset + a, data.byteOffset + b);
  } }, 'progressive');
  assert.equal(reader.hasOverviews, true);
  const columns = ['id', 'geometry'];
  const byId = rows => Object.fromEntries(rows.map(row => [row.id, row.geometry]));
  const source = byId(await readRecords(reader, { columns }));
  const chunks = (lod, groups) => reader.metadata.row_groups.slice(0, groups).flatMap(group => group.columns
    .map(column => column.meta_data).filter(c => c.path_in_schema[1] === lod));

  const levels = [];
  for (let maxLevel = 0; maxLevel < 4; maxLevel++) {
    requests.length = 0;
    const level = byId(await readRecords(reader, { columns, maxLevel, useOverview: true }));
    levels.push(level);
    // LoDs finer than the level are never fetched.
    for (let finer = maxLevel + 1; finer < 4; finer++) {
      for (const c of chunks(`l${finer}`)) {
        const start = Number(c.data_page_offset), end = start + Number(c.total_compressed_size);
        assert.ok(requests.every(([a, b]) => b <= start || a >= end), `level ${maxLevel} read l${finer}`);
      }
    }
    let vertices = 0;
    for (const [id, geometry] of Object.entries(level)) {
      assert.equal(geometry.type, 'MultiPolygon');
      const known = new Set(source[id].coordinates.flat().map(String));
      for (const ring of geometry.coordinates.flat()) {
        assert.ok(ring.length >= 4);
        assert.deepEqual(ring[0], ring.at(-1));
        // The grid of the fixture is that of its integer source coordinates.
        assert.ok(ring.every(vertex => known.has(String(vertex))), `level ${maxLevel}, id ${id}`);
        vertices += ring.length - 1;
      }
    }
    // The footer alone tells how many vertices a level holds.
    const groups = reader.levels[maxLevel].row_group_end + 1;
    let stored = 0;
    for (let lod = 0; lod <= maxLevel; lod++) {
      for (const c of chunks(`l${lod}`, groups)) {
        stored += Number(c.num_values) - Number(c.statistics.null_count);
      }
    }
    assert.equal(vertices, stored, `level ${maxLevel}`);
  }
  // ID 1 enters at level 1 and ID 2 at level 3; the hole of ID 0 at level 1.
  assert.deepEqual(levels.map(level => Object.keys(level)), [['0'], ['0', '1'], ['0', '1'], ['0', '1', '2']]);
  assert.deepEqual(levels.map(level => level[0].coordinates[0].length), [1, 2, 2, 2]);
  // Each level keeps the vertices of the one before, in order, and adds some.
  for (let k = 1; k < 4; k++) {
    for (const [id, coarse] of Object.entries(levels[k - 1])) {
      const fine = levels[k][id].coordinates;
      coarse.coordinates.forEach((polygon, p) => polygon.forEach((ring, r) => {
        let at = 0;
        for (const vertex of fine[p][r]) if (String(vertex) === String(ring[at])) at++;
        assert.equal(at, ring.length, `level ${k}, id ${id}`);
      }));
    }
    assert.ok(levels[k][0].coordinates[0][0].length > levels[k - 1][0].coordinates[0][0].length);
  }
  assert.deepEqual(levels[3][2].coordinates,
    [[[[0, 3000], [8, 3000], [8, 3008], [0, 3008], [0, 3000]]]]);
  const near = await readRecords(reader, { columns, maxLevel: 3, useOverview: true, bbox: [-1, 2999, 9, 3009] });
  assert.deepEqual(near.map(row => row.id), [2]);
});
