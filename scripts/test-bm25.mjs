import test from "node:test";
import assert from "node:assert/strict";
import { bm25IndexesOn, resolveBm25Column } from "../src/lib/bm25.ts";

function makeDetail(indexes) {
  return {
    name: "docs",
    schemaId: 1,
    rowCount: 2,
    columns: [
      { id: 1, name: "doc_id", typeName: "Int64", flags: ["PRIMARY_KEY"], embeddingDim: null, embeddingSource: null },
      { id: 2, name: "title", typeName: "Bytes", flags: [], embeddingDim: null, embeddingSource: null },
      { id: 3, name: "body", typeName: "Bytes", flags: [], embeddingDim: null, embeddingSource: null },
      { id: 4, name: "notes", typeName: "Bytes", flags: [], embeddingDim: null, embeddingSource: null },
    ],
    indexes,
    indexRadar: { bitmap: 0, learnedRange: 0, fmIndex: 0, ann: 0, sparse: 0, minhash: 0, bm25: indexes.length },
    foreignKeys: [],
  };
}

const titleAndBodyBm25 = makeDetail([
  { name: "docs_id_bm", columnId: 1, columnName: "doc_id", kind: "Bitmap", predicate: null, ann: null, optionsSummary: null, semanticIdentity: null },
  { name: "docs_title_bm25", columnId: 2, columnName: "title", kind: "Bm25", predicate: null, ann: null, optionsSummary: null, semanticIdentity: null },
  { name: "docs_body_bm25", columnId: 3, columnName: "body", kind: "Bm25", predicate: null, ann: null, optionsSummary: null, semanticIdentity: null },
]);

test("bm25IndexesOn filters non-BM25 indexes and preserves schema order", () => {
  assert.deepEqual(
    bm25IndexesOn(titleAndBodyBm25).map((idx) => idx.columnName),
    ["title", "body"],
  );
  assert.deepEqual(bm25IndexesOn(null), []);
});

test("resolveBm25Column selects body instead of the first BM25 index when body is chosen", () => {
  // Explicit BM25 dropdown selection always wins when valid on the table.
  assert.equal(resolveBm25Column(titleAndBodyBm25, "body", "title"), "body");
  assert.equal(resolveBm25Column(titleAndBodyBm25, "title", "body"), "title");

  // Without an explicit BM25 selection, honor selected text column if BM25-indexed.
  assert.equal(resolveBm25Column(titleAndBodyBm25, "", "body"), "body");
});

test("resolveBm25Column ignores stale columns from another table and falls back cleanly", () => {
  assert.equal(resolveBm25Column(titleAndBodyBm25, "stale_col", "body"), "body");
  assert.equal(resolveBm25Column(titleAndBodyBm25, "stale_col", "notes"), "title");
  assert.equal(resolveBm25Column(titleAndBodyBm25, "", "notes"), "title");
});

test("resolveBm25Column returns empty string when table detail is missing or has no BM25 index", () => {
  assert.equal(resolveBm25Column(null, "body", "body"), "");
  assert.equal(resolveBm25Column(makeDetail([]), "body", "body"), "");
});
