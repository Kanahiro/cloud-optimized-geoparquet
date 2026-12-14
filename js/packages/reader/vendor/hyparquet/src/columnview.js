/**
 * @import {ColumnLevelPage, DecodedArray, ParquetColumnLeaf, ParquetColumnView, ParquetParsers, SchemaTree} from '../src/types.js'
 */

import { assembleLists, assembleNested } from './assemble.js'
import { DEFAULT_PARSERS } from './convert.js'
import { getMaxDefinitionLevel, getMaxRepetitionLevel } from './schema.js'
import { flatten } from './utils.js'

/**
 * Keep physical leaf values and their row boundaries in columns. A row is
 * assembled only when requested by get() or toArray().
 *
 * @param {SchemaTree} schema top-level selected column
 * @param {{pathInSchema: string[], schemaPath: SchemaTree[], pages: ColumnLevelPage[], rowStart: number}[]} decodedLeaves
 * @param {number} groupStart absolute first row of the row group
 * @param {number} groupRows number of rows in the row group
 * @param {number} rowStart absolute first requested row
 * @param {number} rowEnd absolute end of requested rows
 * @param {Partial<ParquetParsers> | undefined} parsers
 * @returns {ParquetColumnView}
 */
export function createColumnView(schema, decodedLeaves, groupStart, groupRows, rowStart, rowEnd, parsers) {
  if (rowStart < groupStart || rowEnd > groupStart + groupRows) {
    throw new RangeError('parquet column view selection is outside the row group')
  }
  const leaves = decodedLeaves.map(leaf => indexLeaf(leaf, rowStart, rowEnd))
  const allParsers = { ...DEFAULT_PARSERS, ...parsers }
  const length = rowEnd - rowStart

  /**
   * @param {number} index
   * @returns {any}
   */
  function get(index) {
    if (!Number.isSafeInteger(index) || index < 0 || index >= length) {
      throw new RangeError('parquet column view index out of range')
    }
    const row = rowStart + index
    if (!schema.children.length) return materializeLeafRow(leaves[0], row - leaves[0].rowStart)[0]

    /** @type {Map<string, DecodedArray>} */
    const subcolumnData = new Map()
    for (const leaf of leaves) {
      subcolumnData.set(leaf.pathInSchema.join('.'), materializeLeafRow(leaf, row - leaf.rowStart))
    }
    assembleNested(subcolumnData, schema, allParsers)
    const assembled = subcolumnData.get(schema.path.join('.'))
    if (!assembled) throw new Error('parquet column view assembly failed')
    return assembled[0]
  }

  /** @returns {DecodedArray} */
  function toArray() {
    if (!leaves.length) return []
    /** @type {Map<string, DecodedArray>} */
    const subcolumnData = new Map()
    for (const leaf of leaves) {
      /** @type {DecodedArray[]} */
      const chunks = []
      /** @type {DecodedArray | undefined} */
      let previous
      for (const page of leaf.pages) {
        const output = Array.isArray(previous) ? previous : []
        const assembled = assembleLists(
          output, page.definitionLevels, page.repetitionLevels, page.values, leaf.schemaPath
        )
        if (assembled !== previous) chunks.push(assembled)
        previous = assembled
      }
      const complete = flatten(chunks)
      const start = rowStart - leaf.rowStart
      const selected = start === 0 && length === complete.length
        ? complete : complete.slice(start, start + length)
      subcolumnData.set(leaf.pathInSchema.join('.'), selected)
    }
    if (!schema.children.length) {
      const column = subcolumnData.get(schema.path.join('.'))
      if (!column) throw new Error('parquet column view assembly failed')
      return column
    }
    assembleNested(subcolumnData, schema, allParsers)
    const assembled = subcolumnData.get(schema.path.join('.'))
    if (!assembled) throw new Error('parquet column view assembly failed')
    return assembled
  }

  return { groupStart, rowStart, rowEnd, length, leaves, get, toArray }
}

/**
 * @param {{pathInSchema: string[], schemaPath: SchemaTree[], pages: ColumnLevelPage[], rowStart: number}} leaf
 * @param {number} selectedStart
 * @param {number} selectedEnd
 * @returns {ParquetColumnLeaf & { maxDefinitionLevel: number }}
 */
