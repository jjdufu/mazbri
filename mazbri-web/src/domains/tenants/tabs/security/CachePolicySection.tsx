import { useCallback, useEffect, useState } from "react";
import { Plus, Save, Trash2 } from "lucide-react";
import { fetchTenantCacheConfig, updateTenantCacheConfig } from "@/api/tenant";
import {
  ActionChip,
  Button,
  DetailFormSection,
  FormFieldRow,
  IconButton,
  Input,
  NumberInput,
  Switch,
  cn,
} from "@/components/ui";
import { useT } from "@/locales";
import { useAuthStore } from "@/stores/auth";
import type { TenantCacheConfig } from "@/types/api/tenant";
import { isMfaStepUpCancelled } from "@/utils/http/mfa-cancelled";
import { isBizRole } from "@/utils/ops/roles";
import { logger } from "@/utils/sys/logger";
import { showSuccessToast } from "@/utils/ui/message-guard";

export interface CachePolicySectionProps {
  tenantCode: string;
}

const BYTES_PER_MB = 1_048_576;
const MAX_CACHE_SIZE_BYTES = 2_147_483_647;
const CACHE_SIZE_PRESETS_MB = [128, 512, 1024] as const;

function bytesToMb(bytes: number): number {
  return Math.min(2047, Math.max(1, Math.round(bytes / BYTES_PER_MB)));
}

function mbToBytes(mb: number): number {
  return Math.min(
    MAX_CACHE_SIZE_BYTES,
    Math.max(1, Math.round(Number.isFinite(mb) ? mb : 100)) * BYTES_PER_MB,
  );
}

