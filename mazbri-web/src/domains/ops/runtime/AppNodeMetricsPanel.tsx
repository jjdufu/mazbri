import React, { useEffect, useMemo, useRef, useState } from "react";
import {
  fetchMetricTimeseries,
  fetchMetricsCatalog,
} from "@/api/monitoring";
import { fetchOpsChanges, type ChangeEvent } from "@/api/opsChanges";
import {
  ChartCard,
  MetricSeriesChart,
  isMetricSeriesEmpty,
  isMetricSeriesZeroOrEmpty,
} from "@/components/charts";
import { LazyMountSection, cn } from "@/components/ui";
import { useT } from "@/locales";
import type {
  MetricCatalogItem,
  MetricSeries,
  ServiceNodeInstance,
} from "@/types/api/monitoring";
import {
  buildChangeAnnotations,
  normalizeChangeEvents,
  takeChangeTop,
} from "@/utils/ops/changes";
import type { TimeRangeValue } from "@/utils/ops/time-range";
import { resolveStep, useOpsRole } from "../shared/opsHelpers";

const USE_METRIC_KEYS = [
  "process_cpu_cores",
  "process_resident_memory_mb",
  "process_open_fds",
  "tokio_busy_ratio",
  "tokio_alive_tasks",
  "tokio_scheduler_lag_p99_ms",
] as const;

export interface AppNodeMetricsPanelProps {
  selectedService: string | null;
  selectedInstance?: string | null;
  onSelectInstance?: (next: string | null) => void;
  instances?: readonly ServiceNodeInstance[];
  timeRange: TimeRangeValue;
  reloadTick: number;
}

