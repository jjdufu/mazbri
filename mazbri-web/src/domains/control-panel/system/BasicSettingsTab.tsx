import React, { useCallback, useEffect, useImperativeHandle, useMemo, useState } from "react";
import { Globe, Loader2, ShieldCheck } from "lucide-react";
import { fetchSystemSettings, updateSystemSettings } from "@/api/settings";
import {
  InlineSwitch,
  Input,
  NumberInput,
  SettingRow,
  SettingsSectionCard,
  SettingsSectionLayout,
} from "@/components/ui";
import { useT } from "@/locales";
import { useWatermarkStore } from "@/stores/watermark";
import type { UpdateSystemSettingsRequest } from "@/types/api/settings";
import { isMfaStepUpCancelled } from "@/utils/http/mfa-cancelled";
import { logger } from "@/utils/sys/logger";
import {
  showSuccessToast,
  showWarningToast,
} from "@/utils/ui/message-guard";

interface BasicSystemFormState {
  site_name: string;
  tenant_gateway_url: string;
  session_timeout_minutes: number;
  enable_audit_log: boolean;
  watermark_visible: boolean;
  token_rate_limit_qps: number;
  token_rate_limit_burst: number;
}

const DEFAULT_FORM: BasicSystemFormState = {
  site_name: "",
  tenant_gateway_url: "",
  session_timeout_minutes: 120,
  enable_audit_log: true,
  watermark_visible: false,
  token_rate_limit_qps: 0,
  token_rate_limit_burst: 0,
};

export interface BasicSettingsTabHandle {
  save: () => Promise<boolean>;
  reset: () => void;
}

export interface BasicSettingsTabProps {
  onDirtyChange: (dirty: boolean) => void;
  onSavingChange?: (saving: boolean) => void;
  actionRef?: React.Ref<BasicSettingsTabHandle>;
}

