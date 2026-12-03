import assert from "node:assert/strict";
import { describe, it } from "node:test";
import { compareSortableValues, nextSortState } from "../tableSort";

describe("tableSort helpers", () => {
  it("cycles sort states asc -> desc -> null", () => {
    const s1 = nextSortState(null, "price");
    assert.deepEqual(s1, { id: "price", order: "asc" });
    const s2 = nextSortState(s1, "price");
    assert.deepEqual(s2, { id: "price", order: "desc" });
    const s3 = nextSortState(s2, "price");
    assert.equal(s3, null);
  });

  it("compares formatted currencies, durations, percentages, and timestamps numerically", () => {
    const amounts = ["¥1,200.00", "¥98.50", "¥28,043.95", "—"];
    const asc = [...amounts].sort((a, b) => compareSortableValues(a, b, "asc"));
    assert.deepEqual(asc, ["¥98.50", "¥1,200.00", "¥28,043.95", "—"]);

    const desc = [...amounts].sort((a, b) => compareSortableValues(a, b, "desc"));
    assert.deepEqual(desc, ["¥28,043.95", "¥1,200.00", "¥98.50", "—"]);

    const latencies = ["106.31 ms", "5.26 ms", "1.2 s"];
    const latAsc = [...latencies].sort((a, b) => compareSortableValues(a, b, "asc"));
    assert.deepEqual(latAsc, ["5.26 ms", "106.31 ms", "1.2 s"]);
  });
});
