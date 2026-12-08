import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import type { EChartsCoreOption } from "echarts/core";
import {
  Activity,
  AlertCircle,
  AlertTriangle,
  CheckCircle2,
  Package,
  ShieldCheck,
  TrendingUp,
  Wallet,
} from "lucide-react";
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
import { ChartCard, EChartBox, type ChartThemeTokens } from "@/components/charts";
import { detectLegacyAlgorithms } from "@/components/crypto/cryptoSuiteState";
import { escapeHtml } from "@/utils/html";
import {
  Badge,
  Button,
  DetailKeyValueGrid,
  SettingsSectionCard,
  StatCard,
  Tooltip,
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
import type { TenantDetailTabKey } from "../TenantDetailPage";

export interface Overview360TabProps {
  tenantCode: string;
  onSelectTab?: (tab: TenantDetailTabKey) => void;
  onProductCountChange?: (count: number) => void;
}

function last30DayRangeUtc8(): { from: string; to: string } {
  const now = Date.now();
  return {
    from: formatDisplayDateYmd(now - 29 * 86_400_000),
    to: formatDisplayDateYmd(now),
  };
}

export function Overview360Tab({
  tenantCode,
  onSelectTab,
  onProductCountChange,
}: Overview360TabProps) {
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
  const [failedSections, setFailedSections] = useState<{
    errors: boolean;
    apiKeys: boolean;
    crypto: boolean;
    whitelist: boolean;
    rateLimit: boolean;
    cache: boolean;
  }>({
    errors: false,
    apiKeys: false,
    crypto: false,
    whitelist: false,
    rateLimit: false,
    cache: false,
  });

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

      const resolvedProductTotal =
        prodRes.status === "fulfilled"
          ? (prodRes.value.pagination?.total ??
              prodRes.value.products?.length ??
              0)
          : null;
      setProductCount(resolvedProductTotal);
      if (resolvedProductTotal !== null) {
        onProductCountChange?.(resolvedProductTotal);
      }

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
      setFailedSections({
        errors: erRes.status === "rejected",
        apiKeys: isBiz && keyRes.status === "rejected",
        crypto: isBiz && cryptoRes.status === "rejected",
        whitelist: wlRes.status === "rejected",
        rateLimit: rlRes.status === "rejected",
        cache: cacheRes.status === "rejected",
      });

      if (ovRes.status === "rejected" && erRes.status === "rejected") {
        showErrorToast(t("tenant.overview360.loadFailed"));
      }
    } finally {
      if (!controller.signal.aborted) {
        setLoading(false);
      }
    }
  }, [tenantCode, isBiz, onProductCountChange, t]);

  useEffect(() => {
    void reload();
    return () => abortRef.current?.abort();
  }, [reload]);

  const currency = account?.currency || "CNY";
  const currencyPrefix = currency === "CNY" ? "" : `${currency} `;

  const spendDisplay = useMemo(() => {
    const raw = spend?.tenant_spend;
    if (raw == null || raw === "") return EMPTY_PLACEHOLDER;
    const formatted = formatMoney(raw);
    return formatted === EMPTY_PLACEHOLDER
      ? EMPTY_PLACEHOLDER
      : `${currencyPrefix}${formatted}`;
  }, [spend, currencyPrefix]);

  const availableDisplay = useMemo(() => {
    if (!account) return EMPTY_PLACEHOLDER;
    const formatted = formatMoney(
      account.available_balance ?? account.balance ?? "0",
    );
    return formatted === EMPTY_PLACEHOLDER
      ? EMPTY_PLACEHOLDER
      : `${currencyPrefix}${formatted}`;
  }, [account, currencyPrefix]);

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
    return Math.min(240, Math.max(140, count * 36 + 52));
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
          top: 10,
          bottom: 16,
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
            return `<div style="font-weight:600;margin-bottom:4px;">${escapeHtml(first.name ?? "")}</div><div>${escapeHtml(t("tenant.overview360.count"))}: <b>${escapeHtml(val)}</b> (${escapeHtml(share)})</div>`;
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
            barMaxWidth: 22,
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

    const legacyAlgs =
      cryptoMode !== "none" && crypto?.profile
        ? detectLegacyAlgorithms({
            dataAlg: crypto.profile.data_alg ?? null,
            macAlg: crypto.profile.mac_alg ?? null,
          })
        : [];
    const legacyWarning =
      legacyAlgs.length > 0
        ? t("tenant.transportEncryption.hints.legacyRisk", {
            algorithms: legacyAlgs.map((item) => item.label).join(", "),
          })
        : "";

    const cipherSummary =
      cryptoMode !== "none" && crypto?.profile
        ? [crypto.profile.data_alg, crypto.profile.mac_alg]
            .filter(Boolean)
            .join(" + ") || crypto.profile.suite
        : "";

    const renderFailedBadge = () => (
      <span className="inline-flex items-center gap-2">
        <Badge variant="danger">{t("common.feedback.loadFailed")}</Badge>
        <Button
          type="button"
          variant="link"
          size="xs"
          onClick={(e) => {
            e.stopPropagation();
            void reload();
          }}
        >
          {t("common.actions.retry")}
        </Button>
      </span>
    );

    const list: DetailFieldItem[] = [];

    if (isBiz) {
      list.push(
        {
          key: "api-keys",
          label: t("tenant.detail.tabs.apiKeys"),
          onClick: onSelectTab ? () => onSelectTab("security") : undefined,
          value: failedSections.apiKeys ? (
            renderFailedBadge()
          ) : (
            <span className="inline-flex flex-wrap items-center gap-2">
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
            </span>
          ),
        },
        {
          key: "encryption",
          label: t("tenant.detail.tabs.transportEncryption"),
          onClick: onSelectTab ? () => onSelectTab("security") : undefined,
          value: failedSections.crypto ? (
            renderFailedBadge()
          ) : (
            <span className="inline-flex flex-wrap items-center gap-2">
              <Badge variant={cryptoMode !== "none" ? "xblue" : "neutral"}>
                {cryptoLabel}
              </Badge>
              {cipherSummary && (
                <span className="font-mono-tech text-xs text-muted-foreground">
                  {cipherSummary}
                </span>
              )}
              {legacyWarning && (
                <Tooltip content={legacyWarning}>
                  <span className="inline-flex items-center text-warning-fg">
                    <AlertTriangle className="h-3.5 w-3.5" />
                  </span>
                </Tooltip>
              )}
            </span>
          ),
        },
      );
    }

    list.push(
      {
        key: "whitelist",
        label: t("tenant.detail.tabs.whitelist"),
        onClick: onSelectTab ? () => onSelectTab("security") : undefined,
        value: failedSections.whitelist ? (
          renderFailedBadge()
        ) : (
          <span className="inline-flex flex-wrap items-center gap-2">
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
          </span>
        ),
      },
      {
        key: "rate-limit",
        label: t("tenant.detail.tabs.rateLimit"),
        onClick: onSelectTab ? () => onSelectTab("rate-limit-cache") : undefined,
        value: failedSections.rateLimit ? (
          renderFailedBadge()
        ) : (
          <span className="inline-flex flex-wrap items-center gap-2">
            <Badge variant={rateLimit?.enabled ? "success" : "neutral"}>
              {rateLimit?.enabled
                ? t("common.status.enabled")
                : t("common.status.disabled")}
            </Badge>
            {rateLimit?.enabled && (
              <span className="font-mono-tech text-xs text-muted-foreground tabular-nums">
                {rateLimit.max_concurrent.toLocaleString()} QPS
              </span>
            )}
          </span>
        ),
      },
      {
        key: "cache",
        label: t("tenant.detail.tabs.cache"),
        onClick: onSelectTab ? () => onSelectTab("rate-limit-cache") : undefined,
        value: failedSections.cache ? (
          renderFailedBadge()
        ) : (
          <span className="inline-flex flex-wrap items-center gap-2">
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
          </span>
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
    failedSections,
    onSelectTab,
    reload,
    t,
  ]);

  return (
    <div
      className={cn(
        "space-y-4 pb-6 min-w-0",
        loading && "opacity-75 transition-opacity",
      )}
      data-testid="tenant-overview360-tab"
    >
      <div
        className={cn(
          "grid grid-cols-1 sm:grid-cols-2 gap-3",
          isBiz ? "lg:grid-cols-5" : "lg:grid-cols-3",
        )}
      >
        {isBiz && (
          <StatCard
            label={t("tenant.overview360.availableCreditUnit")}
            info={t("tenant.overview360.availableCreditHint")}
            icon={<Wallet className="h-3.5 w-3.5" />}
            iconTone="primary"
            value={availableDisplay}
            hint={
              account?.status
                ? account.status === "active"
                  ? t("tenant.account.status.active")
                  : t("tenant.account.status.frozen")
                : undefined
            }
          />
        )}
        {isBiz && (
          <StatCard
            label={t("tenant.overview360.spend30dUnit")}
            icon={<TrendingUp className="h-3.5 w-3.5" />}
            iconTone="warning"
            value={spendDisplay}
            hint={spend?.window?.label || t("ops.timeRange.presets.30d")}
          />
        )}
        <StatCard
          label={t("tenant.overview360.grantedProducts")}
          icon={<Package className="h-3.5 w-3.5" />}
          iconTone="primary"
          value={
            productCount != null
              ? productCount.toLocaleString()
              : EMPTY_PLACEHOLDER
          }
          hint={t("tenant.overview360.authorizedHint")}
        />
        <StatCard
          label={t("tenant.overview360.calls24h")}
          icon={<Activity className="h-3.5 w-3.5" />}
          iconTone="primary"
          value={
            overview?.calls != null
              ? Math.round(overview.calls).toLocaleString()
              : EMPTY_PLACEHOLDER
          }
          hint={t("ops.timeRange.presets.24h")}
        />
        <StatCard
          label={`${t("tenant.overview360.successRate")} / ${t("tenant.overview360.p95")}`}
          icon={<CheckCircle2 className="h-3.5 w-3.5" />}
          iconTone="success"
          value={
            overview?.success_rate != null
              ? `${overview.success_rate.toFixed(1)}%`
              : EMPTY_PLACEHOLDER
          }
          hint={
            overview?.p95_ms != null
              ? `${t("tenant.overview360.p95")} ${Math.round(overview.p95_ms)} ms`
              : t("ops.timeRange.presets.24h")
          }
        />
      </div>

      <div className="grid grid-cols-1 gap-4 lg:grid-cols-12 items-stretch">
        <div className="lg:col-span-5 flex flex-col">
          <SettingsSectionCard
            icon={<ShieldCheck className="h-4 w-4" />}
            title={t("tenant.overview360.policySummary")}
            info={t("tenant.overview360.policySummaryHint")}
          >
            <DetailKeyValueGrid variant="between" items={policySummaryItems} />
          </SettingsSectionCard>
        </div>

        <div className="lg:col-span-7 flex flex-col">
          <ChartCard
            icon={<AlertCircle className="h-4 w-4" />}
            title={t("tenant.overview360.errors24h")}
            info={t("tenant.overview360.errors24hHint")}
            loading={loading}
            empty={!failedSections.errors && errors.length === 0}
            height={196}
            emptyIcon={
              <span className="inline-flex h-8 w-8 items-center justify-center rounded-full bg-[var(--status-ok-bg)] text-[var(--status-ok-fg)]">
                <CheckCircle2 className="h-4 w-4" />
              </span>
            }
            emptyText={t("tenant.overview360.noErrors24h")}
            className="flex-1 flex flex-col"
            bodyClassName="flex-1 flex flex-col justify-center px-4 pb-4 pt-1.5"
          >
            {failedSections.errors ? (
              <div className="flex min-h-[160px] flex-col items-center justify-center gap-2 text-xs text-muted-foreground">
                <span>{t("common.feedback.loadFailed")}</span>
                <Button
                  type="button"
                  variant="outline"
                  size="xs"
                  onClick={() => void reload()}
                >
                  {t("common.actions.retry")}
                </Button>
              </div>
            ) : topErrors.length <= 3 ? (
              <div className="space-y-3 py-1" data-testid="tenant-errors-compact">
                {topErrors.map((row) => (
                  <div
                    key={row.error_code}
                    className="space-y-1.5 rounded-md border border-border-subtle/70 px-3 py-2.5"
                  >
                    <div className="flex items-center justify-between gap-3 text-xs">
                      <span className="font-mono-tech font-medium text-foreground truncate">
                        {row.error_code}
                      </span>
                      <div className="flex items-center gap-2.5 shrink-0 font-mono-tech tabular-nums">
                        <span className="font-semibold text-foreground">
                          {row.count.toLocaleString()}
                        </span>
                        <span className="text-muted-foreground min-w-[44px] text-right">
                          {row.share}
                        </span>
                      </div>
                    </div>
                    <div className="h-1.5 w-full overflow-hidden rounded-full bg-muted">
                      <div
                        className="h-full rounded-full bg-primary transition-[width] duration-200 ease-out"
                        style={{
                          width: `${Math.max(4, Math.min(100, row.pct))}%`,
                        }}
                      />
                    </div>
                  </div>
                ))}
              </div>
            ) : (
              <div className="grid grid-cols-1 gap-4 xl:grid-cols-12 items-start">
                <div className="xl:col-span-7">
                  <EChartBox
                    option={buildErrorChartOption}
                    height={errorChartHeight}
                    testId="tenant-errors-chart"
                  />
                </div>

                <div className="xl:col-span-5 overflow-x-auto">
                  <table className="w-full border-collapse text-xs text-foreground">
                    <thead>
                      <tr className="border-b border-border-subtle/60 text-muted-foreground">
                        <th className="h-8 pr-2 text-left font-medium whitespace-nowrap">
                          {t("tenant.overview360.errorCode")}
                        </th>
                        <th className="h-8 px-2 text-right font-medium whitespace-nowrap">
                          {t("tenant.overview360.count")}
                        </th>
                        <th className="h-8 pl-2 text-right font-medium whitespace-nowrap">
                          {t("ops.common.share")}
                        </th>
                      </tr>
                    </thead>
                    <tbody className="divide-y divide-border-subtle/50">
                      {topErrors.map((row) => (
                        <tr
                          key={row.error_code}
                          className="transition-colors hover:bg-hover-bg/60"
                        >
                          <td className="py-1.5 pr-2 font-mono-tech text-foreground">
                            {row.error_code}
                          </td>
                          <td className="px-2 py-1.5 text-right font-mono-tech tabular-nums">
                            {row.count.toLocaleString()}
                          </td>
                          <td className="py-1.5 pl-2 text-right font-mono-tech tabular-nums text-muted-foreground">
                            {row.share}
                          </td>
                        </tr>
                      ))}
                    </tbody>
                  </table>
                </div>
              </div>
            )}
          </ChartCard>
        </div>
      </div>
    </div>
  );
}
