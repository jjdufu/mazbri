import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import type { EChartsCoreOption } from "echarts";
import { CheckCircle2 } from "lucide-react";
import { postOlapQuery } from "@/api/olap";
import {
  fetchTenantAccount,
  fetchTenantApiKeys,
  fetchTenantCacheConfig,
  fetchTenantCrypto,
  fetchTenantProducts,
  fetchTenantRateLimitConfig,
  fetchTenantSpend,
  fetchTenantWhitelist,
  type TenantSpend,
} from "@/api/tenant";
import { EChartBox, type ChartThemeTokens } from "@/components/charts";
import {
  Badge,
  DetailFormSection,
  DetailKeyValueGrid,
  MetricStrip,
  cn,
  type DetailFieldItem,
} from "@/components/ui";
import { useT } from "@/locales";
import { useAuthStore } from "@/stores/auth";
import type { TenantErrorRow, TenantOverviewRow } from "@/types/api/olap";
import type {
  TenantAccount,
  TenantCacheConfig,
  TenantCryptoBundle,
  TenantRateLimitConfig,
} from "@/types/api/tenant";
import {
  EMPTY_PLACEHOLDER,
  formatDisplayDateYmd,
  formatMoney,
} from "@/utils/format";
import { isBizRole } from "@/utils/ops/roles";
import { PRESET_SECONDS } from "@/utils/ops/time-range";
import { showErrorToast } from "@/utils/ui/message-guard";

export interface Overview360TabProps {
  tenantCode: string;
}

function last30DayRangeUtc8(): { from: string; to: string } {
  const now = Date.now();
  return {
    from: formatDisplayDateYmd(now - 29 * 86_400_000),
    to: formatDisplayDateYmd(now),
  };
}