function indexLeaf(leaf, selectedStart, selectedEnd) {
  const maxDefinitionLevel = getMaxDefinitionLevel(leaf.schemaPath)
  const maxRepetitionLevel = getMaxRepetitionLevel(leaf.schemaPath)
  let firstEvent = true
  const expectedRows = leaf.pages.reduce((count, page) => {
    const events = page.repetitionLevels.length || page.definitionLevels.length || page.values.length
    if (maxRepetitionLevel && events && !page.repetitionLevels.length) {
      throw new Error('parquet column view missing repetition levels')
    }
    if (!page.repetitionLevels.length) {
      if (events) firstEvent = false
      return count + events
    }
    // COGP local change (see ../README.md): indexed loop instead of an iterator
    const { repetitionLevels } = page
    for (let i = 0; i < repetitionLevels.length; i++) {
      if (firstEvent || repetitionLevels[i] === 0) count++
      firstEvent = false
    }
    return count
  }, 0)
  if (leaf.rowStart > selectedStart || leaf.rowStart + expectedRows < selectedEnd) {
    throw new Error('parquet column view selected pages do not cover requested rows')
  }
  const rowOffsets = new Uint32Array(expectedRows + 1)
  const valueOffsets = new Uint32Array(expectedRows + 1)
  let eventCount = 0
  let valueCount = 0
  let rowCount = 0
  const pages = leaf.pages.map(page => {
    const eventStart = eventCount
    const valueStart = valueCount
    // COGP local change (see ../README.md): the level arrays and their
    // emptiness are read once per page instead of once per event
    const { repetitionLevels, definitionLevels } = page
    const flat = !repetitionLevels.length
    const defined = !definitionLevels.length
    const count = repetitionLevels.length || definitionLevels.length || page.values.length
    for (let i = 0; i < count; i++) {
      if (!eventCount || flat || repetitionLevels[i] === 0) {
        if (rowCount >= expectedRows) throw new Error('parquet column view row count exceeds metadata')
        rowOffsets[rowCount] = eventCount
        valueOffsets[rowCount] = valueCount
        rowCount++
      }
      if (defined || definitionLevels[i] === maxDefinitionLevel) valueCount++
      eventCount++
    }
    return { ...page, eventStart, eventEnd: eventCount, valueStart }
  })
  rowOffsets[rowCount] = eventCount
  valueOffsets[rowCount] = valueCount
  return {
    pathInSchema: leaf.pathInSchema,
    schemaPath: leaf.schemaPath,
    rowStart: leaf.rowStart,
    maxDefinitionLevel,
    pages,
    rowOffsets,
    valueOffsets,
  }
}

/**
 * @param {ReturnType<typeof indexLeaf>} leaf
 * @param {number} row row within row group
 * @returns {DecodedArray}
 */
function materializeLeafRow(leaf, row) {
  const first = leaf.rowOffsets[row]
  const last = leaf.rowOffsets[row + 1]
  let nextValue = leaf.valueOffsets[row]
  /** @type {DecodedArray} */
  let output = []
  let low = 0
  let high = leaf.pages.length
  while (low < high) {
    const middle = Math.floor((low + high) / 2)
    if (leaf.pages[middle].eventEnd <= first) low = middle + 1
    else high = middle
  }
  for (let pageIndex = low; pageIndex < leaf.pages.length; pageIndex++) {
    const page = leaf.pages[pageIndex]
    if (page.eventStart >= last) break
    const start = Math.max(first, page.eventStart)
    const end = Math.min(last, page.eventEnd)
    if (start >= end) continue
    const localStart = start - page.eventStart
    const localEnd = end - page.eventStart
    const definitions = page.definitionLevels.length ? page.definitionLevels.slice(localStart, localEnd) : []
    const repetitions = page.repetitionLevels.length ? page.repetitionLevels.slice(localStart, localEnd) : []
    let defined = localEnd - localStart
    if (definitions.length) {
      defined = 0
      for (const level of definitions) if (level === leaf.maxDefinitionLevel) defined++
    }
    const valueStart = nextValue - page.valueStart
    const values = page.values.slice(valueStart, valueStart + defined)
    nextValue += defined
    // @ts-expect-error the assembler accepts a typed first result and an array thereafter
    output = assembleLists(output, definitions, repetitions, values, leaf.schemaPath)
  }
  return output
}
