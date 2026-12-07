import assert from "node:assert/strict";
import { test } from "node:test";
import {
  countGreptimeDedupedOccurrences,
  filterMiddlewareChartsByService,
  getInfraCharts,
  GREPTIME_DEDUPED_METRICS,
  infraChartMetrics,
} from "../infra-charts";

test("Greptime write/query charts appear exactly once (pipeline only)", () => {
  const counts = countGreptimeDedupedOccurrences();
  for (const metric of GREPTIME_DEDUPED_METRICS) {
    assert.equal(counts[metric], 1, metric);
  }
  const pipeline = new Set(infraChartMetrics("pipeline"));
  const middleware = new Set(infraChartMetrics("middleware"));
  const hosts = new Set(infraChartMetrics("hosts"));
  for (const metric of GREPTIME_DEDUPED_METRICS) {
    assert.ok(pipeline.has(metric), `pipeline has ${metric}`);
    assert.ok(!middleware.has(metric), `middleware must not have ${metric}`);
    assert.ok(!hosts.has(metric), `hosts must not have ${metric}`);
  }
});

test("middleware keeps greptime memory but not write/query", () => {
  const metrics = infraChartMetrics("middleware");
  assert.ok(metrics.includes("greptime_memory_usage_mb"));
  assert.ok(!metrics.includes("greptime_write_rows"));
  assert.ok(!metrics.includes("greptime_promql_query_p99_ms"));
});

test("hosts container metrics are marked remapContainers", () => {
  const hosts = getInfraCharts("hosts");
  const container = hosts.filter((c) => c.metric.startsWith("container_"));
  assert.ok(container.length >= 1);
  for (const chart of container) {
    assert.equal(chart.remapContainers, true, chart.metric);
  }
});

test("filterMiddlewareChartsByService filters charts when a middleware hexagon is selected", () => {
  const base = getInfraCharts("middleware");
  const pg = filterMiddlewareChartsByService(base, "postgres");
  assert.ok(pg.length > 0 && pg.every((c) => c.metric.startsWith("pg_")));

  const redis = filterMiddlewareChartsByService(base, "redis");
  assert.ok(redis.length > 0 && redis.every((c) => c.metric.startsWith("redis_")));

  const vector = filterMiddlewareChartsByService(base, "vector");
  assert.ok(vector.length > 0 && vector.every((c) => c.metric.startsWith("vector_")));

  const cadvisor = filterMiddlewareChartsByService(base, "cadvisor");
  assert.ok(
    cadvisor.length > 0 && cadvisor.every((c) => c.metric.startsWith("container_")),
  );

  assert.equal(filterMiddlewareChartsByService(base, null).length, base.length);
});
