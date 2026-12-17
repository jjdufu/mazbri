import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import { useNavigate } from "react-router";
import type { EChartsCoreOption } from "echarts/core";
import {
  AlertTriangle,
  CircleDollarSign,
  HelpCircle,
  Percent,
  PiggyBank,
  TrendingUp,
  Wallet,
  Zap,
} from "lucide-react";
import {
  fetchFinanceBalances,
  fetchFinanceOverview,
  fetchFinanceRanks,
  type BalanceRow,
  type DailyFinancePoint,
  type FinanceOverview,
  type FinanceRankRow,
  type FinanceRanks,
} from "@/api/billing-ops";
import {
  ChartCard,
  EChartBox,
  type ChartThemeTokens,
} from "@/components/charts";
import {
  DataTablePage,
  EntityDetailCard,
  StatCard,
  StatusBadge,
  Tooltip,
  cn,
  type DataTableColumn,
} from "@/components/ui";
import { useT } from "@/locales";
import { getStatusLabel } from "@/utils/display-labels";
import { EMPTY_PLACEHOLDER, formatDays, formatMoney } from "@/utils/format";
import { showErrorToast } from "@/utils/ui/message-guard";
import { buildUniformCurrencyYAxisFormatter } from "../helpers/financeChartHelpers";

export interface FinanceOverviewPanelProps {
  days?: number;
  reloadTick?: number;
  onLoadingChange?: (loading: boolean) => void;
}

