import { useEffect, useMemo, useRef, useState } from "react";
import { Cpu, Gauge, HardDrive, MemoryStick } from "lucide-react";
import {
  ChartCard,
  MetricSeriesChart,
  isMetricSeriesEmpty,
} from "@/components/charts";
import { StatCard } from "@/components/ui";
import { fetchMetricTimeseries } from "@/api/monitoring";
import { useT } from "@/locales";
import type { MetricSeries } from "@/types/api/monitoring";
import { withContainerDisplayName } from "@/utils/ops/container-name";
import {
  filterMiddlewareChartsByService,
  getInfraCharts,
  type InfraChartDef,
  type InfraChartTab,
  type MiddlewareGroupId,
} from "@/utils/ops/infra-charts";
import { aggregateLastMetricValue } from "@/utils/ops/metric-series";
import { resolveRange, type TimeRangeValue } from "@/utils/ops/time-range";
import { resolveStep } from "../shared/opsHelpers";

const FETCH_CONCURRENCY = 4;

const MIDDLEWARE_GROUP_ORDER: readonly MiddlewareGroupId[] = [
  "postgres",
  "redis",
  "clickhouse",
  "redpanda",
  "greptime",
  "vector",
];

export interface InfraMetricsPanelProps {
  tab: InfraChartTab;
  noteKey: string;
  timeRange: TimeRangeValue;
  reloadTick: number;
  silentTick?: number;
  selectedService?: string | null;
}