export function BasicSettingsTab({
  onDirtyChange,
  onSavingChange,
  actionRef,
}: BasicSettingsTabProps) {
  const { t } = useT();
  const [form, setForm] = useState<BasicSystemFormState>(DEFAULT_FORM);
  const [baseline, setBaseline] = useState<BasicSystemFormState | null>(null);
  const [loading, setLoading] = useState(false);
  const [saving, setSaving] = useState(false);

  const loadSettings = useCallback(async () => {
    setLoading(true);
    try {
      const res = await fetchSystemSettings(true);
      const next: BasicSystemFormState = {
        site_name: res.site_name || "",
        tenant_gateway_url: res.tenant_gateway_url || "",
        session_timeout_minutes: res.session_timeout
          ? Math.max(1, Math.round(res.session_timeout / 60000))
          : 120,
        enable_audit_log: res.enable_audit_log ?? true,
        watermark_visible: Boolean(res.watermark_visible),
        token_rate_limit_qps: Math.max(0, Number(res.token_rate_limit_qps ?? 0)),
        token_rate_limit_burst: Math.max(0, Number(res.token_rate_limit_burst ?? 0)),
      };
      setForm(next);
      setBaseline(next);
    } catch (error) {
      logger.error("Failed to load system settings:", error);
    } finally {
      setLoading(false);
    }
  }, []);

  useEffect(() => {
    void loadSettings();
  }, [loadSettings]);

  const isDirty = useMemo(
    () => baseline !== null && JSON.stringify(form) !== JSON.stringify(baseline),
    [form, baseline],
  );

  useEffect(() => {
    onDirtyChange(isDirty);
    return () => onDirtyChange(false);
  }, [isDirty, onDirtyChange]);

  useEffect(() => {
    onSavingChange?.(saving);
  }, [saving, onSavingChange]);

  const handleReset = useCallback(() => {
    if (baseline) {
      setForm(baseline);
    }
  }, [baseline]);

  const handleSave = useCallback(async (): Promise<boolean> => {
    if (saving) return false;
    const gatewayUrl = form.tenant_gateway_url.trim();
    if (gatewayUrl && !/^https?:\/\//i.test(gatewayUrl)) {
      showWarningToast(t("systemSettings.validation.tenantGatewayUrlInvalid"));
      return false;
    }

    setSaving(true);
    try {
      const payload: UpdateSystemSettingsRequest = {
        site_name: form.site_name.trim() || undefined,
        tenant_gateway_url: gatewayUrl,
        session_timeout: form.session_timeout_minutes * 60000,
        enable_audit_log: Boolean(form.enable_audit_log),
        watermark_visible: Boolean(form.watermark_visible),
        token_rate_limit_qps: Math.max(0, Math.trunc(form.token_rate_limit_qps)),
        token_rate_limit_burst:
          form.token_rate_limit_qps > 0
            ? Math.max(1, Math.trunc(form.token_rate_limit_burst || form.token_rate_limit_qps))
            : 0,
      };
      await updateSystemSettings(payload);
      await useWatermarkStore.getState().loadFromServer(true);
      setBaseline(form);
      showSuccessToast(t("systemSettings.messages.savedSuccess"));
      return true;
    } catch (error) {
      if (!isMfaStepUpCancelled(error)) {
        logger.error("Failed to save system settings:", error);
      }
      return false;
    } finally {
      setSaving(false);
    }
  }, [form, saving, t]);

  useImperativeHandle(
    actionRef,
    () => ({
      save: handleSave,
      reset: handleReset,
    }),
    [handleSave, handleReset],
  );

  if (loading && !baseline) {
    return (
      <div className="flex items-center justify-center py-16 text-xs text-muted-foreground gap-2">
        <Loader2 className="h-4 w-4 animate-spin text-primary" />
        <span>{t("layout.loading")}</span>
      </div>
    );
  }

  return (
    <section data-testid="basic-settings-tab">
      <SettingsSectionLayout columns={2}>
        <SettingsSectionCard
          title={t("systemSettings.sections.basic")}
          icon={<Globe className="h-4 w-4" />}
          info={t("systemSettings.sections.basicInfo")}
        >
          <SettingRow
            label={t("systemSettings.form.siteName")}
            htmlFor="setting-site-name"
            layout="inline"
          >
            <Input
              id="setting-site-name"
              value={form.site_name}
              onChange={(e) =>
                setForm((prev) => ({ ...prev, site_name: e.target.value }))
              }
              placeholder="mazbri"
              className="w-56 sm:w-64"
            />
          </SettingRow>

          <SettingRow
            label={t("systemSettings.form.tenantGatewayUrl")}
            htmlFor="setting-gateway-url"
            hint={t("systemSettings.form.tenantGatewayUrlHint")}
            layout="inline"
          >
            <Input
              id="setting-gateway-url"
              value={form.tenant_gateway_url}
              onChange={(e) =>
                setForm((prev) => ({
                  ...prev,
                  tenant_gateway_url: e.target.value,
                }))
              }
              placeholder="https://gateway.example.com"
              className="w-56 sm:w-64"
            />
          </SettingRow>
        </SettingsSectionCard>

        <SettingsSectionCard
          title={t("systemSettings.sections.runtimeSecurity")}
          icon={<ShieldCheck className="h-4 w-4" />}
          info={t("systemSettings.sections.runtimeSecurityInfo")}
        >
          <SettingRow
            label={t("systemSettings.form.sessionTimeout")}
            layout="inline"
          >
            <NumberInput
              value={form.session_timeout_minutes}
              min={1}
              max={1440}
              onChange={(next) =>
                setForm((prev) => ({ ...prev, session_timeout_minutes: next }))
              }
              aria-label={t("systemSettings.form.sessionTimeout")}
              className="w-36"
            />
          </SettingRow>

          <SettingRow
            label={t("systemSettings.form.tokenRateLimitQps")}
            hint={t("systemSettings.form.tokenRateLimitHint")}
            layout="inline"
          >
            <NumberInput
              value={form.token_rate_limit_qps}
              min={0}
              max={1000000}
              onChange={(next) =>
                setForm((prev) => ({
                  ...prev,
                  token_rate_limit_qps: next,
                  token_rate_limit_burst:
                    next === 0
                      ? 0
                      : prev.token_rate_limit_burst > 0
                        ? prev.token_rate_limit_burst
                        : Math.min(1000000, Math.max(next * 2, 1)),
                }))
              }
              aria-label={t("systemSettings.form.tokenRateLimitQps")}
              className="w-36"
            />
          </SettingRow>

          <SettingRow
            label={t("systemSettings.form.tokenRateLimitBurst")}
            dimmed={form.token_rate_limit_qps === 0}
            layout="inline"
          >
            <NumberInput
              value={form.token_rate_limit_burst}
              min={0}
              max={1000000}
              disabled={form.token_rate_limit_qps === 0}
              onChange={(next) =>
                setForm((prev) => ({ ...prev, token_rate_limit_burst: next }))
              }
              aria-label={t("systemSettings.form.tokenRateLimitBurst")}
              className="w-36"
            />
          </SettingRow>

          <div className="grid grid-cols-1 sm:grid-cols-2 gap-x-6 gap-y-2 min-h-[32px] items-center">
            <InlineSwitch
              id="setting-enable-audit-log"
              label={t("systemSettings.form.enableAuditLog")}
              checked={form.enable_audit_log}
              onCheckedChange={(checked) =>
                setForm((prev) => ({ ...prev, enable_audit_log: checked }))
              }
              className="w-full justify-between"
            />
            <InlineSwitch
              id="setting-watermark-visible"
              label={t("systemSettings.form.watermarkVisible")}
              checked={form.watermark_visible}
              onCheckedChange={(checked) =>
                setForm((prev) => ({ ...prev, watermark_visible: checked }))
              }
              className="w-full justify-between"
            />
          </div>
        </SettingsSectionCard>
      </SettingsSectionLayout>
    </section>
  );
}
