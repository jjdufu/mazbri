import React, { useEffect, useMemo, useRef, useState } from "react";
import {
  ChartCard,
  MetricSeriesChart,
  isMetricSeriesEmpty,
} from "@/components/charts";
import { fetchMetricTimeseries } from "@/api/monitoring";
import { useT } from "@/locales";
import type { MetricSeries } from "@/types/api/monitoring";
import { withContainerDisplayName } from "@/utils/ops/container-name";
import {
  filterMiddlewareChartsByService,
  getInfraCharts,
  type InfraChartTab,
} from "@/utils/ops/infra-charts";
import type { TimeRangeValue } from "@/utils/ops/time-range";
import { resolveStep } from "../shared/opsHelpers";

const FETCH_CONCURRENCY = 4;

export interface InfraMetricsPanelProps {
  tab: InfraChartTab;
  noteKey: string;
  timeRange: TimeRangeValue;
  reloadTick: number;
  selectedService?: string | null;
}

export function InfraMetricsPanel({
  tab,
  noteKey: _noteKey,
  timeRange,
  reloadTick,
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

  const chartWindow = useMemo(
    () => ({ start: timeRange.start, end: timeRange.end }),
    [timeRange.start, timeRange.end],
  );

  useEffect(() => {
    const mine = ++seqRef.current;
    const ctrl = new AbortController();
    const step = resolveStep(Math.max(60, timeRange.end - timeRange.start));
    setLoadingMetrics(new Set(charts.map((c) => c.metric)));

    let cursor = 0;
    const accumulated: Record<string, MetricSeries | null> = {};
    const pendingSet = new Set(charts.map((c) => c.metric));

    const flushProgress = () => {
      if (mine !== seqRef.current || ctrl.signal.aborted) return;
      setSeriesMap({ ...accumulated });
      setLoadingMetrics(new Set(pendingSet));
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
              start: timeRange.start,
              end: timeRange.end,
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
        if (idx < FETCH_CONCURRENCY || completedInWorker % 2 === 0) {
          flushProgress();
        }
      }
    };

    void Promise.all(
      Array.from(
        { length: Math.min(FETCH_CONCURRENCY, charts.length) },
        () => worker(),
      ),
    ).then(() => {
      flushProgress();
    });

    return () => ctrl.abort();
  }, [charts, timeRange.start, timeRange.end, reloadTick]);

  return (
    <div className="min-w-0">
      <div className="grid grid-cols-1 gap-4 lg:grid-cols-2">
        {charts.map((chart) => {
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
    </div>
  );
}
