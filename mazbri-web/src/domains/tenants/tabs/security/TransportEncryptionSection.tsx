import React, { useCallback, useEffect, useMemo, useRef, useState } from "react";
import { useNavigate } from "react-router";
import {
  AlertTriangle,
  Copy,
  Lock,
  LockOpen,
  LogIn,
  Plus,
  RefreshCw,
  Shield,
  Trash2,
} from "lucide-react";
import {
  createTenantCryptoKey,
  deleteTenantCryptoKey,
  fetchTenantCrypto,
  rotateTenantCryptoKey,
  updateTenantCryptoProfile,
} from "@/api/tenant";
import {
  CryptoSuiteSelect,
  type CryptoSuiteSelectValue,
} from "@/components/crypto/CryptoSuiteSelect";
import {
  DEFAULT_CRYPTO_SUITE_ID,
  detectLegacyAlgorithms,
} from "@/components/crypto/cryptoSuiteState";
import {
  Button,
  ConfirmDialog,
  DetailKeyValueGrid,
  Modal,
  NumberInput,
  SegmentedControl,
  SettingRow,
  SettingsSectionCard,
  SettingsSectionLayout,
  StatusBadge,
  StickySaveDock,
  Switch,
  Textarea,
  type DetailFieldItem,
} from "@/components/ui";
import { useT } from "@/locales";
import type {
  TenantCryptoActions,
  TenantCryptoKey,
  TenantCryptoKeyCreateResponse,
  TenantCryptoLicenseStatus,
  TenantCryptoProfile,
  TenantEncryptionMode,
} from "@/types/api/tenant";
import { getStatusLabel } from "@/utils/display-labels";
import { EMPTY_PLACEHOLDER, formatDateTime } from "@/utils/format";
import { isMfaStepUpCancelled } from "@/utils/http/mfa-cancelled";
import { logger } from "@/utils/sys/logger";
import { copyWithFeedback } from "@/utils/ui/copy-feedback";
import { showSuccessToast } from "@/utils/ui/message-guard";

export interface TransportEncryptionSectionProps {
  tenantCode: string;
  leadingCard?: React.ReactNode;
  bottomSection?: React.ReactNode;
}

interface CryptoProfileSnapshot {
  encryptionMode: TenantEncryptionMode;
  requireSignature: boolean;
  nonceTtlSeconds: number;
  clockSkewSeconds: number;
  suite: string | null;
  dataAlg: string | null;
  macAlg: string | null;
  allowInsecure: boolean;
}

const DEFAULT_ACTIONS: TenantCryptoActions = {
  update_profile: false,
  create_key: false,
  rotate_key: false,
  delete_key: false,
  allow_insecure: false,
  manage_root_package: false,
};

function buildSnapshotFromProfile(
  profile: TenantCryptoProfile,
): CryptoProfileSnapshot {
  const mode = profile.encryption_mode;
  let suite = profile.suite ?? null;
  const dataAlg = profile.data_alg ?? null;
  const macAlg = profile.mac_alg ?? null;
  if (mode !== "none" && !suite && !dataAlg) {
    suite = DEFAULT_CRYPTO_SUITE_ID;
  }
  return {
    encryptionMode: mode,
    requireSignature: mode === "none" ? false : profile.require_signature,
    nonceTtlSeconds: profile.nonce_ttl_seconds,
    clockSkewSeconds: profile.clock_skew_seconds,
    suite: mode === "none" ? null : suite,
    dataAlg: mode === "none" ? null : dataAlg,
    macAlg: mode === "none" ? null : macAlg,
    allowInsecure: mode === "none" ? false : profile.allow_insecure === true,
  };
}

