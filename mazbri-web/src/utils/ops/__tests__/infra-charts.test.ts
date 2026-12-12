import assert from "node:assert/strict";
import { test } from "node:test";
import {
  countGreptimeDedupedOccurrences,
  filterMiddlewareChartsByService,
  getInfraCharts,
  GREPTIME_DEDUPED_METRICS,
  infraChartMetrics,
} from "../infra-charts";

test("Greptime write/query charts appear exactly once (middleware only)", () => {
  const counts = countGreptimeDedupedOccurrences();
  for (const metric of GREPTIME_DEDUPED_METRICS) {
    assert.equal(counts[metric], 1, metric);
  }
  const middleware = new Set(infraChartMetrics("middleware"));
  const hosts = new Set(infraChartMetrics("hosts"));
  for (const metric of GREPTIME_DEDUPED_METRICS) {
    assert.ok(middleware.has(metric), `middleware has ${metric}`);
    assert.ok(!hosts.has(metric), `hosts must not have ${metric}`);
  }
});

test("middleware includes unified storage and pipeline charts for each component", () => {
  const base = getInfraCharts("middleware");
  const gt = filterMiddlewareChartsByService(base, "greptime");
  assert.ok(gt.some((c) => c.metric === "greptime_memory_usage_mb"));
  assert.ok(gt.some((c) => c.metric === "greptime_write_rows"));
  assert.ok(gt.some((c) => c.metric === "greptime_promql_query_p99_ms"));

  const ch = filterMiddlewareChartsByService(base, "clickhouse");
  assert.ok(ch.some((c) => c.metric === "clickhouse_disk_usage_ratio"));
  assert.ok(ch.some((c) => c.metric === "clickhouse_inserted_rows"));

  const rp = filterMiddlewareChartsByService(base, "redpanda");
  assert.ok(rp.some((c) => c.metric === "redpanda_partitions"));
  assert.ok(rp.some((c) => c.metric === "redpanda_consumer_lag"));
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
  assert.ok(
    vector.length > 0 &&
      vector.every(
        (c) =>
          c.metric.startsWith("vector_") ||
          c.metric === "pipeline_freshness_seconds",
      ),
  );

  const cadvisor = filterMiddlewareChartsByService(base, "cadvisor");
  assert.ok(
    cadvisor.length > 0 && cadvisor.every((c) => c.metric.startsWith("container_")),
  );

  assert.equal(filterMiddlewareChartsByService(base, null).length, base.length);
});
