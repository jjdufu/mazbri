import React, { useCallback, useEffect, useMemo, useRef, useState } from "react";
import { useNavigate } from "react-router";
import {
  Activity,
  AlertTriangle,
  Building2,
  CheckCircle2,
  ChevronDown,
  ChevronUp,
  Clock,
  Layers,
  Link2,
  OctagonAlert,
  PowerOff,
  StopCircle,
} from "lucide-react";
import {
  ChartCard,
  MetricSeriesChart,
  isMetricSeriesEmpty,
  isMetricSeriesZeroOrEmpty,
  type MetricPointClick,
} from "@/components/charts";
import { Button, Card, LazyMountSection, cn } from "@/components/ui";
import { fetchAlertSummary } from "@/api/alerts";
import { fetchPlatformInventory } from "@/api/analytics";
import { fetchMetricTimeseries, fetchMetricsOverview } from "@/api/monitoring";
import { postOlapQuery } from "@/api/olap";
import { LanguageEnum } from "@/enums/appEnum";
import { useT } from "@/locales";
import type { AlertSummary } from "@/types/api/alerts";
import type { PlatformInventory } from "@/types/api/analytics";
import type {
  MetricOverview,
  MetricSeries,
  TrafficKpis,
} from "@/types/api/monitoring";
import type { ExemplarRow } from "@/types/api/olap";
import { formatWallClockHm } from "@/utils/format";
import {
  TRAFFIC_PATH,
  buildAlertsRoute,
  buildCallsRoute,
  buildTraceSearchRoute,
} from "@/utils/ops/opsRoutes";
import {
  canOverviewDrill,
  resolveOverviewDrill,
  type OverviewDrillId,
} from "@/utils/ops/overview-drill";
import { resolveRange, resolveRetentionRange } from "@/utils/ops/time-range";
import { useOpsAutoRefresh } from "@/utils/ops/useSilentPoll";
import { showErrorToast, showInfoToast } from "@/utils/ui/message-guard";
import { OpsTimeBar } from "../shared/OpsTimeBar";
import {
  resolveStep,
  toLocationHref,
  useOpsRole,
  useOpsTimeRangeUrl,
} from "../shared/opsHelpers";
import { CertExpiryBadge } from "./CertExpiryBadge";
import { ProductTopN } from "./ProductTopN";
import { RecentAnomalies } from "./RecentAnomalies";
import { SecurityGovSummary } from "./SecurityGovSummary";
import { SloBudgetPanel } from "./SloBudgetPanel";

const WINDOWED_DRILLS: ReadonlySet<OverviewDrillId> = new Set([
  "2.1",
  "2.2",
  "2.4",
  "4.1",
]);

interface KpiCardProps {
  label: string;
  value: number | null | undefined;
  unit?: string;
  hint?: string;
  digits?: number;
  icon: React.ReactNode;
  iconTone?: "primary" | "success" | "warning" | "danger" | "neutral";
  interactive?: boolean;
  mutedValue?: boolean;
  loading?: boolean;
  locale: string;
  onClick?: () => void;
}

const ICON_TONE_CLASS = {
  primary: "bg-primary-soft text-primary",
  success: "bg-success-fg/12 text-success-fg",
  warning: "bg-warning-bg text-warning-fg",
  danger: "bg-danger-fg/12 text-danger-fg",
  neutral: "bg-muted text-muted-foreground",
} as const;

