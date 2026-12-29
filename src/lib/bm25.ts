import type { IndexInfo, TableDetail } from "./api";

/** All BM25 indexes on the table detail, preserving schema order. */
export function bm25IndexesOn(detail: TableDetail | null): IndexInfo[] {
  return (detail?.indexes ?? []).filter((i) => i.kind.toLowerCase().includes("bm25"));
}

/**
 * Pick the BM25 column to search: honor an explicit BM25 selection, then the
 * active text column if it has a BM25 index, before falling back to the first
 * BM25 index on the table. Returns an empty string when no BM25 index is loaded.
 */
export function resolveBm25Column(
  detail: TableDetail | null,
  selectedBm25Col: string,
  selectedTextCol: string,
): string {
  const bm25Cols = bm25IndexesOn(detail).map((idx) => idx.columnName);
  if (bm25Cols.length === 0) {
    return "";
  }
  if (selectedBm25Col && bm25Cols.includes(selectedBm25Col)) {
    return selectedBm25Col;
  }
  if (selectedTextCol && bm25Cols.includes(selectedTextCol)) {
    return selectedTextCol;
  }
  return bm25Cols[0];
}