export function TransportEncryptionSection({
  tenantCode,
  leadingCard,
  bottomSection,
}: TransportEncryptionSectionProps) {
  const { t } = useT();
  const navigate = useNavigate();

  const [isInitialized, setIsInitialized] = useState(false);
  const [loading, setLoading] = useState(false);
  const [saving, setSaving] = useState(false);
  const [creating, setCreating] = useState(false);
  const [rotating, setRotating] = useState(false);
  const [deleting, setDeleting] = useState(false);

  const [cryptoKey, setCryptoKey] = useState<TenantCryptoKey | null>(null);
  const [licenseStatus, setLicenseStatus] =
    useState<TenantCryptoLicenseStatus | null>(null);
  const [cryptoActions, setCryptoActions] =
    useState<TenantCryptoActions>(DEFAULT_ACTIONS);

  const [encryptionMode, setEncryptionMode] =
    useState<TenantEncryptionMode>("none");
  const [requireSignature, setRequireSignature] = useState(false);
  const [nonceTtlSeconds, setNonceTtlSeconds] = useState(300);
  const [clockSkewSeconds, setClockSkewSeconds] = useState(300);

  const [suiteForm, setSuiteForm] = useState<CryptoSuiteSelectValue>({
    suite: DEFAULT_CRYPTO_SUITE_ID,
    dataAlg: null,
    macAlg: null,
    allowInsecure: false,
  });

  const [baselineProfile, setBaselineProfile] =
    useState<TenantCryptoProfile | null>(null);

  const [revealedKey, setRevealedKey] =
    useState<TenantCryptoKeyCreateResponse | null>(null);
  const [rotateConfirmOpen, setRotateConfirmOpen] = useState(false);
  const [deleteConfirmOpen, setDeleteConfirmOpen] = useState(false);

  const abortRef = useRef<AbortController | null>(null);

  const isSuperAdmin = cryptoActions.allow_insecure;
  const canWrite = cryptoActions.update_profile;
  const tenantCryptoEnabled = licenseStatus?.issuanceAllowed === true;

  const applyProfile = useCallback((profile: TenantCryptoProfile) => {
    const snap = buildSnapshotFromProfile(profile);
    setEncryptionMode(snap.encryptionMode);
    setRequireSignature(snap.requireSignature);
    setNonceTtlSeconds(snap.nonceTtlSeconds);
    setClockSkewSeconds(snap.clockSkewSeconds);
    setSuiteForm({
      suite: snap.suite,
      dataAlg: snap.dataAlg,
      macAlg: snap.macAlg,
      allowInsecure: snap.allowInsecure,
    });
    setBaselineProfile(profile);
  }, []);

  const loadData = useCallback(async () => {
    if (!tenantCode) return;
    abortRef.current?.abort();
    const controller = new AbortController();
    abortRef.current = controller;
    setLoading(true);
    try {
      const bundle = await fetchTenantCrypto(tenantCode, controller.signal);
      if (controller.signal.aborted) return;
      applyProfile(bundle.profile);
      setCryptoKey(bundle.key ?? null);
      setLicenseStatus(bundle.license_status);
      setCryptoActions(bundle.actions);
      setIsInitialized(true);
    } catch (error) {
      if (controller.signal.aborted) return;
      setLicenseStatus(null);
      setCryptoActions(DEFAULT_ACTIONS);
      setIsInitialized(false);
      if (!isMfaStepUpCancelled(error)) {
        logger.error("Failed to load tenant crypto settings:", error);
      }
    } finally {
      if (!controller.signal.aborted) {
        setLoading(false);
      }
    }
  }, [tenantCode, applyProfile]);

  useEffect(() => {
    void loadData();
    return () => abortRef.current?.abort();
  }, [loadData]);

  const handleSelectMode = (mode: TenantEncryptionMode) => {
    if (!tenantCryptoEnabled || !canWrite) return;
    setEncryptionMode(mode);
    if (mode === "none") {
      setRequireSignature(false);
      setSuiteForm({
        suite: null,
        dataAlg: null,
        macAlg: null,
        allowInsecure: false,
      });
    } else if (!suiteForm.suite && !suiteForm.dataAlg) {
      setSuiteForm((prev) => ({
        ...prev,
        suite: DEFAULT_CRYPTO_SUITE_ID,
      }));
    }
  };

  const handleResetProfile = useCallback(() => {
    if (baselineProfile) {
      applyProfile(baselineProfile);
    }
  }, [baselineProfile, applyProfile]);

  const isDirty = useMemo(() => {
    if (!baselineProfile) return false;
    const base = buildSnapshotFromProfile(baselineProfile);
    const cur: CryptoProfileSnapshot = {
      encryptionMode,
      requireSignature: encryptionMode === "none" ? false : requireSignature,
      nonceTtlSeconds,
      clockSkewSeconds,
      suite: encryptionMode === "none" ? null : suiteForm.suite,
      dataAlg: encryptionMode === "none" ? null : suiteForm.dataAlg,
      macAlg: encryptionMode === "none" ? null : suiteForm.macAlg,
      allowInsecure:
        encryptionMode === "none" ? false : suiteForm.allowInsecure,
    };
    return JSON.stringify(cur) !== JSON.stringify(base);
  }, [
    baselineProfile,
    encryptionMode,
    requireSignature,
    nonceTtlSeconds,
    clockSkewSeconds,
    suiteForm,
  ]);

  const modeCards = useMemo(
    () => [
      {
        value: "none" as const,
        label: t("tenant.transportEncryption.modes.none"),
        icon: <LockOpen className="h-3.5 w-3.5" />,
      },
      {
        value: "request" as const,
        label: t("tenant.transportEncryption.modes.request"),
        icon: <LogIn className="h-3.5 w-3.5" />,
      },
      {
        value: "full" as const,
        label: t("tenant.transportEncryption.modes.full"),
        icon: <Lock className="h-3.5 w-3.5" />,
      },
    ],
    [t],
  );

  const missingKeyForEncryption =
    encryptionMode !== "none" && cryptoKey === null;

  const legacyAlgorithms = useMemo(
    () =>
      encryptionMode === "none" ? [] : detectLegacyAlgorithms(suiteForm),
    [encryptionMode, suiteForm],
  );

  const legacyRiskMessage = useMemo(
    () =>
      legacyAlgorithms.length > 0
        ? t("tenant.transportEncryption.hints.legacyRisk", {
            algorithms: legacyAlgorithms.map((item) => item.label).join(", "),
          })
        : "",
    [legacyAlgorithms, t],
  );

  const handleSaveProfile = async () => {
    if (
      !tenantCryptoEnabled ||
      !cryptoActions.update_profile ||
      saving ||
      missingKeyForEncryption
    ) {
      return;
    }
    const hasLegacy = legacyAlgorithms.length > 0;
    const effectiveAllowInsecure =
      encryptionMode === "none"
        ? false
        : cryptoActions.allow_insecure
          ? hasLegacy
          : suiteForm.allowInsecure;
    if (
      effectiveAllowInsecure &&
      !cryptoActions.allow_insecure &&
      !suiteForm.allowInsecure
    ) {
      return;
    }
    setSaving(true);
    try {
      await updateTenantCryptoProfile(tenantCode, {
        encryptionMode,
        suite: encryptionMode === "none" ? null : suiteForm.suite,
        dataAlg: encryptionMode === "none" ? null : suiteForm.dataAlg,
        macAlg: encryptionMode === "none" ? null : suiteForm.macAlg,
        allowInsecure: effectiveAllowInsecure,
        requireSignature: encryptionMode === "none" ? false : requireSignature,
        nonceTtlSeconds,
        clockSkewSeconds,
      });
      await loadData();
      showSuccessToast(t("common.feedback.saveSuccess"));
    } catch (error) {
      if (!isMfaStepUpCancelled(error)) {
        logger.error("Failed to update transport crypto profile:", error);
      }
    } finally {
      setSaving(false);
    }
  };

  const handleCreateKey = async () => {
    if (!tenantCryptoEnabled || !cryptoActions.create_key || creating) return;
    setCreating(true);
    try {
      const res = await createTenantCryptoKey(tenantCode);
      setRevealedKey(res);
      await loadData();
    } catch (error) {
      if (!isMfaStepUpCancelled(error)) {
        logger.error("Failed to create crypto key:", error);
      }
    } finally {
      setCreating(false);
    }
  };

  const handleConfirmRotateKey = async () => {
    if (!tenantCryptoEnabled || !cryptoActions.rotate_key || rotating) return;
    setRotating(true);
    try {
      const res = await rotateTenantCryptoKey(tenantCode);
      setRotateConfirmOpen(false);
      setRevealedKey(res);
      await loadData();
    } catch (error) {
      if (!isMfaStepUpCancelled(error)) {
        logger.error("Failed to rotate crypto key:", error);
      }
    } finally {
      setRotating(false);
    }
  };

  const handleConfirmDeleteKey = async () => {
    if (!tenantCryptoEnabled || !cryptoActions.delete_key || deleting) return;
    setDeleting(true);
    try {
      await deleteTenantCryptoKey(tenantCode);
      showSuccessToast(t("common.feedback.deleteSuccess"));
      setDeleteConfirmOpen(false);
      await loadData();
    } catch (error) {
      if (!isMfaStepUpCancelled(error)) {
        logger.error("Failed to delete crypto key:", error);
      }
    } finally {
      setDeleting(false);
    }
  };

  const digestPreview = cryptoKey?.secret_key_digest
    ? `${cryptoKey.secret_key_digest.slice(0, 16)}…`
    : EMPTY_PLACEHOLDER;

  const secretKeyItems = useMemo<DetailFieldItem[]>(
    () => [
      {
        key: "status",
        label: t("tenant.apiKey.statusLabel"),
        value:
          loading && !isInitialized ? (
            <span className="text-muted-foreground">{t("layout.loading")}</span>
          ) : cryptoKey ? (
            <StatusBadge
              status="ACTIVE"
              label={t("tenant.transportEncryption.keyStatus.ready")}
            />
          ) : (
            <StatusBadge
              status="DISABLED"
              label={t("tenant.transportEncryption.keyStatus.unconfigured")}
            />
          ),
      },
      {
        key: "digest",
        label: t("tenant.transportEncryption.fields.digest"),
        mono: true,
        value: cryptoKey ? (
          <code className="rounded bg-muted px-2 py-0.5 font-mono-tech text-[11px] text-foreground">
            {digestPreview}
          </code>
        ) : (
          EMPTY_PLACEHOLDER
        ),
      },
      {
        key: "updated_at",
        label: t("common.fields.updatedAt"),
        mono: true,
        value: cryptoKey ? formatDateTime(cryptoKey.updated_at) : EMPTY_PLACEHOLDER,
      },
    ],
    [loading, isInitialized, cryptoKey, digestPreview, t],
  );

  const licenseDisabledReason =
    isInitialized && licenseStatus !== null && !tenantCryptoEnabled
      ? `${t("tenant.transportEncryption.alert.title")} ${t(
          "tenant.transportEncryption.alert.currentStatus",
          { status: getStatusLabel(licenseStatus.status ?? "") },
        )}`
      : "";

  const modeCardInfo =
    licenseDisabledReason ||
    (missingKeyForEncryption
      ? t("tenant.transportEncryption.hints.mustCreateKeyBeforeEnable")
      : t("tenant.transportEncryption.modeCardHint"));

  const modeCardInfoTone: "muted" | "warning" =
    licenseDisabledReason || missingKeyForEncryption ? "warning" : "muted";

  const secretKeyCard = (
    <SettingsSectionCard
      icon={<Shield className="h-4 w-4" />}
      title={t("tenant.transportEncryption.sections.secretKey")}
      info={t("tenant.transportEncryption.secretKeyHint")}
      actions={
        <>
          {!cryptoKey && cryptoActions.create_key && (
            <Button
              type="button"
              variant="outline"
              size="sm"
              loading={creating}
              disabled={!tenantCryptoEnabled}
              onClick={() => void handleCreateKey()}
              data-testid="tenant-crypto-create-key-btn"
            >
              <Plus className="h-3.5 w-3.5" />
              {t("tenant.transportEncryption.actions.createKey")}
            </Button>
          )}
          {cryptoKey && cryptoActions.rotate_key && (
            <Button
              type="button"
              variant="outline"
              size="sm"
              loading={rotating}
              disabled={!tenantCryptoEnabled}
              onClick={() => setRotateConfirmOpen(true)}
              data-testid="tenant-crypto-rotate-key-btn"
            >
              <RefreshCw className="h-3.5 w-3.5" />
              {t("tenant.transportEncryption.actions.rotateKey")}
            </Button>
          )}
          {cryptoKey && cryptoActions.delete_key && (
            <Button
              type="button"
              variant="outline"
              size="sm"
              disabled={!tenantCryptoEnabled}
              onClick={() => setDeleteConfirmOpen(true)}
              className="text-danger-fg hover:text-danger-fg"
              data-testid="tenant-crypto-delete-key-btn"
            >
              <Trash2 className="h-3.5 w-3.5" />
              {t("tenant.transportEncryption.actions.delete")}
            </Button>
          )}
        </>
      }
    >
      <DetailKeyValueGrid variant="between" items={secretKeyItems} />
    </SettingsSectionCard>
  );

  return (
    <div
      className="space-y-4 min-w-0"
      data-testid="tenant-transport-encryption-section"
    >
      {leadingCard ? (
        <SettingsSectionLayout columns={2}>
          {leadingCard}
          {secretKeyCard}
        </SettingsSectionLayout>
      ) : (
        secretKeyCard
      )}

      {/* Encryption Mode & Replay Protection */}
      <SettingsSectionCard
        testId="tenant-transport-crypto-card"
        icon={<Lock className="h-4 w-4" />}
        title={t("tenant.transportEncryption.fields.encryptionMode")}
        info={modeCardInfo}
        infoTone={modeCardInfoTone}
        actions={
          <>
            {licenseDisabledReason && cryptoActions.manage_root_package && (
              <Button
                type="button"
                variant="outline"
                size="sm"
                onClick={() => navigate("/control-panel/system#license")}
              >
                {t("tenant.transportEncryption.actions.goRootPackage")}
              </Button>
            )}
            <SegmentedControl<TenantEncryptionMode>
              size="sm"
              value={encryptionMode}
              onChange={handleSelectMode}
              items={modeCards.map((opt) => ({
                key: opt.value,
                label: (
                  <span className="inline-flex items-center gap-1">
                    {opt.icon}
                    <span>{opt.label}</span>
                  </span>
                ),
                disabled: !tenantCryptoEnabled || !canWrite,
              }))}
            />
          </>
        }
      >
        {encryptionMode === "none" ? (
          <div className="py-1 text-xs text-muted-foreground">
            {t("tenant.transportEncryption.noneStatusText")}
          </div>
        ) : (
          <div className="grid grid-cols-1 md:grid-cols-2 gap-x-10 gap-y-3">
            <CryptoSuiteSelect
              asGridCells
              value={suiteForm}
              onChange={setSuiteForm}
              disabled={!tenantCryptoEnabled || !canWrite}
              canToggleInsecure={isSuperAdmin}
              legacyRiskMessage={legacyRiskMessage || undefined}
              firstRowRight={
                <SettingRow
                  layout="inline"
                  label={t("tenant.transportEncryption.fields.signatureCheck")}
                  hint={t("tenant.transportEncryption.hints.signatureCheck")}
                  dimmed={!tenantCryptoEnabled || !canWrite}
                >
                  <Switch
                    checked={requireSignature}
                    disabled={!tenantCryptoEnabled || !canWrite}
                    onCheckedChange={setRequireSignature}
                    aria-label={t(
                      "tenant.transportEncryption.fields.signatureCheck",
                    )}
                  />
                </SettingRow>
              }
            />

            <SettingRow
              layout="inline"
              label={t("tenant.transportEncryption.fields.nonceTtlWithUnit")}
              hint={t("tenant.transportEncryption.hints.nonceTtl")}
              dimmed={!tenantCryptoEnabled || !canWrite}
            >
              <NumberInput
                value={nonceTtlSeconds}
                min={60}
                max={3600}
                step={60}
                disabled={!tenantCryptoEnabled || !canWrite}
                onChange={setNonceTtlSeconds}
                className="w-36"
                aria-label={t(
                  "tenant.transportEncryption.fields.nonceTtlWithUnit",
                )}
              />
            </SettingRow>

            <SettingRow
              layout="inline"
              label={t("tenant.transportEncryption.fields.clockSkewWithUnit")}
              hint={t("tenant.transportEncryption.hints.clockSkew")}
              dimmed={!tenantCryptoEnabled || !canWrite}
            >
              <NumberInput
                value={clockSkewSeconds}
                min={60}
                max={3600}
                step={60}
                disabled={!tenantCryptoEnabled || !canWrite}
                onChange={setClockSkewSeconds}
                className="w-36"
                aria-label={t(
                  "tenant.transportEncryption.fields.clockSkewWithUnit",
                )}
              />
            </SettingRow>
          </div>
        )}
      </SettingsSectionCard>

      {bottomSection}

      {cryptoActions.update_profile && (
        <StickySaveDock
          dirty={isDirty}
          saving={saving}
          disabled={!tenantCryptoEnabled || missingKeyForEncryption}
          onReset={handleResetProfile}
          onSave={() => void handleSaveProfile()}
          saveTestId="tenant-crypto-save-btn"
        />
      )}

      {/* Rotate Key Confirm */}
      <ConfirmDialog
        open={rotateConfirmOpen}
        onClose={() => setRotateConfirmOpen(false)}
        onConfirm={() => void handleConfirmRotateKey()}
        loading={rotating}
        danger
        title={t("tenant.transportEncryption.actions.rotateKey")}
        confirmLabel={t("tenant.transportEncryption.actions.rotateKey")}
        description={t("tenant.transportEncryption.messages.rotateKeyConfirm")}
      />

      {/* Delete Key Confirm */}
      <ConfirmDialog
        open={deleteConfirmOpen}
        onClose={() => setDeleteConfirmOpen(false)}
        onConfirm={() => void handleConfirmDeleteKey()}
        loading={deleting}
        danger
        title={t("tenant.transportEncryption.actions.delete")}
        confirmLabel={t("common.confirm")}
        description={t("tenant.transportEncryption.messages.deleteKeyConfirm")}
      />

      {/* One-time Secret Key Modal */}
      <Modal
        open={Boolean(revealedKey)}
        onClose={() => setRevealedKey(null)}
        title={t("tenant.transportEncryption.secretDialog.title")}
        size="md"
        closeOnBackdrop={false}
        footer={
          <>
            <Button
              type="button"
              variant="outline"
              onClick={() =>
                revealedKey &&
                void copyWithFeedback(revealedKey.tenantSecretKey)
              }
            >
              <Copy className="h-3.5 w-3.5" />
              {t("common.actions.copy")}
            </Button>
            <Button
              type="button"
              variant="primary"
              onClick={() => setRevealedKey(null)}
            >
              {t("common.actions.close")}
            </Button>
          </>
        }
      >
        <div className="flex items-start gap-2 rounded-md border border-warning-border bg-warning-bg px-3 py-2 text-xs text-warning-fg">
          <AlertTriangle className="mt-0.5 h-4 w-4 shrink-0" />
          <span>{t("tenant.transportEncryption.secretDialog.warning")}</span>
        </div>
        {revealedKey && (
          <Textarea
            rows={4}
            readOnly
            value={revealedKey.tenantSecretKey}
            className="font-mono-tech"
          />
        )}
      </Modal>
    </div>
  );
}