export function AppNodeMetricsPanel({
  selectedService,
  selectedInstance = null,
  onSelectInstance,
  instances = [],
  timeRange,
  reloadTick,
}: AppNodeMetricsPanelProps) {
  const { t } = useT();
  const { isAdmin, isBiz } = useOpsRole();

  // Control-plane metrics (shown for BIZ/ADMIN)
  const [cpLoading, setCpLoading] = useState(false);
  const [routeSeries, setRouteSeries] = useState<MetricSeries | null>(null);
  const [publishSeries, setPublishSeries] = useState<MetricSeries | null>(null);
  const [changeEvents, setChangeEvents] = useState<ChangeEvent[]>([]);
  const cpSeqRef = useRef(0);

  // Per-service inline RED / USE / Specific metrics (when a hexagon is selected by Admin)
  const [redLoading, setRedLoading] = useState(false);
  const [secondaryLoading, setSecondaryLoading] = useState(false);
  const [catalogMetrics, setCatalogMetrics] = useState<MetricCatalogItem[]>([]);
  const [qpsSeries, setQpsSeries] = useState<MetricSeries | null>(null);
  const [errorSeries, setErrorSeries] = useState<MetricSeries | null>(null);
  const [latencySeries, setLatencySeries] = useState<MetricSeries | null>(null);
  const [useSeries, setUseSeries] = useState<Record<string, MetricSeries | null>>({});
  const [specificSeries, setSpecificSeries] = useState<Record<string, MetricSeries | null>>({});
  const catalogCacheRef = useRef<MetricCatalogItem[] | null>(null);
  const srvSeqRef = useRef(0);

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
        if (mine === cpSeqRef.current && !ctrl.signal.aborted) {
          setCpLoading(false);
        }
      });

    return () => ctrl.abort();
  }, [isBiz, timeRange.start, timeRange.end, reloadTick]);

  const serviceKey = (selectedService ?? "").trim();
  const instanceParam = (selectedInstance ?? "").trim() || undefined;

  const specificPrefix = useMemo(() => {
    const key = serviceKey.replace(/^mazbri-/, "").replace(/-/g, "_");
    if (key === "gateway") return "gateway_";
    if (key === "auth") return "auth_";
    if (key === "cert") return "cert_";
    if (key === "billing") return "billing_";
    if (key === "cache") return "cache_";
    if (key === "bypass") return "bypass_";
    if (key.startsWith("cbpro")) return "cbpro_";
    return `${key}_`;
  }, [serviceKey]);

  const useMetrics = useMemo(
    () =>
      USE_METRIC_KEYS.map((key) =>
        catalogMetrics.find((m) => m.key === key),
      ).filter((m): m is MetricCatalogItem => m !== undefined),
    [catalogMetrics],
  );

  const specificMetrics = useMemo(
    () =>
      catalogMetrics
        .filter((m) => m.key.startsWith(specificPrefix))
        .slice(0, 9),
    [catalogMetrics, specificPrefix],
  );

  useEffect(() => {
    if (!serviceKey || !isAdmin) return;
    const mine = ++srvSeqRef.current;
    const ctrl = new AbortController();
    const start = timeRange.start;
    const end = timeRange.end;
    const step = resolveStep(Math.max(60, end - start));

    setRedLoading(true);
    setSecondaryLoading(true);

    void (async () => {
      try {
        const [catalogRes, qps, errors, latency] = await Promise.all([
          catalogCacheRef.current
            ? Promise.resolve({ metrics: catalogCacheRef.current })
            : fetchMetricsCatalog().catch(() => ({ metrics: [] })),
          fetchMetricTimeseries(
            {
              metric: "service_qps",
              start,
              end,
              step,
              service: serviceKey,
              instance: instanceParam,
            },
            ctrl.signal,
          ).catch(() => null),
          fetchMetricTimeseries(
            {
              metric: "service_error_rate",
              start,
              end,
              step,
              service: serviceKey,
              instance: instanceParam,
            },
            ctrl.signal,
          ).catch(() => null),
          fetchMetricTimeseries(
            {
              metric: "p95_latency_ms",
              start,
              end,
              step,
              service: serviceKey,
              instance: instanceParam,
            },
            ctrl.signal,
          ).catch(() => null),
        ]);
        if (mine !== srvSeqRef.current || ctrl.signal.aborted) return;

        const metricsList = catalogRes.metrics ?? [];
        if (metricsList.length > 0) {
          catalogCacheRef.current = metricsList;
        }
        setCatalogMetrics(metricsList);
        setQpsSeries(qps);
        setErrorSeries(errors);
        setLatencySeries(latency);
        setRedLoading(false);

        const resolvedUse = USE_METRIC_KEYS.map((key) =>
          metricsList.find((m) => m.key === key),
        ).filter((m): m is MetricCatalogItem => m !== undefined);

        const resolvedSpecific = metricsList
          .filter((m) => m.key.startsWith(specificPrefix))
          .slice(0, 9);

        const allSecondary = [...resolvedUse, ...resolvedSpecific];
        const results = new Map<string, MetricSeries | null>();
        let cursor = 0;
        const worker = async () => {
          while (cursor < allSecondary.length && !ctrl.signal.aborted) {
            const item = allSecondary[cursor++];
            if (!item) break;
            const data = await fetchMetricTimeseries(
              {
                metric: item.key,
                start,
                end,
                step,
                service: serviceKey,
                instance: instanceParam,
              },
              ctrl.signal,
            ).catch(() => null);
            results.set(item.key, data);
          }
        };
        await Promise.all(
          Array.from({ length: Math.min(4, allSecondary.length) }, () =>
            worker(),
          ),
        );

        if (mine !== srvSeqRef.current || ctrl.signal.aborted) return;
        setUseSeries(
          Object.fromEntries(
            resolvedUse.map((m) => [m.key, results.get(m.key) ?? null]),
          ),
        );
        setSpecificSeries(
          Object.fromEntries(
            resolvedSpecific.map((m) => [m.key, results.get(m.key) ?? null]),
          ),
        );
      } finally {
        if (mine === srvSeqRef.current && !ctrl.signal.aborted) {
          setRedLoading(false);
          setSecondaryLoading(false);
        }
      }
    })();

    return () => ctrl.abort();
  }, [
    serviceKey,
    instanceParam,
    isAdmin,
    timeRange.start,
    timeRange.end,
    specificPrefix,
    reloadTick,
  ]);

  const redHasNoTraffic =
    isMetricSeriesZeroOrEmpty(qpsSeries) &&
    isMetricSeriesEmpty(errorSeries) &&
    isMetricSeriesEmpty(latencySeries);

  const redPanels = useMemo(
    () => [
      {
        key: "qps",
        title: t("ops.services.detail.redQps"),
        series: qpsSeries,
        empty: redHasNoTraffic || isMetricSeriesEmpty(qpsSeries),
      },
      {
        key: "errors",
        title: t("ops.services.detail.redErrors"),
        series: errorSeries,
        empty: redHasNoTraffic || isMetricSeriesEmpty(errorSeries),
      },
      {
        key: "latency",
        title: t("ops.services.detail.redLatencyP95"),
        series: latencySeries,
        empty: redHasNoTraffic || isMetricSeriesEmpty(latencySeries),
      },
    ],
    [t, qpsSeries, errorSeries, latencySeries, redHasNoTraffic],
  );

  return (
    <div className="space-y-4 min-w-0">
      {serviceKey && isAdmin && (
        <>
          <section className="space-y-2.5">
            <div className="flex flex-wrap items-center justify-between gap-2">
              <h2 className="text-sm font-semibold text-foreground">
                {t("ops.services.detail.redTitle")} · {serviceKey}
              </h2>
              {instances.length > 0 && onSelectInstance && (
                <div className="inline-flex flex-wrap items-center gap-1 rounded-lg bg-muted/60 p-0.5 text-xs">
                  <button
                    type="button"
                    onClick={() => onSelectInstance(null)}
                    className={cn(
                      "rounded-md px-2.5 py-1 font-medium transition-colors cursor-pointer",
                      !selectedInstance
                        ? "bg-card text-foreground shadow-xs"
                        : "text-muted-foreground hover:text-foreground",
                    )}
                  >
                    {t("ops.services.instanceFilterAll")}
                  </button>
                  {instances.length > 1 && (
                    <button
                      type="button"
                      onClick={() => onSelectInstance("*")}
                      className={cn(
                        "rounded-md px-2.5 py-1 font-medium transition-colors cursor-pointer",
                        selectedInstance === "*"
                          ? "bg-card text-foreground shadow-xs"
                          : "text-muted-foreground hover:text-foreground",
                      )}
                    >
                      {t("ops.services.instanceCompare")}
                    </button>
                  )}
                  {instances.map((inst) => {
                    const active = selectedInstance === inst.instance;
                    const label = inst.node_ip
                      ? `${inst.node_ip} (${inst.instance})`
                      : inst.instance;
                    return (
                      <button
                        key={inst.instance}
                        type="button"
                        onClick={() =>
                          onSelectInstance(active ? null : inst.instance)
                        }
                        className={cn(
                          "rounded-md px-2.5 py-1 font-mono-tech text-[11px] transition-colors cursor-pointer",
                          active
                            ? "bg-card text-xblue font-semibold shadow-xs"
                            : "text-muted-foreground hover:text-foreground",
                        )}
                      >
                        {label}
                      </button>
                    );
                  })}
                </div>
              )}
            </div>
            <div className="grid grid-cols-1 gap-4 lg:grid-cols-3">
              {redPanels.map((red) => (
                <ChartCard
                  key={red.key}
                  title={red.title}
                  loading={redLoading}
                  empty={!redLoading && red.empty}
                  emptyText={t("ops.services.detail.noTraffic")}
                  height={210}
                >
                  <MetricSeriesChart
                    series={red.series}
                    window={chartWindow}
                    height={210}
                  />
                </ChartCard>
              ))}
            </div>
          </section>

          {useMetrics.length > 0 && (
            <LazyMountSection minHeight={220}>
              <section className="space-y-2.5">
                <h2 className="text-sm font-semibold text-foreground">
                  {t("ops.services.detail.useTitle")}
                </h2>
                <div className="grid grid-cols-1 gap-4 md:grid-cols-2 lg:grid-cols-3">
                  {useMetrics.map((item) => {
                    const data = useSeries[item.key] ?? null;
                    return (
                      <ChartCard
                        key={item.key}
                        title={item.label}
                        loading={secondaryLoading}
                        empty={!secondaryLoading && isMetricSeriesEmpty(data)}
                        emptyText={t("ops.charts.empty")}
                        height={200}
                      >
                        <MetricSeriesChart
                          series={data}
                          window={chartWindow}
                          unitType={
                            item.key === "process_cpu_cores"
                              ? "cores"
                              : undefined
                          }
                          height={200}
                        />
                      </ChartCard>
                    );
                  })}
                </div>
              </section>
            </LazyMountSection>
          )}

          {specificMetrics.length > 0 && (
            <LazyMountSection minHeight={220}>
              <section className="space-y-2.5">
                <h2 className="text-sm font-semibold text-foreground">
                  {t("ops.services.detail.specific")}
                </h2>
                <div className="grid grid-cols-1 gap-4 md:grid-cols-2 lg:grid-cols-3">
                  {specificMetrics.map((item) => {
                    const data = specificSeries[item.key] ?? null;
                    return (
                      <ChartCard
                        key={item.key}
                        title={item.label}
                        loading={secondaryLoading}
                        empty={!secondaryLoading && isMetricSeriesEmpty(data)}
                        emptyText={t("ops.charts.empty")}
                        height={200}
                      >
                        <MetricSeriesChart
                          series={data}
                          window={chartWindow}
                          height={200}
                        />
                      </ChartCard>
                    );
                  })}
                </div>
              </section>
            </LazyMountSection>
          )}
        </>
      )}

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
