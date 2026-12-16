import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import {
  AlertTriangle,
  Gauge,
  Inbox,
  RefreshCw,
  Timer,
} from "lucide-react";
import {
  ChartCard,
  MetricSeriesChart,
  isMetricSeriesEmpty,
} from "@/components/charts";
import {
  DEFAULT_PAGE_SIZE,
  Card,
  DataTablePage,
  LazyMountSection,
  StatCard,
  type DataTableColumn,
} from "@/components/ui";
import { fetchBillingFailures, fetchBillingFunnel } from "@/api/billing-ops";
import { fetchMetricTimeseries } from "@/api/monitoring";
import { useT } from "@/locales";
import type {
  BillingFunnelPg,
  ChargeFailureRow,
  DeadLetterRow,
} from "@/types/api/billing-ops";
import type { MetricSeries } from "@/types/api/monitoring";
import { getStatusLabel } from "@/utils/display-labels";
import { formatDateTime } from "@/utils/format";
import { aggregateLastMetricValue } from "@/utils/ops/metric-series";
import { resolveRange, type TimeRangeValue } from "@/utils/ops/time-range";
import { showErrorToast } from "@/utils/ui/message-guard";
import { resolveStep, toOpsRange } from "../shared/opsHelpers";
import {
  buildDeadLettersQueueQuery,
  buildFailuresQueueQuery,
  formatPipelineStageLabel,
} from "./billingPipelineHelpers";

const CHART_METRICS = [
  "billing_outbox_pending",
  "billing_oldest_pending_age",
  "billing_charge_failures",
  "billing_dead_letters",
  "billing_charge_lag_p50_ms",
  "billing_charge_lag_p99_ms",
  "billing_charge_items",
  "billing_charge_batches",
  "billing_deductions",
  "balance_precheck",
] as const;

type ChartMetric = (typeof CHART_METRICS)[number];

export interface BillingPipelinePanelProps {
  timeRange: TimeRangeValue;
  reloadTick: number;
  silentTick?: number;
}

