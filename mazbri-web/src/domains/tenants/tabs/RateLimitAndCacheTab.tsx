import { useCallback, useEffect, useMemo, useState } from "react";
import { Link } from "react-router";
import {
  AlertTriangle,
  Database,
  Gauge,
  HelpCircle,
  Plus,
  RefreshCw,
  Send,
  Terminal,
  Trash2,
} from "lucide-react";
import {
  cancelTenantRateLimitCommand,
  createTenantRateLimitCommand,
  fetchTenantCacheConfig,
  fetchTenantRateLimitCommands,
  fetchTenantRateLimitConfig,
  updateTenantCacheConfig,
  updateTenantRateLimitConfig,
} from "@/api/tenant";
import {
  Badge,
  Button,
  ConfirmDialog,
  DataTablePage,
  DetailSection,
  Drawer,
  FormField,
  FormModal,
  IconButton,
  Input,
  Modal,
  NumberInput,
  SegmentedControl,
  SettingRow,
  SettingsSectionCard,
  SettingsSectionLayout,
  StickySaveDock,
  Switch,
  Tooltip,
  cn,
  type DataTableColumn,
} from "@/components/ui";
import { useT } from "@/locales";
import { useAuthStore } from "@/stores/auth";
import type {
  RateLimitControlCommand,
  TenantCacheConfig,
  TenantRateLimitConfig,
  UpdateTenantRateLimitConfigRequest,
} from "@/types/api/tenant";
import { HttpError } from "@/utils/http/error";
import { isMfaStepUpCancelled } from "@/utils/http/mfa-cancelled";
import { isBizRole } from "@/utils/ops/roles";
import {
  RATE_LIMIT_REASON_GUIDE,
  reasonNavLocation,
} from "@/utils/rate-limit-reason";
import { logger } from "@/utils/sys/logger";
import {
  showSuccessToast,
  showWarningToast,
} from "@/utils/ui/message-guard";
import { summarizeRateLimitConflict } from "../helpers/conflict-summary";
import { commandTypeLabel, formatTime } from "../helpers/rate-limit-helpers";

export interface RateLimitAndCacheTabProps {
  tenantCode: string;
}

type IssueCommandKind = "deny" | "quota" | "refresh";
type CacheScopeKind = "isolated" | "shared";

const BYTES_PER_MB = 1_048_576;
const MAX_CACHE_SIZE_BYTES = 2_147_483_647;

function bytesToMb(bytes: number): number {
  return Math.min(2047, Math.max(1, Math.round(bytes / BYTES_PER_MB)));
}

function mbToBytes(mb: number): number {
  return Math.min(
    MAX_CACHE_SIZE_BYTES,
    Math.max(1, Math.round(Number.isFinite(mb) ? mb : 100)) * BYTES_PER_MB,
  );
}

