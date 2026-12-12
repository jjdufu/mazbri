import assert from "node:assert/strict";
import { test } from "node:test";
import {
  AUTO_REFRESH_INTERVALS,
  DEFAULT_AUTO_REFRESH_INTERVAL,
  autoRefreshIntervalMs,
  parseAutoRefreshInterval,
} from "../useSilentPoll";

test("auto refresh defaults to off and validates persisted values", () => {
  assert.equal(DEFAULT_AUTO_REFRESH_INTERVAL, "off");
  assert.deepEqual(AUTO_REFRESH_INTERVALS, ["off", "15", "30"]);
  assert.equal(parseAutoRefreshInterval(null), "off");
  assert.equal(parseAutoRefreshInterval(undefined), "off");
  assert.equal(parseAutoRefreshInterval("invalid"), "off");
  assert.equal(parseAutoRefreshInterval("off"), "off");
  assert.equal(parseAutoRefreshInterval("15"), "15");
  assert.equal(parseAutoRefreshInterval("30"), "30");
});

test("autoRefreshIntervalMs returns null for off and milliseconds otherwise", () => {
  assert.equal(autoRefreshIntervalMs("off"), null);
  assert.equal(autoRefreshIntervalMs("15"), 15_000);
  assert.equal(autoRefreshIntervalMs("30"), 30_000);
});
