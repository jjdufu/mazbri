import { useCallback, useEffect, useState } from "react";
import { AlertTriangle, Loader2, Plus, X } from "lucide-react";
import {
  createDefaultCBProPolicyConfig,
  fetchTenantProductConfig,
  mergeTenantProductConfig,
  updateTenantProductConfig,
} from "@/api/tenant";
import {
  ActionChip,
  Badge,
  Button,
  DetailSection,
  FormDrawer,
  FormField,
  Input,
  Modal,
  NumberInput,
  Select,
  SettingRow,
  Switch,
} from "@/components/ui";
import { useT } from "@/locales";
import type {
  CBProPolicyConfig,
  SimDelayMode,
  TenantProduct,
  TenantProductConfig,
  VaultCaptureMode,
  VaultEncryptionMode,
} from "@/types/api/tenant";
import { HttpError } from "@/utils/http/error";
import { isMfaStepUpCancelled } from "@/utils/http/mfa-cancelled";
import {
  isRequestCancelled,
  useAbortableRequest,
} from "@/utils/http/useAbortableRequest";
import { logger } from "@/utils/sys/logger";
import { showSuccessToast } from "@/utils/ui/message-guard";
import { summarizeTenantProductConflict } from "@/utils/conflictSummary";
import {
  MAX_HARD_TTL_SECS,
  TTL_PRESETS,
  allowedVaultEncryptionModes,
  applyAllowBodyCacheChange,
  applyBaseTtlSecsChange,
  applySimDelayModeChange,
  applyTenantIsolatedChange,
  applyVaultCaptureModeChange,
  computeCbProFallback,
  formatBizRuleEqualsText,
  isValidFingerprintField,
  normalizeCbproForProduct,
  shouldShowCostSavingSection,
  validatePolicyForm,
  type PolicyValidationErrors,
} from "./cbpro-policy-helpers";

export interface AuthorizationConfigModalProps {
  open: boolean;
  tenantCode: string;
  product: TenantProduct | null;
  /** True when the caller already fetched authoritative latest config immediately before opening. */
  authoritative?: boolean;
  onClose: () => void;
  onUpdated: () => void | Promise<void>;
}