export function Overview360Tab({ tenantCode }: Overview360TabProps) {
  const { t } = useT();
  const role = useAuthStore((s) => s.info.role);
  const isBiz = isBizRole(role);

  const [loading, setLoading] = useState(false);
  const [overview, setOverview] = useState<TenantOverviewRow | null>(null);
  const [spend, setSpend] = useState<TenantSpend | null>(null);
  const [errors, setErrors] = useState<TenantErrorRow[]>([]);
  const [account, setAccount] = useState<TenantAccount | null>(null);
  const [productCount, setProductCount] = useState<number | null>(null);
  const [activeKeyCount, setActiveKeyCount] = useState<number | null>(null);
  const [crypto, setCrypto] = useState<TenantCryptoBundle | null>(null);
  const [whitelistCount, setWhitelistCount] = useState<number | null>(null);
  const [rateLimit, setRateLimit] = useState<TenantRateLimitConfig | null>(
    null,
  );
  const [cacheConfig, setCacheConfig] = useState<TenantCacheConfig | null>(
    null,
  );

  const abortRef = useRef<AbortController | null>(null);

  const reload = useCallback(async () => {
    if (!tenantCode) {
      setOverview(null);
      setSpend(null);
      setErrors([]);
      return;
    }
    abortRef.current?.abort();
    const controller = new AbortController();
    abortRef.current = controller;
    setLoading(true);
    try {
      const range = last30DayRangeUtc8();
      const end = Math.floor(Date.now() / 1000);
      const start = end - PRESET_SECONDS["24h"];
      const settled = await Promise.allSettled([
        postOlapQuery<TenantOverviewRow>(
          {
            template: "tenant_overview",
            params: { tenant_code: tenantCode, start, end },
          },
          controller.signal,
        ),
        postOlapQuery<TenantErrorRow>(
          {
            template: "tenant_errors",
            params: { tenant_code: tenantCode, start, end, limit: 20 },
          },
          controller.signal,
        ),
        isBiz
          ? fetchTenantSpend(tenantCode, range, controller.signal)
          : Promise.resolve(null),
        isBiz
          ? fetchTenantAccount(tenantCode, controller.signal)
          : Promise.resolve(null),
        fetchTenantProducts(
          tenantCode,
          { page: 1, page_size: 1 },
          controller.signal,
        ),
        isBiz
          ? fetchTenantApiKeys(tenantCode, controller.signal)
          : Promise.resolve(null),
        isBiz
          ? fetchTenantCrypto(tenantCode, controller.signal)
          : Promise.resolve(null),
        fetchTenantWhitelist(tenantCode, controller.signal),
        fetchTenantRateLimitConfig(tenantCode, controller.signal),
        fetchTenantCacheConfig(tenantCode, controller.signal),
      ]);
      if (controller.signal.aborted) return;

      const [
        ovRes,
        erRes,
        spRes,
        accRes,
        prodRes,
        keyRes,
        cryptoRes,
        wlRes,
        rlRes,
        cacheRes,
      ] = settled;

      setOverview(
        ovRes.status === "fulfilled" ? (ovRes.value.rows?.[0] ?? null) : null,
      );
      setErrors(erRes.status === "fulfilled" ? (erRes.value.rows ?? []) : []);
      setSpend(spRes.status === "fulfilled" ? spRes.value : null);
      setAccount(accRes.status === "fulfilled" ? accRes.value : null);
      setProductCount(
        prodRes.status === "fulfilled"
          ? (prodRes.value.pagination?.total ??
              prodRes.value.products?.length ??
              0)
          : null,
      );
      setActiveKeyCount(
        keyRes.status === "fulfilled" && keyRes.value
          ? (keyRes.value.keys ?? []).filter((k) => k.is_active).length
          : null,
      );
      setCrypto(cryptoRes.status === "fulfilled" ? cryptoRes.value : null);
      setWhitelistCount(
        wlRes.status === "fulfilled" ? (wlRes.value.entries ?? []).length : null,
      );
      setRateLimit(rlRes.status === "fulfilled" ? rlRes.value : null);
      setCacheConfig(cacheRes.status === "fulfilled" ? cacheRes.value : null);

      if (ovRes.status === "rejected" && erRes.status === "rejected") {
        showErrorToast(t("tenant.overview360.loadFailed"));
      }
    } finally {
      if (!controller.signal.aborted) {
        setLoading(false);
      }
    }
  }, [tenantCode, isBiz, t]);

  useEffect(() => {
    void reload();
    return () => abortRef.current?.abort();
  }, [reload]);

  const currency = account?.currency || "CNY";

  const spendDisplay = useMemo(() => {
    const raw = spend?.tenant_spend;
    if (raw == null || raw === "") return EMPTY_PLACEHOLDER;
    const formatted = formatMoney(raw);
    return formatted === EMPTY_PLACEHOLDER
      ? EMPTY_PLACEHOLDER
      : `${currency} ${formatted}`;
  }, [spend, currency]);

  const availableDisplay = useMemo(() => {
    if (!account) return EMPTY_PLACEHOLDER;
    return `${currency} ${formatMoney(account.available_balance ?? account.balance ?? "0")}`;
  }, [account, currency]);

  const totalErrorCount = useMemo(
    () => errors.reduce((acc, row) => acc + (Number(row.count) || 0), 0),
    [errors],
  );

  const errorTableRows = useMemo(
    () =>
      errors.map((row) => {
        const count = Number(row.count) || 0;
        const pct = totalErrorCount > 0 ? (count / totalErrorCount) * 100 : 0;
        return {
          ...row,
          count,
          pct,
          share: `${pct.toFixed(1)}%`,
        };
      }),
    [errors, totalErrorCount],
  );

  const topErrors = useMemo(
    () => errorTableRows.slice(0, 10),
    [errorTableRows],
  );

  const errorChartHeight = useMemo(() => {
    const count = topErrors.length;
    return Math.min(260, Math.max(140, count * 38 + 56));
  }, [topErrors.length]);

  const buildErrorChartOption = useCallback(
    (tokens: ChartThemeTokens): EChartsCoreOption => {
      const reversed = [...topErrors].reverse();
      const categories = reversed.map((r) => r.error_code);
      const data = reversed.map((r) => ({
        value: r.count,
        share: r.share,
      }));
      const maxVal = Math.max(1, ...reversed.map((r) => r.count));

      return {
        grid: {
          left: 8,
          right: 72,
          top: 12,
          bottom: 20,
          containLabel: true,
        },
        tooltip: {
          trigger: "axis",
          axisPointer: { type: "shadow" },
          formatter: (params: unknown) => {
            const list = Array.isArray(params) ? params : [params];
            const first = list[0] as
              | { name?: string; value?: number; data?: { share?: string } }
              | undefined;
            if (!first) return "";
            const val = Number(first.value ?? 0).toLocaleString();
            const share = first.data?.share ?? "";
            return `<div style="font-weight:600;margin-bottom:4px;">${first.name ?? ""}</div><div>${t("tenant.overview360.count")}: <b>${val}</b> (${share})</div>`;
          },
        },
        xAxis: {
          type: "value",
          min: 0,
          max: Math.ceil(maxVal * 1.15),
          minInterval: 1,
          axisLabel: { color: tokens.textColor, fontSize: 11 },
          splitLine: { lineStyle: { color: tokens.splitLineColor } },
        },
        yAxis: {
          type: "category",
          data: categories,
          axisLine: { lineStyle: { color: tokens.axisLineColor } },
          axisLabel: {
            color: tokens.textColor,
            fontSize: 11,
            width: 120,
            overflow: "truncate",
          },
        },
        series: [
          {
            name: t("tenant.overview360.count"),
            type: "bar",
            barMaxWidth: 24,
            barCategoryGap: "42%",
            itemStyle: {
              color: tokens.primaryColor,
              borderRadius: [0, 4, 4, 0],
            },
            label: {
              show: true,
              position: "right",
              color: tokens.textColor,
              fontSize: 11,
              formatter: (p: unknown) => {
                const item = p as {
                  value?: number;
                  data?: { share?: string };
                };
                const cnt = Number(item.value ?? 0).toLocaleString();
                const share = item.data?.share ?? "";
                return share ? `${cnt} (${share})` : cnt;
              },
            },
            data,
          },
        ],
      };
    },
    [topErrors, t],
  );

  const policySummaryItems = useMemo<DetailFieldItem[]>(() => {
    const cryptoMode = crypto?.profile?.encryption_mode ?? "none";
    const cryptoLabel =
      cryptoMode === "full"
        ? t("tenant.transportEncryption.modes.full")
        : cryptoMode === "request"
          ? t("tenant.transportEncryption.modes.request")
          : t("tenant.transportEncryption.modes.none");

    const list: DetailFieldItem[] = [];

    if (isBiz) {
      list.push(
        {
          key: "api-keys",
          label: t("tenant.detail.tabs.apiKeys"),
          value: (
            <div className="inline-flex flex-wrap items-center gap-2">
              <Badge
                variant={
                  activeKeyCount && activeKeyCount > 0 ? "success" : "neutral"
                }
              >
                {activeKeyCount && activeKeyCount > 0
                  ? t("common.status.enabled")
                  : t("tenant.overview360.notConfigured")}
              </Badge>
              {activeKeyCount != null && activeKeyCount > 0 && (
                <span className="font-mono-tech text-xs text-muted-foreground tabular-nums">
                  {t("tenant.overview360.apiKeyActiveCount", {
                    count: activeKeyCount,
                  })}
                </span>
              )}
            </div>
          ),
        },
        {
          key: "encryption",
          label: t("tenant.detail.tabs.transportEncryption"),
          value: (
            <div className="inline-flex flex-wrap items-center gap-2">
              <Badge variant={cryptoMode !== "none" ? "xblue" : "neutral"}>
                {cryptoLabel}
              </Badge>
              {cryptoMode !== "none" && crypto?.profile?.data_alg && (
                <span className="font-mono-tech text-xs text-muted-foreground">
                  {crypto.profile.data_alg}
                </span>
              )}
            </div>
          ),
        },
      );
    }

    list.push(
      {
        key: "whitelist",
        label: t("tenant.detail.tabs.whitelist"),
        value: (
          <div className="inline-flex flex-wrap items-center gap-2">
            <Badge
              variant={
                whitelistCount && whitelistCount > 0 ? "success" : "neutral"
              }
            >
              {whitelistCount && whitelistCount > 0
                ? t("common.status.enabled")
                : t("tenant.overview360.unlimited")}
            </Badge>
            {whitelistCount != null && whitelistCount > 0 && (
              <span className="font-mono-tech text-xs text-muted-foreground tabular-nums">
                {t("tenant.overview360.ipWhitelistCount", {
                  count: whitelistCount,
                })}
              </span>
            )}
          </div>
        ),
      },
      {
        key: "rate-limit",
        label: t("tenant.detail.tabs.rateLimit"),
        value: (
          <div className="inline-flex flex-wrap items-center gap-2">
            <Badge variant={rateLimit?.enabled ? "success" : "neutral"}>
              {rateLimit?.enabled
                ? t("common.status.enabled")
                : t("common.status.disabled")}
            </Badge>
            {rateLimit?.enabled && (
              <span className="font-mono-tech text-xs text-muted-foreground tabular-nums">
                {rateLimit.max_concurrent} QPS
              </span>
            )}
          </div>
        ),
      },
      {
        key: "cache",
        label: t("tenant.detail.tabs.cache"),
        value: (
          <div className="inline-flex flex-wrap items-center gap-2">
            <Badge variant={cacheConfig?.enabled ? "success" : "neutral"}>
              {cacheConfig?.enabled
                ? t("common.status.enabled")
                : t("common.status.disabled")}
            </Badge>
            {cacheConfig?.enabled && (
              <span className="font-mono-tech text-xs text-muted-foreground tabular-nums">
                {cacheConfig.default_ttl}s TTL
              </span>
            )}
          </div>
        ),
      },
    );

    return list;
  }, [
    isBiz,
    activeKeyCount,
    crypto,
    whitelistCount,
    rateLimit,
    cacheConfig,
    t,
  ]);

  return (
    <div
      className={cn(
        "space-y-6 pb-6 min-w-0",
        loading && "opacity-75 transition-opacity",
      )}
      data-testid="tenant-overview360-tab"
    >
      <MetricStrip
        items={[
          isBiz
            ? {
                key: "available",
                label: t("tenant.overview360.availableBalance"),
                value: availableDisplay,
                hint: account?.status
                  ? account.status === "active"
                    ? t("tenant.account.status.active")
                    : t("tenant.account.status.frozen")
                  : undefined,
              }
            : null,
          isBiz
            ? {
                key: "spend",
                label: t("tenant.overview360.tenantSpend"),
                value: spendDisplay,
                hint: spend?.window?.label || t("ops.timeRange.presets.30d"),
              }
            : null,
          {
            key: "products",
            label: t("tenant.overview360.grantedProducts"),
            value:
              productCount != null
                ? productCount.toLocaleString()
                : EMPTY_PLACEHOLDER,
          },
          {
            key: "calls",
            label: t("tenant.overview360.calls"),
            value:
              overview?.calls != null
                ? Math.round(overview.calls).toLocaleString()
                : EMPTY_PLACEHOLDER,
            hint: t("ops.timeRange.presets.24h"),
          },
          {
            key: "quality",
            label: `${t("tenant.overview360.successRate")} / ${t("tenant.overview360.p95")}`,
            value:
              overview?.success_rate != null
                ? `${overview.success_rate.toFixed(1)}%`
                : EMPTY_PLACEHOLDER,
            hint:
              overview?.p95_ms != null
                ? `${t("tenant.overview360.p95")} ${Math.round(overview.p95_ms)} ms`
                : t("ops.timeRange.presets.24h"),
          },
        ]}
      />

      <DetailFormSection title={t("tenant.overview360.policySummary")} divider>
        <DetailKeyValueGrid columns={3} items={policySummaryItems} />
      </DetailFormSection>

      <DetailFormSection title={t("tenant.overview360.errors")} divider>
        {errors.length === 0 && !loading ? (
          <div className="flex items-center gap-2 py-1 text-xs text-muted-foreground">
            <CheckCircle2 className="h-4 w-4 shrink-0 text-success-fg" />
            <span>{t("tenant.overview360.noErrors24h")}</span>
          </div>
        ) : (
          <div className="grid grid-cols-1 gap-6 lg:grid-cols-12 items-start">
            <div className="lg:col-span-7 rounded-lg bg-muted/25 p-3">
              <EChartBox
                option={buildErrorChartOption}
                height={errorChartHeight}
                testId="tenant-errors-chart"
              />
            </div>

            <div className="lg:col-span-5 overflow-x-auto">
              <table className="w-full border-collapse text-xs text-foreground">
                <thead>
                  <tr className="border-b border-border-subtle text-muted-foreground">
                    <th className="h-8 pr-3 text-left font-medium whitespace-nowrap">
                      {t("tenant.overview360.errorCode")}
                    </th>
                    <th className="h-8 px-3 text-right font-medium whitespace-nowrap">
                      {t("tenant.overview360.count")}
                    </th>
                    <th className="h-8 pl-3 text-right font-medium whitespace-nowrap">
                      {t("ops.common.share")}
                    </th>
                  </tr>
                </thead>
                <tbody className="divide-y divide-border-subtle/60">
                  {errorTableRows.map((row) => (
                    <tr
                      key={row.error_code}
                      className="transition-colors hover:bg-hover-bg/60"
                    >
                      <td className="py-2 pr-3 font-mono-tech text-foreground">
                        {row.error_code}
                      </td>
                      <td className="px-3 py-2 text-right font-mono-tech tabular-nums">
                        {row.count.toLocaleString()}
                      </td>
                      <td className="py-2 pl-3 text-right font-mono-tech tabular-nums text-muted-foreground">
                        {row.share}
                      </td>
                    </tr>
                  ))}
                </tbody>
              </table>
            </div>
          </div>
        )}
      </DetailFormSection>
    </div>
  );
}