function OverviewKpiCard({
  label,
  value,
  unit,
  hint,
  digits = 2,
  icon,
  iconTone = "primary",
  interactive = false,
  mutedValue = false,
  loading = false,
  locale,
  onClick,
}: KpiCardProps) {
  const formatted = useMemo(() => {
    if (value === null || value === undefined || Number.isNaN(value)) {
      return "—";
    }
    return new Intl.NumberFormat(locale, {
      maximumFractionDigits: digits,
    }).format(value);
  }, [value, locale, digits]);

  const showSkeleton = loading && (value === null || value === undefined);

  const inner = (
    <>
      <div className="flex w-full items-center justify-between gap-2">
        <span className="truncate text-xs text-muted-foreground">{label}</span>
        <span
          className={cn(
            "inline-flex h-6 w-6 shrink-0 items-center justify-center rounded-md",
            ICON_TONE_CLASS[iconTone],
          )}
        >
          {icon}
        </span>
      </div>
      <div className="flex w-full items-baseline gap-1 min-w-0 min-h-[28px]">
        {showSkeleton ? (
          <span className="inline-block h-6 w-20 rounded bg-muted animate-pulse" />
        ) : (
          <>
            <span
              className={cn(
                "text-xl font-semibold font-mono-tech tabular-nums tracking-tight truncate",
                mutedValue
                  ? "font-medium text-muted-foreground"
                  : "text-foreground",
                loading && "opacity-60",
              )}
            >
              {formatted}
            </span>
            {unit && formatted !== "—" && (
              <span className="text-[11px] text-muted-foreground shrink-0">
                {unit}
              </span>
            )}
          </>
        )}
      </div>
      <div
        title={hint || undefined}
        className="w-full h-4 truncate text-[11px] leading-4 text-muted-foreground font-mono-tech tabular-nums"
      >
        {hint || "\u00a0"}
      </div>
    </>
  );

  if (interactive && onClick) {
    return (
      <button
        type="button"
        onClick={onClick}
        className="flex flex-col items-start justify-start gap-1.5 w-full min-h-[106px] rounded-lg border border-border mazbri-card mazbri-card-interactive p-3.5 text-left cursor-pointer focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-primary/40"
      >
        {inner}
      </button>
    );
  }

  return (
    <Card className="flex flex-col items-start justify-start gap-1.5 min-h-[106px] p-3.5">
      {inner}
    </Card>
  );
}

