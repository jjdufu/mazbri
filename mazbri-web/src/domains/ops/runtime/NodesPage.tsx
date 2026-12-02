import React, { useEffect, useMemo, useRef, useState } from "react";
import { fetchMetricTimeseries } from "@/api/monitoring";
import { fetchOpsChanges, type ChangeEvent } from "@/api/opsChanges";
import {
  ChartCard,
  MetricSeriesChart,
  isMetricSeriesEmpty,
} from "@/components/charts";
import { PageHeaderActions } from "@/components/layout";
import { LazyMountSection } from "@/components/ui";
import { useT } from "@/locales";
import type { MetricSeries } from "@/types/api/monitoring";
import {
  buildChangeAnnotations,
  normalizeChangeEvents,
  takeChangeTop,
} from "@/utils/ops/changes";
import { OpsTimeBar } from "../shared/OpsTimeBar";
import {
  resolveStep,
  useOpsRole,
  useOpsTimeRangeUrl,
} from "../shared/opsHelpers";
import { HealthPanel } from "./HealthPanel";

export function NodesPage() {
  const { t } = useT();
  const { isBiz } = useOpsRole();
  const { timeRange, setTimeRange } = useOpsTimeRangeUrl("1h");
  const [reloadTick, setReloadTick] = useState(0);

  const [cpLoading, setCpLoading] = useState(false);
  const [routeSeries, setRouteSeries] = useState<MetricSeries | null>(null);
  const [publishSeries, setPublishSeries] = useState<MetricSeries | null>(null);
  const [changeEvents, setChangeEvents] = useState<ChangeEvent[]>([]);
  const cpSeqRef = useRef(0);

  const chartWindow = useMemo(
    () => ({ start: timeRange.start, end: timeRange.end }),
    [timeRange.start, timeRange.end],
  );

  const changeAnnotations = useMemo(
    () => buildChangeAnnotations(changeEvents),
    [changeEvents],
  );

  useEffect(() => {
    if (!isBiz) return;
    const mine = ++cpSeqRef.current;
    const ctrl = new AbortController();
    const start = timeRange.start;
    const end = timeRange.end;
    const step = resolveStep(Math.max(60, end - start));

    setCpLoading(true);
    Promise.all([
      fetchOpsChanges({ start, end, limit: 50 }, ctrl.signal).catch(() => null),
      fetchMetricTimeseries(
        { metric: "route_reload_total", start, end, step },
        ctrl.signal,
      ).catch(() => null),
      fetchMetricTimeseries(
        { metric: "connector_publish_total", start, end, step },
        ctrl.signal,
      ).catch(() => null),
    ])
      .then(([changesRes, route, publish]) => {
        if (mine !== cpSeqRef.current || ctrl.signal.aborted) return;
        setChangeEvents(
          takeChangeTop(normalizeChangeEvents(changesRes?.events), 50),
        );
        setRouteSeries(route);
        setPublishSeries(publish);
      })
      .finally(() => {
        if (mine === cpSeqRef.current) setCpLoading(false);
      });

    return () => ctrl.abort();
  }, [isBiz, timeRange.start, timeRange.end, reloadTick]);

  return (
    <div className="flex flex-col flex-1 min-h-0 gap-4 min-w-0">
      <PageHeaderActions>
        <OpsTimeBar
          value={timeRange}
          onChange={setTimeRange}
          onRefresh={() => setReloadTick((v) => v + 1)}
        />
      </PageHeaderActions>

      <HealthPanel
        mode="apps"
        timeRange={timeRange}
        reloadTick={reloadTick}
      />

      {isBiz && (
        <LazyMountSection minHeight={220}>
        <div className="grid grid-cols-1 gap-4 lg:grid-cols-2">
          <ChartCard
            title={t("ops.assets.routeReload")}
            info={t("ops.infra.controlPlaneNote")}
            loading={cpLoading}
            empty={!cpLoading && isMetricSeriesEmpty(routeSeries)}
            height={220}
          >
            <MetricSeriesChart
              series={routeSeries}
              annotations={changeAnnotations}
              window={chartWindow}
              height={220}
            />
          </ChartCard>

          <ChartCard
            title={t("ops.assets.connectorPublish")}
            loading={cpLoading}
            empty={!cpLoading && isMetricSeriesEmpty(publishSeries)}
            height={220}
          >
            <MetricSeriesChart
              series={publishSeries}
              annotations={changeAnnotations}
              window={chartWindow}
              height={220}
            />
          </ChartCard>
        </div>
        </LazyMountSection>
      )}
    </div>
  );
}
