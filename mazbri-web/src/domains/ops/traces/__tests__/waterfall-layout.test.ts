import assert from "node:assert/strict";
import test from "node:test";
import {
  WATERFALL_ROW_HEIGHT,
  WATERFALL_VIRTUALIZE_THRESHOLD,
  computeSelfSegments,
  computeTreeConnectors,
  computeWaterfallWindow,
  createWaterfallProjector,
  findFoldableUpstream,
  formatTraceMs,
  resolveWaterfallDurPlacement,
} from "../waterfall-layout";

test("resolveWaterfallDurPlacement chooses non-overflowing side", () => {
  assert.equal(resolveWaterfallDurPlacement(10, 25).mode, "outside-right");
  assert.equal(resolveWaterfallDurPlacement(15, 80).mode, "inside-bar");
  assert.equal(resolveWaterfallDurPlacement(92, 5).mode, "outside-left");
});

test("formatTraceMs formats nanoseconds into unified millisecond strings", () => {
  assert.equal(formatTraceMs(0), "0.00 ms");
  assert.equal(formatTraceMs(4_000), "<0.01 ms");
  assert.equal(formatTraceMs(770_000), "0.77 ms");
  assert.equal(formatTraceMs(87_780_000), "87.78 ms");
  assert.equal(formatTraceMs(12_345_600_000), "12345.6 ms");
});

test("computeTreeConnectors draws accurate ancestor pipes and branch elbows", () => {
  const connectors = computeTreeConnectors([0, 1, 2, 3, 2, 1, 2]);
  assert.deepEqual(connectors, [
    { guides: [], connector: "none" },
    { guides: [], connector: "tee" },
    { guides: ["pipe"], connector: "tee" },
    { guides: ["pipe", "pipe"], connector: "elbow" },
    { guides: ["pipe"], connector: "elbow" },
    { guides: [], connector: "elbow" },
    { guides: ["blank"], connector: "elbow" },
  ]);
});

test("computeSelfSegments isolates uncovered active intervals on container spans", () => {
  const parent = {
    span_id: "attempt",
    parent_span_id: "upstream",
    start_ns: 0,
    end_ns: 100_000_000,
  };
  const children = [
    {
      span_id: "bypass",
      parent_span_id: "attempt",
      start_ns: 10_000_000,
      end_ns: 90_000_000,
    },
  ];
  const segs = computeSelfSegments(parent, children, (ns) => ns / 1_000_000);
  assert.equal(segs.length, 2);
  assert.deepEqual(segs[0], { left: 0, width: 10 });
  assert.deepEqual(segs[1], { left: 90, width: 10 });
});

test("findFoldableUpstream and createWaterfallProjector expand pre/post stages", () => {
  const spans = [
    {
      span_id: "root",
      parent_span_id: null,
      service_name: "mazbri-gateway",
      span_name: "POST /api/v1/proxy",
      start_ns: 0,
      end_ns: 100_000_000,
      child_count: 2,
    },
    {
      span_id: "wire",
      parent_span_id: "bypass",
      service_name: "mazbri-bypass",
      span_name: "upstream_wire",
      span_kind: "SPAN_KIND_CLIENT",
      start_ns: 5_000_000,
      end_ns: 93_000_000,
      child_count: 0,
    },
  ];
  const foldable = findFoldableUpstream(0, 100_000_000, spans);
  assert.deepEqual(foldable, { startNs: 5_000_000, endNs: 93_000_000 });

  const proj = createWaterfallProjector(
    0,
    100_000_000,
    "fold-upstream",
    foldable,
  );
  assert.ok(proj.breakZone !== null);
  assert.equal(proj.breakZone.width, 22);
  const preWidth = proj.project(5_000_000) - proj.project(0);
  assert.ok(preWidth >= 30, `expected preWidth >= 30, got ${preWidth}`);
  const postWidth = proj.project(100_000_000) - proj.project(93_000_000);
  assert.ok(postWidth >= 35, `expected postWidth >= 35, got ${postWidth}`);
});

test("computeWaterfallWindow disables virtualization at <= 300 rows and slices viewport when > 300", () => {
  const small = computeWaterfallWindow(WATERFALL_VIRTUALIZE_THRESHOLD, 0, 600);
  assert.equal(small.virtualized, false);
  assert.equal(small.startIndex, 0);
  assert.equal(small.endIndex, WATERFALL_VIRTUALIZE_THRESHOLD);

  const largeTop = computeWaterfallWindow(1000, 0, 600);
  assert.equal(largeTop.virtualized, true);
  assert.equal(largeTop.startIndex, 0);
  assert.ok(largeTop.endIndex < 100, `expected sliced window, got ${largeTop.endIndex}`);
  assert.equal(largeTop.totalHeight, 1000 * WATERFALL_ROW_HEIGHT);

  const largeMid = computeWaterfallWindow(1000, 500 * WATERFALL_ROW_HEIGHT, 600);
  assert.equal(largeMid.virtualized, true);
  assert.equal(largeMid.startIndex, 480);
  assert.equal(largeMid.offsetY, 480 * WATERFALL_ROW_HEIGHT);
  assert.ok(largeMid.endIndex > 520 && largeMid.endIndex < 560);
});
