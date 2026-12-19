import assert from "node:assert/strict";
import { test } from "node:test";
import {
  DEFAULT_TIME_RANGE_PRESET,
  clampTimeRangeToRetention,
  defaultTimeRange,
  formatAxisTime,
  formatClockHm,
  resolveRange,
  resolveRetentionRange,
  retentionMinDateYmd,
  shouldSyncTimeRangeUrl,
  PRESET_SECONDS,
  rangeFromQuery,
  sameRange,
} from "../time-range";

test("rangeFromQuery reads Unix seconds from the route query", () => {
  const r = rangeFromQuery({
    tr_preset: "custom",
    tr_start: "1793504100",
    tr_end: "1793505000",
  });
  assert.deepEqual(r, { preset: "custom", start: 1793504100, end: 1793505000 });
});

test("rangeFromQuery rejects NaN, inverted or unknown presets", () => {
  assert.equal(rangeFromQuery({ tr_preset: "custom", tr_start: "1", tr_end: "NaN" }), null);
  assert.equal(rangeFromQuery({ tr_preset: "custom", tr_start: "5", tr_end: "4" }), null);
  assert.equal(rangeFromQuery({ tr_preset: "2h", tr_start: "1", tr_end: "4" }), null);
  assert.equal(rangeFromQuery({}), null);
});

test("sameRange compares preset and bounds", () => {
  const v = { preset: "custom" as const, start: 1, end: 2 };
  assert.ok(sameRange(v, { ...v }));
  assert.ok(!sameRange(v, { ...v, end: 3 }));
  assert.ok(!sameRange(null, v));
});

test("defaultTimeRange defaults to 15m and honors explicit preset seconds", () => {
  const before = Math.floor(Date.now() / 1000);
  const defRange = defaultTimeRange();
  const range = defaultTimeRange("1h");
  const after = Math.floor(Date.now() / 1000);
  assert.equal(DEFAULT_TIME_RANGE_PRESET, "15m");
  assert.equal(defRange.preset, "15m");
  assert.equal(defRange.end - defRange.start, PRESET_SECONDS["15m"]);
  assert.equal(range.preset, "1h");
  assert.ok(range.end >= before && range.end <= after);
  assert.equal(range.end - range.start, PRESET_SECONDS["1h"]);
});

test("formatClockHm renders Asia/Shanghai wall clock", () => {
  // 2024-01-01T00:05:00Z → 08:05 (UTC+8)
  assert.equal(formatClockHm(1704067500), "08:05");
});

test("formatAxisTime adds the date only for windows over 24h", () => {
  assert.equal(formatAxisTime(1704067500_000, 3600), "08:05");
  assert.equal(formatAxisTime(1704067500_000, 7 * 86400), "01-01 08:05");
});

test("resolveRange rolls presets to now and keeps custom ranges", () => {
  const rolled = resolveRange({ preset: "6h", start: 1, end: 2 }, 100_000);
  assert.deepEqual(rolled, { preset: "6h", start: 100_000 - 6 * 3600, end: 100_000 });
  const short = resolveRange({ preset: "5m", start: 1, end: 2 }, 100_000);
  assert.deepEqual(short, { preset: "5m", start: 100_000 - 300, end: 100_000 });
  const mid = resolveRange({ preset: "30m", start: 1, end: 2 }, 100_000);
  assert.deepEqual(mid, { preset: "30m", start: 100_000 - 1800, end: 100_000 });
  const custom = { preset: "custom" as const, start: 10, end: 500 };
  assert.deepEqual(resolveRange(custom, 100_000), custom);
});

test("clampTimeRangeToRetention keeps valid presets and clamps expired ranges", () => {
  const now = 2_000_000_000;
  const ok7d = { preset: "7d" as const, start: now - PRESET_SECONDS["7d"], end: now };
  assert.deepEqual(clampTimeRangeToRetention(ok7d, 7, now), ok7d);

  const clamped30d = clampTimeRangeToRetention(
    { preset: "30d", start: now - PRESET_SECONDS["30d"], end: now },
    7,
    now,
  );
  assert.deepEqual(clamped30d, {
    preset: "7d",
    start: now - PRESET_SECONDS["7d"],
    end: now,
  });

  const clampedForTraces = clampTimeRangeToRetention(ok7d, 3, now);
  assert.deepEqual(clampedForTraces, {
    preset: "3d",
    start: now - PRESET_SECONDS["3d"],
    end: now,
  });

  const partialCustom = clampTimeRangeToRetention(
    { preset: "custom", start: now - 10 * 86400, end: now - 86400 },
    7,
    now,
  );
  assert.deepEqual(partialCustom, {
    preset: "custom",
    start: now - 7 * 86400,
    end: now - 86400,
  });

  const expiredCustom = clampTimeRangeToRetention(
    { preset: "custom", start: now - 20 * 86400, end: now - 10 * 86400 },
    7,
    now,
  );
  assert.deepEqual(expiredCustom, {
    preset: "7d",
    start: now - PRESET_SECONDS["7d"],
    end: now,
  });
});

