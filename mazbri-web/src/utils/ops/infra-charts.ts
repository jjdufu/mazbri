/** 基础设施监控页图表配置：中间件含存储与采集链路，Greptime 指标仅出现一次。 */

export type InfraChartTab = "middleware" | "hosts";

export type MiddlewareGroupId =
  | "postgres"
  | "redis"
  | "clickhouse"
  | "redpanda"
  | "greptime"
  | "vector";

export interface InfraChartDef {
  metric: string;
  /** i18n key under ops.infra.charts.* */
  title: string;
  /** hosts 容器类指标需要显示名重映射 */
  remapContainers?: boolean;
  /** middleware 归属组件分组 */
  group?: MiddlewareGroupId;
}

const MIDDLEWARE_CHARTS: readonly InfraChartDef[] = [
  { metric: "pg_up", title: "ops.infra.charts.pgUp", group: "postgres" },
  { metric: "pg_connections", title: "ops.infra.charts.pgConn", group: "postgres" },
  { metric: "pg_max_connections", title: "ops.infra.charts.pgMaxConn", group: "postgres" },
  { metric: "pg_tps", title: "ops.infra.charts.pgTps", group: "postgres" },
  { metric: "pg_cache_hit_ratio", title: "ops.infra.charts.pgCache", group: "postgres" },
  { metric: "pg_deadlocks", title: "ops.infra.charts.pgDeadlocks", group: "postgres" },
  { metric: "pg_slow_query_seconds", title: "ops.infra.charts.pgSlow", group: "postgres" },
  { metric: "pg_database_size_mb", title: "ops.infra.charts.pgSize", group: "postgres" },
  { metric: "redis_up", title: "ops.infra.charts.redisUp", group: "redis" },
  { metric: "redis_memory_mb", title: "ops.infra.charts.redisMem", group: "redis" },
  { metric: "redis_hit_ratio", title: "ops.infra.charts.redisHit", group: "redis" },
  { metric: "redis_commands", title: "ops.infra.charts.redisCmds", group: "redis" },
  { metric: "redis_connected_clients", title: "ops.infra.charts.redisConn", group: "redis" },
  { metric: "redis_evicted_keys", title: "ops.infra.charts.redisEvict", group: "redis" },
  { metric: "redis_keyspace_keys", title: "ops.infra.charts.redisKeys", group: "redis" },
  { metric: "clickhouse_disk_usage_ratio", title: "ops.infra.charts.chDisk", group: "clickhouse" },
  { metric: "clickhouse_inserted_rows", title: "ops.infra.charts.chInsert", group: "clickhouse" },
  { metric: "clickhouse_kafka_errors", title: "ops.infra.charts.chKafkaErrors", group: "clickhouse" },
  { metric: "clickhouse_parts_active", title: "ops.infra.charts.chParts", group: "clickhouse" },
  { metric: "clickhouse_merges", title: "ops.infra.charts.chMerges", group: "clickhouse" },
  { metric: "clickhouse_query_time_ms", title: "ops.infra.charts.chQuery", group: "clickhouse" },
  { metric: "redpanda_partitions", title: "ops.infra.charts.rpParts", group: "redpanda" },
  { metric: "redpanda_under_replicated", title: "ops.infra.charts.rpUnder", group: "redpanda" },
  { metric: "redpanda_disk_free_bytes", title: "ops.infra.charts.rpDisk", group: "redpanda" },
  { metric: "redpanda_topic_bytes", title: "ops.infra.charts.redpandaBytes", group: "redpanda" },
  { metric: "redpanda_consumer_lag", title: "ops.infra.charts.redpandaLag", group: "redpanda" },
  { metric: "greptime_memory_usage_mb", title: "ops.infra.charts.gtMem", group: "greptime" },
  { metric: "greptime_write_rows", title: "ops.infra.charts.gtWrite", group: "greptime" },
  { metric: "greptime_promql_query_p99_ms", title: "ops.infra.charts.gtQuery", group: "greptime" },
  { metric: "pipeline_freshness_seconds", title: "ops.infra.charts.pipelineFreshness", group: "vector" },
  { metric: "vector_events_received", title: "ops.infra.charts.vectorReceived", group: "vector" },
  { metric: "vector_events_sent", title: "ops.infra.charts.vectorSent", group: "vector" },
  { metric: "vector_component_errors", title: "ops.infra.charts.vectorErrors", group: "vector" },
  { metric: "vector_buffer_usage_ratio", title: "ops.infra.charts.vectorBuffer", group: "vector" },
] as const;

