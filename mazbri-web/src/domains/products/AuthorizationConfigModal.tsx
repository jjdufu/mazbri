import { useCallback, useEffect, useState } from "react";
import { AlertTriangle, Loader2 } from "lucide-react";
import {
  createDefaultCBProPolicyConfig,
  fetchTenantProductConfig,
  mergeTenantProductConfig,
  updateTenantProductConfig,
} from "@/api/tenant";
import {
  Button,
  FormModal,
  Input,
  Modal,
  SettingRow,
  Switch,
} from "@/components/ui";
import { useT } from "@/locales";
import type {
  CBProPolicyConfig,
  TenantProduct,
  TenantProductConfig,
} from "@/types/api/tenant";
import { HttpError } from "@/utils/http/error";
import { isMfaStepUpCancelled } from "@/utils/http/mfa-cancelled";
import { logger } from "@/utils/sys/logger";
import { showSuccessToast } from "@/utils/ui/message-guard";
import { summarizeTenantProductConflict } from "./conflict-summary";

export interface AuthorizationConfigModalProps {
  open: boolean;
  tenantCode: string;
  product: TenantProduct | null;
  onClose: () => void;
  onUpdated: () => void | Promise<void>;
}

const UNIT_PRICE_RE = /^(?:0|[1-9]\d{0,11})(?:\.\d{1,6})?$/;

export function AuthorizationConfigModal({
  open,
  tenantCode,
  product,
  onClose,
  onUpdated,
}: AuthorizationConfigModalProps) {
  const { t } = useT();
  const [loading, setLoading] = useState(false);
  const [saving, setSaving] = useState(false);
  const [currentProduct, setCurrentProduct] = useState<TenantProduct | null>(
    null,
  );
  const [unitPrice, setUnitPrice] = useState("0.001");
  const [cbProFallback, setCbProFallback] = useState(false);
  const [cbpro, setCbpro] = useState<CBProPolicyConfig>(() =>
    createDefaultCBProPolicyConfig(),
  );
  const [priceError, setPriceError] = useState<string | undefined>(undefined);
  const [conflictSummary, setConflictSummary] = useState<string | null>(null);

  const syncFromProduct = useCallback((item: TenantProduct | null) => {
    if (!item) return;
    const merged = mergeTenantProductConfig(item.config);
    setCurrentProduct({ ...item, config: merged });
    setUnitPrice(merged.unit_price);
    setCbProFallback(item.cb_pro_enabled ? merged.cb_pro_fallback : false);
    setCbpro(merged.cbpro);
    setPriceError(undefined);
  }, []);

  const loadCurrentConfig = useCallback(async () => {
    if (!product || !tenantCode) return;
    syncFromProduct(product);
    setLoading(true);
    try {
      const latest = await fetchTenantProductConfig(
        tenantCode,
        product.product_id,
      );
      syncFromProduct(latest);
    } catch (error) {
      logger.error("Failed to load latest tenant product config:", error);
    } finally {
      setLoading(false);
    }
  }, [product, tenantCode, syncFromProduct]);

  useEffect(() => {
    if (open && product) {
      setConflictSummary(null);
      void loadCurrentConfig();
    }
  }, [open, product, loadCurrentConfig]);

  const activeProduct = currentProduct ?? product;
  const title = activeProduct
    ? `${t("authorization.config.title")} · ${activeProduct.name}`
    : t("authorization.config.title");

  const handleSave = async () => {
    const target = currentProduct ?? product;
    if (!target || saving) return;

    const trimmedPrice = unitPrice.trim();
    if (!UNIT_PRICE_RE.test(trimmedPrice)) {
      setPriceError(t("authorization.config.unitPricePlaceholder"));
      return;
    }
    setPriceError(undefined);

    const submittedPayload: TenantProductConfig = {
      unit_price: trimmedPrice,
      currency: "CNY",
      cb_pro_fallback: target.cb_pro_enabled ? cbProFallback : false,
      cbpro: mergeTenantProductConfig({
        unit_price: trimmedPrice,
        currency: "CNY",
        cb_pro_fallback: cbProFallback,
        cbpro,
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

  return (
    <>
      <FormModal
        open={open}
        onClose={onClose}
        onSubmit={handleSave}
        title={title}
        size="sm"
        submitLabel={t("common.actions.save")}
        cancelLabel={t("common.cancel")}
        submitting={saving}
        submitDisabled={!activeProduct || loading}
        testId="tenant-product-config-modal"
      >
        {loading && !currentProduct ? (
          <div className="flex items-center justify-center py-6 text-xs text-muted-foreground gap-2">
            <Loader2 className="h-4 w-4 animate-spin text-primary" />
            <span>{t("layout.loading")}</span>
          </div>
        ) : (
          <div className="divide-y divide-border-subtle/55">
            <div className="pb-3">
              <SettingRow
                layout="inline"
                label={t("tenant.products.unitPriceHeader")}
                htmlFor="tenant-product-unit-price"
                required
                error={priceError}
              >
                <Input
                  id="tenant-product-unit-price"
                  value={unitPrice}
                  disabled={loading}
                  onChange={(e) => {
                    setUnitPrice(e.target.value);
                    if (priceError) setPriceError(undefined);
                  }}
                  placeholder={t("authorization.config.unitPricePlaceholder")}
                  className="w-36 font-mono-tech tabular-nums"
                />
              </SettingRow>
            </div>

            <div className="pt-3">
              <SettingRow
                layout="inline"
                label={t("authorization.config.cbProFallback")}
                hint={
                  !activeProduct?.cb_pro_enabled
                    ? t("authorization.config.cbProDisabledHint")
                    : t("tenant.products.cbProHint")
                }
                dimmed={!activeProduct?.cb_pro_enabled}
              >
                <Switch
                  checked={cbProFallback}
                  onCheckedChange={setCbProFallback}
                  disabled={loading || !activeProduct?.cb_pro_enabled}
                  aria-label={t("authorization.config.cbProFallback")}
                />
              </SettingRow>
            </div>
          </div>
        )}
      </FormModal>

      <Modal
        open={Boolean(conflictSummary)}
        onClose={() => setConflictSummary(null)}
        title={
          <span className="inline-flex items-center gap-1.5">
            <AlertTriangle className="h-4 w-4 text-warning-fg" />
            <span>{t("authorization.config.conflictTitle")}</span>
          </span>
        }
        size="sm"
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