export function CachePolicySection({ tenantCode }: CachePolicySectionProps) {
  const { t } = useT();
  const role = useAuthStore((s) => s.info.role);
  const canWrite = isBizRole(role);

  const [loading, setLoading] = useState(false);
  const [saving, setSaving] = useState(false);

  const [enabled, setEnabled] = useState(true);
  const [tenantIsolated, setTenantIsolated] = useState(true);
  const [defaultTtl, setDefaultTtl] = useState(300);
  const [cacheSizeMb, setCacheSizeMb] = useState(100);
  const [expectedUpdatedAt, setExpectedUpdatedAt] = useState<
    string | undefined
  >(undefined);
  const [warmupKeys, setWarmupKeys] = useState<string[]>([]);
  const [overrides, setOverrides] = useState<
    Array<{ path: string; ttl: number }>
  >([]);

  const applyConfig = useCallback((res: TenantCacheConfig) => {
    setEnabled(res.enabled ?? true);
    setDefaultTtl(res.default_ttl ?? 300);
    setCacheSizeMb(bytesToMb(res.max_cache_size ?? 100 * BYTES_PER_MB));
    setTenantIsolated(res.tenant_isolated ?? true);
    setExpectedUpdatedAt(res.updated_at);
    setWarmupKeys([...(res.warmup_keys ?? [])]);
    setOverrides(
      Object.entries(res.api_ttl ?? {}).map(([path, ttl]) => ({
        path,
        ttl: Number(ttl) || 0,
      })),
    );
  }, []);

  const loadData = useCallback(async () => {
    if (!tenantCode) return;
    setLoading(true);
    try {
      const res = await fetchTenantCacheConfig(tenantCode);
      if (res) applyConfig(res);
    } catch (error) {
      if (!isMfaStepUpCancelled(error)) {
        logger.error("Failed to load cache policy:", error);
      }
    } finally {
      setLoading(false);
    }
  }, [tenantCode, applyConfig]);

  useEffect(() => {
    void loadData();
  }, [loadData]);

  const handleSave = async () => {
    if (saving || !canWrite) return;
    setSaving(true);
    try {
      const api_ttl: Record<string, number> = {};
      for (const item of overrides) {
        const trimmed = item.path.trim();
        if (trimmed) {
          api_ttl[trimmed] = item.ttl;
        }
      }
      const cleanedWarmup = warmupKeys.map((k) => k.trim()).filter(Boolean);
      const saved = await updateTenantCacheConfig(tenantCode, {
        enabled,
        default_ttl: defaultTtl,
        max_cache_size: mbToBytes(cacheSizeMb),
        tenant_isolated: tenantIsolated,
        api_ttl,
        warmup_enabled: cleanedWarmup.length > 0,
        warmup_keys: cleanedWarmup,
        expected_updated_at: expectedUpdatedAt,
      });
      if (saved) applyConfig(saved);
      showSuccessToast(t("common.feedback.saveSuccess"));
    } catch (error) {
      if (!isMfaStepUpCancelled(error)) {
        logger.error("Failed to save cache policy:", error);
      }
    } finally {
      setSaving(false);
    }
  };

  return (
    <div
      className="space-y-6 pb-6 min-w-0"
      data-testid="tenant-cache-policy-card"
    >
      {/* 1. Core Cache Policy */}
      <DetailFormSection title={t("tenant.cachePolicy.title")}>
        <div className="space-y-3.5">
          <FormFieldRow label={t("tenant.cachePolicy.fields.enabled")}>
            <Switch
              checked={enabled}
              disabled={!canWrite}
              onCheckedChange={setEnabled}
              aria-label={t("tenant.cachePolicy.fields.enabled")}
            />
          </FormFieldRow>

          <FormFieldRow label={t("tenant.cachePolicy.fields.isolated")}>
            <Switch
              checked={tenantIsolated}
              disabled={!enabled || !canWrite}
              onCheckedChange={setTenantIsolated}
              aria-label={t("tenant.cachePolicy.fields.isolated")}
            />
          </FormFieldRow>

          <div
            className={cn(
              "space-y-3.5 transition-opacity",
              (!enabled || !canWrite) && "opacity-60",
            )}
          >
            <FormFieldRow
              label={t("tenant.cachePolicy.fields.ttl")}
              unit={t("tenant.cachePolicy.seconds")}
            >
              <NumberInput
                value={defaultTtl}
                onChange={setDefaultTtl}
                min={0}
                disabled={!enabled || !canWrite}
                className="w-32"
                aria-label={t("tenant.cachePolicy.fields.ttl")}
              />
            </FormFieldRow>

            <FormFieldRow label={t("tenant.cachePolicy.fields.maxSize")}>
              <NumberInput
                value={cacheSizeMb}
                onChange={setCacheSizeMb}
                min={1}
                max={2047}
                step={64}
                disabled={!enabled || !canWrite}
                className="w-32"
                aria-label={t("tenant.cachePolicy.fields.maxSize")}
              />
              <span className="shrink-0 whitespace-nowrap text-xs text-muted-foreground">
                MB
              </span>
              {canWrite && (
                <div className="flex flex-wrap items-center gap-1.5 pl-1">
                  {CACHE_SIZE_PRESETS_MB.map((presetMb) => (
                    <ActionChip
                      key={presetMb}
                      size="xs"
                      active={cacheSizeMb === presetMb}
                      onClick={() => setCacheSizeMb(presetMb)}
                    >
                      {presetMb} MB
                    </ActionChip>
                  ))}
                </div>
              )}
            </FormFieldRow>
          </div>
        </div>
      </DetailFormSection>

      {/* 2. API TTL Overrides */}
      <DetailFormSection
        title={t("tenant.cachePolicy.apiOverrides")}
        divider
      >
        <div className="flex items-center justify-between gap-2">
          <span className="text-xs text-muted-foreground">
            {overrides.length === 0 ? t("common.feedback.noData") : ""}
          </span>
          {canWrite && (
            <Button
              type="button"
              variant="outline"
              size="xs"
              disabled={!enabled}
              onClick={() =>
                setOverrides((prev) => [...prev, { path: "", ttl: 300 }])
              }
            >
              <Plus className="h-3.5 w-3.5" />
              {t("tenant.cachePolicy.addRule")}
            </Button>
          )}
        </div>

        {overrides.length > 0 && (
          <div className="overflow-x-auto">
            <table className="w-full border-collapse text-xs">
              <thead>
                <tr className="border-b border-border-subtle text-muted-foreground">
                  <th className="h-8 pr-3 text-left font-medium">
                    {t("tenant.cachePolicy.fields.apiPath")}
                  </th>
                  <th className="h-8 w-44 px-3 text-left font-medium">
                    {t("tenant.cachePolicy.fields.overrideTtl")}
                  </th>
                  {canWrite && (
                    <th className="h-8 w-12 pl-2 text-center font-medium">
                      {t("common.fields.operations")}
                    </th>
                  )}
                </tr>
              </thead>
              <tbody className="divide-y divide-border-subtle/60">
                {overrides.map((item, idx) => (
                  <tr key={idx}>
                    <td className="py-2 pr-3">
                      <Input
                        value={item.path}
                        disabled={!canWrite}
                        onChange={(e) =>
                          setOverrides((prev) =>
                            prev.map((row, i) =>
                              i === idx
                                ? { ...row, path: e.target.value }
                                : row,
                            ),
                          )
                        }
                        placeholder={t("tenant.cachePolicy.apiPathPlaceholder")}
                        className="font-mono-tech"
                      />
                    </td>
                    <td className="px-3 py-2">
                      <div className="flex items-center gap-1.5">
                        <NumberInput
                          value={item.ttl}
                          min={0}
                          disabled={!canWrite}
                          onChange={(next) =>
                            setOverrides((prev) =>
                              prev.map((row, i) =>
                                i === idx ? { ...row, ttl: next } : row,
                              ),
                            )
                          }
                          className="w-28"
                          aria-label={t(
                            "tenant.cachePolicy.fields.overrideTtl",
                          )}
                        />
                        <span className="shrink-0 whitespace-nowrap text-muted-foreground">
                          {t("tenant.cachePolicy.seconds")}
                        </span>
                      </div>
                    </td>
                    {canWrite && (
                      <td className="py-2 pl-2 text-center">
                        <IconButton
                          size="sm"
                          aria-label={t("common.actions.delete")}
                          onClick={() =>
                            setOverrides((prev) =>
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

      {/* 3. Warmup Keys */}
      <DetailFormSection
        title={t("tenant.cachePolicy.warmupList")}
        divider
      >
        <div className="flex items-center justify-between gap-2">
          <span className="text-xs text-muted-foreground">
            {warmupKeys.length === 0 ? t("common.feedback.noData") : ""}
          </span>
          {canWrite && (
            <Button
              type="button"
              variant="outline"
              size="xs"
              disabled={!enabled}
              onClick={() => setWarmupKeys((prev) => [...prev, ""])}
            >
              <Plus className="h-3.5 w-3.5" />
              {t("tenant.cachePolicy.newWarmupKeyPlaceholder")}
            </Button>
          )}
        </div>

        {warmupKeys.length > 0 && (
          <div className="space-y-2 max-w-xl">
            {warmupKeys.map((val, idx) => (
              <div key={idx} className="flex items-center gap-2">
                <Input
                  value={val}
                  disabled={!canWrite}
                  onChange={(e) =>
                    setWarmupKeys((prev) =>
                      prev.map((k, i) => (i === idx ? e.target.value : k)),
                    )
                  }
                  placeholder={t("tenant.cachePolicy.fields.warmupKeys")}
                  className="font-mono-tech"
                />
                {canWrite && (
                  <IconButton
                    size="sm"
                    aria-label={t("common.actions.delete")}
                    onClick={() =>
                      setWarmupKeys((prev) => prev.filter((_, i) => i !== idx))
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
      </DetailFormSection>

      {canWrite && (
        <div className="grid grid-cols-1 gap-x-8 md:grid-cols-[200px_minmax(0,1fr)] pt-5 border-t border-border-subtle/75">
          <div />
          <div>
            <Button
              type="button"
              variant="primary"
              size="sm"
              loading={saving}
              disabled={loading}
              onClick={() => void handleSave()}
            >
              <Save className="h-3.5 w-3.5" />
              {t("common.actions.save")}
            </Button>
          </div>
        </div>
      )}
    </div>
  );
}
