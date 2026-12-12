import { useEffect, useMemo, useRef, useState } from "react";
import {
  fetchMetricTimeseries,
  fetchMetricsCatalog,
} from "@/api/monitoring";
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
import { getServiceMetricCapabilities } from "@/utils/ops/service-metrics-matrix";
import { resolveRange, type TimeRangeValue } from "@/utils/ops/time-range";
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
  silentTick?: number;
}

function resolveMetricsByKeys(
  catalog: readonly MetricCatalogItem[],
  keys: readonly string[],
): MetricCatalogItem[] {
  const byKey = new Map(catalog.map((item) => [item.key, item]));
  return keys
    .map((key) => byKey.get(key))
    .filter((item): item is MetricCatalogItem => item !== undefined);
}

export function AppNodeMetricsPanel({
  selectedService,
  selectedInstance = null,
  onSelectInstance,
  instances = [],
  timeRange,
  reloadTick,
  silentTick = 0,
}: AppNodeMetricsPanelProps) {
  const { t } = useT();
  const { isAdmin } = useOpsRole();

  const [redLoading, setRedLoading] = useState(false);
  const [secondaryLoading, setSecondaryLoading] = useState(false);
  const [catalogMetrics, setCatalogMetrics] = useState<MetricCatalogItem[]>([]);
  const [qpsSeries, setQpsSeries] = useState<MetricSeries | null>(null);
  const [errorSeries, setErrorSeries] = useState<MetricSeries | null>(null);
  const [latencySeries, setLatencySeries] = useState<MetricSeries | null>(null);
  const [useSeries, setUseSeries] = useState<
    Record<string, MetricSeries | null>
  >({});
  const [specificSeries, setSpecificSeries] = useState<
    Record<string, MetricSeries | null>
  >({});
  const catalogCacheRef = useRef<MetricCatalogItem[] | null>(null);
  const srvSeqRef = useRef(0);
  const lastHardKeyRef = useRef("");
  const lastSilentTickRef = useRef(silentTick);
  const busyRef = useRef(false);
  busyRef.current = redLoading || secondaryLoading;
  const [liveWindow, setLiveWindow] = useState(() => ({
    start: timeRange.start,
    end: timeRange.end,
  }));

  useEffect(() => {
    setLiveWindow({ start: timeRange.start, end: timeRange.end });
  }, [timeRange.start, timeRange.end]);

  const chartWindow = liveWindow;

  const serviceKey = (selectedService ?? "").trim();
  const instanceParam = (selectedInstance ?? "").trim() || undefined;
  const capabilities = useMemo(
    () => getServiceMetricCapabilities(serviceKey),
    [serviceKey],
  );

  const useMetrics = useMemo(
    () => resolveMetricsByKeys(catalogMetrics, USE_METRIC_KEYS),
    [catalogMetrics],
  );

  const alwaysOnSpecificMetrics = useMemo(
    () =>
      resolveMetricsByKeys(catalogMetrics, capabilities.alwaysOnSpecific),
    [catalogMetrics, capabilities.alwaysOnSpecific],
  );

  const sparseSpecificMetrics = useMemo(
    () => resolveMetricsByKeys(catalogMetrics, capabilities.sparseSpecific),
    [catalogMetrics, capabilities.sparseSpecific],
  );

  useEffect(() => {
    if (!serviceKey || !isAdmin) return;
    const hardKey = `${serviceKey}|${instanceParam ?? ""}|${timeRange.preset}|${timeRange.start}|${timeRange.end}|${reloadTick}`;
    const isSilent =
      hardKey === lastHardKeyRef.current &&
      silentTick !== lastSilentTickRef.current;
    lastHardKeyRef.current = hardKey;
    lastSilentTickRef.current = silentTick;
    if (isSilent && busyRef.current) return;

    const mine = ++srvSeqRef.current;
    const ctrl = new AbortController();
    const fresh = resolveRange(timeRange);
    const start = fresh.start;
    const end = fresh.end;
    const step = resolveStep(Math.max(60, end - start));
    const shouldFetchRed = capabilities.redMode !== "none";

    if (!isSilent) {
      setRedLoading(shouldFetchRed);
      setSecondaryLoading(true);
      if (!shouldFetchRed) {
        setQpsSeries(null);
        setErrorSeries(null);
        setLatencySeries(null);
      }
    }

    void (async () => {
      try {
        const catalogPromise = catalogCacheRef.current
          ? Promise.resolve({ metrics: catalogCacheRef.current })
          : fetchMetricsCatalog().catch(() => ({ metrics: [] }));

        const [catalogRes, qps, errors, latency] = shouldFetchRed
          ? await Promise.all([
              catalogPromise,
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
            ])
          : [await catalogPromise, null, null, null];

        if (mine !== srvSeqRef.current || ctrl.signal.aborted) return;

        const metricsList = catalogRes.metrics ?? [];
        if (metricsList.length > 0) {
          catalogCacheRef.current = metricsList;
        }
        setCatalogMetrics(metricsList);
        if (!isSilent || qps !== null) setQpsSeries(qps);
        if (!isSilent || errors !== null) setErrorSeries(errors);
        if (!isSilent || latency !== null) setLatencySeries(latency);
        setLiveWindow({ start, end });
        if (!isSilent) setRedLoading(false);

        const resolvedUse = resolveMetricsByKeys(metricsList, USE_METRIC_KEYS);
        const resolvedSpecific = resolveMetricsByKeys(metricsList, [
          ...capabilities.alwaysOnSpecific,
          ...capabilities.sparseSpecific,
        ]);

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
        setUseSeries((prev) =>
          Object.fromEntries(
            resolvedUse.map((m) => {
              const nextVal = results.get(m.key) ?? null;
              return [m.key, isSilent && nextVal === null ? (prev[m.key] ?? null) : nextVal];
            }),
          ),
        );
        setSpecificSeries((prev) =>
          Object.fromEntries(
            resolvedSpecific.map((m) => {
              const nextVal = results.get(m.key) ?? null;
              return [m.key, isSilent && nextVal === null ? (prev[m.key] ?? null) : nextVal];
            }),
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
    timeRange,
    capabilities,
    reloadTick,
    silentTick,
  ]);

  const redHasNoTraffic =
    isMetricSeriesZeroOrEmpty(qpsSeries) &&
    isMetricSeriesEmpty(errorSeries) &&
    isMetricSeriesEmpty(latencySeries);

  const showRedSection =
    capabilities.redMode === "always" ||
    (capabilities.redMode === "on_traffic" &&
      !redLoading &&
      !isMetricSeriesEmpty(qpsSeries));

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

  const visibleSpecificMetrics = useMemo(() => {
    if (secondaryLoading) {
      return alwaysOnSpecificMetrics;
    }
    const activeSparse = sparseSpecificMetrics.filter(
      (item) => !isMetricSeriesEmpty(specificSeries[item.key]),
    );
    return [...alwaysOnSpecificMetrics, ...activeSparse];
  }, [
    alwaysOnSpecificMetrics,
    sparseSpecificMetrics,
    secondaryLoading,
    specificSeries,
  ]);

  if (!serviceKey || !isAdmin) {
    return null;
  }

  const instanceSelector =
    instances.length > 0 && onSelectInstance ? (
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
              onClick={() => onSelectInstance(active ? null : inst.instance)}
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
    ) : null;

  return (
    <div className="space-y-4 min-w-0">
      {showRedSection && (
        <section className="space-y-2.5">
          <div className="flex flex-wrap items-center justify-between gap-2">
            <h2 className="text-sm font-semibold text-foreground">
              {t("ops.services.detail.redTitle")} · {serviceKey}
            </h2>
            {instanceSelector}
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
      )}

      {useMetrics.length > 0 && (
        <LazyMountSection minHeight={220}>
          <section className="space-y-2.5">
            <div className="flex flex-wrap items-center justify-between gap-2">
              <h2 className="text-sm font-semibold text-foreground">
                {showRedSection
                  ? t("ops.services.detail.useTitle")
                  : `${t("ops.services.detail.useTitle")} · ${serviceKey}`}
              </h2>
              {!showRedSection && instanceSelector}
            </div>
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
                        item.key === "process_cpu_cores" ? "cores" : undefined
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

      {visibleSpecificMetrics.length > 0 && (
        <LazyMountSection minHeight={220}>
          <section className="space-y-2.5">
            <h2 className="text-sm font-semibold text-foreground">
              {t("ops.services.detail.specific")}
            </h2>
            <div className="grid grid-cols-1 gap-4 md:grid-cols-2 lg:grid-cols-3">
              {visibleSpecificMetrics.map((item) => {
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
    </div>
  );
}