const HOSTS_CHARTS: readonly InfraChartDef[] = [
  { metric: "host_cpu_usage_ratio", title: "ops.infra.charts.hostCpu" },
  { metric: "host_load1", title: "ops.infra.charts.hostLoad" },
  { metric: "host_memory_usage_ratio", title: "ops.infra.charts.hostMem" },
  { metric: "host_filesystem_usage_ratio", title: "ops.infra.charts.hostFs" },
  { metric: "host_disk_read_bytes", title: "ops.infra.charts.hostDiskRead" },
  { metric: "host_disk_write_bytes", title: "ops.infra.charts.hostDiskWrite" },
  { metric: "host_network_rx_bytes", title: "ops.infra.charts.hostNetRx" },
  { metric: "host_network_tx_bytes", title: "ops.infra.charts.hostNetTx" },
  { metric: "container_cpu_cores", title: "ops.infra.charts.ctrCpu", remapContainers: true },
  { metric: "container_memory_mb", title: "ops.infra.charts.ctrMem", remapContainers: true },
  { metric: "container_restarts", title: "ops.infra.charts.ctrRestarts", remapContainers: true },
  { metric: "container_oom_events", title: "ops.infra.charts.ctrOom", remapContainers: true },
  { metric: "container_network_rx_bytes", title: "ops.infra.charts.ctrNetRx", remapContainers: true },
  { metric: "container_network_tx_bytes", title: "ops.infra.charts.ctrNetTx", remapContainers: true },
] as const;

const BY_TAB: Record<InfraChartTab, readonly InfraChartDef[]> = {
  middleware: MIDDLEWARE_CHARTS,
  hosts: HOSTS_CHARTS,
};

/** Greptime 写入行数 / PromQL P99：整站 infra 配置只允许出现一次。 */
export const GREPTIME_DEDUPED_METRICS = [
  "greptime_write_rows",
  "greptime_promql_query_p99_ms",
] as const;

export function getInfraCharts(tab: InfraChartTab): readonly InfraChartDef[] {
  return BY_TAB[tab];
}

export function infraChartMetrics(tab: InfraChartTab): string[] {
  return getInfraCharts(tab).map((c) => c.metric);
}

/** 返回各 Tab 中出现 GREPTIME_DEDUPED_METRICS 的次数（验收用）。 */
export function countGreptimeDedupedOccurrences(): Record<
  (typeof GREPTIME_DEDUPED_METRICS)[number],
  number
> {
  const counts = {
    greptime_write_rows: 0,
    greptime_promql_query_p99_ms: 0,
  };
  for (const tab of Object.keys(BY_TAB) as InfraChartTab[]) {
    for (const chart of BY_TAB[tab]) {
      if (chart.metric === "greptime_write_rows") {
        counts.greptime_write_rows += 1;
      }
      if (chart.metric === "greptime_promql_query_p99_ms") {
        counts.greptime_promql_query_p99_ms += 1;
      }
    }
  }
  return counts;
}

const SERVICE_METRIC_PREFIX_MAP: Record<string, readonly string[]> = {
  postgres: ["pg_"],
  postgresql: ["pg_"],
  pg: ["pg_"],
  redis: ["redis_"],
  clickhouse: ["clickhouse_"],
  redpanda: ["redpanda_"],
  kafka: ["redpanda_"],
  greptime: ["greptime_"],
  greptimedb: ["greptime_"],
  vector: ["vector_", "pipeline_freshness_"],
};

export function filterMiddlewareChartsByService(
  charts: readonly InfraChartDef[],
  service: string | null | undefined,
): readonly InfraChartDef[] {
  const key = (service ?? "").trim().toLowerCase().replace(/^mazbri-/, "");
  if (!key) return charts;
  if (key === "cadvisor") {
    return HOSTS_CHARTS.filter((c) => c.metric.startsWith("container_"));
  }
  const prefixes = SERVICE_METRIC_PREFIX_MAP[key] ?? [`${key}_`];
  const matched = charts.filter((c) =>
    prefixes.some((prefix) => c.metric.startsWith(prefix)),
  );
  return matched.length > 0 ? matched : charts;
}
