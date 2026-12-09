import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import {
  Activity,
  AlertTriangle,
  Building2,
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
import { ErrorDistributionCard } from "@/components/charts";
import { detectLegacyAlgorithms } from "@/components/crypto/cryptoSuiteState";
import {
  Badge,
  Button,
  CopyableText,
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
  Tenant,
  TenantAccount,
  TenantCacheConfig,
  TenantCryptoBundle,
  TenantRateLimitConfig,
} from "@/types/api/tenant";
import {
  EMPTY_PLACEHOLDER,
  formatDateTime,
  formatDisplayDateYmd,
  formatMoney,
} from "@/utils/format";
import { isBizRole } from "@/utils/ops/roles";
import { PRESET_SECONDS } from "@/utils/ops/time-range";
import { showErrorToast } from "@/utils/ui/message-guard";
import type { TenantDetailTabKey } from "../TenantDetailPage";

export interface Overview360TabProps {
  tenant?: Tenant | null;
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
  tenant,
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
          <ErrorDistributionCard
            rows={errors}
            loading={loading}
            failed={failedSections.errors}
            onRetry={() => void reload()}
            compactTestId="tenant-errors-compact"
            chartTestId="tenant-errors-chart"
          />
        </div>
      </div>

      {tenant && (
        <SettingsSectionCard
          icon={<Building2 className="h-4 w-4" />}
          title={t("tenant.detail.basicInfo.title")}
          testId="tenant-basic-info-card"
        >
          <div className="grid grid-cols-1 md:grid-cols-2 gap-x-10 gap-y-2">
            <DetailKeyValueGrid
              variant="between"
              items={[
                {
                  key: "accountId",
                  label: t("tenant.fields.accountId"),
                  value: tenant.tenant_id ? (
                    <CopyableText value={tenant.tenant_id} mono truncate />
                  ) : (
                    EMPTY_PLACEHOLDER
                  ),
                },
                {
                  key: "contactPerson",
                  label: t("tenant.fields.contactPerson"),
                  value: tenant.contact_person || EMPTY_PLACEHOLDER,
                },
                {
                  key: "contactPhone",
                  label: t("tenant.fields.contactPhone"),
                  mono: true,
                  value: tenant.contact_phone || EMPTY_PLACEHOLDER,
                },
              ]}
            />
            <DetailKeyValueGrid
              variant="between"
              items={[
                {
                  key: "contactEmail",
                  label: t("tenant.fields.contactEmail"),
                  value: tenant.contact_email || EMPTY_PLACEHOLDER,
                },
                {
                  key: "createdAt",
                  label: t("common.fields.createdAt"),
                  mono: true,
                  value: formatDateTime(tenant.created_at),
                },
              ]}
            />
          </div>
        </SettingsSectionCard>
      )}
    </div>
  );
}
