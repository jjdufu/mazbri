import React, { useCallback, useEffect, useImperativeHandle, useMemo, useState } from "react";
import { Globe, Loader2, Settings, ShieldCheck } from "lucide-react";
import { fetchSystemSettings, updateSystemSettings } from "@/api/settings";
import {
  Input,
  NumberInput,
  SettingRow,
  SettingsSectionCard,
  SettingsSectionLayout,
  Switch,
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

const BYTES_PER_MB = 1024 * 1024;

interface BasicSystemFormState {
  site_name: string;
  site_url: string;
  tenant_gateway_url: string;
  session_timeout_minutes: number;
  max_upload_size_mb: number;
  enable_audit_log: boolean;
  watermark_visible: boolean;
}

const DEFAULT_FORM: BasicSystemFormState = {
  site_name: "",
  site_url: "",
  tenant_gateway_url: "",
  session_timeout_minutes: 120,
  max_upload_size_mb: 10,
  enable_audit_log: true,
  watermark_visible: false,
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
        site_url: res.site_url || "",
        tenant_gateway_url: res.tenant_gateway_url || "",
        session_timeout_minutes: res.session_timeout
          ? Math.max(1, Math.round(res.session_timeout / 60000))
          : 120,
        max_upload_size_mb: res.max_upload_size
          ? Math.max(1, Math.round(res.max_upload_size / BYTES_PER_MB))
          : 10,
        enable_audit_log: res.enable_audit_log ?? true,
        watermark_visible: Boolean(res.watermark_visible),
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
    const siteUrl = form.site_url.trim();
    if (siteUrl && !/^https?:\/\//i.test(siteUrl)) {
      showWarningToast(t("systemSettings.validation.siteUrlInvalid"));
      return false;
    }
    const gatewayUrl = form.tenant_gateway_url.trim();
    if (gatewayUrl && !/^https?:\/\//i.test(gatewayUrl)) {
      showWarningToast(t("systemSettings.validation.tenantGatewayUrlInvalid"));
      return false;
    }

    setSaving(true);
    try {
      const payload: UpdateSystemSettingsRequest = {
        site_name: form.site_name.trim() || undefined,
        site_url: siteUrl,
        tenant_gateway_url: gatewayUrl || undefined,
        session_timeout: form.session_timeout_minutes * 60000,
        max_upload_size: form.max_upload_size_mb * BYTES_PER_MB,
        enable_audit_log: Boolean(form.enable_audit_log),
        watermark_visible: Boolean(form.watermark_visible),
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
              placeholder="Mazbri Console"
              className="w-56 sm:w-64"
            />
          </SettingRow>

          <SettingRow
            label={t("systemSettings.form.siteUrl")}
            htmlFor="setting-site-url"
            layout="inline"
          >
            <Input
              id="setting-site-url"
              value={form.site_url}
              onChange={(e) =>
                setForm((prev) => ({ ...prev, site_url: e.target.value }))
              }
              placeholder="https://console.example.com"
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
            label={t("systemSettings.form.maxUploadSize")}
            layout="inline"
          >
            <NumberInput
              value={form.max_upload_size_mb}
              min={1}
              max={512}
              onChange={(next) =>
                setForm((prev) => ({ ...prev, max_upload_size_mb: next }))
              }
              aria-label={t("systemSettings.form.maxUploadSize")}
              className="w-36"
            />
          </SettingRow>

          <div className="flex flex-wrap items-center justify-between gap-x-8 gap-y-2 min-h-[32px]">
            <div className="inline-flex items-center gap-2.5">
              <label
                htmlFor="setting-enable-audit-log"
                className="text-xs font-medium text-foreground/90 cursor-pointer select-none"
              >
                {t("systemSettings.form.enableAuditLog")}
              </label>
              <Switch
                id="setting-enable-audit-log"
                checked={form.enable_audit_log}
                onCheckedChange={(checked) =>
                  setForm((prev) => ({ ...prev, enable_audit_log: checked }))
                }
                aria-label={t("systemSettings.form.enableAuditLog")}
              />
            </div>

            <div className="inline-flex items-center gap-2.5">
              <label
                htmlFor="setting-watermark-visible"
                className="text-xs font-medium text-foreground/90 cursor-pointer select-none"
              >
                {t("systemSettings.form.watermarkVisible")}
              </label>
              <Switch
                id="setting-watermark-visible"
                checked={form.watermark_visible}
                onCheckedChange={(checked) =>
                  setForm((prev) => ({ ...prev, watermark_visible: checked }))
                }
                aria-label={t("systemSettings.form.watermarkVisible")}
              />
            </div>
          </div>
        </SettingsSectionCard>
      </SettingsSectionLayout>
    </section>
  );
}
