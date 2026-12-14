/**
 * @import {DataReader, DecodedArray, ParquetType} from '../src/types.js'
 */
import type { DataReader, DecodedArray, ParquetType } from '../src/types.js';
/**
 * Read values from a run-length encoded/bit-packed hybrid encoding.
 *
 * If length is zero, then read int32 length at the start.
 *
 * @param {DataReader} reader
 * @param {number} width - bitwidth
 * @param {DecodedArray} output
 * @param {number} [length] - length of the encoded data
 */
export declare function readRleBitPackedHybrid(reader: DataReader, width: number, output: DecodedArray, length?: number): void;
/**
 * COGP local change (see ../README.md): the streams are read through a
 * Uint8Array instead of one DataView call per byte, and `flat` returns
 * FIXED_LEN_BYTE_ARRAY values as their contiguous bytes instead of one
 * Uint8Array per value.
 *
 * @param {DataReader} reader
 * @param {number} count
 * @param {ParquetType} type
 * @param {number | undefined} typeLength
 * @param {boolean} [flat] return FIXED_LEN_BYTE_ARRAY values as one Uint8Array of count * typeLength bytes
 * @returns {DecodedArray}
 */
export declare function byteStreamSplit(reader: DataReader, count: number, type: ParquetType, typeLength: number | undefined, flat?: boolean): DecodedArray;
//# sourceMappingURL=encoding.d.ts.map