export function InfraMetricsPanel({
  tab,
  noteKey: _noteKey,
  timeRange,
  reloadTick,
  silentTick = 0,
  selectedService,
}: InfraMetricsPanelProps) {
  const { t } = useT();
  const charts = useMemo(() => {
    const base = getInfraCharts(tab);
    return tab === "middleware"
      ? filterMiddlewareChartsByService(base, selectedService)
      : base;
  }, [tab, selectedService]);
  const [loadingMetrics, setLoadingMetrics] = useState<ReadonlySet<string>>(
    () => new Set(),
  );
  const [seriesMap, setSeriesMap] = useState<
    Record<string, MetricSeries | null>
  >({});
  const seqRef = useRef(0);
  const lastHardKeyRef = useRef("");
  const lastSilentTickRef = useRef(silentTick);
  const busyRef = useRef(false);
  busyRef.current = loadingMetrics.size > 0;
  const [liveWindow, setLiveWindow] = useState(() => ({
    start: timeRange.start,
    end: timeRange.end,
  }));

  useEffect(() => {
    setLiveWindow({ start: timeRange.start, end: timeRange.end });
  }, [timeRange.start, timeRange.end]);

  const chartWindow = liveWindow;

  useEffect(() => {
    const hardKey = `${tab}|${selectedService ?? ""}|${timeRange.preset}|${timeRange.start}|${timeRange.end}|${reloadTick}`;
    const isSilent =
      hardKey === lastHardKeyRef.current &&
      silentTick !== lastSilentTickRef.current;
    lastHardKeyRef.current = hardKey;
    lastSilentTickRef.current = silentTick;
    if (isSilent && busyRef.current) return;

    const mine = ++seqRef.current;
    const ctrl = new AbortController();
    const fresh = resolveRange(timeRange);
    const step = resolveStep(Math.max(60, fresh.end - fresh.start));
    if (!isSilent) {
      setLoadingMetrics(new Set(charts.map((c) => c.metric)));
    }

    let cursor = 0;
    const accumulated: Record<string, MetricSeries | null> = {};
    const pendingSet = new Set(charts.map((c) => c.metric));

    const flushProgress = (finalFlush = false) => {
      if (mine !== seqRef.current || ctrl.signal.aborted) return;
      if (isSilent) {
        if (!finalFlush) return;
        setSeriesMap((prev) => {
          const next = { ...prev };
          for (const [k, v] of Object.entries(accumulated)) {
            if (v !== null) next[k] = v;
          }
          return next;
        });
        setLiveWindow({ start: fresh.start, end: fresh.end });
        setLoadingMetrics((prev) => (prev.size ? new Set() : prev));
        return;
      }
      setSeriesMap({ ...accumulated });
      setLoadingMetrics(new Set(pendingSet));
      setLiveWindow({ start: fresh.start, end: fresh.end });
    };

    const worker = async () => {
      let completedInWorker = 0;
      while (cursor < charts.length && !ctrl.signal.aborted) {
        const idx = cursor++;
        const def = charts[idx];
        if (!def) break;
        try {
          const data = await fetchMetricTimeseries(
            {
              metric: def.metric,
              start: fresh.start,
              end: fresh.end,
              step,
            },
            ctrl.signal,
          );
          if (!data) {
            accumulated[def.metric] = null;
          } else if (def.remapContainers && data.series?.length) {
            accumulated[def.metric] = {
              ...data,
              series: withContainerDisplayName(data.series),
            };
          } else {
            accumulated[def.metric] = data;
          }
        } catch {
          accumulated[def.metric] = null;
        }
        pendingSet.delete(def.metric);
        completedInWorker += 1;
        if (!isSilent && (idx < FETCH_CONCURRENCY || completedInWorker % 2 === 0)) {
          flushProgress(false);
        }
      }
    };

    void Promise.all(
      Array.from(
        { length: Math.min(FETCH_CONCURRENCY, charts.length) },
        () => worker(),
      ),
    ).then(() => {
      flushProgress(true);
    });

    return () => ctrl.abort();
  }, [charts, tab, selectedService, timeRange, reloadTick, silentTick]);

  const renderChartGrid = (items: readonly InfraChartDef[]) => (
    <div className="grid grid-cols-1 gap-4 lg:grid-cols-2">
      {items.map((chart) => {
        const data = seriesMap[chart.metric] ?? null;
        const isChartLoading = loadingMetrics.has(chart.metric);
        const empty = !isChartLoading && isMetricSeriesEmpty(data);
        return (
          <ChartCard
            key={chart.metric}
            title={t(chart.title)}
            loading={isChartLoading}
            empty={empty}
            emptyText={t("ops.charts.empty")}
            height={220}
          >
            <MetricSeriesChart
              series={data}
              window={chartWindow}
              height={220}
            />
          </ChartCard>
        );
      })}
    </div>
  );

  if (tab === "hosts") {
    const hostCharts = charts.filter((c) => !c.remapContainers);
    const containerCharts = charts.filter((c) => Boolean(c.remapContainers));
    const cpuPeak = aggregateLastMetricValue(
      seriesMap.host_cpu_usage_ratio,
      "max",
    );
    const memPeak = aggregateLastMetricValue(
      seriesMap.host_memory_usage_ratio,
      "max",
    );
    const fsPeak = aggregateLastMetricValue(
      seriesMap.host_filesystem_usage_ratio,
      "max",
    );
    const loadPeak = aggregateLastMetricValue(seriesMap.host_load1, "max");
    const fmtPct = (v: number | null) =>
      v === null ? "—" : `${(v <= 1 ? v * 100 : v).toFixed(1)}%`;

    return (
      <div className="min-w-0 space-y-5">
        <div className="grid grid-cols-2 gap-3 lg:grid-cols-4">
          <StatCard
            label={t("ops.infra.sections.hostCpuPeak")}
            value={fmtPct(cpuPeak)}
            icon={<Cpu className="h-4 w-4" />}
            iconTone="primary"
          />
          <StatCard
            label={t("ops.infra.sections.hostMemPeak")}
            value={fmtPct(memPeak)}
            icon={<MemoryStick className="h-4 w-4" />}
            iconTone="success"
          />
          <StatCard
            label={t("ops.infra.sections.hostDiskPeak")}
            value={fmtPct(fsPeak)}
            icon={<HardDrive className="h-4 w-4" />}
            iconTone="warning"
          />
          <StatCard
            label={t("ops.infra.sections.hostLoadPeak")}
            value={loadPeak === null ? "—" : loadPeak.toFixed(2)}
            icon={<Gauge className="h-4 w-4" />}
            iconTone="primary"
          />
        </div>

        <section className="space-y-3">
          <h3 className="text-xs font-semibold uppercase tracking-wide text-muted-foreground">
            {t("ops.infra.sections.hostResources")}
          </h3>
          {renderChartGrid(hostCharts)}
        </section>

        <section className="space-y-3">
          <h3 className="text-xs font-semibold uppercase tracking-wide text-muted-foreground">
            {t("ops.infra.sections.containerResources")}
          </h3>
          {renderChartGrid(containerCharts)}
        </section>
      </div>
    );
  }

  if (tab === "middleware" && !selectedService) {
    const grouped = MIDDLEWARE_GROUP_ORDER.map((groupId) => ({
      groupId,
      items: charts.filter((c) => c.group === groupId),
    })).filter((g) => g.items.length > 0);
    return (
      <div className="min-w-0 space-y-5">
        {grouped.map(({ groupId, items }) => (
          <section key={groupId} className="space-y-3">
            <h3 className="text-xs font-semibold uppercase tracking-wide text-muted-foreground">
              {t(`ops.infra.groups.${groupId}`)}
            </h3>
            {renderChartGrid(items)}
          </section>
        ))}
      </div>
    );
  }

  return <div className="min-w-0">{renderChartGrid(charts)}</div>;
}
