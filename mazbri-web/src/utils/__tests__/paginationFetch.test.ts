import assert from "node:assert/strict";
import { test } from "node:test";
import { fetchAllPages } from "../paginationFetch";

test("fetchAllPages iterates until total items are fetched", async () => {
  const pagesCalled: number[] = [];
  const result = await fetchAllPages<number>(
    async (page, pageSize) => {
      pagesCalled.push(page);
      const start = (page - 1) * pageSize;
      const total = 5;
      const count = Math.max(0, Math.min(pageSize, total - start));
      return {
        items: Array.from({ length: count }, (_, i) => start + i + 1),
        total,
      };
    },
    { pageSize: 2, maxPages: 10 },
  );
  assert.deepEqual(result, [1, 2, 3, 4, 5]);
  assert.deepEqual(pagesCalled, [1, 2, 3]);
});
