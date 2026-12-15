import assert from "node:assert/strict";
import { describe, it } from "node:test";
import {
  computeAdaptiveColumnWidths,
  measureVisualChars,
  percentile90,
  type AdaptiveColumnSpec,
} from "../tableColumnLayout";

describe("tableColumnLayout", () => {
  it("weights CJK characters wider than ASCII characters", () => {
    assert.equal(measureVisualChars("abc"), 3);
    assert.ok(Math.abs(measureVisualChars("租户名") - 5.7) < 1e-4);
    assert.ok(Math.abs(measureVisualChars("  ACME 科技  ") - 8.8) < 1e-4);
    assert.equal(measureVisualChars("   "), 0);
  });

  it("computes deterministic P90 values", () => {
    assert.equal(percentile90([]), 0);
    assert.equal(percentile90([12]), 12);
    assert.equal(
      percentile90([10, 20, 30, 40, 50, 60, 70, 80, 90, 100]),
      90,
    );
    assert.equal(percentile90([100, 10, 50, 20, 30]), 100);
  });

  it("locks anchor columns and distributes surplus breathing room evenly across all data columns without horizontal overflow", () => {
    const specs: AdaptiveColumnSpec[] = [
      { id: "__select__", width: 40, headerChars: 0, sampleP90Chars: 0 },
      { id: "tenant_code", width: 124, headerChars: 7.6, sampleP90Chars: 8, mono: true },
      { id: "tenant_id", minWidth: 160, headerChars: 7.6, sampleP90Chars: 25, mono: true },
      { id: "name", minWidth: 160, headerChars: 3.8, sampleP90Chars: 30 },
      { id: "status", width: 88, headerChars: 3.8, sampleP90Chars: 4 },
      { id: "created_at", width: 164, headerChars: 7.6, sampleP90Chars: 19, mono: true },
      { id: "operations", width: 96, headerChars: 3.8, sampleP90Chars: 4 },
    ];

    const result = computeAdaptiveColumnWidths(specs, 1309);

    assert.equal(result.overflowsX, false);
    assert.equal(result.tableWidth, 1309);
    // Anchor columns stay strictly locked
    assert.equal(result.colWidths[0], 40);
    assert.equal(result.colWidths[6], 96);
    // Compact data columns receive uniform breathing room (status & created_at no longer cramped)
    const codeExtra = result.colWidths[1] - 124;
    const statusExtra = result.colWidths[4] - 88;
    const dateExtra = result.colWidths[5] - 164;
    assert.ok(statusExtra >= 40, `expected status breathing gutter >= 40, got ${statusExtra}`);
    assert.ok(Math.abs(codeExtra - statusExtra) <= 2);
    assert.ok(Math.abs(statusExtra - dateExtra) <= 2);
    // Fluid columns remain wider for longer content without ballooning into giant gaps
    assert.ok(result.colWidths[3] > result.colWidths[2]);
    assert.ok(result.colWidths[3] < 360, `expected name width < 360, got ${result.colWidths[3]}`);
    assert.equal(
      result.colWidths.reduce((a, b) => a + b, 0),
      1309,
    );
  });

  it("respects maxWidth cap on fluid columns while distributing leftover space cleanly", () => {
    const specs: AdaptiveColumnSpec[] = [
      { id: "code", width: 100, headerChars: 4, sampleP90Chars: 8 },
      { id: "shortFluid", minWidth: 120, maxWidth: 220, headerChars: 6, sampleP90Chars: 12 },
      { id: "longFluid", minWidth: 160, headerChars: 6, sampleP90Chars: 24 },
      { id: "operations", width: 100, headerChars: 4, sampleP90Chars: 4 },
    ];

    const result = computeAdaptiveColumnWidths(specs, 1200);
    assert.equal(result.overflowsX, false);
    assert.equal(result.colWidths[3], 100);
    assert.ok(result.colWidths[1] <= 220);
    assert.ok(result.colWidths[2] > result.colWidths[1]);
    assert.equal(
      result.colWidths.reduce((a, b) => a + b, 0),
      1200,
    );
  });

  it("distributes surplus equally when all data columns have fixed widths", () => {
    const specs: AdaptiveColumnSpec[] = [
      { id: "__select__", width: 40, headerChars: 0, sampleP90Chars: 0 },
      { id: "time", width: 164, headerChars: 4, sampleP90Chars: 19 },
      { id: "status", width: 96, headerChars: 4, sampleP90Chars: 4 },
      { id: "ip", width: 156, headerChars: 6, sampleP90Chars: 15 },
      { id: "operations", width: 68, headerChars: 4, sampleP90Chars: 4 },
    ];

    const result = computeAdaptiveColumnWidths(specs, 824);
    assert.equal(result.overflowsX, false);
    // 300px surplus split equally across 3 data columns = +100px each
    assert.deepEqual(result.colWidths, [40, 264, 196, 256, 68]);
  });

  it("activates horizontal overflow cleanly when container is narrower than minimum sum", () => {
    const specs: AdaptiveColumnSpec[] = [
      { id: "a", width: 200, headerChars: 4, sampleP90Chars: 10 },
      { id: "b", minWidth: 250, headerChars: 4, sampleP90Chars: 20 },
      { id: "c", width: 200, headerChars: 4, sampleP90Chars: 10 },
    ];

    const result = computeAdaptiveColumnWidths(specs, 500);
    assert.equal(result.overflowsX, true);
    assert.equal(result.tableWidth, 650);
    assert.deepEqual(result.colWidths, [200, 250, 200]);
  });

  it("gently squeezes non-anchor columns to avoid horizontal overflow on <=15% mild deficit", () => {
    const specs: AdaptiveColumnSpec[] = [
      { id: "__select__", width: 40, headerChars: 0, sampleP90Chars: 0 },
      { id: "a", width: 200, headerChars: 4, sampleP90Chars: 10 },
      { id: "b", width: 200, headerChars: 4, sampleP90Chars: 10 },
      { id: "c", width: 200, headerChars: 4, sampleP90Chars: 10 },
      { id: "operations", width: 96, headerChars: 4, sampleP90Chars: 4 },
    ];
    // totalMin = 736; container = 680 (~8.2% deficit <= 15%)
    const result = computeAdaptiveColumnWidths(specs, 680);
    assert.equal(result.overflowsX, false);
    assert.equal(result.tableWidth, 680);
    assert.equal(result.colWidths[0], 40);
    assert.equal(result.colWidths[4], 96);
    assert.equal(
      result.colWidths.reduce((sum, w) => sum + w, 0),
      680,
    );
  });

  it("locks __expand__ anchor and routes surplus away from maxWidth-capped compact columns to fluid columns", () => {
    const specs: AdaptiveColumnSpec[] = [
      { id: "__expand__", width: 36, headerChars: 0, sampleP90Chars: 0 },
      { id: "response_time", width: 152, maxWidth: 176, headerChars: 7.7, sampleP90Chars: 23, mono: true },
      { id: "status_code", width: 84, maxWidth: 96, headerChars: 7.7, sampleP90Chars: 3 },
      { id: "latency", width: 98, maxWidth: 112, headerChars: 7.7, sampleP90Chars: 8, mono: true },
      { id: "upstream_latency", width: 98, maxWidth: 112, headerChars: 9.6, sampleP90Chars: 8, mono: true },
      { id: "internal_latency", width: 98, maxWidth: 112, headerChars: 9.6, sampleP90Chars: 7, mono: true },
      { id: "party", minWidth: 108, maxWidth: 260, headerChars: 5.8, sampleP90Chars: 20 },
      { id: "channel", minWidth: 112, maxWidth: 320, headerChars: 5.8, sampleP90Chars: 22 },
      { id: "serial_no", width: 164, maxWidth: 184, headerChars: 7.7, sampleP90Chars: 19, mono: true },
      { id: "operations", width: 64, headerChars: 3.8, sampleP90Chars: 4 },
    ];

    // 1280px desktop viewport (~1072px table canvas): fits 10 columns with zero overflow & zero header clipping
    const narrow = computeAdaptiveColumnWidths(specs, 1072);
    assert.equal(narrow.overflowsX, false);
    assert.equal(narrow.colWidths[0], 36);
    assert.equal(narrow.colWidths[9], 64);
    assert.ok(narrow.colWidths[2] >= 84);
    assert.ok(narrow.colWidths[4] >= 98);
    assert.ok(narrow.colWidths[5] >= 98);
    assert.equal(narrow.colWidths.reduce((a, b) => a + b, 0), 1072);

    // 1600px wide viewport (~1336px table canvas): status_code & latency stay compact, fluid columns absorb surplus
    const wide = computeAdaptiveColumnWidths(specs, 1336);
    assert.equal(wide.overflowsX, false);
    assert.equal(wide.colWidths[0], 36);
    assert.ok(wide.colWidths[2] <= 96, `status_code should stay <= 96px, got ${wide.colWidths[2]}`);
    assert.ok(wide.colWidths[3] <= 112);
    assert.ok(wide.colWidths[4] <= 112);
    assert.ok(wide.colWidths[5] <= 112);
    assert.ok(wide.colWidths[7] > 200, `channel should expand on wide screens, got ${wide.colWidths[7]}`);
    assert.ok(wide.colWidths[8] <= 184, `middle-ellipsized serial_no stays compact <= 184px, got ${wide.colWidths[8]}`);
    assert.equal(wide.colWidths.reduce((a, b) => a + b, 0), 1336);
  });

  it("never shrinks compact columns below their header width minimum", () => {
    const specs: AdaptiveColumnSpec[] = [
      { id: "status_code", width: 64, maxWidth: 80, headerChars: 7.7, sampleP90Chars: 3 },
      { id: "upstream_latency", width: 80, maxWidth: 90, headerChars: 9.6, sampleP90Chars: 8, mono: true },
      { id: "tenant", minWidth: 160, headerChars: 5.8, sampleP90Chars: 24 },
      { id: "operations", width: 64, headerChars: 3.8, sampleP90Chars: 4 },
    ];
    const result = computeAdaptiveColumnWidths(specs, 440);
    assert.equal(result.overflowsX, false);
    // status_code headerMin = ceil(7.7*7.2 + 28) = 84; upstream_latency headerMin = ceil(9.6*7.2 + 28) = 98
    assert.ok(result.colWidths[0] >= 84, `status_code header clipped: ${result.colWidths[0]}`);
    assert.ok(result.colWidths[1] >= 98, `upstream_latency header clipped: ${result.colWidths[1]}`);
  });
});