export function AuthorizationConfigModal({
  open,
  tenantCode,
  product,
  authoritative = false,
  onClose,
  onUpdated,
}: AuthorizationConfigModalProps) {
  const { t } = useT();
  const [loading, setLoading] = useState(false);
  const [loadError, setLoadError] = useState(false);
  const [saving, setSaving] = useState(false);
  const configRequest = useAbortableRequest();
  const [currentProduct, setCurrentProduct] = useState<TenantProduct | null>(
    null,
  );
  const [unitPrice, setUnitPrice] = useState("0.001");
  const [cbpro, setCbpro] = useState<CBProPolicyConfig>(() =>
    createDefaultCBProPolicyConfig(),
  );
  const [fingerprintDraft, setFingerprintDraft] = useState("");
  const [bizRulePath, setBizRulePath] = useState("");
  const [bizRuleEqualsText, setBizRuleEqualsText] = useState("");
  const [pdfUrlJsonpath, setPdfUrlJsonpath] = useState("");
  const [errors, setErrors] = useState<PolicyValidationErrors>({});
  const [conflictSummary, setConflictSummary] = useState<string | null>(null);

  const syncFromProduct = useCallback((item: TenantProduct | null) => {
    if (!item) return;
    const merged = mergeTenantProductConfig(item.config);
    const normalizedCbpro = normalizeCbproForProduct(
      merged.cbpro,
      item.cb_pro_enabled,
    );
    setCurrentProduct({ ...item, config: { ...merged, cbpro: normalizedCbpro } });
    setUnitPrice(merged.unit_price);
    setCbpro(normalizedCbpro);
    setFingerprintDraft("");
    setBizRulePath(normalizedCbpro.cacheable_biz_rule?.path ?? "");
    setBizRuleEqualsText(
      formatBizRuleEqualsText(normalizedCbpro.cacheable_biz_rule),
    );
    setPdfUrlJsonpath(normalizedCbpro.pdf_cache_url_jsonpath ?? "");
    setErrors({});
  }, []);

  const loadCurrentConfig = useCallback(async () => {
    if (!product || !tenantCode) return;
    setLoadError(false);
    if (authoritative && product.updated_at) {
      configRequest.abort();
      setLoading(false);
      syncFromProduct(product);
      return;
    }
    const req = configRequest.begin();
    setCurrentProduct(null);
    setLoading(true);
    try {
      const latest = await fetchTenantProductConfig(
        tenantCode,
        product.product_id,
        req.signal,
      );
      if (!req.isCurrent()) return;
      syncFromProduct(latest);
      setLoadError(false);
    } catch (error) {
      if (!req.isCurrent() || isRequestCancelled(error)) return;
      setCurrentProduct(null);
      setLoadError(true);
      if (!isMfaStepUpCancelled(error)) {
        logger.error("Failed to load latest tenant product config:", error);
      }
    } finally {
      if (req.isCurrent()) {
        setLoading(false);
      }
    }
  }, [authoritative, configRequest, product, tenantCode, syncFromProduct]);

  useEffect(() => {
    if (open && product) {
      setConflictSummary(null);
      void loadCurrentConfig();
    } else if (!open) {
      configRequest.abort();
      setCurrentProduct(null);
      setLoadError(false);
      setLoading(false);
    }
  }, [open, product, loadCurrentConfig, configRequest]);

  const activeProduct = currentProduct;
  const headerProduct = currentProduct ?? product;
  const productCbProEnabled = Boolean(activeProduct?.cb_pro_enabled);
  const title = headerProduct
    ? `${t("authorization.config.title")} · ${headerProduct.name}`
    : t("authorization.config.title");

  const handleAddFingerprintField = () => {
    const trimmed = fingerprintDraft.trim();
    if (!trimmed) return;
    if (!isValidFingerprintField(trimmed)) {
      setErrors((prev) => ({
        ...prev,
        fingerprintField: "invalidFingerprintField",
      }));
      return;
    }
    setCbpro((prev) => ({
      ...prev,
      fingerprint_fields: prev.fingerprint_fields.includes(trimmed)
        ? prev.fingerprint_fields
        : [...prev.fingerprint_fields, trimmed],
    }));
    setFingerprintDraft("");
    setErrors((prev) => ({ ...prev, fingerprintField: undefined }));
  };

  const handleRemoveFingerprintField = (target: string) => {
    setCbpro((prev) => ({
      ...prev,
      fingerprint_fields: prev.fingerprint_fields.filter((f) => f !== target),
    }));
    setErrors((prev) => ({ ...prev, fingerprintField: undefined }));
  };

  const handleSave = async () => {
    const target = currentProduct;
    if (!target || !target.updated_at || saving || loading || loadError) return;

    let nextCbpro = normalizeCbproForProduct(cbpro, target.cb_pro_enabled);
    const draftTrimmed = fingerprintDraft.trim();
    if (draftTrimmed) {
      if (!isValidFingerprintField(draftTrimmed)) {
        setErrors((prev) => ({
          ...prev,
          fingerprintField: "invalidFingerprintField",
        }));
        return;
      }
      if (!nextCbpro.fingerprint_fields.includes(draftTrimmed)) {
        nextCbpro = {
          ...nextCbpro,
          fingerprint_fields: [...nextCbpro.fingerprint_fields, draftTrimmed],
        };
      }
    }

    const validation = validatePolicyForm({
      unitPrice,
      cbpro: nextCbpro,
      bizRulePath,
      bizRuleEqualsText,
      pdfUrlJsonpath,
    });
    if (Object.keys(validation.errors).length > 0) {
      setErrors(validation.errors);
      return;
    }
    setErrors({});

    const fallbackEnabled = computeCbProFallback(
      target.cb_pro_enabled,
      nextCbpro.mode,
    );
    const submittedCbpro: CBProPolicyConfig = {
      ...nextCbpro,
      cacheable_biz_rule: validation.parsedBizRule,
      pdf_cache_url_jsonpath: validation.parsedPdfJsonpath,
    };

    const submittedPayload: TenantProductConfig = {
      unit_price: unitPrice.trim(),
      currency: "CNY",
      cb_pro_fallback: fallbackEnabled,
      cbpro: mergeTenantProductConfig({
        unit_price: unitPrice.trim(),
        currency: "CNY",
        cb_pro_fallback: fallbackEnabled,
        cbpro: submittedCbpro,
      }).cbpro,
    };

    setSaving(true);
    try {
      await updateTenantProductConfig(tenantCode, target.product_id, {
        config: submittedPayload,
        expected_updated_at: target.updated_at,
      });
      showSuccessToast(t("authorization.config.saveSuccess"));
      await onUpdated();
      onClose();
    } catch (error) {
      if (isMfaStepUpCancelled(error)) return;
      if (error instanceof HttpError && error.code === 409) {
        try {
          const latest = await fetchTenantProductConfig(
            tenantCode,
            target.product_id,
          );
          syncFromProduct(latest);
          setConflictSummary(
            summarizeTenantProductConflict(
              submittedPayload,
              latest.config,
              latest.updated_at,
            ),
          );
        } catch {
          setConflictSummary(
            summarizeTenantProductConflict(
              submittedPayload,
              target.config,
              target.updated_at,
            ),
          );
        }
      }
      logger.error("Failed to update tenant product config:", error);
    } finally {
      setSaving(false);
    }
  };

  const encryptionModes = allowedVaultEncryptionModes(cbpro.tenant_isolated);
  const showCostSavingGroup = shouldShowCostSavingSection(cbpro);

  return (
    <>
      <FormDrawer
        open={open}
        onClose={onClose}
        onSubmit={handleSave}
        title={title}
        size="lg"
        submitLabel={t("common.actions.save")}
        cancelLabel={t("common.cancel")}
        submitting={saving}
        submitDisabled={
          !activeProduct || !activeProduct.updated_at || loading || loadError
        }
        testId="tenant-product-config-modal"
      >
        {loading && !currentProduct ? (
          <div className="flex items-center justify-center py-8 text-xs text-muted-foreground gap-2">
            <Loader2 className="h-4 w-4 animate-spin text-primary" />
            <span>{t("layout.loading")}</span>
          </div>
        ) : (
          <div className="space-y-5">
            <DetailSection title={t("authorization.config.billingModeSection")}>
              <div className="space-y-3.5">
                <FormField
                  label={t("tenant.products.unitPriceHeader")}
                  htmlFor="tenant-product-unit-price"
                  required
                  error={
                    errors.unitPrice
                      ? t(`authorization.config.${errors.unitPrice}`)
                      : undefined
                  }
                >
                  <Input
                    id="tenant-product-unit-price"
                    inputMode="decimal"
                    value={unitPrice}
                    disabled={loading}
                    onChange={(e) => {
                      setUnitPrice(e.target.value);
                      if (errors.unitPrice) {
                        setErrors((prev) => ({ ...prev, unitPrice: undefined }));
                      }
                    }}
                    placeholder="0.001"
                    className="font-mono-tech tabular-nums"
                  />
                </FormField>

                <div className="grid grid-cols-1 sm:grid-cols-2 gap-3.5">
                  <FormField
                    label={t("authorization.config.policyMode")}
                    htmlFor="tenant-product-policy-mode"
                    hint={
                      !productCbProEnabled
                        ? t("authorization.config.cbProDisabledHint")
                        : undefined
                    }
                  >
                    <Select
                      id="tenant-product-policy-mode"
                      value={cbpro.mode}
                      disabled={loading || !productCbProEnabled}
                      onChange={(e) => {
                        const nextMode = e.target
                          .value as CBProPolicyConfig["mode"];
                        setCbpro((prev) =>
                          normalizeCbproForProduct(
                            { ...prev, mode: nextMode },
                            productCbProEnabled,
                          ),
                        );
                      }}
                      options={[
                        {
                          value: "disabled",
                          label: t("authorization.config.modeDisabled"),
                          text: t("authorization.config.modeDisabled"),
                        },
                        {
                          value: "fallback_only",
                          label: t("authorization.config.modeFallbackOnly"),
                          text: t("authorization.config.modeFallbackOnly"),
                        },
                        {
                          value: "cost_saving",
                          label: t("authorization.config.modeCostSaving"),
                          text: t("authorization.config.modeCostSaving"),
                        },
                      ]}
                    />
                  </FormField>

                  <FormField
                    label={t("authorization.config.vaultCaptureMode")}
                    htmlFor="tenant-product-capture-mode"
                  >
                    <Select
                      id="tenant-product-capture-mode"
                      value={cbpro.vault_capture_mode}
                      disabled={loading}
                      onChange={(e) => {
                        const nextCapture = e.target.value as VaultCaptureMode;
                        setCbpro((prev) =>
                          applyVaultCaptureModeChange(
                            prev,
                            nextCapture,
                            productCbProEnabled,
                          ),
                        );
                      }}
                      options={[
                        {
                          value: "off",
                          label: t("authorization.config.captureOff"),
                          text: t("authorization.config.captureOff"),
                        },
                        {
                          value: "audit_only",
                          label: t("authorization.config.captureAuditOnly"),
                          text: t("authorization.config.captureAuditOnly"),
                        },
                        ...(productCbProEnabled
                          ? [
                              {
                                value: "audit_and_cbpro",
                                label: t(
                                  "authorization.config.captureAuditAndCbpro",
                                ),
                                text: t(
                                  "authorization.config.captureAuditAndCbpro",
                                ),
                              },
                            ]
                          : []),
                      ]}
                    />
                  </FormField>
                </div>
              </div>
            </DetailSection>

            <DetailSection
              title={t("authorization.config.isolationSealingSection")}
              divider
            >
              <div className="space-y-3.5">
                <SettingRow
                  layout="inline"
                  label={t("authorization.config.tenantIsolated")}
                  dimmed={cbpro.vault_capture_mode === "audit_only"}
                >
                  <Switch
                    checked={cbpro.tenant_isolated}
                    disabled={
                      loading || cbpro.vault_capture_mode === "audit_only"
                    }
                    onCheckedChange={(checked) =>
                      setCbpro((prev) =>
                        applyTenantIsolatedChange(prev, checked),
                      )
                    }
                    aria-label={t("authorization.config.tenantIsolated")}
                  />
                </SettingRow>

                <FormField
                  label={t("authorization.config.vaultEncryption")}
                  htmlFor="tenant-product-vault-encryption"
                >
                  <Select
                    id="tenant-product-vault-encryption"
                    value={cbpro.vault_encryption}
                    disabled={loading}
                    onChange={(e) => {
                      const nextEnc = e.target.value as VaultEncryptionMode;
                      setCbpro((prev) => ({
                        ...prev,
                        vault_encryption: nextEnc,
                      }));
                    }}
                    options={encryptionModes.map((mode) => {
                      const label =
                        mode === "plain"
                          ? t("authorization.config.encryptionPlain")
                          : mode === "tenant_sealed"
                            ? t("authorization.config.encryptionTenantSealed")
                            : t("authorization.config.encryptionPlatformSealed");
                      return { value: mode, label, text: label };
                    })}
                  />
                </FormField>
              </div>
            </DetailSection>

            {showCostSavingGroup && (
              <DetailSection
                title={t("authorization.config.fingerprintTtlSection")}
                divider
              >
                <div className="space-y-3.5">
                  <FormField
                    label={t("authorization.config.baseTtlSecs")}
                    htmlFor="tenant-product-base-ttl"
                    error={
                      errors.baseTtl
                        ? t(`authorization.config.${errors.baseTtl}`)
                        : undefined
                    }
                  >
                    <div className="space-y-2">
                      <div className="flex flex-wrap items-center gap-1.5">
                        {TTL_PRESETS.map((preset) => (
                          <ActionChip
                            key={preset.key}
                            size="sm"
                            active={cbpro.base_ttl_secs === preset.secs}
                            onClick={() => {
                              setCbpro((prev) =>
                                applyBaseTtlSecsChange(prev, preset.secs),
                              );
                              setErrors((prev) => ({
                                ...prev,
                                baseTtl: undefined,
                              }));
                            }}
                          >
                            {t(`authorization.config.${preset.key}`)}
                          </ActionChip>
                        ))}
                      </div>
                      <NumberInput
                        id="tenant-product-base-ttl"
                        value={cbpro.base_ttl_secs}
                        min={0}
                        max={MAX_HARD_TTL_SECS}
                        disabled={loading}
                        onChange={(val) => {
                          setCbpro((prev) => applyBaseTtlSecsChange(prev, val));
                          setErrors((prev) => ({ ...prev, baseTtl: undefined }));
                        }}
                        aria-label={t("authorization.config.baseTtlSecs")}
                      />
                    </div>
                  </FormField>

                  <FormField
                    label={t("authorization.config.fingerprintFields")}
                    htmlFor="tenant-product-fingerprint-input"
                    error={
                      errors.fingerprintField
                        ? t(`authorization.config.${errors.fingerprintField}`)
                        : undefined
                    }
                  >
                    <div className="space-y-2">
                      <div className="flex items-center gap-2">
                        <Input
                          id="tenant-product-fingerprint-input"
                          value={fingerprintDraft}
                          disabled={loading}
                          onChange={(e) => {
                            setFingerprintDraft(e.target.value);
                            if (errors.fingerprintField) {
                              setErrors((prev) => ({
                                ...prev,
                                fingerprintField: undefined,
                              }));
                            }
                          }}
                          onKeyDown={(e) => {
                            if (e.key === "Enter") {
                              e.preventDefault();
                              handleAddFingerprintField();
                            }
                          }}
                          placeholder="$.idCard"
                          className="font-mono-tech"
                        />
                        <Button
                          type="button"
                          variant="outline"
                          size="md"
                          disabled={loading || !fingerprintDraft.trim()}
                          onClick={handleAddFingerprintField}
                        >
                          <Plus className="h-3.5 w-3.5" />
                          {t("authorization.config.addField")}
                        </Button>
                      </div>
                      {cbpro.fingerprint_fields.length > 0 && (
                        <div className="flex flex-wrap items-center gap-1.5">
                          {cbpro.fingerprint_fields.map((field) => (
                            <Badge
                              key={field}
                              variant="outline"
                              className="font-mono-tech pr-1"
                            >
                              <span>{field}</span>
                              <button
                                type="button"
                                aria-label={`${t("authorization.config.removeField")} ${field}`}
                                onClick={() =>
                                  handleRemoveFingerprintField(field)
                                }
                                className="inline-flex h-4 w-4 items-center justify-center rounded-full text-muted-foreground hover:bg-hover-bg hover:text-foreground cursor-pointer"
                              >
                                <X className="h-2.5 w-2.5" />
                              </button>
                            </Badge>
                          ))}
                        </div>
                      )}
                    </div>
                  </FormField>

                  <SettingRow
                    layout="inline"
                    label={t("authorization.config.allowBodyCache")}
                  >
                    <Switch
                      checked={cbpro.allow_body_cache}
                      disabled={loading}
                      onCheckedChange={(checked) =>
                        setCbpro((prev) =>
                          applyAllowBodyCacheChange(prev, checked),
                        )
                      }
                      aria-label={t("authorization.config.allowBodyCache")}
                    />
                  </SettingRow>

                  <div className="grid grid-cols-1 sm:grid-cols-2 gap-3.5">
                    <FormField
                      label={t("authorization.config.cacheableBizRulePath")}
                      htmlFor="tenant-product-biz-rule-path"
                      error={
                        errors.bizRulePath
                          ? t(`authorization.config.${errors.bizRulePath}`)
                          : undefined
                      }
                    >
                      <Input
                        id="tenant-product-biz-rule-path"
                        value={bizRulePath}
                        disabled={loading}
                        onChange={(e) => {
                          setBizRulePath(e.target.value);
                          if (errors.bizRulePath) {
                            setErrors((prev) => ({
                              ...prev,
                              bizRulePath: undefined,
                            }));
                          }
                        }}
                        placeholder="$.resultCode"
                        className="font-mono-tech"
                      />
                    </FormField>

                    <FormField
                      label={t("authorization.config.cacheableBizRuleEquals")}
                      htmlFor="tenant-product-biz-rule-equals"
                      error={
                        errors.bizRuleEquals
                          ? t(`authorization.config.${errors.bizRuleEquals}`)
                          : undefined
                      }
                    >
                      <Input
                        id="tenant-product-biz-rule-equals"
                        value={bizRuleEqualsText}
                        disabled={loading}
                        onChange={(e) => {
                          setBizRuleEqualsText(e.target.value);
                          if (errors.bizRuleEquals) {
                            setErrors((prev) => ({
                              ...prev,
                              bizRuleEquals: undefined,
                            }));
                          }
                        }}
                        placeholder="0, 200"
                        className="font-mono-tech"
                      />
                    </FormField>
                  </div>

                  <FormField
                    label={t("authorization.config.pdfCacheUrlJsonpath")}
                    htmlFor="tenant-product-pdf-jsonpath"
                    error={
                      errors.pdfUrlJsonpath
                        ? t(`authorization.config.${errors.pdfUrlJsonpath}`)
                        : undefined
                    }
                  >
                    <Input
                      id="tenant-product-pdf-jsonpath"
                      value={pdfUrlJsonpath}
                      disabled={loading}
                      onChange={(e) => {
                        setPdfUrlJsonpath(e.target.value);
                        if (errors.pdfUrlJsonpath) {
                          setErrors((prev) => ({
                            ...prev,
                            pdfUrlJsonpath: undefined,
                          }));
                        }
                      }}
                      placeholder="$.data.reportUrl"
                      className="font-mono-tech"
                    />
                  </FormField>
                </div>
              </DetailSection>
            )}

            <DetailSection
              title={t("authorization.config.simDelaySection")}
              divider
            >
              <div className="space-y-3.5">
                <FormField
                  label={t("authorization.config.simDelayMode")}
                  htmlFor="tenant-product-sim-delay-mode"
                >
                  <Select
                    id="tenant-product-sim-delay-mode"
                    value={cbpro.sim_delay_mode}
                    disabled={loading}
                    onChange={(e) => {
                      const nextMode = e.target.value as SimDelayMode;
                      setCbpro((prev) => applySimDelayModeChange(prev, nextMode));
                      setErrors((prev) => ({
                        ...prev,
                        jitterMax: undefined,
                        maxDelay: undefined,
                      }));
                    }}
                    options={[
                      {
                        value: "off",
                        label: t("authorization.config.simDelayOff"),
                        text: t("authorization.config.simDelayOff"),
                      },
                      {
                        value: "auto_quantile",
                        label: t("authorization.config.simDelayAutoQuantile"),
                        text: t("authorization.config.simDelayAutoQuantile"),
                      },
                      {
                        value: "manual_range",
                        label: t("authorization.config.simDelayManualRange"),
                        text: t("authorization.config.simDelayManualRange"),
                      },
                    ]}
                  />
                </FormField>

                {cbpro.sim_delay_mode === "manual_range" && (
                  <div className="grid grid-cols-1 sm:grid-cols-2 gap-3.5">
                    <FormField
                      label={t("authorization.config.baseLatencyMs")}
                      htmlFor="tenant-product-base-latency"
                    >
                      <NumberInput
                        id="tenant-product-base-latency"
                        value={cbpro.latency.default_simulated_latency_ms}
                        min={0}
                        disabled={loading}
                        onChange={(val) => {
                          setCbpro((prev) => ({
                            ...prev,
                            latency: {
                              ...prev.latency,
                              default_simulated_latency_ms: Math.max(
                                0,
                                Math.trunc(val),
                              ),
                            },
                          }));
                          setErrors((prev) => ({
                            ...prev,
                            maxDelay: undefined,
                          }));
                        }}
                        aria-label={t("authorization.config.baseLatencyMs")}
                      />
                    </FormField>

                    <FormField
                      label={t("authorization.config.maxDelayMs")}
                      htmlFor="tenant-product-max-delay"
                      error={
                        errors.maxDelay
                          ? t(`authorization.config.${errors.maxDelay}`)
                          : undefined
                      }
                    >
                      <NumberInput
                        id="tenant-product-max-delay"
                        value={cbpro.latency.max_simulated_delay_ms}
                        min={0}
                        disabled={loading}
                        onChange={(val) => {
                          setCbpro((prev) => ({
                            ...prev,
                            latency: {
                              ...prev.latency,
                              max_simulated_delay_ms: Math.max(
                                0,
                                Math.trunc(val),
                              ),
                            },
                          }));
                          setErrors((prev) => ({
                            ...prev,
                            maxDelay: undefined,
                          }));
                        }}
                        aria-label={t("authorization.config.maxDelayMs")}
                      />
                    </FormField>

                    <FormField
                      label={t("authorization.config.jitterMinMs")}
                      htmlFor="tenant-product-jitter-min"
                    >
                      <NumberInput
                        id="tenant-product-jitter-min"
                        value={cbpro.latency.latency_jitter_min_ms}
                        min={0}
                        disabled={loading}
                        onChange={(val) => {
                          setCbpro((prev) => ({
                            ...prev,
                            latency: {
                              ...prev.latency,
                              latency_jitter_min_ms: Math.max(
                                0,
                                Math.trunc(val),
                              ),
                            },
                          }));
                          setErrors((prev) => ({
                            ...prev,
                            jitterMax: undefined,
                          }));
                        }}
                        aria-label={t("authorization.config.jitterMinMs")}
                      />
                    </FormField>

                    <FormField
                      label={t("authorization.config.jitterMaxMs")}
                      htmlFor="tenant-product-jitter-max"
                      error={
                        errors.jitterMax
                          ? t(`authorization.config.${errors.jitterMax}`)
                          : undefined
                      }
                    >
                      <NumberInput
                        id="tenant-product-jitter-max"
                        value={cbpro.latency.latency_jitter_max_ms}
                        min={0}
                        disabled={loading}
                        onChange={(val) => {
                          setCbpro((prev) => ({
                            ...prev,
                            latency: {
                              ...prev.latency,
                              latency_jitter_max_ms: Math.max(
                                0,
                                Math.trunc(val),
                              ),
                            },
                          }));
                          setErrors((prev) => ({
                            ...prev,
                            jitterMax: undefined,
                            maxDelay: undefined,
                          }));
                        }}
                        aria-label={t("authorization.config.jitterMaxMs")}
                      />
                    </FormField>
                  </div>
                )}
              </div>
            </DetailSection>
          </div>
        )}
      </FormDrawer>

      <Modal
        open={Boolean(conflictSummary)}
        onClose={() => setConflictSummary(null)}
        title={
          <span className="inline-flex items-center gap-1.5">
            <AlertTriangle className="h-4 w-4 text-warning-fg" />
            <span>{t("authorization.config.conflictTitle")}</span>
          </span>
        }
        size="xs"
        footer={
          <Button
            type="button"
            variant="primary"
            onClick={() => setConflictSummary(null)}
          >
            {t("common.confirm")}
          </Button>
        }
      >
        <pre className="whitespace-pre-wrap rounded-md border border-border bg-muted/35 p-3 font-mono-tech text-xs text-foreground">
          {conflictSummary}
        </pre>
      </Modal>
    </>
  );
}
