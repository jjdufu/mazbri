import { useCallback, useEffect, useMemo, useState } from "react";
import { Link } from "react-router";
import {
  AlertTriangle,
  HelpCircle,
  Info,
  Plus,
  RefreshCw,
  Save,
  Send,
  Trash2,
} from "lucide-react";
import {
  cancelTenantRateLimitCommand,
  createTenantRateLimitCommand,
  fetchTenantRateLimitCommands,
  fetchTenantRateLimitConfig,
  updateTenantRateLimitConfig,
} from "@/api/tenant";
import {
  Badge,
  Button,
  ConfirmDialog,
  DetailFormSection,
  Drawer,
  FormField,
  FormFieldRow,
  FormModal,
  IconButton,
  Input,
  Modal,
  NumberInput,
  SegmentedControl,
  Switch,
  Tooltip,
  cn,
} from "@/components/ui";
import { useT } from "@/locales";
import { useAuthStore } from "@/stores/auth";
import type {
  RateLimitControlCommand,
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
import { summarizeRateLimitConflict } from "../../helpers/conflict-summary";
import { commandTypeLabel, formatTime } from "../../helpers/rate-limit-helpers";

export interface RateLimitSectionProps {
  tenantCode: string;
}

type IssueCommandKind = "deny" | "quota" | "refresh";

export function RateLimitSection({ tenantCode }: RateLimitSectionProps) {
  const { t } = useT();
  const role = useAuthStore((s) => s.info.role);
  const canWrite = isBizRole(role);

  const [loading, setLoading] = useState(false);
  const [saving, setSaving] = useState(false);
  const [commandsLoading, setCommandsLoading] = useState(false);
  const [opsBusy, setOpsBusy] = useState(false);

  const [enabled, setEnabled] = useState(true);
  const [maxConcurrent, setMaxConcurrent] = useState(1000);
  const [burstSize, setBurstSize] = useState(100);
  const [clientIpQps, setClientIpQps] = useState(1000);
  const [clientIpBurst, setClientIpBurst] = useState(100);
  const [maxBandwidthMbps, setMaxBandwidthMbps] = useState(0);
  const [expectedUpdatedAt, setExpectedUpdatedAt] = useState<
    string | undefined
  >(undefined);
  const [clientIpManuallyEdited, setClientIpManuallyEdited] = useState(false);

  const [apiLimits, setApiLimits] = useState<
    Array<{ path: string; qps: number; burst: number }>
  >([]);

  const [commands, setCommands] = useState<RateLimitControlCommand[]>([]);

  // Issue command modal state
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

  const applyConfig = useCallback((config: TenantRateLimitConfig) => {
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
    setEnabled(config.enabled);
    setMaxConcurrent(tenantQps);
    setBurstSize(burst);
    setClientIpQps(ipQps);
    setClientIpBurst(ipBurst);
    setMaxBandwidthMbps(config.max_bandwidth_mbps);
    setExpectedUpdatedAt(config.updated_at);
    setClientIpManuallyEdited(ipQps !== tenantQps || ipBurst !== burst);
    setApiLimits(
      Object.entries(config.api_limits ?? {}).map(([path, rule]) => ({
        path,
        qps: rule.qps,
        burst: rule.burst,
      })),
    );
  }, []);

  const loadConfig = useCallback(async () => {
    if (!tenantCode) return;
    setLoading(true);
    try {
      const config = await fetchTenantRateLimitConfig(tenantCode);
      applyConfig(config);
    } catch (error) {
      if (!isMfaStepUpCancelled(error)) {
        logger.error("Failed to load rate limit config:", error);
      }
    } finally {
      setLoading(false);
    }
  }, [tenantCode, applyConfig]);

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
    void loadConfig();
    void loadCommands();
  }, [loadConfig, loadCommands]);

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

  const handleSave = async () => {
    if (saving || !canWrite) return;
    if (!validateApiOverrides()) {
      return;
    }

    const api_limits: Record<string, { qps: number; burst: number }> = {};
    for (const item of apiLimits) {
      const path = item.path.trim();
      if (path) {
        api_limits[path] = { qps: item.qps, burst: item.burst };
      }
    }

    const payload: UpdateTenantRateLimitConfigRequest = {
      enabled,
      max_concurrent: maxConcurrent,
      burst_size: burstSize,
      client_ip_qps: clientIpQps,
      client_ip_burst: clientIpBurst,
      max_bandwidth_mbps: maxBandwidthMbps,
      api_limits,
      expected_updated_at: expectedUpdatedAt,
    };

    setSaving(true);
    try {
      const saved = await updateTenantRateLimitConfig(tenantCode, payload);
      applyConfig(saved);
      showSuccessToast(t("common.feedback.saveSuccess"));
    } catch (error) {
      if (isMfaStepUpCancelled(error)) return;
      if (error instanceof HttpError && error.code === 409) {
        try {
          const latest = await fetchTenantRateLimitConfig(tenantCode);
          applyConfig(latest);
          setConflictText(summarizeRateLimitConflict(payload, latest));
        } catch {
          // ignore secondary fetch error
        }
      }
      logger.error("Failed to save rate limit config:", error);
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

  return (
    <div
      className="space-y-6 pb-6 min-w-0"
      data-testid="tenant-rate-limit-card"
    >
      {/* 1. Base Rate Limit Policy */}
      <DetailFormSection
        title={t("tenant.overview360.rateLimitQuotaNav")}
        titleExtra={
          <div className="inline-flex items-center gap-1">
            <Tooltip content={t("rateLimit.clusterNote")}>
              <span className="inline-flex text-muted-foreground hover:text-foreground cursor-help">
                <Info className="h-3.5 w-3.5" />
              </span>
            </Tooltip>
            <Tooltip content={t("rateLimit.reasons.title")}>
              <IconButton
                size="sm"
                onClick={() => setGuideDrawerOpen(true)}
                aria-label={t("rateLimit.reasons.title")}
              >
                <HelpCircle className="h-3.5 w-3.5" />
              </IconButton>
            </Tooltip>
          </div>
        }
      >
        <div className="space-y-3.5">
          <FormFieldRow label={t("rateLimit.enablePlan")}>
            <Switch
              checked={enabled}
              disabled={!canWrite}
              onCheckedChange={setEnabled}
              aria-label={t("rateLimit.enablePlan")}
            />
          </FormFieldRow>

          <div
            className={cn(
              "space-y-3.5 transition-opacity",
              (!enabled || !canWrite) && "opacity-60",
            )}
          >
            <div className="grid grid-cols-1 gap-x-8 gap-y-3.5 lg:grid-cols-2 max-w-3xl">
              <FormFieldRow label={t("rateLimit.planQps")}>
                <NumberInput
                  value={maxConcurrent}
                  min={1}
                  step={10}
                  disabled={!enabled || !canWrite}
                  onChange={handleTenantQpsChange}
                  className="w-32"
                  aria-label={t("rateLimit.planQps")}
                />
              </FormFieldRow>

              <FormFieldRow label={t("rateLimit.planBurst")}>
                <NumberInput
                  value={burstSize}
                  min={1}
                  step={10}
                  disabled={!enabled || !canWrite}
                  onChange={handleTenantBurstChange}
                  className="w-32"
                  aria-label={t("rateLimit.planBurst")}
                />
              </FormFieldRow>

              <FormFieldRow label={t("rateLimit.clientIpQps")}>
                <NumberInput
                  value={clientIpQps}
                  min={1}
                  max={maxConcurrent > 0 ? maxConcurrent : undefined}
                  step={10}
                  disabled={!enabled || !canWrite}
                  onChange={(next) => {
                    setClientIpManuallyEdited(true);
                    setClientIpQps(Math.min(next, maxConcurrent));
                  }}
                  className="w-32"
                  aria-label={t("rateLimit.clientIpQps")}
                />
              </FormFieldRow>

              <FormFieldRow label={t("rateLimit.clientIpBurst")}>
                <NumberInput
                  value={clientIpBurst}
                  min={1}
                  max={burstSize > 0 ? burstSize : undefined}
                  step={10}
                  disabled={!enabled || !canWrite}
                  onChange={(next) => {
                    setClientIpManuallyEdited(true);
                    setClientIpBurst(Math.min(next, burstSize));
                  }}
                  className="w-32"
                  aria-label={t("rateLimit.clientIpBurst")}
                />
              </FormFieldRow>
            </div>

            <FormFieldRow
              label={t("rateLimit.bandwidthMbps")}
              unit={t("rateLimit.bandwidthUnit")}
            >
              <NumberInput
                value={maxBandwidthMbps}
                min={0}
                step={10}
                disabled={!enabled || !canWrite}
                onChange={setMaxBandwidthMbps}
                className="w-32"
                aria-label={t("rateLimit.bandwidthMbps")}
              />
            </FormFieldRow>
          </div>
        </div>
      </DetailFormSection>

      {/* 2. Per-API Path Overrides */}
      <DetailFormSection
        title={t("rateLimit.apiOverridesSection")}
        titleExtra={
          apiLimits.length > 0 ? (
            <Badge variant="neutral">{apiLimits.length}</Badge>
          ) : undefined
        }
        divider
      >
        <div className="flex items-center justify-between gap-2">
          <span className="text-xs text-muted-foreground">
            {apiLimits.length === 0 ? t("rateLimit.apiOverridesEmpty") : ""}
          </span>
          {canWrite && (
            <Button
              type="button"
              variant="outline"
              size="xs"
              disabled={!enabled}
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
              <Plus className="h-3.5 w-3.5" />
              {t("rateLimit.addOverride")}
            </Button>
          )}
        </div>

        {apiLimits.length > 0 && (
          <div className="overflow-x-auto">
            <table className="w-full border-collapse text-xs">
              <thead>
                <tr className="border-b border-border-subtle text-muted-foreground">
                  <th className="h-8 pr-3 text-left font-medium">
                    {t("rateLimit.columns.path")}
                  </th>
                  <th className="h-8 w-36 px-3 text-left font-medium">
                    {t("rateLimit.columns.qps")}
                  </th>
                  <th className="h-8 w-36 px-3 text-left font-medium">
                    {t("rateLimit.columns.burst")}
                  </th>
                  {canWrite && (
                    <th className="h-8 w-12 pl-2 text-center font-medium">
                      {t("rateLimit.columns.operations")}
                    </th>
                  )}
                </tr>
              </thead>
              <tbody className="divide-y divide-border-subtle/60">
                {apiLimits.map((row, idx) => (
                  <tr key={idx}>
                    <td className="py-2 pr-3">
                      <Input
                        value={row.path}
                        disabled={!enabled || !canWrite}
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
                        className="font-mono-tech"
                      />
                    </td>
                    <td className="px-3 py-2">
                      <NumberInput
                        value={row.qps}
                        min={1}
                        max={maxConcurrent > 0 ? maxConcurrent : undefined}
                        disabled={!enabled || !canWrite}
                        onChange={(next) =>
                          setApiLimits((prev) =>
                            prev.map((item, i) =>
                              i === idx ? { ...item, qps: next } : item,
                            ),
                          )
                        }
                        className="w-28"
                        aria-label={t("rateLimit.columns.qps")}
                      />
                    </td>
                    <td className="px-3 py-2">
                      <NumberInput
                        value={row.burst}
                        min={1}
                        max={burstSize > 0 ? burstSize : undefined}
                        disabled={!enabled || !canWrite}
                        onChange={(next) =>
                          setApiLimits((prev) =>
                            prev.map((item, i) =>
                              i === idx ? { ...item, burst: next } : item,
                            ),
                          )
                        }
                        className="w-28"
                        aria-label={t("rateLimit.columns.burst")}
                      />
                    </td>
                    {canWrite && (
                      <td className="py-2 pl-2 text-center">
                        <IconButton
                          size="sm"
                          disabled={!enabled}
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
                      </td>
                    )}
                  </tr>
                ))}
              </tbody>
            </table>
          </div>
        )}
      </DetailFormSection>

      {/* Unified Save for Persistent Rate Limit Config (Base + API Overrides) */}
      {canWrite && (
        <div className="grid grid-cols-1 gap-x-8 md:grid-cols-[200px_minmax(0,1fr)]">
          <div />
          <div>
            <Button
              type="button"
              variant="primary"
              size="sm"
              loading={saving}
              disabled={loading}
              onClick={() => void handleSave()}
              data-testid="tenant-rate-limit-save-btn"
            >
              <Save className="h-3.5 w-3.5" />
              {t("common.actions.save")}
            </Button>
          </div>
        </div>
      )}

      {/* 3. Runtime Control Commands (Immediate actions via Modal) */}
      {canWrite && (
        <DetailFormSection
          title={t("rateLimit.activeCommands")}
          titleExtra={
            activeCommandCount > 0 ? (
              <Badge variant="warning">{activeCommandCount}</Badge>
            ) : undefined
          }
          divider
        >
          <div className="flex items-center justify-between gap-2">
            <span className="text-xs text-muted-foreground">
              {commands.length === 0 ? t("rateLimit.noCommands") : ""}
            </span>
            <div className="inline-flex items-center gap-2 shrink-0">
              <Button
                type="button"
                variant="ghost"
                size="xs"
                loading={commandsLoading}
                onClick={() => void loadCommands()}
              >
                <RefreshCw className="h-3.5 w-3.5" />
                {t("common.actions.refresh")}
              </Button>
              <Button
                type="button"
                variant="outline"
                size="xs"
                onClick={handleOpenIssueModal}
                data-testid="tenant-rate-limit-issue-command-btn"
              >
                <Send className="h-3.5 w-3.5" />
                {t("rateLimit.issueCommand")}
              </Button>
            </div>
          </div>

          {commands.length > 0 && (
            <div className="overflow-x-auto">
              <table className="w-full border-collapse text-xs">
                <thead>
                  <tr className="border-b border-border-subtle text-muted-foreground">
                    <th className="h-8 pr-3 text-left font-medium">
                      {t("rateLimit.columns.type")}
                    </th>
                    <th className="h-8 px-3 text-left font-medium">
                      {t("rateLimit.columns.status")}
                    </th>
                    <th className="h-8 px-3 text-left font-medium">
                      {t("rateLimit.columns.expires")}
                    </th>
                    <th className="h-8 px-3 text-left font-medium">
                      {t("rateLimit.columns.created")}
                    </th>
                    <th className="h-8 pl-3 text-right font-medium">
                      {t("rateLimit.columns.operations")}
                    </th>
                  </tr>
                </thead>
                <tbody className="divide-y divide-border-subtle/60">
                  {commands.map((row) => (
                    <tr key={row.id}>
                      <td className="py-2 pr-3">
                        {commandTypeLabel(row.command_type)}
                      </td>
                      <td className="px-3 py-2">
                        <Badge
                          variant={
                            row.status === "active" ? "success" : "neutral"
                          }
                        >
                          {row.status === "active"
                            ? t("rateLimit.statusActive")
                            : t("rateLimit.statusExpired")}
                        </Badge>
                      </td>
                      <td className="px-3 py-2 font-mono-tech tabular-nums">
                        {formatTime(row.expires_at)}
                      </td>
                      <td className="px-3 py-2 font-mono-tech tabular-nums">
                        {formatTime(row.created_at)}
                      </td>
                      <td className="py-2 pl-3 text-right">
                        {row.status === "active" && (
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
                        )}
                      </td>
                    </tr>
                  ))}
                </tbody>
              </table>
            </div>
          )}
        </DetailFormSection>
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
          <FormField label={t("rateLimit.denyForMinutes")} required>
            <div className="flex items-center gap-2">
              <NumberInput
                value={denyMinutes}
                min={1}
                max={1440}
                step={5}
                onChange={setDenyMinutes}
                className="w-36"
                aria-label={t("rateLimit.denyForMinutes")}
              />
              <span className="shrink-0 whitespace-nowrap text-xs text-muted-foreground">
                {t("rateLimit.minutesUnit")}
              </span>
            </div>
          </FormField>
        )}

        {commandKind === "quota" && (
          <div className="grid grid-cols-1 gap-4 sm:grid-cols-2">
            <FormField label={t("rateLimit.quotaMultiplier")} required>
              <div className="flex items-center gap-2">
                <NumberInput
                  value={quotaMultiplier}
                  min={0.1}
                  max={10}
                  step={0.1}
                  onChange={setQuotaMultiplier}
                  className="w-28"
                  aria-label={t("rateLimit.quotaMultiplier")}
                />
                <span className="shrink-0 whitespace-nowrap text-xs text-muted-foreground">
                  {t("rateLimit.multiplierUnit")}
                </span>
              </div>
            </FormField>

            <FormField label={t("rateLimit.expiresInMinutes")} required>
              <div className="flex items-center gap-2">
                <NumberInput
                  value={quotaExpiresMinutes}
                  min={1}
                  max={10080}
                  step={10}
                  onChange={setQuotaExpiresMinutes}
                  className="w-28"
                  aria-label={t("rateLimit.expiresInMinutes")}
                />
                <span className="shrink-0 whitespace-nowrap text-xs text-muted-foreground">
                  {t("rateLimit.minutesUnit")}
                </span>
              </div>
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