export function RateLimitAndCacheTab({
  tenantCode,
}: RateLimitAndCacheTabProps) {
  const { t } = useT();
  const role = useAuthStore((s) => s.info.role);
  const canWrite = isBizRole(role);

  const [loading, setLoading] = useState(false);
  const [saving, setSaving] = useState(false);
  const [commandsLoading, setCommandsLoading] = useState(false);
  const [opsBusy, setOpsBusy] = useState(false);

  // Rate Limit state
  const [rlEnabled, setRlEnabled] = useState(true);
  const [maxConcurrent, setMaxConcurrent] = useState(1000);
  const [burstSize, setBurstSize] = useState(100);
  const [clientIpQps, setClientIpQps] = useState(1000);
  const [clientIpBurst, setClientIpBurst] = useState(100);
  const [maxBandwidthMbps, setMaxBandwidthMbps] = useState(0);
  const [rlUpdatedAt, setRlUpdatedAt] = useState<string | undefined>(undefined);
  const [clientIpManuallyEdited, setClientIpManuallyEdited] = useState(false);
  const [apiLimits, setApiLimits] = useState<
    Array<{ path: string; qps: number; burst: number }>
  >([]);
  const [rlBaseline, setRlBaseline] = useState<TenantRateLimitConfig | null>(
    null,
  );

  // Cache Policy state
  const [cacheEnabled, setCacheEnabled] = useState(true);
  const [tenantIsolated, setTenantIsolated] = useState(true);
  const [defaultTtl, setDefaultTtl] = useState(300);
  const [cacheSizeMb, setCacheSizeMb] = useState(100);
  const [cacheUpdatedAt, setCacheUpdatedAt] = useState<string | undefined>(
    undefined,
  );
  const [warmupKeys, setWarmupKeys] = useState<string[]>([]);
  const [cacheOverrides, setCacheOverrides] = useState<
    Array<{ path: string; ttl: number }>
  >([]);
  const [cacheBaseline, setCacheBaseline] = useState<TenantCacheConfig | null>(
    null,
  );

  // Control commands state
  const [commands, setCommands] = useState<RateLimitControlCommand[]>([]);
  const [issueOpen, setIssueOpen] = useState(false);
  const [commandKind, setCommandKind] = useState<IssueCommandKind>("deny");
  const [denyMinutes, setDenyMinutes] = useState(5);
  const [quotaMultiplier, setQuotaMultiplier] = useState(0.5);
  const [quotaExpiresMinutes, setQuotaExpiresMinutes] = useState(60);
  const [commandReason, setCommandReason] = useState("");
  const [cancelTarget, setCancelTarget] =
    useState<RateLimitControlCommand | null>(null);
  const [guideDrawerOpen, setGuideDrawerOpen] = useState(false);
  const [conflictText, setConflictText] = useState<string | null>(null);

  const applyRateLimit = useCallback((config: TenantRateLimitConfig) => {
    const tenantQps = config.max_concurrent;
    const burst = config.burst_size;
    const ipQps =
      typeof config.client_ip_qps === "number" && config.client_ip_qps > 0
        ? config.client_ip_qps
        : tenantQps;
    const ipBurst =
      typeof config.client_ip_burst === "number" && config.client_ip_burst > 0
        ? config.client_ip_burst
        : burst;
    setRlEnabled(config.enabled);
    setMaxConcurrent(tenantQps);
    setBurstSize(burst);
    setClientIpQps(ipQps);
    setClientIpBurst(ipBurst);
    setMaxBandwidthMbps(config.max_bandwidth_mbps);
    setRlUpdatedAt(config.updated_at);
    setClientIpManuallyEdited(ipQps !== tenantQps || ipBurst !== burst);
    setApiLimits(
      Object.entries(config.api_limits ?? {}).map(([path, rule]) => ({
        path,
        qps: rule.qps,
        burst: rule.burst,
      })),
    );
    setRlBaseline(config);
  }, []);

  const applyCacheConfig = useCallback((res: TenantCacheConfig) => {
    setCacheEnabled(res.enabled ?? true);
    setDefaultTtl(res.default_ttl ?? 300);
    setCacheSizeMb(bytesToMb(res.max_cache_size ?? 100 * BYTES_PER_MB));
    setTenantIsolated(res.tenant_isolated ?? true);
    setCacheUpdatedAt(res.updated_at);
    setWarmupKeys([...(res.warmup_keys ?? [])]);
    setCacheOverrides(
      Object.entries(res.api_ttl ?? {}).map(([path, ttl]) => ({
        path,
        ttl: Number(ttl) || 0,
      })),
    );
    setCacheBaseline(res);
  }, []);

  const loadPolicies = useCallback(async () => {
    if (!tenantCode) return;
    setLoading(true);
    try {
      const [rlRes, cacheRes] = await Promise.all([
        fetchTenantRateLimitConfig(tenantCode),
        fetchTenantCacheConfig(tenantCode),
      ]);
      applyRateLimit(rlRes);
      if (cacheRes) applyCacheConfig(cacheRes);
    } catch (error) {
      if (!isMfaStepUpCancelled(error)) {
        logger.error("Failed to load rate limit and cache policy:", error);
      }
    } finally {
      setLoading(false);
    }
  }, [tenantCode, applyRateLimit, applyCacheConfig]);

  const loadCommands = useCallback(async () => {
    if (!tenantCode || !canWrite) {
      setCommands([]);
      return;
    }
    setCommandsLoading(true);
    try {
      const res = await fetchTenantRateLimitCommands(tenantCode, 50);
      setCommands(res.commands ?? []);
    } catch (error) {
      if (!isMfaStepUpCancelled(error)) {
        logger.error("Failed to load rate limit commands:", error);
      }
    } finally {
      setCommandsLoading(false);
    }
  }, [tenantCode, canWrite]);

  useEffect(() => {
    void loadPolicies();
    void loadCommands();
  }, [loadPolicies, loadCommands]);

  const isDirty = useMemo(() => {
    if (!rlBaseline) return false;
    const baseTenantQps = rlBaseline.max_concurrent;
    const baseBurst = rlBaseline.burst_size;
    const baseIpQps =
      typeof rlBaseline.client_ip_qps === "number" &&
      rlBaseline.client_ip_qps > 0
        ? rlBaseline.client_ip_qps
        : baseTenantQps;
    const baseIpBurst =
      typeof rlBaseline.client_ip_burst === "number" &&
      rlBaseline.client_ip_burst > 0
        ? rlBaseline.client_ip_burst
        : baseBurst;
    const baseLimits = Object.entries(rlBaseline.api_limits ?? {}).map(
      ([path, rule]) => ({ path, qps: rule.qps, burst: rule.burst }),
    );

    const baseCacheEnabled = cacheBaseline?.enabled ?? true;
    const baseTtl = cacheBaseline?.default_ttl ?? 300;
    const baseSizeMb = bytesToMb(
      cacheBaseline?.max_cache_size ?? 100 * BYTES_PER_MB,
    );
    const baseIsolated = cacheBaseline?.tenant_isolated ?? true;
    const baseWarmup = [...(cacheBaseline?.warmup_keys ?? [])];
    const baseOverrides = Object.entries(cacheBaseline?.api_ttl ?? {}).map(
      ([path, ttl]) => ({ path, ttl: Number(ttl) || 0 }),
    );

    const curSnap = {
      rlEnabled,
      maxConcurrent,
      burstSize,
      clientIpQps,
      clientIpBurst,
      maxBandwidthMbps,
      apiLimits,
      cacheEnabled,
      tenantIsolated,
      defaultTtl,
      cacheSizeMb,
      warmupKeys,
      cacheOverrides,
    };
    const baseSnap = {
      rlEnabled: rlBaseline.enabled,
      maxConcurrent: baseTenantQps,
      burstSize: baseBurst,
      clientIpQps: baseIpQps,
      clientIpBurst: baseIpBurst,
      maxBandwidthMbps: rlBaseline.max_bandwidth_mbps,
      apiLimits: baseLimits,
      cacheEnabled: baseCacheEnabled,
      tenantIsolated: baseIsolated,
      defaultTtl: baseTtl,
      cacheSizeMb: baseSizeMb,
      warmupKeys: baseWarmup,
      cacheOverrides: baseOverrides,
    };
    return JSON.stringify(curSnap) !== JSON.stringify(baseSnap);
  }, [
    rlBaseline,
    cacheBaseline,
    rlEnabled,
    maxConcurrent,
    burstSize,
    clientIpQps,
    clientIpBurst,
    maxBandwidthMbps,
    apiLimits,
    cacheEnabled,
    tenantIsolated,
    defaultTtl,
    cacheSizeMb,
    warmupKeys,
    cacheOverrides,
  ]);

  const handleResetAll = useCallback(() => {
    if (rlBaseline) applyRateLimit(rlBaseline);
    if (cacheBaseline) applyCacheConfig(cacheBaseline);
  }, [rlBaseline, cacheBaseline, applyRateLimit, applyCacheConfig]);

  const activeCommandCount = useMemo(
    () => commands.filter((c) => c.status === "active").length,
    [commands],
  );

  const handleTenantQpsChange = (nextVal: number) => {
    setMaxConcurrent(nextVal);
    if (!clientIpManuallyEdited || clientIpQps > nextVal) {
      setClientIpQps(nextVal);
    }
    setApiLimits((prev) =>
      prev.map((item) =>
        item.qps > nextVal ? { ...item, qps: nextVal } : item,
      ),
    );
  };

  const handleTenantBurstChange = (nextVal: number) => {
    setBurstSize(nextVal);
    if (!clientIpManuallyEdited || clientIpBurst > nextVal) {
      setClientIpBurst(nextVal);
    }
    setApiLimits((prev) =>
      prev.map((item) =>
        item.burst > nextVal ? { ...item, burst: nextVal } : item,
      ),
    );
  };

  const validateApiOverrides = (): boolean => {
    for (const item of apiLimits) {
      const path = item.path.trim();
      if (!path) continue;
      if (!Number.isFinite(item.qps) || item.qps < 1) {
        showWarningToast(t("rateLimit.overrideInvalidLimit", { path }));
        return false;
      }
      if (!Number.isFinite(item.burst) || item.burst < 1) {
        showWarningToast(t("rateLimit.overrideInvalidBurst", { path }));
        return false;
      }
      if (item.qps > maxConcurrent) {
        showWarningToast(
          t("rateLimit.overrideExceedsPlan", {
            path,
            limit: item.qps,
            planQps: maxConcurrent,
          }),
        );
        return false;
      }
      if (item.burst > burstSize) {
        showWarningToast(
          t("rateLimit.overrideExceedsBurst", {
            path,
            burst: item.burst,
            planBurst: burstSize,
          }),
        );
        return false;
      }
    }
    return true;
  };

  const handleSaveAll = async () => {
    if (saving || !canWrite) return;
    if (!validateApiOverrides()) return;

    const api_limits: Record<string, { qps: number; burst: number }> = {};
    for (const item of apiLimits) {
      const path = item.path.trim();
      if (path) {
        api_limits[path] = { qps: item.qps, burst: item.burst };
      }
    }

    const rlPayload: UpdateTenantRateLimitConfigRequest = {
      enabled: rlEnabled,
      max_concurrent: maxConcurrent,
      burst_size: burstSize,
      client_ip_qps: clientIpQps,
      client_ip_burst: clientIpBurst,
      max_bandwidth_mbps: maxBandwidthMbps,
      api_limits,
      expected_updated_at: rlUpdatedAt,
    };

    const api_ttl: Record<string, number> = {};
    for (const item of cacheOverrides) {
      const trimmed = item.path.trim();
      if (trimmed) {
        api_ttl[trimmed] = item.ttl;
      }
    }
    const cleanedWarmup = warmupKeys.map((k) => k.trim()).filter(Boolean);

    setSaving(true);
    try {
      const savedRl = await updateTenantRateLimitConfig(tenantCode, rlPayload);
      applyRateLimit(savedRl);

      const savedCache = await updateTenantCacheConfig(tenantCode, {
        enabled: cacheEnabled,
        default_ttl: defaultTtl,
        max_cache_size: mbToBytes(cacheSizeMb),
        tenant_isolated: tenantIsolated,
        api_ttl,
        warmup_enabled: cleanedWarmup.length > 0,
        warmup_keys: cleanedWarmup,
        expected_updated_at: cacheUpdatedAt,
      });
      if (savedCache) applyCacheConfig(savedCache);

      showSuccessToast(t("common.feedback.saveSuccess"));
    } catch (error) {
      if (isMfaStepUpCancelled(error)) return;
      if (error instanceof HttpError && error.code === 409) {
        try {
          const latest = await fetchTenantRateLimitConfig(tenantCode);
          applyRateLimit(latest);
          setConflictText(summarizeRateLimitConflict(rlPayload, latest));
        } catch {
          // ignore secondary fetch error
        }
      }
      logger.error("Failed to save rate limit and cache policy:", error);
    } finally {
      setSaving(false);
    }
  };

  const handleOpenIssueModal = () => {
    setCommandKind("deny");
    setDenyMinutes(5);
    setQuotaMultiplier(0.5);
    setQuotaExpiresMinutes(60);
    setCommandReason("");
    setIssueOpen(true);
  };

  const handleSubmitCommand = async () => {
    if (opsBusy) return;
    setOpsBusy(true);
    try {
      if (commandKind === "deny") {
        await createTenantRateLimitCommand(tenantCode, {
          command_type: "deny_until",
          deny_for_secs: Math.round(denyMinutes * 60),
          reason: commandReason.trim() || undefined,
        });
      } else if (commandKind === "quota") {
        await createTenantRateLimitCommand(tenantCode, {
          command_type: "quota_correction",
          quota_multiplier: quotaMultiplier,
          expires_in_secs: Math.round(quotaExpiresMinutes * 60),
          reason: commandReason.trim() || undefined,
        });
      } else {
        await createTenantRateLimitCommand(tenantCode, {
          command_type: "refresh_policy",
          reason: commandReason.trim() || undefined,
        });
      }
      showSuccessToast(t("common.feedback.saveSuccess"));
      setIssueOpen(false);
      await loadCommands();
    } catch (error) {
      if (!isMfaStepUpCancelled(error)) {
        logger.error("Failed to issue rate limit command:", error);
      }
    } finally {
      setOpsBusy(false);
    }
  };

  const handleConfirmCancel = async () => {
    if (!cancelTarget || opsBusy) return;
    setOpsBusy(true);
    try {
      await cancelTenantRateLimitCommand(tenantCode, cancelTarget.id);
      setCancelTarget(null);
      await loadCommands();
    } catch (error) {
      if (!isMfaStepUpCancelled(error)) {
        logger.error("Failed to cancel rate limit command:", error);
      }
    } finally {
      setOpsBusy(false);
    }
  };

  const commandColumns = useMemo<DataTableColumn<RateLimitControlCommand>[]>(
    () => [
      {
        id: "command_type",
        header: t("rateLimit.columns.type"),
        minWidth: 120,
        cell: (row) => commandTypeLabel(row.command_type),
      },
      {
        id: "status",
        header: t("rateLimit.columns.status"),
        width: 100,
        cell: (row) => (
          <Badge variant={row.status === "active" ? "success" : "neutral"}>
            {row.status === "active"
              ? t("rateLimit.statusActive")
              : t("rateLimit.statusExpired")}
          </Badge>
        ),
      },
      {
        id: "expires_at",
        header: t("rateLimit.columns.expires"),
        width: 168,
        mono: true,
        cell: (row) => formatTime(row.expires_at),
      },
      {
        id: "created_at",
        header: t("rateLimit.columns.created"),
        width: 168,
        mono: true,
        cell: (row) => formatTime(row.created_at),
      },
      {
        id: "operations",
        header: t("rateLimit.columns.operations"),
        width: 88,
        align: "right",
        cell: (row) =>
          row.status === "active" ? (
            <Button
              type="button"
              variant="link"
              size="xs"
              className="text-danger-fg hover:text-danger-fg"
              loading={opsBusy}
              onClick={() => setCancelTarget(row)}
            >
              {t("rateLimit.cancelCommand")}
            </Button>
          ) : null,
      },
    ],
    [opsBusy, t],
  );

  return (
    <div
      className="space-y-4 pb-6 min-w-0"
      data-testid="tenant-rate-limit-cache-tab"
    >
      <SettingsSectionLayout
        columns={2}
        testId="tenant-policy-switches-section"
      >
        {/* Left Card: Gateway Traffic Rate Limit */}
        <SettingsSectionCard
          testId="tenant-thresholds-section"
          icon={<Gauge className="h-4 w-4" />}
          title={t("rateLimit.gatewaySectionTitle")}
          info={t("rateLimit.clusterNote")}
          actions={
            <>
              <Tooltip content={t("rateLimit.reasons.title")}>
                <button
                  type="button"
                  onClick={() => setGuideDrawerOpen(true)}
                  aria-label={t("rateLimit.reasons.title")}
                  className="inline-flex h-6 w-6 items-center justify-center rounded-md text-muted-foreground hover:bg-hover-bg hover:text-foreground transition-colors cursor-pointer"
                >
                  <HelpCircle className="h-3.5 w-3.5" />
                </button>
              </Tooltip>
              <Switch
                checked={rlEnabled}
                disabled={!canWrite}
                onCheckedChange={setRlEnabled}
                aria-label={t("rateLimit.enablePlan")}
              />
            </>
          }
        >
          <div className="space-y-2.5">
            <SettingRow
              layout="inline"
              label={t("rateLimit.planQpsUnit")}
              dimmed={!rlEnabled || !canWrite}
            >
              <NumberInput
                value={maxConcurrent}
                min={1}
                step={10}
                disabled={!rlEnabled || !canWrite}
                onChange={handleTenantQpsChange}
                className="w-36"
                aria-label={t("rateLimit.planQpsUnit")}
              />
            </SettingRow>

            <SettingRow
              layout="inline"
              label={t("rateLimit.planBurstUnit")}
              hint={t("rateLimit.planBurstHint")}
              dimmed={!rlEnabled || !canWrite}
            >
              <NumberInput
                value={burstSize}
                min={1}
                step={10}
                disabled={!rlEnabled || !canWrite}
                onChange={handleTenantBurstChange}
                className="w-36"
                aria-label={t("rateLimit.planBurstUnit")}
              />
            </SettingRow>

            <SettingRow
              layout="inline"
              label={t("rateLimit.clientIpQpsUnit")}
              hint={t("rateLimit.clientIpQpsHint")}
              dimmed={!rlEnabled || !canWrite}
            >
              <NumberInput
                value={clientIpQps}
                min={1}
                max={maxConcurrent > 0 ? maxConcurrent : undefined}
                step={10}
                disabled={!rlEnabled || !canWrite}
                onChange={(next) => {
                  setClientIpManuallyEdited(true);
                  setClientIpQps(Math.min(next, maxConcurrent));
                }}
                className="w-36"
                aria-label={t("rateLimit.clientIpQpsUnit")}
              />
            </SettingRow>

            <SettingRow
              layout="inline"
              label={t("rateLimit.clientIpBurstUnit")}
              dimmed={!rlEnabled || !canWrite}
            >
              <NumberInput
                value={clientIpBurst}
                min={1}
                max={burstSize > 0 ? burstSize : undefined}
                step={10}
                disabled={!rlEnabled || !canWrite}
                onChange={(next) => {
                  setClientIpManuallyEdited(true);
                  setClientIpBurst(Math.min(next, burstSize));
                }}
                className="w-36"
                aria-label={t("rateLimit.clientIpBurstUnit")}
              />
            </SettingRow>

            <SettingRow
              layout="inline"
              label={t("rateLimit.bandwidthMbpsUnit")}
              hint={t("rateLimit.bandwidthZeroHint")}
              hintTestId="bandwidth-limit-info-btn"
              dimmed={!rlEnabled || !canWrite}
            >
              <NumberInput
                value={maxBandwidthMbps}
                min={0}
                step={10}
                disabled={!rlEnabled || !canWrite}
                onChange={setMaxBandwidthMbps}
                className="w-36"
                aria-label={t("rateLimit.bandwidthMbpsUnit")}
              />
            </SettingRow>
          </div>

          {/* Per-API Rate Overrides */}
          <DetailSection
            divider
            testId="tenant-rate-limit-overrides-section"
            title={
              <span className="inline-flex items-center gap-1.5">
                <span>{t("rateLimit.fineGrainedOverrides")}</span>
                {apiLimits.length > 0 && (
                  <Badge variant="neutral">{apiLimits.length}</Badge>
                )}
              </span>
            }
            info={t("rateLimit.fineGrainedOverridesHint")}
            extra={
              canWrite && (
                <Button
                  type="button"
                  variant="outline"
                  size="xs"
                  disabled={!rlEnabled}
                  onClick={() =>
                    setApiLimits((prev) => [
                      ...prev,
                      {
                        path: "",
                        qps: Math.min(1000, maxConcurrent),
                        burst: Math.min(1000, burstSize),
                      },
                    ])
                  }
                >
                  <Plus className="h-3 w-3" />
                  {t("rateLimit.addOverride")}
                </Button>
              )
            }
          >
            <div
              className={cn(
                "transition-opacity",
                (!rlEnabled || !canWrite) && "opacity-50",
              )}
            >
              {apiLimits.length === 0 ? (
                <div className="text-xs text-muted-foreground">
                  {t("rateLimit.apiOverridesEmpty")}
                </div>
              ) : (
                <div className="space-y-2">
                  <div className="grid grid-cols-[minmax(0,1fr)_96px_96px_28px] gap-2 text-[11px] text-muted-foreground">
                    <span>{t("rateLimit.columns.path")}</span>
                    <span>{t("rateLimit.columns.qps")}</span>
                    <span>{t("rateLimit.columns.burst")}</span>
                    <span />
                  </div>
                  {apiLimits.map((row, idx) => (
                    <div
                      key={idx}
                      className="grid grid-cols-[minmax(0,1fr)_96px_96px_28px] items-center gap-2"
                    >
                      <Input
                        value={row.path}
                        disabled={!rlEnabled || !canWrite}
                        onChange={(e) =>
                          setApiLimits((prev) =>
                            prev.map((item, i) =>
                              i === idx
                                ? { ...item, path: e.target.value }
                                : item,
                            ),
                          )
                        }
                        placeholder={t("rateLimit.pathPlaceholder")}
                        aria-label={t("rateLimit.columns.path")}
                        className="font-mono-tech"
                      />
                      <NumberInput
                        value={row.qps}
                        min={1}
                        max={maxConcurrent > 0 ? maxConcurrent : undefined}
                        disabled={!rlEnabled || !canWrite}
                        onChange={(next) =>
                          setApiLimits((prev) =>
                            prev.map((item, i) =>
                              i === idx ? { ...item, qps: next } : item,
                            ),
                          )
                        }
                        aria-label={t("rateLimit.columns.qps")}
                      />
                      <NumberInput
                        value={row.burst}
                        min={1}
                        max={burstSize > 0 ? burstSize : undefined}
                        disabled={!rlEnabled || !canWrite}
                        onChange={(next) =>
                          setApiLimits((prev) =>
                            prev.map((item, i) =>
                              i === idx ? { ...item, burst: next } : item,
                            ),
                          )
                        }
                        aria-label={t("rateLimit.columns.burst")}
                      />
                      {canWrite ? (
                        <IconButton
                          size="sm"
                          disabled={!rlEnabled}
                          aria-label={t("common.actions.delete")}
                          onClick={() =>
                            setApiLimits((prev) =>
                              prev.filter((_, i) => i !== idx),
                            )
                          }
                          className="text-danger-fg hover:text-danger-fg"
                        >
                          <Trash2 className="h-3.5 w-3.5" />
                        </IconButton>
                      ) : (
                        <span />
                      )}
                    </div>
                  ))}
                </div>
              )}
            </div>
          </DetailSection>
        </SettingsSectionCard>

        {/* Right Card: Response Data Cache Policy */}
        <SettingsSectionCard
          icon={<Database className="h-4 w-4" />}
          title={t("tenant.cachePolicy.cardTitle")}
          info={t("tenant.cachePolicy.cardHint")}
          actions={
            <Switch
              checked={cacheEnabled}
              disabled={!canWrite}
              onCheckedChange={setCacheEnabled}
              aria-label={t("tenant.cachePolicy.fields.enabled")}
            />
          }
        >
          <div className="space-y-2.5">
            <SettingRow
              layout="inline"
              label={t("tenant.cachePolicy.scopeLabel")}
              hint={t("tenant.cachePolicy.scopeHint")}
              dimmed={!cacheEnabled || !canWrite}
            >
              <SegmentedControl<CacheScopeKind>
                fullWidth
                value={tenantIsolated ? "isolated" : "shared"}
                onChange={(next) => setTenantIsolated(next === "isolated")}
                className="w-36"
                items={[
                  {
                    key: "isolated",
                    label: t("tenant.cachePolicy.scopeIsolated"),
                    disabled: !cacheEnabled || !canWrite,
                  },
                  {
                    key: "shared",
                    label: t("tenant.cachePolicy.scopeShared"),
                    disabled: !cacheEnabled || !canWrite,
                  },
                ]}
              />
            </SettingRow>

            <SettingRow
              layout="inline"
              label={t("tenant.cachePolicy.ttlWithUnit")}
              hint={t("tenant.cachePolicy.ttlHint")}
              dimmed={!cacheEnabled || !canWrite}
            >
              <NumberInput
                value={defaultTtl}
                onChange={setDefaultTtl}
                min={0}
                step={60}
                disabled={!cacheEnabled || !canWrite}
                className="w-36"
                aria-label={t("tenant.cachePolicy.ttlWithUnit")}
              />
            </SettingRow>

            <SettingRow
              layout="inline"
              label={t("tenant.cachePolicy.maxSizeWithUnit")}
              hint={t("tenant.cachePolicy.maxSizeHint")}
              dimmed={!cacheEnabled || !canWrite}
            >
              <NumberInput
                value={cacheSizeMb}
                onChange={setCacheSizeMb}
                min={1}
                max={2047}
                step={64}
                disabled={!cacheEnabled || !canWrite}
                className="w-36"
                aria-label={t("tenant.cachePolicy.maxSizeWithUnit")}
              />
            </SettingRow>
          </div>

          {/* Per-API Cache Overrides */}
          <DetailSection
            divider
            testId="tenant-cache-overrides-section"
            title={
              <span className="inline-flex items-center gap-1.5">
                <span>{t("tenant.cachePolicy.apiOverrides")}</span>
                {cacheOverrides.length > 0 && (
                  <Badge variant="neutral">{cacheOverrides.length}</Badge>
                )}
              </span>
            }
            info={t("tenant.cachePolicy.apiOverridesHint")}
            extra={
              canWrite && (
                <Button
                  type="button"
                  variant="outline"
                  size="xs"
                  disabled={!cacheEnabled}
                  onClick={() =>
                    setCacheOverrides((prev) => [
                      ...prev,
                      { path: "", ttl: 300 },
                    ])
                  }
                >
                  <Plus className="h-3 w-3" />
                  {t("tenant.cachePolicy.addRule")}
                </Button>
              )
            }
          >
            <div
              className={cn(
                "transition-opacity",
                (!cacheEnabled || !canWrite) && "opacity-50",
              )}
            >
              {cacheOverrides.length === 0 ? (
                <div className="text-xs text-muted-foreground">
                  {t("common.feedback.noData")}
                </div>
              ) : (
                <div className="space-y-2">
                  <div className="grid grid-cols-[minmax(0,1fr)_120px_28px] gap-2 text-[11px] text-muted-foreground">
                    <span>{t("tenant.cachePolicy.fields.apiPath")}</span>
                    <span>{t("tenant.cachePolicy.ttlWithUnit")}</span>
                    <span />
                  </div>
                  {cacheOverrides.map((item, idx) => (
                    <div
                      key={idx}
                      className="grid grid-cols-[minmax(0,1fr)_120px_28px] items-center gap-2"
                    >
                      <Input
                        value={item.path}
                        disabled={!cacheEnabled || !canWrite}
                        onChange={(e) =>
                          setCacheOverrides((prev) =>
                            prev.map((row, i) =>
                              i === idx
                                ? { ...row, path: e.target.value }
                                : row,
                            ),
                          )
                        }
                        placeholder={t(
                          "tenant.cachePolicy.apiPathPlaceholder",
                        )}
                        aria-label={t("tenant.cachePolicy.fields.apiPath")}
                        className="font-mono-tech"
                      />
                      <NumberInput
                        value={item.ttl}
                        min={0}
                        step={60}
                        disabled={!cacheEnabled || !canWrite}
                        onChange={(next) =>
                          setCacheOverrides((prev) =>
                            prev.map((row, i) =>
                              i === idx ? { ...row, ttl: next } : row,
                            ),
                          )
                        }
                        aria-label={t("tenant.cachePolicy.fields.overrideTtl")}
                      />
                      {canWrite ? (
                        <IconButton
                          size="sm"
                          disabled={!cacheEnabled}
                          aria-label={t("common.actions.delete")}
                          onClick={() =>
                            setCacheOverrides((prev) =>
                              prev.filter((_, i) => i !== idx),
                            )
                          }
                          className="text-danger-fg hover:text-danger-fg"
                        >
                          <Trash2 className="h-3.5 w-3.5" />
                        </IconButton>
                      ) : (
                        <span />
                      )}
                    </div>
                  ))}
                </div>
              )}
            </div>
          </DetailSection>

          {/* Data Warmup */}
          <DetailSection
            divider
            testId="tenant-cache-warmup-section"
            title={
              <span className="inline-flex items-center gap-1.5">
                <span>{t("tenant.cachePolicy.warmupList")}</span>
                {warmupKeys.length > 0 && (
                  <Badge variant="neutral">{warmupKeys.length}</Badge>
                )}
              </span>
            }
            info={t("tenant.cachePolicy.warmupHint")}
            extra={
              canWrite && (
                <Button
                  type="button"
                  variant="outline"
                  size="xs"
                  disabled={!cacheEnabled}
                  onClick={() => setWarmupKeys((prev) => [...prev, ""])}
                >
                  <Plus className="h-3 w-3" />
                  {t("tenant.cachePolicy.newWarmupKeyPlaceholder")}
                </Button>
              )
            }
          >
            <div
              className={cn(
                "transition-opacity",
                (!cacheEnabled || !canWrite) && "opacity-50",
              )}
            >
              {warmupKeys.length === 0 ? (
                <div className="text-xs text-muted-foreground">
                  {t("common.feedback.noData")}
                </div>
              ) : (
                <div className="space-y-2">
                  {warmupKeys.map((val, idx) => (
                    <div key={idx} className="flex items-center gap-2">
                      <Input
                        value={val}
                        disabled={!cacheEnabled || !canWrite}
                        onChange={(e) =>
                          setWarmupKeys((prev) =>
                            prev.map((k, i) => (i === idx ? e.target.value : k)),
                          )
                        }
                        placeholder={t("tenant.cachePolicy.fields.warmupKeys")}
                        aria-label={t("tenant.cachePolicy.fields.warmupKeys")}
                        className="font-mono-tech"
                      />
                      {canWrite && (
                        <IconButton
                          size="sm"
                          disabled={!cacheEnabled}
                          aria-label={t("common.actions.delete")}
                          onClick={() =>
                            setWarmupKeys((prev) =>
                              prev.filter((_, i) => i !== idx),
                            )
                          }
                          className="text-danger-fg hover:text-danger-fg"
                        >
                          <Trash2 className="h-3.5 w-3.5" />
                        </IconButton>
                      )}
                    </div>
                  ))}
                </div>
              )}
            </div>
          </DetailSection>
        </SettingsSectionCard>
      </SettingsSectionLayout>

      {/* Runtime Control Commands (Immediate actions via Modal) */}
      {canWrite && (
        <SettingsSectionCard
          icon={<Terminal className="h-4 w-4" />}
          title={t("rateLimit.activeCommands")}
          info={t("rateLimit.activeCommandsHint")}
          badge={
            activeCommandCount > 0 ? (
              <Badge variant="warning">{activeCommandCount}</Badge>
            ) : undefined
          }
          bodyClassName={commands.length > 0 ? "p-0 pt-1" : undefined}
          actions={
            <>
              <Button
                type="button"
                variant="outline"
                size="sm"
                loading={commandsLoading}
                onClick={() => void loadCommands()}
              >
                <RefreshCw className="h-3.5 w-3.5" />
                {t("common.actions.refresh")}
              </Button>
              <Button
                type="button"
                variant="outline"
                size="sm"
                onClick={handleOpenIssueModal}
                data-testid="tenant-rate-limit-issue-command-btn"
              >
                <Send className="h-3.5 w-3.5" />
                {t("rateLimit.issueCommand")}
              </Button>
            </>
          }
        >
          {commands.length === 0 ? (
            <div className="text-xs text-muted-foreground">
              {t("rateLimit.noCommands")}
            </div>
          ) : (
            <DataTablePage<RateLimitControlCommand>
              embedded
              columns={commandColumns}
              data={commands}
              getRowId={(row) => row.id}
              loading={commandsLoading}
            />
          )}
        </SettingsSectionCard>
      )}

      {/* Unified Sticky Save Dock */}
      {canWrite && (
        <StickySaveDock
          dirty={isDirty}
          saving={saving}
          disabled={loading}
          onReset={handleResetAll}
          onSave={() => void handleSaveAll()}
          saveTestId="tenant-rate-limit-save-btn"
        />
      )}

      {/* Issue Control Command Modal */}
      <FormModal
        open={issueOpen}
        onClose={() => setIssueOpen(false)}
        onSubmit={handleSubmitCommand}
        title={t("rateLimit.issueCommand")}
        size="sm"
        submitLabel={t("rateLimit.confirmIssue")}
        submitting={opsBusy}
        danger={commandKind === "deny"}
        testId="tenant-rate-limit-command-modal"
      >
        <FormField label={t("rateLimit.commandType")}>
          <SegmentedControl<IssueCommandKind>
            value={commandKind}
            onChange={setCommandKind}
            items={[
              { key: "deny", label: t("rateLimit.issueDeny") },
              { key: "quota", label: t("rateLimit.issueQuota") },
              { key: "refresh", label: t("rateLimit.issueRefresh") },
            ]}
          />
        </FormField>

        {commandKind === "deny" && (
          <FormField
            label={`${t("rateLimit.denyForMinutes")} (${t("rateLimit.minutesUnit")})`}
            required
          >
            <NumberInput
              value={denyMinutes}
              min={1}
              max={1440}
              step={5}
              onChange={setDenyMinutes}
              className="w-36"
              aria-label={t("rateLimit.denyForMinutes")}
            />
          </FormField>
        )}

        {commandKind === "quota" && (
          <div className="grid grid-cols-1 gap-4 sm:grid-cols-2">
            <FormField
              label={`${t("rateLimit.quotaMultiplier")} (${t("rateLimit.multiplierUnit")})`}
              required
            >
              <NumberInput
                value={quotaMultiplier}
                min={0.1}
                max={10}
                step={0.1}
                onChange={setQuotaMultiplier}
                className="w-36"
                aria-label={t("rateLimit.quotaMultiplier")}
              />
            </FormField>

            <FormField
              label={`${t("rateLimit.expiresInMinutes")} (${t("rateLimit.minutesUnit")})`}
              required
            >
              <NumberInput
                value={quotaExpiresMinutes}
                min={1}
                max={10080}
                step={10}
                onChange={setQuotaExpiresMinutes}
                className="w-36"
                aria-label={t("rateLimit.expiresInMinutes")}
              />
            </FormField>
          </div>
        )}

        <FormField label={t("rateLimit.reason")}>
          <Input
            value={commandReason}
            onChange={(e) => setCommandReason(e.target.value)}
            placeholder={t("rateLimit.reason")}
          />
        </FormField>
      </FormModal>

      <Drawer
        open={guideDrawerOpen}
        onClose={() => setGuideDrawerOpen(false)}
        title={t("rateLimit.reasons.title")}
        size="md"
      >
        <div className="divide-y divide-border-subtle/70">
          {RATE_LIMIT_REASON_GUIDE.map((item) => {
            const loc = reasonNavLocation(item.target, tenantCode);
            const to = loc.query?.tab
              ? `${loc.path}?tab=${encodeURIComponent(loc.query.tab)}`
              : loc.path;
            return (
              <div
                key={item.reason}
                className="flex flex-wrap items-center gap-2.5 py-2.5 text-xs"
              >
                <code className="shrink-0 rounded bg-muted px-1.5 py-0.5 font-mono-tech text-[11px] text-primary">
                  {item.reason}
                </code>
                <span className="min-w-0 flex-1 text-muted-foreground">
                  {t(item.talkKey)}
                </span>
                <Link
                  to={to}
                  onClick={() => setGuideDrawerOpen(false)}
                  className="shrink-0 font-medium text-primary hover:underline"
                >
                  {t("rateLimit.reasons.goConfig")}
                </Link>
              </div>
            );
          })}
        </div>
      </Drawer>

      <ConfirmDialog
        open={Boolean(cancelTarget)}
        onClose={() => setCancelTarget(null)}
        onConfirm={() => void handleConfirmCancel()}
        loading={opsBusy}
        danger
        title={t("rateLimit.cancelCommand")}
        confirmLabel={t("common.confirm")}
        description={t("rateLimit.confirmCancel")}
      />

      <Modal
        open={Boolean(conflictText)}
        onClose={() => setConflictText(null)}
        title={
          <span className="inline-flex items-center gap-1.5">
            <AlertTriangle className="h-4 w-4 text-warning-fg" />
            <span>{t("common.conflict.title")}</span>
          </span>
        }
        size="sm"
        footer={
          <Button
            type="button"
            variant="primary"
            onClick={() => setConflictText(null)}
          >
            {t("common.confirm")}
          </Button>
        }
      >
        <pre className="whitespace-pre-wrap rounded-md border border-border bg-muted/35 p-3 font-mono-tech text-xs text-foreground">
          {conflictText}
        </pre>
      </Modal>
    </div>
  );
}