export function buildFinanceTrendOption(params: {
  dayList: readonly DailyFinancePoint[];
  costUnavailable: boolean;
  tokens: ChartThemeTokens;
  t: (key: string) => string;
}): EChartsCoreOption {
  const { dayList, costUnavailable, tokens, t } = params;
  const categories = dayList.map((d) => d.day);
  const revValues = dayList.map((d) => Number(d.revenue) || 0);
  const costValues = dayList.map((d) => Number(d.cost) || 0);
  const marginValues = dayList.map((d) =>
    d.margin == null || d.margin === "" ? 0 : Number(d.margin) || 0,
  );
  const cbproRevValues = dayList.map((d) => Number(d.cbpro_revenue) || 0);
  const savedCostValues = dayList.map(
    (d) => Number(d.saved_upstream_cost) || 0,
  );

  const allValues = costUnavailable
    ? [...revValues, ...cbproRevValues, ...savedCostValues]
    : [
        ...revValues,
        ...costValues,
        ...marginValues,
        ...cbproRevValues,
        ...savedCostValues,
      ];
  const yFormatter = buildUniformCurrencyYAxisFormatter(allValues, "¥");
  const fewDays = categories.length <= 3;

  const series: Array<Record<string, unknown>> = [
    {
      name: t("ops.finance.revenue"),
      type: "bar",
      barMaxWidth: fewDays ? 36 : 24,
      barGap: fewDays ? "18%" : "12%",
      barCategoryGap: fewDays ? "45%" : "30%",
      itemStyle: {
        color: tokens.primaryColor,
        borderRadius: [3, 3, 0, 0],
      },
      data: revValues,
    },
  ];

  if (!costUnavailable) {
    series.push(
      {
        name: t("ops.finance.cost"),
        type: "bar",
        barMaxWidth: fewDays ? 36 : 24,
        barGap: fewDays ? "18%" : "12%",
        barCategoryGap: fewDays ? "45%" : "30%",
        itemStyle: {
          color: tokens.warningColor,
          borderRadius: [3, 3, 0, 0],
        },
        data: costValues,
      },
      {
        name: t("ops.finance.margin"),
        type: "bar",
        barMaxWidth: fewDays ? 36 : 24,
        barGap: fewDays ? "18%" : "12%",
        barCategoryGap: fewDays ? "45%" : "30%",
        itemStyle: {
          color: tokens.successColor,
          borderRadius: [3, 3, 0, 0],
        },
        data: marginValues,
      },
    );
  }

  series.push(
    {
      name: t("ops.finance.cbproRevenue"),
      type: "line",
      smooth: 0.25,
      showSymbol: categories.length <= 14,
      symbolSize: 5,
      lineStyle: { width: 2, color: tokens.palette[4] ?? tokens.primaryColor },
      itemStyle: { color: tokens.palette[4] ?? tokens.primaryColor },
      data: cbproRevValues,
    },
    {
      name: t("ops.finance.savedUpstreamCost"),
      type: "line",
      smooth: 0.25,
      showSymbol: categories.length <= 14,
      symbolSize: 5,
      lineStyle: {
        width: 2,
        type: "dashed",
        color: tokens.palette[5] ?? tokens.successColor,
      },
      itemStyle: { color: tokens.palette[5] ?? tokens.successColor },
      data: savedCostValues,
    },
  );

  return {
    grid: {
      left: fewDays ? 24 : 14,
      right: fewDays ? 24 : 16,
      top: 42,
      bottom: 26,
      containLabel: true,
    },
    legend: {
      top: 6,
      right: 12,
      itemWidth: 10,
      itemHeight: 10,
      textStyle: { color: tokens.textColor, fontSize: 11 },
    },
    tooltip: {
      trigger: "axis",
      axisPointer: { type: "shadow" },
      formatter: (entries: unknown) => {
        const list = Array.isArray(entries) ? entries : [entries];
        const first = list[0] as { axisValueLabel?: string } | undefined;
        const title = first?.axisValueLabel ?? "";
        const rows = list
          .map((entry) => {
            const item = entry as {
              marker?: string;
              seriesName?: string;
              value?: number;
            };
            return `<div style="display:flex;justify-content:space-between;gap:14px;"><span>${item.marker ?? ""}${item.seriesName ?? ""}</span><b style="font-variant-numeric:tabular-nums;">¥${formatMoney(item.value ?? 0)}</b></div>`;
          })
          .join("");
        return `<div style="font-weight:600;margin-bottom:4px;">${title}</div>${rows}`;
      },
    },
    xAxis: {
      type: "category",
      data: categories,
      axisLine: { lineStyle: { color: tokens.axisLineColor } },
      axisLabel: { color: tokens.textColor, fontSize: 11 },
    },
    yAxis: {
      type: "value",
      axisLabel: {
        color: tokens.textColor,
        fontSize: 11,
        formatter: (val: number) => yFormatter(val),
      },
      splitLine: { lineStyle: { color: tokens.splitLineColor } },
    },
    series,
  };
}