test("clampTimeRangeToRetention rolls forward stale valid presets and clamps over-span custom ranges", () => {
  const now = 2_000_000_000;
  const stale7d = {
    preset: "7d" as const,
    start: now - PRESET_SECONDS["7d"] - 180,
    end: now - 180,
  };
  const expected7d = {
    preset: "7d" as const,
    start: now - PRESET_SECONDS["7d"],
    end: now,
  };
  assert.deepEqual(clampTimeRangeToRetention(stale7d, 7, now), expected7d);
  assert.deepEqual(resolveRetentionRange(stale7d, 7, now), expected7d);

  const stale15m = {
    preset: "15m" as const,
    start: now - 900 - 300,
    end: now - 300,
  };
  assert.deepEqual(resolveRetentionRange(stale15m, 7, now), {
    preset: "15m",
    start: now - 900,
    end: now,
  });

  const overSpanCustom = clampTimeRangeToRetention(
    { preset: "custom", start: now - 2 * 86400, end: now + 2 * 86400 },
    3,
    now,
  );
  assert.deepEqual(overSpanCustom, {
    preset: "custom",
    start: now - 86400,
    end: now + 2 * 86400,
  });
  assert.equal(overSpanCustom.end - overSpanCustom.start, 3 * 86400);
});

test("shouldSyncTimeRangeUrl is fixed-point idempotent across seconds including narrow boundary windows", () => {
  const now = 2_000_000_000;
  const range7d = { preset: "7d" as const, start: now - PRESET_SECONDS["7d"], end: now };
  assert.equal(shouldSyncTimeRangeUrl(range7d, 3, now), true);

  const clamped3d = clampTimeRangeToRetention(range7d, 3, now);
  assert.equal(shouldSyncTimeRangeUrl(clamped3d, 3, now), false);
  assert.equal(shouldSyncTimeRangeUrl(clamped3d, 3, now + 1), false);
  assert.equal(shouldSyncTimeRangeUrl(clamped3d, 3, now + 300), false);

  const partialCustom = clampTimeRangeToRetention(
    { preset: "custom", start: now - 10 * 86400, end: now - 86400 },
    3,
    now,
  );
  assert.equal(shouldSyncTimeRangeUrl(partialCustom, 3, now), false);
  assert.equal(shouldSyncTimeRangeUrl(partialCustom, 3, now + 1), false);
  assert.equal(shouldSyncTimeRangeUrl(partialCustom, 3, now + 30), false);
  assert.equal(shouldSyncTimeRangeUrl(partialCustom, 3, now + 31), true);

  const nearExpiryNarrowCustom = clampTimeRangeToRetention(
    { preset: "custom", start: now - 5 * 86400, end: now - 3 * 86400 + 1 },
    3,
    now,
  );
  assert.equal(shouldSyncTimeRangeUrl(nearExpiryNarrowCustom, 3, now), false);
  assert.equal(shouldSyncTimeRangeUrl(nearExpiryNarrowCustom, 3, now + 1), false);
  assert.equal(shouldSyncTimeRangeUrl(nearExpiryNarrowCustom, 3, now + 30), false);
  assert.equal(shouldSyncTimeRangeUrl(nearExpiryNarrowCustom, 3, now + 31), true);
});

test("retentionMinDateYmd returns Asia/Shanghai YYYY-MM-DD minus retention days", () => {
  // 2026-04-15T04:00:00Z → 2026-04-15 12:00 Asia/Shanghai; minus 7d → 2026-04-08
  const ms = Date.UTC(2026, 3, 15, 4, 0, 0);
  assert.equal(retentionMinDateYmd(7, ms), "2026-04-08");
  assert.equal(retentionMinDateYmd(3, ms), "2026-04-12");
});