export function OverviewPage() {
  const { t, locale } = useT();
  const navigate = useNavigate();
  const { isAdmin, isBiz, isViewer } = useOpsRole();
  const { timeRange, setTimeRange } = useOpsTimeRangeUrl();
  const {
    autoRefresh,
    setAutoRefresh,
    autoRefreshPaused,
    silentTick,
  } = useOpsAutoRefresh(timeRange);

  const [reloadTick, setReloadTick] = useState(0);
  const [loading, setLoading] = useState(false);
  const [exemplarLoading, setExemplarLoading] = useState(false);
  const [alertsExpanded, setAlertsExpanded] = useState(false);

  const [overview, setOverview] = useState<MetricOverview | null>(null);
  const [inventory, setInventory] = useState<PlatformInventory | null>(null);
  const [qpsSeries, setQpsSeries] = useState<MetricSeries | null>(null);
  const [p99Series, setP99Series] = useState<MetricSeries | null>(null);
  const [alertSummary, setAlertSummary] = useState<AlertSummary | null>(null);

  const resolvedRange = useMemo(() => resolveRange(timeRange), [timeRange, reloadTick]);
  const chartWindow = useMemo(
    () => ({ start: resolvedRange.start, end: resolvedRange.end }),
    [resolvedRange.start, resolvedRange.end],
  );
  const [liveChartWindow, setLiveChartWindow] = useState(chartWindow);

  useEffect(() => {
    setLiveChartWindow(chartWindow);
  }, [chartWindow]);

  const seqRef = useRef(0);
  const abortRef = useRef<AbortController | null>(null);
  const staticLoadedRef = useRef(false);
  const lastSilentTickRef = useRef(silentTick);
  const loadingRef = useRef(false);
  loadingRef.current = loading;
  const drillRole = useMemo(
    () => ({ isAdmin, isBiz, isViewer }),
    [isAdmin, isBiz, isViewer],
  );

  const fmt = useCallback(
    (n: number | null | undefined) => {
      if (n === null || n === undefined || Number.isNaN(n)) return "—";
      return new Intl.NumberFormat(locale, { maximumFractionDigits: 2 }).format(
        n,
      );
    },
    [locale],
  );

  const reload = useCallback(
    async (forceStatic = false, silent = false) => {
      abortRef.current?.abort();
      const ctrl = new AbortController();
      abortRef.current = ctrl;
      const mine = ++seqRef.current;
      const fresh = resolveRange(timeRange);
      const win = { start: fresh.start, end: fresh.end };
      const step = resolveStep(Math.max(60, win.end - win.start));
      const shouldLoadStatic = forceStatic || !staticLoadedRef.current;
      if (!silent) {
        setLoading(true);
      }

      try {
        const [ovData, inv, qps, p99, alerts] = await Promise.all([
          fetchMetricsOverview(win, ctrl.signal).catch((err: unknown) => {
            if (!silent && mine === seqRef.current && !ctrl.signal.aborted) {
              showErrorToast(
                err instanceof Error
                  ? err.message
                  : t("ops.overview.loadFailed"),
              );
            }
            return null;
          }),
          shouldLoadStatic
            ? fetchPlatformInventory().catch(() => null)
            : Promise.resolve(undefined),
          fetchMetricTimeseries({ metric: "qps", ...win, step }, ctrl.signal).catch(
            () => null,
          ),
          fetchMetricTimeseries(
            { metric: "p99_latency_ms", ...win, step },
            ctrl.signal,
          ).catch(() => null),
          shouldLoadStatic || silent
            ? fetchAlertSummary().catch(() => null)
            : Promise.resolve(undefined),
        ]);
        if (mine !== seqRef.current || ctrl.signal.aborted) return;
        if (!silent || ovData !== null) setOverview(ovData ?? null);
        if (inv !== undefined) setInventory(inv);
        if (alerts !== undefined && (!silent || alerts !== null)) {
          setAlertSummary(alerts);
        }
        if (shouldLoadStatic) staticLoadedRef.current = true;
        if (!silent || qps !== null) setQpsSeries(qps);
        if (!silent || p99 !== null) setP99Series(p99);
        setLiveChartWindow(win);
      } catch (error) {
        if (silent || mine !== seqRef.current || ctrl.signal.aborted) return;
        showErrorToast(
          error instanceof Error ? error.message : t("ops.overview.loadFailed"),
        );
      } finally {
        if (mine === seqRef.current && !ctrl.signal.aborted) {
          setLoading(false);
        }
      }
    },
    [timeRange, t],
  );

  useEffect(() => {
    void reload(false, false);
    return () => abortRef.current?.abort();
  }, [reload]);

  useEffect(() => {
    if (silentTick === lastSilentTickRef.current) return;
    lastSilentTickRef.current = silentTick;
    if (loadingRef.current) return;
    void reload(false, true);
  }, [silentTick, reload]);

  const traffic = overview?.traffic ?? null;
  const realtime = overview?.realtime ?? null;


  const realtimeSemantics = useMemo(() => {
    if (!realtime) return t("ops.overview.realtimeNow");
    return t("ops.overview.realtimeSemantics", {
      secs: realtime.lookback_secs,
      at: formatWallClockHm(realtime.eval_at * 1000),
    });
  }, [realtime, t]);

  const fmtCompactMs = useCallback(
    (n: number | null | undefined) => {
      if (n === null || n === undefined || Number.isNaN(n)) return "—";
      const maxDigits = Math.abs(n) >= 10 ? 0 : 1;
      return new Intl.NumberFormat(locale, {
        maximumFractionDigits: maxDigits,
      }).format(n);
    },
    [locale],
  );

  const latencyHint = useCallback(
    (k: TrafficKpis | null) => {
      if (!k || k.p99_latency_ms == null) return "";
      return t("ops.overview.latencySecondary", {
        p50: fmtCompactMs(k.p50_latency_ms),
        p95: fmtCompactMs(k.p95_latency_ms),
      });
    },
    [t, fmtCompactMs],
  );

  const inventoryHint = useMemo(() => {
    if (!inventory) return "";
    return t("ops.overview.inventoryHint", {
      total: inventory.tenants.total,
      products: inventory.products.enabled,
    });
  }, [inventory, t]);

  const billingBacklogHint = useMemo(() => {
    const age = realtime?.billing_pipeline?.oldest_pending_age_seconds;
    if (age === undefined || age === null) return "";
    return t("ops.overview.billingOldestAgeHint", { age: fmt(age) });
  }, [realtime?.billing_pipeline?.oldest_pending_age_seconds, t, fmt]);

  const canDrill = (id: OverviewDrillId) => canOverviewDrill(id, drillRole);

  const drill = (id: OverviewDrillId) => {
    const target = resolveOverviewDrill(id, drillRole);
    if (!target) return;
    const query: Record<string, string> = { ...target.query };
    if (WINDOWED_DRILLS.has(id)) {
      if (target.path === TRAFFIC_PATH) {
        const drillWin = resolveRetentionRange(timeRange, 7);
        query.tr_preset = drillWin.preset;
        query.tr_start = String(drillWin.start);
        query.tr_end = String(drillWin.end);
      } else {
        const drillWin =
          timeRange.preset === "custom" ? liveChartWindow : resolveRange(timeRange);
        query.tr_preset = timeRange.preset;
        query.tr_start = String(drillWin.start);
        query.tr_end = String(drillWin.end);
      }
    }
    if (target.path === TRAFFIC_PATH && !query.tab) {
      query.tab = "customer";
    }
    void navigate(toLocationHref({ path: target.path, query }));
  };

  const openCallsWindow = () => {
    const drillWin = resolveRetentionRange(timeRange, 7);
    const target = buildCallsRoute({
      tab: "customer",
      start: drillWin.start,
      end: drillWin.end,
    });
    void navigate(toLocationHref(target));
  };

  const onQpsClick = useCallback(
    (point: MetricPointClick) => {
      if (isViewer) return;
      const span = chartWindow ? chartWindow.end - chartWindow.start : 3600;
      const windowSecs = Math.min(3600, Math.max(60, Math.ceil(span / 120)));
      void navigate(
        toLocationHref(
          buildCallsRoute({
            tab: "customer",
            start: point.timestamp - windowSecs,
            end: point.timestamp + windowSecs,
          }),
        ),
      );
    },
    [isViewer, chartWindow, navigate],
  );

  const onP99Click = useCallback(
    async (point: MetricPointClick) => {
      if (isViewer) return;
      const span = chartWindow ? chartWindow.end - chartWindow.start : 3600;
      const windowSecs = Math.min(3600, Math.max(60, Math.ceil(span / 120)));
      const start = point.timestamp - windowSecs;
      const end = point.timestamp + windowSecs;

      if (!isAdmin) {
        void navigate(
          toLocationHref(
            buildCallsRoute({
              tab: "customer",
              start,
              end,
              filters: {
                duration_us_gte: Math.max(0, Math.floor(point.value * 1000)),
              },
            }),
          ),
        );
        return;
      }

      setExemplarLoading(true);
      try {
        const res = await postOlapQuery<ExemplarRow>({
          template: "exemplar_traces",
          params: { ts: point.timestamp, window_secs: windowSecs, limit: 5 },
        });
        const rows = res.rows.filter((r) => r.trace_id);
        if (!rows.length) {
          showInfoToast(t("ops.traces.exemplarEmpty"));
          return;
        }
        const threshold = Math.floor(
          Math.min(...rows.map((r) => (r.p99_us || r.value_us) / 1000)),
        );
        void navigate(
          toLocationHref(
            buildTraceSearchRoute({
              start,
              end,
              filters: { min_duration_ms: threshold },
            }),
          ),
        );
      } catch {
        showErrorToast(t("ops.traces.loadFailed"));
      } finally {
        setExemplarLoading(false);
      }
    },
    [isViewer, isAdmin, chartWindow, navigate, t],
  );

  const firingCount = alertSummary?.firing ?? 0;
  const noTrafficInWindow =
    isMetricSeriesZeroOrEmpty(qpsSeries) && isMetricSeriesEmpty(p99Series);
  const qpsEmpty = noTrafficInWindow || isMetricSeriesEmpty(qpsSeries);
  const p99Empty = noTrafficInWindow || isMetricSeriesEmpty(p99Series);

  const p99Ms = traffic?.p99_latency_ms ?? 0;
  const latencyTone =
    p99Ms >= 2000 ? "danger" : p99Ms >= 500 ? "warning" : "primary";
  const successRateTone =
    traffic?.success_rate != null && traffic.success_rate < 99
      ? "warning"
      : "success";
  const error4xxTone = (traffic?.error_rate_4xx ?? 0) > 0 ? "warning" : "neutral";
  const error5xxTone = (traffic?.error_rate_5xx ?? 0) > 0 ? "danger" : "neutral";
  const ratelimitTone =
    (traffic?.rate_limit_rejections_per_sec ?? 0) > 0 ? "warning" : "neutral";

  return (
    <div className="space-y-4 min-w-0">
      {/* Window KPI section (merged header + time-range bar) */}
      <section className="space-y-2.5">
        <div className="flex flex-wrap lg:flex-nowrap items-center justify-between gap-2.5">
          <h2 className="text-sm font-semibold text-foreground whitespace-nowrap shrink-0">
            {t("ops.overview.sections.kpi")}
          </h2>
          <OpsTimeBar
            value={timeRange}
            onChange={setTimeRange}
            onRefresh={() => {
              setReloadTick((v) => v + 1);
              void reload(true, false);
            }}
            loading={loading}
            autoRefresh={autoRefresh}
            onAutoRefreshChange={setAutoRefresh}
            autoRefreshPaused={autoRefreshPaused}
          />
        </div>

        <div className="grid grid-cols-2 gap-3 md:grid-cols-3 xl:grid-cols-6">
          <OverviewKpiCard
            label={t("ops.overview.stats.qps")}
            value={traffic?.qps}
            unit={t("ops.units.perSec")}
            icon={<Activity className="h-3.5 w-3.5" />}
            iconTone="primary"
            loading={loading}
            locale={locale}
            interactive={canDrill("2.1")}
            onClick={() => drill("2.1")}
          />
          <OverviewKpiCard
            label={t("ops.overview.stats.successRate")}
            value={traffic?.success_rate}
            unit={t("ops.units.percent")}
            icon={<CheckCircle2 className="h-3.5 w-3.5" />}
            iconTone={successRateTone}
            loading={loading}
            locale={locale}
            interactive={canDrill("2.4")}
            onClick={() => drill("2.4")}
          />
          <OverviewKpiCard
            label={t("ops.overview.stats.latency")}
            value={traffic?.p99_latency_ms}
            unit={t("ops.units.ms")}
            hint={latencyHint(traffic)}
            icon={<Clock className="h-3.5 w-3.5" />}
            iconTone={latencyTone}
            loading={loading}
            locale={locale}
            interactive={canDrill("2.2")}
            onClick={() => drill("2.2")}
          />
          <OverviewKpiCard
            label={t("ops.overview.stats.error4xx")}
            value={traffic?.error_rate_4xx}
            unit={t("ops.units.percent")}
            icon={<AlertTriangle className="h-3.5 w-3.5" />}
            iconTone={error4xxTone}
            loading={loading}
            locale={locale}
            interactive={canDrill("2.4")}
            onClick={() => drill("2.4")}
          />
          <OverviewKpiCard
            label={t("ops.overview.stats.error5xx")}
            value={traffic?.error_rate_5xx}
            unit={t("ops.units.percent")}
            icon={<OctagonAlert className="h-3.5 w-3.5" />}
            iconTone={error5xxTone}
            loading={loading}
            locale={locale}
            interactive={canDrill("2.4")}
            onClick={() => drill("2.4")}
          />
          <OverviewKpiCard
            label={t("ops.overview.stats.ratelimit")}
            value={traffic?.rate_limit_rejections_per_sec}
            unit={t("ops.units.perSec")}
            icon={<StopCircle className="h-3.5 w-3.5" />}
            iconTone={ratelimitTone}
            loading={loading}
            locale={locale}
            interactive={canDrill("4.1")}
            onClick={() => drill("4.1")}
          />
        </div>
      </section>

      {/* Realtime section (inline zero-alert status capsule on right) */}
      <section className="space-y-2.5">
        <div className="flex flex-wrap items-center justify-between gap-2">
          <div className="flex flex-wrap items-baseline gap-2.5 min-w-0">
            <h2 className="text-sm font-semibold text-foreground">
              {t("ops.overview.sections.realtime")}
            </h2>
            <span className="text-xs text-muted-foreground font-mono-tech tabular-nums">
              {realtimeSemantics}
            </span>
          </div>

          {firingCount === 0 && (
            <div className="flex flex-wrap items-center gap-2.5 shrink-0">
              {isAdmin && (
                <CertExpiryBadge days={realtime?.cert_min_expiry_days} />
              )}
              <button
                type="button"
                onClick={() =>
                  void navigate(toLocationHref(buildAlertsRoute()))
                }
                className="inline-flex h-7 items-center gap-2 rounded-full border border-border bg-card px-3 text-xs text-foreground transition-colors hover:border-border-hover hover:bg-hover-bg cursor-pointer"
              >
                <span className="h-1.5 w-1.5 rounded-full bg-success-fg shrink-0" />
                <span className="font-medium text-foreground">
                  {t("ops.overview.alertsNone")}
                </span>
                <span className="text-border-hover">·</span>
                <span className="text-xblue">{t("ops.overview.alertsOpen")}</span>
              </button>
            </div>
          )}
        </div>

        <div
          className={cn(
            "grid grid-cols-1 gap-3 sm:grid-cols-2",
            isBiz ? "lg:grid-cols-4" : "lg:grid-cols-3",
          )}
        >
          <OverviewKpiCard
            label={t("ops.overview.stats.proxyConnections")}
            value={realtime?.proxy_active_connections}
            digits={0}
            icon={<Link2 className="h-3.5 w-3.5" />}
            iconTone="primary"
            loading={loading}
            locale={locale}
          />
          <OverviewKpiCard
            label={t("ops.overview.stats.circuitOpen")}
            value={realtime?.circuit_breaker_open_count}
            digits={0}
            icon={<PowerOff className="h-3.5 w-3.5" />}
            iconTone={
              (realtime?.circuit_breaker_open_count ?? 0) > 0
                ? "danger"
                : "neutral"
            }
            loading={loading}
            locale={locale}
            interactive={canDrill("3.2")}
            onClick={() => drill("3.2")}
          />
          <OverviewKpiCard
            label={t("ops.overview.stats.enabledTenants")}
            value={inventory?.tenants.enabled}
            hint={inventoryHint}
            digits={0}
            icon={<Building2 className="h-3.5 w-3.5" />}
            iconTone="neutral"
            mutedValue={isViewer}
            loading={loading}
            locale={locale}
          />
          {isBiz && (
            <OverviewKpiCard
              label={t("ops.overview.stats.billingBacklog")}
              value={realtime?.billing_pipeline?.backlog}
              hint={billingBacklogHint}
              digits={0}
              icon={<Layers className="h-3.5 w-3.5" />}
              iconTone={
                (realtime?.billing_pipeline?.backlog ?? 0) > 0
                  ? "warning"
                  : "neutral"
              }
              loading={loading}
              locale={locale}
              interactive={canDrill("6.1")}
              onClick={() => drill("6.1")}
            />
          )}
        </div>
      </section>

      {/* Active alerts banner (rendered prominently only when firing > 0) */}
      {firingCount > 0 && (
        <div className="rounded-lg border border-danger-fg/40 bg-danger-fg/8 px-4 shadow-[0_1px_2px_rgba(15,23,42,0.04)]">
          <div className="flex min-h-[44px] flex-wrap items-center justify-between gap-3 py-1.5">
            <div className="flex items-center gap-2.5 min-w-0">
              <span className="h-2 w-2 rounded-full bg-danger-fg shrink-0" />
              <span className="text-xs font-medium text-foreground">
                {t("ops.overview.alertsFiring", { n: firingCount })}
              </span>
              {Boolean(alertSummary?.latest.length) && (
                <Button
                  type="button"
                  variant="ghost"
                  size="xs"
                  onClick={() => setAlertsExpanded((v) => !v)}
                  className="text-danger-fg hover:text-danger-fg"
                >
                  {alertsExpanded ? (
                    <>
                      <span>{locale === LanguageEnum.ZH ? "收起" : "Collapse"}</span>
                      <ChevronUp className="h-3.5 w-3.5" />
                    </>
                  ) : (
                    <>
                      <span>{locale === LanguageEnum.ZH ? "展开" : "Expand"}</span>
                      <ChevronDown className="h-3.5 w-3.5" />
                    </>
                  )}
                </Button>
              )}
            </div>

            <div className="flex items-center gap-3 shrink-0">
              {isAdmin && (
                <CertExpiryBadge days={realtime?.cert_min_expiry_days} />
              )}
              <Button
                type="button"
                variant="link"
                size="xs"
                onClick={() => void navigate(toLocationHref(buildAlertsRoute()))}
              >
                {t("ops.overview.alertsOpen")}
              </Button>
            </div>
          </div>

          {alertsExpanded && alertSummary?.latest.length ? (
            <div className="border-t border-border-subtle py-2 space-y-1">
              {alertSummary.latest.map((item) => {
                const labelText = Object.entries(item.labels ?? {})
                  .filter(([k]) => k !== "category" && k !== "unit")
                  .map(([k, v]) => `${k}=${v}`)
                  .join(", ");
                return (
                  <button
                    key={item.id}
                    type="button"
                    onClick={() =>
                      void navigate(
                        toLocationHref(buildAlertsRoute({ eventId: item.id })),
                      )
                    }
                    className="flex w-full items-center gap-2 rounded-md px-2 py-1 text-left text-xs hover:bg-hover-bg cursor-pointer"
                  >
                    <span
                      className={cn(
                        "h-2 w-2 rounded-full shrink-0",
                        item.severity === "critical"
                          ? "bg-danger-fg"
                          : "bg-warning-fg",
                      )}
                    />
                    <span className="font-medium text-foreground shrink-0">
                      {item.rule_name}
                    </span>
                    {labelText && (
                      <span className="truncate font-mono-tech text-muted-foreground">
                        {labelText}
                      </span>
                    )}
                  </button>
                );
              })}
            </div>
          ) : null}
        </div>
      )}

      {/* Traffic quality charts */}
      <section className="space-y-2.5">
        <div className="flex items-center justify-between gap-2">
          <h2 className="text-sm font-semibold text-foreground">
            {t("ops.overview.sections.trafficQuality")}
          </h2>
          <Button
            type="button"
            variant="link"
            size="xs"
            onClick={openCallsWindow}
          >
            {t("ops.overview.trafficQualityOpenCalls")}
          </Button>
        </div>

        <div className="grid grid-cols-1 gap-4 lg:grid-cols-2">
          <ChartCard
            title={t("ops.overview.charts.qps")}
            unit={t("ops.units.perSec")}
            extra={
              <span className="text-[11px] font-mono-tech text-muted-foreground/80">
                UTC+8
              </span>
            }
            loading={loading}
            empty={!loading && qpsEmpty}
            emptyText={t("ops.charts.empty")}
            height={216}
          >
            <MetricSeriesChart
              series={qpsSeries}
              window={liveChartWindow}
              height={216}
              hideYAxisName
              onPointClick={isViewer ? undefined : onQpsClick}
            />
          </ChartCard>

          <ChartCard
            title={t("ops.overview.charts.p99")}
            unit={t("ops.units.ms")}
            extra={
              <span className="text-[11px] font-mono-tech text-muted-foreground/80">
                UTC+8
              </span>
            }
            loading={loading || exemplarLoading}
            empty={!loading && p99Empty}
            emptyText={t("ops.charts.empty")}
            height={216}
          >
            <MetricSeriesChart
              series={p99Series}
              window={liveChartWindow}
              height={216}
              hideYAxisName
              onPointClick={isViewer ? undefined : (p) => void onP99Click(p)}
            />
          </ChartCard>
        </div>
      </section>

      {/* Security & Governance summary (Admin only) */}
      {isAdmin && chartWindow && (
        <LazyMountSection minHeight={120}>
          <section className="space-y-2.5">
            <h2 className="text-sm font-semibold text-foreground">
              {t("ops.overview.sections.securityGov")}
            </h2>
            <SecurityGovSummary
              start={chartWindow.start}
              end={chartWindow.end}
              timeRange={timeRange}
              reloadTick={reloadTick}
            />
          </section>
        </LazyMountSection>
      )}

      {/* Insights: ProductTopN + RecentAnomalies + SloBudgetPanel */}
      <LazyMountSection minHeight={360}>
        <section className="space-y-3">
          <h2 className="text-sm font-semibold text-foreground">
            {t("ops.overview.sections.insight")}
          </h2>
          <ProductTopN window={chartWindow} reloadTick={reloadTick} />
          {isBiz && (
            <RecentAnomalies window={chartWindow} reloadTick={reloadTick} />
          )}
          <SloBudgetPanel
            connected={overview?.error_budget_connected}
            remaining={overview?.error_budget_remaining}
            sloName={overview?.error_budget_slo}
            reloadTick={reloadTick}
          />
        </section>
      </LazyMountSection>
    </div>
  );
}