export function FinanceOverviewPanel({
  days = 30,
  reloadTick = 0,
  onLoadingChange,
}: FinanceOverviewPanelProps) {
  const { t } = useT();
  const navigate = useNavigate();

  const [loading, setLoading] = useState(false);

  const [overview, setOverview] = useState<FinanceOverview | null>(null);
  const [ranks, setRanks] = useState<FinanceRanks | null>(null);
  const [balances, setBalances] = useState<BalanceRow[]>([]);

  const abortRef = useRef<AbortController | null>(null);

  const reload = useCallback(async () => {
    abortRef.current?.abort();
    const controller = new AbortController();
    abortRef.current = controller;
    setLoading(true);
    onLoadingChange?.(true);
    try {
      const [ov, rk, bal] = await Promise.all([
        fetchFinanceOverview(days, controller.signal),
        fetchFinanceRanks(days, 10, controller.signal),
        fetchFinanceBalances(200, controller.signal),
      ]);
      if (controller.signal.aborted) return;
      setOverview(ov);
      setRanks(rk);
      setBalances(bal ?? []);
    } catch {
      if (!controller.signal.aborted) {
        showErrorToast(t("ops.finance.loadFailed"));
      }
    } finally {
      if (!controller.signal.aborted) {
        setLoading(false);
        onLoadingChange?.(false);
      }
    }
  }, [days, onLoadingChange, t]);

  useEffect(() => {
    void reload();
    return () => abortRef.current?.abort();
  }, [reload, reloadTick]);

  const costUnavailable =
    overview != null && overview.cost_status === "unavailable";
  const costPartial = overview?.cost_status === "partial";

  const windowHint =
    overview?.window?.label ?? t("ops.finance.windowFallback", { days });
  const costHint = costPartial
    ? `${windowHint} · ${t("ops.finance.partialBadge")}`
    : windowHint;



  const dayList = useMemo(() => overview?.days ?? [], [overview?.days]);

  const buildTrendOption = useCallback(
    (tokens: ChartThemeTokens): EChartsCoreOption =>
      buildFinanceTrendOption({
        dayList,
        costUnavailable,
        tokens,
        t,
      }),
    [dayList, costUnavailable, t],
  );

  const rankName = (row: FinanceRankRow) =>
    row.display_name?.trim() || t("ops.finance.unnamed");

  const moneyOrDash = (value: string | null | undefined, status: string) =>
    status === "unavailable" ? EMPTY_PLACEHOLDER : formatMoney(value);

  const formatDaysCell = (val: number | null | undefined) => {
    const formatted = formatDays(val);
    return formatted === EMPTY_PLACEHOLDER
      ? formatted
      : `${formatted} ${t("ops.finance.daysUnit")}`;
  };

  return (
    <div
      className="space-y-4 min-w-0"
      data-testid="billing-finance-overview-panel"
    >

      {/* Cost Unavailable Alert */}
      {costUnavailable && (
        <div className="flex items-start gap-2.5 rounded-lg border border-warning-border bg-warning-bg px-4 py-3 text-xs text-warning-fg">
          <AlertTriangle className="mt-0.5 h-4 w-4 shrink-0" />
          <div className="space-y-0.5">
            <div className="font-semibold">
              {t("ops.finance.costUnavailableTitle")}
            </div>
            <div>{t("ops.finance.costUnavailableDesc")}</div>
          </div>
        </div>
      )}

      {/* 6 KPI Cards */}
      <div
        className={cn(
          "grid grid-cols-1 gap-3 sm:grid-cols-2 xl:grid-cols-3",
          loading && "opacity-75 transition-opacity",
        )}
      >
        <StatCard
          label={t("ops.finance.revenue")}
          value={
            overview?.revenue_total != null
              ? `${formatMoney(overview.revenue_total)} ${t("common.currencies.cny")}`
              : EMPTY_PLACEHOLDER
          }
          hint={windowHint}
          icon={
            <span className="inline-flex h-7 w-7 items-center justify-center rounded-md bg-primary-soft text-primary">
              <CircleDollarSign className="h-4 w-4" />
            </span>
          }
        />

        <StatCard
          label={t("ops.finance.cost")}
          value={
            costUnavailable || overview?.cost_total == null
              ? EMPTY_PLACEHOLDER
              : `${formatMoney(overview.cost_total)} ${t("common.currencies.cny")}`
          }
          hint={costHint}
          icon={
            <span className="inline-flex h-7 w-7 items-center justify-center rounded-md bg-warning-bg text-warning-fg">
              <Wallet className="h-4 w-4" />
            </span>
          }
        />

        <StatCard
          label={t("ops.finance.margin")}
          value={
            costUnavailable || overview?.margin_total == null
              ? EMPTY_PLACEHOLDER
              : `${formatMoney(overview.margin_total)} ${t("common.currencies.cny")}`
          }
          hint={costHint}
          icon={
            <span className="inline-flex h-7 w-7 items-center justify-center rounded-md bg-success-fg/12 text-success-fg">
              <TrendingUp className="h-4 w-4" />
            </span>
          }
        />

        <StatCard
          label={t("ops.finance.marginRate")}
          value={
            costUnavailable || overview?.margin_rate == null
              ? EMPTY_PLACEHOLDER
              : `${overview.margin_rate.toFixed(1)}%`
          }
          hint={costHint}
          icon={
            <span className="inline-flex h-7 w-7 items-center justify-center rounded-md bg-primary-soft text-primary">
              <Percent className="h-4 w-4" />
            </span>
          }
        />

        <StatCard
          label={t("ops.finance.cbproRevenue")}
          value={
            overview?.cbpro_revenue_total != null
              ? `${formatMoney(overview.cbpro_revenue_total)} ${t("common.currencies.cny")}`
              : EMPTY_PLACEHOLDER
          }
          hint={windowHint}
          icon={
            <span className="inline-flex h-7 w-7 items-center justify-center rounded-md bg-xblue-soft text-xblue">
              <Zap className="h-4 w-4" />
            </span>
          }
        />

        <StatCard
          label={t("ops.finance.savedUpstreamCost")}
          value={
            overview?.saved_upstream_cost_total != null
              ? `${formatMoney(overview.saved_upstream_cost_total)} ${t("common.currencies.cny")}`
              : EMPTY_PLACEHOLDER
          }
          hint={windowHint}
          icon={
            <span className="inline-flex h-7 w-7 items-center justify-center rounded-md bg-success-fg/12 text-success-fg">
              <PiggyBank className="h-4 w-4" />
            </span>
          }
        />
      </div>

      {/* Inverted Days Alert */}
      {(overview?.inverted_days?.length ?? 0) > 0 && (
        <div className="flex items-start gap-2.5 rounded-lg border border-warning-border bg-warning-bg px-4 py-3 text-xs text-warning-fg">
          <AlertTriangle className="mt-0.5 h-4 w-4 shrink-0" />
          <div className="space-y-0.5">
            <div className="font-semibold">{t("ops.finance.invertedWarn")}</div>
            <div className="font-mono-tech">
              {overview?.inverted_days.join(", ")}
            </div>
          </div>
        </div>
      )}

      {/* Trend Chart (A-02 Fix: uniform Y-axis + balanced bar width) */}
      <ChartCard
        title={t("ops.finance.trend")}
        loading={loading}
        empty={dayList.length === 0}
        height={280}
        testId="finance-trend-chart-card"
      >
        <EChartBox
          option={buildTrendOption}
          height={280}
          testId="finance-trend-chart"
        />
      </ChartCard>

      {/* 3 Rankings Grid (Top 10 each) */}
      <div className="grid grid-cols-1 gap-4 lg:grid-cols-3">
        <EntityDetailCard
          title={t("ops.finance.rankTenant")}
          bodyClassName="p-0"
        >
          <DataTablePage<FinanceRankRow>
            embedded
            paginated={false}
            loading={loading}
            data={(ranks?.by_tenant ?? []).slice(0, 10)}
            getRowId={(r) => r.key}
            emptyText={t("common.feedback.noData")}
            onRowClick={(row) => {
              if (row.tenant_code) {
                void navigate(
                  `/operations/tenants/${row.tenant_code}?tab=account`,
                );
              }
            }}
            columns={[
              {
                id: "tenant_name",
                header: t("ops.finance.tenantName"),
                sortValue: (row) => rankName(row),
                textValue: (row) => rankName(row),
                cell: (row) => (
                  <span className="font-medium truncate block max-w-[140px]">
                    {rankName(row)}
                  </span>
                ),
              },
              {
                id: "tenant_code",
                header: t("ops.finance.tenantCode"),
                sortValue: (row) => row.tenant_code?.trim() || "",
                textValue: (row) =>
                  row.tenant_code?.trim() || EMPTY_PLACEHOLDER,
                cell: (row) => (
                  <span className="font-mono-tech text-muted-foreground">
                    {row.tenant_code?.trim() || EMPTY_PLACEHOLDER}
                  </span>
                ),
              },
              {
                id: "revenue",
                header: t("ops.finance.revenue"),
                align: "right",
                sortValue: (row) => Number(row.revenue) || 0,
                textValue: (row) => formatMoney(row.revenue),
                cell: (row) => (
                  <span className="font-mono-tech tabular-nums">
                    {formatMoney(row.revenue)}
                  </span>
                ),
              },
            ]}
          />
        </EntityDetailCard>

        <EntityDetailCard
          title={t("ops.finance.rankProduct")}
          bodyClassName="p-0"
        >
          <DataTablePage<FinanceRankRow>
            embedded
            paginated={false}
            loading={loading}
            data={(ranks?.by_product ?? []).slice(0, 10)}
            getRowId={(r) => r.key}
            emptyText={t("common.feedback.noData")}
            columns={[
              {
                id: "product_name",
                header: t("ops.finance.productName"),
                sortValue: (row) => rankName(row),
                textValue: (row) => rankName(row),
                cell: (row) => (
                  <span className="font-medium truncate block max-w-[200px]">
                    {rankName(row)}
                  </span>
                ),
              },
              {
                id: "revenue",
                header: t("ops.finance.revenue"),
                align: "right",
                sortValue: (row) => Number(row.revenue) || 0,
                textValue: (row) => formatMoney(row.revenue),
                cell: (row) => (
                  <span className="font-mono-tech tabular-nums">
                    {formatMoney(row.revenue)}
                  </span>
                ),
              },
            ]}
          />
        </EntityDetailCard>

        <EntityDetailCard
          title={t("ops.finance.rankSupplier")}
          bodyClassName="p-0"
        >
          <DataTablePage<FinanceRankRow>
            embedded
            paginated={false}
            loading={loading}
            data={(ranks?.by_supplier ?? []).slice(0, 10)}
            getRowId={(r) => r.key}
            emptyText={t("common.feedback.noData")}
            columns={[
              {
                id: "supplier_name",
                header: t("ops.finance.supplierName"),
                sortValue: (row) => rankName(row),
                textValue: (row) => rankName(row),
                cell: (row) => (
                  <span className="font-medium truncate block max-w-[200px]">
                    {rankName(row)}
                  </span>
                ),
              },
              {
                id: "cost",
                header: t("ops.finance.cost"),
                align: "right",
                sortValue: (row) =>
                  row.cost_status === "unavailable"
                    ? null
                    : Number(row.cost) || 0,
                textValue: (row) => moneyOrDash(row.cost, row.cost_status),
                cell: (row) => (
                  <span className="font-mono-tech tabular-nums">
                    {moneyOrDash(row.cost, row.cost_status)}
                  </span>
                ),
              },
            ]}
          />
        </EntityDetailCard>
      </div>

      {/* Balances & Days Remaining Table (auto-paginated via DataTablePage) */}
      <EntityDetailCard title={t("ops.finance.balances")} bodyClassName="p-0">
        <DataTablePage<BalanceRow>
          embedded
          loading={loading}
          data={balances}
          getRowId={(r) => r.tenant_id}
          emptyText={t("common.feedback.noData")}
          onRowClick={(row) => {
            if (row.tenant_code) {
              void navigate(
                `/operations/tenants/${row.tenant_code}?tab=account`,
              );
            }
          }}
          columns={
            [
              {
                id: "tenant_name",
                header: t("ops.finance.tenantName"),
                sortValue: (row) =>
                  row.tenant_name?.trim() ||
                  row.tenant_code?.trim() ||
                  t("ops.finance.unnamed"),
                textValue: (row) =>
                  row.tenant_name?.trim() ||
                  row.tenant_code?.trim() ||
                  t("ops.finance.unnamed"),
                cell: (row) => (
                  <span className="font-medium text-primary">
                    {row.tenant_name?.trim() ||
                      row.tenant_code?.trim() ||
                      t("ops.finance.unnamed")}
                  </span>
                ),
              },
              {
                id: "tenant_code",
                header: t("ops.finance.tenantCode"),
                sortValue: (row) => row.tenant_code?.trim() || "",
                textValue: (row) =>
                  row.tenant_code?.trim() || EMPTY_PLACEHOLDER,
                cell: (row) => (
                  <span className="font-mono-tech text-muted-foreground">
                    {row.tenant_code?.trim() || EMPTY_PLACEHOLDER}
                  </span>
                ),
              },
              {
                id: "balance",
                header: t("ops.finance.cashBalance"),
                align: "right",
                sortValue: (row) => Number(row.balance) || 0,
                textValue: (row) => formatMoney(row.balance),
                cell: (row) => (
                  <span className="font-mono-tech tabular-nums">
                    {formatMoney(row.balance)}
                  </span>
                ),
              },
              {
                id: "credit_limit",
                header: t("ops.finance.creditLimit"),
                align: "right",
                sortValue: (row) => Number(row.credit_limit) || 0,
                textValue: (row) => formatMoney(row.credit_limit),
                cell: (row) => (
                  <span className="font-mono-tech tabular-nums">
                    {formatMoney(row.credit_limit)}
                  </span>
                ),
              },
              {
                id: "available_balance",
                minWidth: 124,
                header: (
                  <span className="inline-flex items-center justify-end gap-1">
                    <span>{t("ops.finance.available")}</span>
                    <Tooltip content={t("ops.finance.availableTooltip")}>
                      <span
                        onClick={(e) => e.stopPropagation()}
                        className="inline-flex text-muted-foreground hover:text-foreground cursor-help"
                      >
                        <HelpCircle className="h-3.5 w-3.5" />
                      </span>
                    </Tooltip>
                  </span>
                ),
                align: "right",
                sortValue: (row) => Number(row.available_balance) || 0,
                textValue: (row) => formatMoney(row.available_balance),
                cell: (row) => (
                  <span className="font-mono-tech tabular-nums font-medium">
                    {formatMoney(row.available_balance)}
                  </span>
                ),
              },
              {
                id: "recent_recharge",
                header: t("ops.finance.recharge"),
                align: "right",
                sortValue: (row) => Number(row.recent_recharge) || 0,
                textValue: (row) => formatMoney(row.recent_recharge),
                cell: (row) => (
                  <span className="font-mono-tech tabular-nums">
                    {formatMoney(row.recent_recharge)}
                  </span>
                ),
              },
              {
                id: "avg_daily_spend",
                header: t("ops.finance.avgSpend"),
                align: "right",
                sortValue: (row) => Number(row.avg_daily_spend) || 0,
                textValue: (row) => formatMoney(row.avg_daily_spend),
                cell: (row) => (
                  <span className="font-mono-tech tabular-nums">
                    {formatMoney(row.avg_daily_spend)}
                  </span>
                ),
              },
              {
                id: "days_remaining",
                header: t("ops.finance.daysLeft"),
                align: "right",
                sortValue: (row) =>
                  row.days_remaining != null &&
                  Number.isFinite(row.days_remaining)
                    ? row.days_remaining
                    : null,
                textValue: (row) => formatDaysCell(row.days_remaining),
                cell: (row) => {
                  const lowDays =
                    row.days_remaining != null &&
                    Number.isFinite(row.days_remaining) &&
                    row.days_remaining <= 7;
                  return (
                    <span
                      className={cn(
                        "font-mono-tech tabular-nums",
                        lowDays && "font-semibold text-warning-fg",
                      )}
                    >
                      {formatDaysCell(row.days_remaining)}
                    </span>
                  );
                },
              },
              {
                id: "status",
                header: t("ops.finance.status"),
                sortValue: (row) => getStatusLabel(row.status),
                textValue: (row) => getStatusLabel(row.status),
                cell: (row) => (
                  <StatusBadge
                    status={row.status}
                    label={getStatusLabel(row.status)}
                  />
                ),
              },
            ] satisfies DataTableColumn<BalanceRow>[]
          }
        />
      </EntityDetailCard>
    </div>
  );
}
