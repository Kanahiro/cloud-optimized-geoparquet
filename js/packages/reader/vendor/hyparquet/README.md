# Vendored hyparquet

Source: https://github.com/Kanahiro/hyparquet (fork of https://github.com/hyparam/hyparquet)
Commit: 9365a88f34a0816b9a77e08c176ca0c480d3524c (based on upstream 23a36d8, package version 1.31.1)
License: MIT; see LICENSE.

The source JavaScript is the fork commit plus the local changes listed below.
The fork adds column views (`onColumnView` in `parquetRead`, `readColumnView` in `parquetScan`),
which expose decoded leaf values with definition and repetition levels before
nested list assembly. Generated declarations (`npm run build:types`) are
colocated with JavaScript to make the bundled code usable from TypeScript
without installation hooks. This snapshot is shipped in the cogp npm package:
consumers do not need GitHub access or a dependency build.

COGP uses the page planning interfaces in src/plan.js, including
pageRangesByGroup and pageLocationsByGroup, and reads `quantized_geoarrow` and
`progressive_geoarrow` overviews through `onColumnView`. Keep this source and its declarations
together when upgrading. Run reader, page index, HTTP range, and package smoke
tests after an update. Replace the snapshot with a registry dependency once the
required interfaces have a supported public contract.

## Local changes

These differ from the fork commit above and are marked `COGP local change` in
the source. Port them to the fork, or drop them, when upgrading. Times are the
median of a 64-tile window read at level 12 of a 130k-row administrative
boundary file, decoded from memory: `progressive_geoarrow` went from 1113 ms
to 492 ms and `quantized_geoarrow` from 350 ms to 215 ms.

| Change | Files | Why |
| --- | --- | --- |
| `byteStreamSplit` reads its streams through a `Uint8Array` instead of one `DataView` call per byte. Results are unchanged. | `src/encoding.js` | With the row below: `byteStreamSplit` took 15% of a progressive read and garbage collection 32%; after both changes, 7% each. |
| New read option `flatFixedLenByteArray` (default `false`). When set, a `BYTE_STREAM_SPLIT` page of a `FIXED_LEN_BYTE_ARRAY` column without a logical or converted type yields one `Uint8Array` of `count * type_length` contiguous bytes instead of one `Uint8Array` per value. Meant for `onColumnView` readers that walk the leaf pages themselves; `get()` and `toArray()` of a view do not support it. Other encodings and typed columns are unaffected. | `src/encoding.js`, `src/encoding.d.ts`, `src/datapage.js`, `src/types.d.ts` | One array object per vertex was the garbage in the row above. |
| Repetition and definition levels are a `Uint8Array` instead of an `Array` of numbers whenever the maximum level is below 256. Consumers only index them, take their length, iterate or slice them. `ColumnLevelPage` and `DataPage` declare both types. | `src/datapage.js`, `src/encoding.js` (`readRle` fills a `Uint8Array` natively), `src/types.d.ts`, JSDoc in `src/assemble.js`, `src/assemble.d.ts`, `src/column.js` | Level arrays took about 15% of a quantized read. |
| `indexLeaf` counts rows with an indexed loop and reads each page's level arrays once instead of once per event. Results are unchanged. | `src/columnview.js` | These two loops took about 13% of a quantized read. |