export function BillingPipelinePanel({
  timeRange,
  reloadTick,
  silentTick = 0,
}: BillingPipelinePanelProps) {
  const { t, locale } = useT();
  const [chartsLoading, setChartsLoading] = useState(false);
  const [funnelLoading, setFunnelLoading] = useState(false);
  const [failuresLoading, setFailuresLoading] = useState(false);
  const [deadLoading, setDeadLoading] = useState(false);

  const [funnel, setFunnel] = useState<BillingFunnelPg | null>(null);
  const [failures, setFailures] = useState<ChargeFailureRow[]>([]);
  const [deadLetters, setDeadLetters] = useState<DeadLetterRow[]>([]);
  const [failuresTotal, setFailuresTotal] = useState(0);
  const [deadLettersTotal, setDeadLettersTotal] = useState(0);
  const [failurePage, setFailurePage] = useState(1);
  const [failurePageSize, setFailurePageSize] = useState(DEFAULT_PAGE_SIZE);
  const [deadPage, setDeadPage] = useState(1);
  const [deadPageSize, setDeadPageSize] = useState(DEFAULT_PAGE_SIZE);

  const [series, setSeries] = useState<Record<ChartMetric, MetricSeries | null>>(
    () =>
      Object.fromEntries(CHART_METRICS.map((m) => [m, null])) as Record<
        ChartMetric,
        MetricSeries | null
      >,
  );

  const seqRef = useRef(0);
  const lastHardKeyRef = useRef("");
  const lastSilentTickRef = useRef(silentTick);
  const busyRef = useRef(false);
  busyRef.current =
    chartsLoading || funnelLoading || failuresLoading || deadLoading;
  const failurePageRef = useRef(failurePage);
  const deadPageRef = useRef(deadPage);
  const failurePageSizeRef = useRef(failurePageSize);
  const deadPageSizeRef = useRef(deadPageSize);
  failurePageRef.current = failurePage;
  deadPageRef.current = deadPage;
  failurePageSizeRef.current = failurePageSize;
  deadPageSizeRef.current = deadPageSize;

  const failureAbortRef = useRef<AbortController | null>(null);
  const deadAbortRef = useRef<AbortController | null>(null);
  const failureSeqRef = useRef(0);
  const deadSeqRef = useRef(0);

  const [liveWindow, setLiveWindow] = useState(() => ({
    start: timeRange.start,
    end: timeRange.end,
  }));

  useEffect(() => {
    setLiveWindow({ start: timeRange.start, end: timeRange.end });
  }, [timeRange.start, timeRange.end]);

  const chartWindow = liveWindow;

  useEffect(() => {
    const hardKey = `${timeRange.preset}|${timeRange.start}|${timeRange.end}|${reloadTick}`;
    const isSilent =
      hardKey === lastHardKeyRef.current &&
      silentTick !== lastSilentTickRef.current;
    lastHardKeyRef.current = hardKey;
    lastSilentTickRef.current = silentTick;
    if (isSilent && busyRef.current) return;

    const mine = ++seqRef.current;
    const ctrl = new AbortController();
    const fresh = resolveRange(timeRange);
    const start = fresh.start;
    const end = fresh.end;
    const step = resolveStep(end - start);
    const opsRange = toOpsRange(fresh);

    if (!isSilent) {
      failureAbortRef.current?.abort();
      deadAbortRef.current?.abort();
      setFailurePage(1);
      setDeadPage(1);
      setChartsLoading(true);
      setFunnelLoading(true);
      setFailuresLoading(true);
      setDeadLoading(true);
    }

    let toasted = false;
    const notifyLoadFailedOnce = () => {
      if (!isSilent && !toasted && mine === seqRef.current && !ctrl.signal.aborted) {
        toasted = true;
        showErrorToast(t("ops.billing.loadFailed"));
      }
    };

    Promise.all(
      CHART_METRICS.map((metric) =>
        fetchMetricTimeseries({ metric, start, end, step }, ctrl.signal).catch(
          () => null,
        ),
      ),
    )
      .then((charts) => {
        if (mine !== seqRef.current || ctrl.signal.aborted) return;
        setSeries((prev) => {
          const next: Partial<Record<ChartMetric, MetricSeries | null>> = {};
          CHART_METRICS.forEach((m, i) => {
            const val = (charts[i] as MetricSeries | null) ?? null;
            next[m] = isSilent && val === null ? (prev[m] ?? null) : val;
          });
          return next as Record<ChartMetric, MetricSeries | null>;
        });
        setLiveWindow({ start, end });
      })
      .catch(notifyLoadFailedOnce)
      .finally(() => {
        if (mine === seqRef.current) setChartsLoading(false);
      });

    fetchBillingFunnel(opsRange, ctrl.signal)
      .then((pg) => {
        if (mine !== seqRef.current || ctrl.signal.aborted) return;
        setFunnel(pg);
      })
      .catch(notifyLoadFailedOnce)
      .finally(() => {
        if (mine === seqRef.current) setFunnelLoading(false);
      });

    const shouldRefreshFailures = !isSilent || failurePageRef.current === 1;
    const shouldRefreshDead = !isSilent || deadPageRef.current === 1;
    if (shouldRefreshFailures || shouldRefreshDead) {
      const fSize = failurePageSizeRef.current;
      const dSize = deadPageSizeRef.current;
      fetchBillingFailures(
        {
          range: opsRange,
          limit: Math.max(fSize, dSize),
          failed_offset: 0,
          dlq_offset: 0,
        },
        ctrl.signal,
      )
        .then((fail) => {
          if (mine !== seqRef.current || ctrl.signal.aborted) return;
          if (shouldRefreshFailures) {
            setFailures((fail.failures ?? []).slice(0, fSize));
            setFailuresTotal(fail.failures_total ?? 0);
          }
          if (shouldRefreshDead) {
            setDeadLetters((fail.dead_letters ?? []).slice(0, dSize));
            setDeadLettersTotal(fail.dead_letters_total ?? 0);
          }
        })
        .catch(notifyLoadFailedOnce)
        .finally(() => {
          if (mine === seqRef.current) {
            setFailuresLoading(false);
            setDeadLoading(false);
          }
        });
    }

    return () => {
      ctrl.abort();
      if (!isSilent) {
        failureAbortRef.current?.abort();
        deadAbortRef.current?.abort();
      }
    };
  }, [timeRange, reloadTick, silentTick]);

  const loadFailuresPage = useCallback(
    async (nextPage: number, nextSize: number) => {
      failureAbortRef.current?.abort();
      const ctrl = new AbortController();
      failureAbortRef.current = ctrl;
      const mine = ++failureSeqRef.current;
      setFailuresLoading(true);
      try {
        const res = await fetchBillingFailures(
          buildFailuresQueueQuery(toOpsRange(timeRange), nextPage, nextSize),
          ctrl.signal,
        );
        if (mine !== failureSeqRef.current || ctrl.signal.aborted) return;
        setFailures(res.failures ?? []);
        setFailuresTotal(res.failures_total ?? 0);
      } catch {
        if (mine === failureSeqRef.current && !ctrl.signal.aborted) {
          showErrorToast(t("ops.billing.loadFailed"));
        }
      } finally {
        if (mine === failureSeqRef.current) setFailuresLoading(false);
      }
    },
    [timeRange, t],
  );

  const loadDeadLettersPage = useCallback(
    async (nextPage: number, nextSize: number) => {
      deadAbortRef.current?.abort();
      const ctrl = new AbortController();
      deadAbortRef.current = ctrl;
      const mine = ++deadSeqRef.current;
      setDeadLoading(true);
      try {
        const res = await fetchBillingFailures(
          buildDeadLettersQueueQuery(toOpsRange(timeRange), nextPage, nextSize),
          ctrl.signal,
        );
        if (mine !== deadSeqRef.current || ctrl.signal.aborted) return;
        setDeadLetters(res.dead_letters ?? []);
        setDeadLettersTotal(res.dead_letters_total ?? 0);
      } catch {
        if (mine === deadSeqRef.current && !ctrl.signal.aborted) {
          showErrorToast(t("ops.billing.loadFailed"));
        }
      } finally {
        if (mine === deadSeqRef.current) setDeadLoading(false);
      }
    },
    [timeRange, t],
  );

  const fmtVal = (val: number | null, digits: number, suffix = "") => {
    if (val === null || !Number.isFinite(val)) return "—";
    const text = new Intl.NumberFormat(locale, {
      maximumFractionDigits: digits,
    }).format(val);
    return suffix ? `${text} ${suffix}` : text;
  };

  const lagSeries = useMemo<MetricSeries | null>(() => {
    const p50 = series.billing_charge_lag_p50_ms;
    const p99 = series.billing_charge_lag_p99_ms;
    if (!p50 && !p99) return null;
    const tag = (data: MetricSeries | null, quantile: string) =>
      (data?.series ?? []).map((s) => ({
        ...s,
        labels: { ...s.labels, quantile },
      }));
    return {
      metric: "billing_charge_lag_ms",
      label: t("ops.billing.lagTrend"),
      unit: "ms",
      series: [...tag(p50, "p50"), ...tag(p99, "p99")],
    };
  }, [series.billing_charge_lag_p50_ms, series.billing_charge_lag_p99_ms, t]);

  const batchThroughputSeries = useMemo<MetricSeries | null>(() => {
    const items = series.billing_charge_items;
    const batches = series.billing_charge_batches;
    if (!items && !batches) return null;
    const tag = (data: MetricSeries | null, kind: string) =>
      (data?.series ?? []).map((s) => ({
        ...s,
        labels: { ...s.labels, kind },
      }));
    return {
      metric: "billing_charge_throughput",
      label: t("ops.billing.batchThroughput"),
      unit: items?.unit ?? batches?.unit ?? "",
      series: [...tag(items, "items"), ...tag(batches, "batches")],
    };
  }, [series.billing_charge_items, series.billing_charge_batches, t]);

  const trendCharts = useMemo(
    () => [
      {
        key: "failures",
        title: t("ops.billing.failureTrend"),
        data: series.billing_charge_failures,
      },
      {
        key: "dead",
        title: t("ops.billing.deadLetterTrend"),
        data: series.billing_dead_letters,
      },
      { key: "lag", title: t("ops.billing.lagTrend"), data: lagSeries },
      {
        key: "throughput",
        title: t("ops.billing.batchThroughput"),
        data: batchThroughputSeries,
      },
      {
        key: "deductions",
        title: t("ops.billing.deductions"),
        data: series.billing_deductions,
      },
      {
        key: "precheck",
        title: t("ops.billing.precheck"),
        data: series.balance_precheck,
      },
    ],
    [series, lagSeries, batchThroughputSeries, t],
  );

  const failureColumns = useMemo<DataTableColumn<ChargeFailureRow>[]>(
    () => [
      {
        id: "created_at",
        header: t("ops.billing.columns.time"),
        minWidth: 156,
        mono: true,
        cell: (r) => formatDateTime(r.created_at),
      },
      {
        id: "tenant_id",
        header: t("ops.billing.columns.tenant"),
        minWidth: 120,
        mono: true,
        accessorKey: "tenant_id",
      },
      {
        id: "queue_id",
        header: t("ops.billing.columns.queueId"),
        minWidth: 120,
        mono: true,
        accessorKey: "queue_id",
      },
      {
        id: "attempt_number",
        header: t("ops.billing.columns.attempt"),
        width: 84,
        align: "right",
        mono: true,
        accessorKey: "attempt_number",
      },
      {
        id: "queue_status",
        header: t("ops.billing.columns.status"),
        width: 96,
        cell: (r) => (r.queue_status ? getStatusLabel(r.queue_status) : "—"),
      },
      {
        id: "error_message",
        header: t("ops.billing.columns.error"),
        minWidth: 160,
        accessorKey: "error_message",
      },
    ],
    [t],
  );

  const deadColumns = useMemo<DataTableColumn<DeadLetterRow>[]>(
    () => [
      {
        id: "created_at",
        header: t("ops.billing.columns.time"),
        minWidth: 156,
        mono: true,
        cell: (r) => formatDateTime(r.created_at),
      },
      {
        id: "source",
        header: t("ops.billing.columns.source"),
        minWidth: 140,
        cell: (r) => formatPipelineStageLabel(r.source, t),
      },
      {
        id: "id",
        header: t("ops.billing.columns.id"),
        minWidth: 120,
        mono: true,
        accessorKey: "id",
      },
      {
        id: "tenant_id",
        header: t("ops.billing.columns.tenant"),
        minWidth: 120,
        mono: true,
        accessorKey: "tenant_id",
      },
      {
        id: "retry_count",
        header: t("ops.billing.columns.attempt"),
        width: 84,
        align: "right",
        mono: true,
        accessorKey: "retry_count",
      },
      {
        id: "error_message",
        header: t("ops.billing.columns.error"),
        minWidth: 160,
        accessorKey: "error_message",
      },
    ],
    [t],
  );

  const funnelTitle =
    funnel?.mode === "sync_pass_through"
      ? t("ops.billing.pipelineHealth")
      : t("ops.billing.funnel");

  return (
    <div className="space-y-4 min-w-0">
      <div className="grid grid-cols-2 gap-3 md:grid-cols-3 xl:grid-cols-5">
        <StatCard
          label={t("ops.billing.backlog")}
          value={fmtVal(
            aggregateLastMetricValue(series.billing_outbox_pending, "sum"),
            0,
          )}
          icon={<Inbox className="h-3.5 w-3.5 text-primary" />}
        />
        <StatCard
          label={t("ops.billing.throughputNow")}
          value={fmtVal(
            aggregateLastMetricValue(series.billing_charge_items, "sum"),
            2,
            t("ops.units.perSec"),
          )}
          icon={<Gauge className="h-3.5 w-3.5 text-success-fg" />}
        />
        <StatCard
          label={t("ops.billing.failureCount")}
          value={fmtVal(funnel?.charge_failures ?? null, 0)}
          icon={<RefreshCw className="h-3.5 w-3.5 text-warning-fg" />}
        />
        <StatCard
          label={t("ops.billing.deadLettersNow")}
          value={fmtVal(
            aggregateLastMetricValue(series.billing_dead_letters, "sum"),
            0,
          )}
          icon={<AlertTriangle className="h-3.5 w-3.5 text-danger-fg" />}
        />
        <StatCard
          label={t("ops.billing.lagP99")}
          value={fmtVal(
            aggregateLastMetricValue(series.billing_charge_lag_p99_ms, "max"),
            1,
            "ms",
          )}
          icon={<Timer className="h-3.5 w-3.5 text-muted-foreground" />}
        />
      </div>

      <Card className="overflow-hidden">
        <div className="flex items-center justify-between gap-2 border-b border-border px-4 py-2.5">
          <h3 className="text-xs font-semibold text-foreground">
            {funnelTitle}
          </h3>
          {funnel?.residual_unavailable && (
            <span className="rounded bg-warning-bg px-1.5 py-0.5 text-[11px] font-medium text-warning-fg">
              {t("ops.billing.residualUnavailable")}
            </span>
          )}
        </div>
        {(funnel?.stages ?? []).length === 0 ? (
          <div className="px-4 py-4 text-center text-xs text-muted-foreground">
            {funnelLoading ? t("layout.loading") : t("ops.charts.empty")}
          </div>
        ) : (
          <div className="grid grid-cols-1 divide-y divide-border-subtle/60 sm:grid-cols-2 sm:divide-y-0 sm:divide-x">
            {(funnel?.stages ?? []).map((stage, idx) => {
              const ratioText =
                stage.ratio_from_prev === null ||
                stage.ratio_from_prev === undefined ||
                Number.isNaN(stage.ratio_from_prev)
                  ? "—"
                  : `${(stage.ratio_from_prev * 100).toFixed(1)}%`;
              const hasFailed = (stage.failed ?? 0) > 0;
              return (
                <div
                  key={stage.key}
                  className="flex flex-col justify-between gap-1.5 px-4 py-2.5"
                >
                  <div className="flex items-center justify-between gap-2 text-xs">
                    <span className="inline-flex items-center gap-1.5 font-medium text-foreground truncate">
                      <span className="inline-flex h-4 w-4 shrink-0 items-center justify-center rounded-full bg-primary-soft text-[10px] font-mono-tech font-semibold text-primary">
                        {idx + 1}
                      </span>
                      <span className="truncate">
                        {formatPipelineStageLabel(stage.name || stage.key, t)}
                      </span>
                    </span>
                    <span className="shrink-0 rounded bg-muted px-1.5 py-0.5 text-[11px] font-mono-tech tabular-nums text-muted-foreground">
                      {t("ops.billing.ratioFromPrev")} {ratioText}
                    </span>
                  </div>
                  <div className="flex items-baseline justify-between gap-2">
                    <span className="text-base font-semibold font-mono-tech tabular-nums text-foreground">
                      {Number(stage.count ?? 0).toLocaleString()}
                    </span>
                    <span
                      className={
                        hasFailed
                          ? "text-xs font-semibold font-mono-tech tabular-nums text-danger-fg"
                          : "text-xs font-mono-tech tabular-nums text-muted-foreground"
                      }
                    >
                      {t("ops.billing.stageFailed")}{" "}
                      {Number(stage.failed ?? 0).toLocaleString()}
                    </span>
                  </div>
                </div>
              );
            })}
          </div>
        )}
      </Card>

      <div className="grid grid-cols-1 gap-4 lg:grid-cols-2">
        <ChartCard
          title={t("ops.billing.queueTrend")}
          loading={chartsLoading}
          empty={
            !chartsLoading && isMetricSeriesEmpty(series.billing_outbox_pending)
          }
          height={180}
        >
          <MetricSeriesChart
            series={series.billing_outbox_pending}
            window={chartWindow}
            height={180}
          />
        </ChartCard>
        <ChartCard
          title={t("ops.billing.oldestAge")}
          loading={chartsLoading}
          empty={
            !chartsLoading &&
            isMetricSeriesEmpty(series.billing_oldest_pending_age)
          }
          height={180}
        >
          <MetricSeriesChart
            series={series.billing_oldest_pending_age}
            window={chartWindow}
            height={180}
          />
        </ChartCard>
      </div>

      <LazyMountSection minHeight={220}>
      <div className="grid grid-cols-1 gap-4 md:grid-cols-2 xl:grid-cols-3">
        {trendCharts.map((c) => (
          <ChartCard
            key={c.key}
            title={c.title}
            loading={chartsLoading}
            empty={!chartsLoading && isMetricSeriesEmpty(c.data)}
            height={210}
          >
            <MetricSeriesChart
              series={c.data}
              window={chartWindow}
              height={210}
            />
          </ChartCard>
        ))}
      </div>

      </LazyMountSection>

      <LazyMountSection minHeight={260}>
      <div className="grid grid-cols-1 gap-4 lg:grid-cols-2">
        <Card className="overflow-hidden">
          <div className="border-b border-border px-4 py-3">
            <h3 className="text-xs font-semibold text-foreground">
              {t("ops.billing.failures")}
            </h3>
          </div>
          <DataTablePage
            embedded
            columns={failureColumns}
            data={failures}
            getRowId={(r) => String(r.id)}
            loading={failuresLoading}
            emptyText={t("ops.charts.empty")}
            page={failurePage}
            pageSize={failurePageSize}
            total={failuresTotal}
            onPageChange={(nextPage) => {
              setFailurePage(nextPage);
              void loadFailuresPage(nextPage, failurePageSize);
            }}
            onPageSizeChange={(nextSize) => {
              setFailurePageSize(nextSize);
              setFailurePage(1);
              void loadFailuresPage(1, nextSize);
            }}
            className="[&>div]:border-0 [&>div]:rounded-none"
          />
        </Card>

        <Card className="overflow-hidden">
          <div className="border-b border-border px-4 py-3">
            <h3 className="text-xs font-semibold text-foreground">
              {t("ops.billing.deadLetters")}
            </h3>
          </div>
          <DataTablePage
            embedded
            columns={deadColumns}
            data={deadLetters}
            getRowId={(r) => r.id}
            loading={deadLoading}
            emptyText={t("ops.charts.empty")}
            page={deadPage}
            pageSize={deadPageSize}
            total={deadLettersTotal}
            onPageChange={(nextPage) => {
              setDeadPage(nextPage);
              void loadDeadLettersPage(nextPage, deadPageSize);
            }}
            onPageSizeChange={(nextSize) => {
              setDeadPageSize(nextSize);
              setDeadPage(1);
              void loadDeadLettersPage(1, nextSize);
            }}
            className="[&>div]:border-0 [&>div]:rounded-none"
          />
        </Card>
      </div>
      </LazyMountSection>
    </div>
  );
}