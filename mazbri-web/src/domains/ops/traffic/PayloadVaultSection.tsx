import { useEffect, useRef, useState } from "react";
import { Loader2 } from "lucide-react";
import {
  exportEncryptedPayloadZip,
  fetchCallPayloadVault,
  stepUpPayloadVault,
} from "@/api/call-monitor";
import {
  Badge,
  DetailSection,
  FormField,
  FormModal,
  Input,
  PasswordInput,
} from "@/components/ui";
import { useT } from "@/locales";
import type {
  PayloadVaultLookupRequest,
  PayloadVaultPreviewResponse,
} from "@/types/api/call-monitor";
import { downloadBinary } from "@/utils/archive";
import { isMfaStepUpCancelled } from "@/utils/http/mfa-cancelled";
import { isRequestCancelled } from "@/utils/http/useAbortableRequest";
import {
  buildSafeExportZipFilename,
  classifyVaultExportError,
  classifyVaultStepUpError,
  formatBytesCompact,
  formatVaultPayloadText,
  getHttpStatusFromError,
  validateExportPasswords,
} from "./payload-vault-helpers";

export interface PayloadVaultSectionProps {
  lookupRequest: PayloadVaultLookupRequest | null;
  vaultActive: boolean;
  vaultEpoch: number;
  onVaultExpired: () => void;
}

export function PayloadVaultSection({
  lookupRequest,
  vaultActive,
  vaultEpoch,
  onVaultExpired,
}: PayloadVaultSectionProps) {
  const { t } = useT();
  const [preview, setPreview] = useState<PayloadVaultPreviewResponse | null>(null);
  const [loading, setLoading] = useState(false);
  const [unavailable, setUnavailable] = useState(false);
  const onVaultExpiredRef = useRef(onVaultExpired);
  onVaultExpiredRef.current = onVaultExpired;

  const lookupKey = lookupRequest
    ? `${lookupRequest.tenant_id}:${lookupRequest.product_id}:${lookupRequest.timestamp_ns}:${lookupRequest.request_id}:${lookupRequest.event_id}:${lookupRequest.attempt_order}`
    : "";

  useEffect(() => {
    if (!vaultActive || !lookupRequest) {
      setPreview(null);
      setLoading(false);
      setUnavailable(false);
      return;
    }

    const controller = new AbortController();
    setPreview(null);
    setUnavailable(false);
    setLoading(true);

    void fetchCallPayloadVault(lookupRequest, controller.signal)
      .then((res) => {
        if (controller.signal.aborted) return;
        setPreview(res);
      })
      .catch((error) => {
        if (
          controller.signal.aborted ||
          isRequestCancelled(error) ||
          isMfaStepUpCancelled(error)
        )
          return;
        if (getHttpStatusFromError(error) === 403) {
          setPreview(null);
          onVaultExpiredRef.current();
          return;
        }
        setUnavailable(true);
      })
      .finally(() => {
        if (!controller.signal.aborted) {
          setLoading(false);
        }
      });

    return () => {
      controller.abort();
    };
  }, [vaultActive, vaultEpoch, lookupKey]);

  if (!vaultActive || !lookupRequest) {
    return null;
  }

  const requestText = preview
    ? formatVaultPayloadText(preview.request_body)
    : "";
  const responseText = preview
    ? formatVaultPayloadText(preview.response_body)
    : "";

  return (
    <DetailSection
      title={t("ops.calls.payloadVault.sectionTitle")}
      divider
      testId="payload-vault-section"
    >
      {loading ? (
        <div className="flex items-center gap-2 py-4 text-xs text-muted-foreground">
          <Loader2 className="h-3.5 w-3.5 animate-spin text-primary" />
          <span>{t("layout.loading")}</span>
        </div>
      ) : unavailable ? (
        <div className="py-2 text-xs text-muted-foreground">
          {t("ops.calls.payloadVault.unavailable")}
        </div>
      ) : preview ? (
        <div className="space-y-3">
          {(preview.truncated || preview.omitted_base64_paths.length > 0) && (
            <div className="flex flex-wrap items-center gap-1.5">
              {preview.truncated && (
                <>
                  <Badge variant="warning">
                    {t("ops.calls.payloadVault.truncated")}
                  </Badge>
                  <Badge variant="neutral">
                    {t("ops.calls.payloadVault.originalBytes", {
                      bytes: formatBytesCompact(preview.original_bytes),
                    })}
                  </Badge>
                </>
              )}
              {preview.omitted_base64_paths.map((path) => (
                <Badge key={path} variant="outline" className="font-mono-tech">
                  {t("ops.calls.payloadVault.omittedBase64", { path })}
                </Badge>
              ))}
            </div>
          )}

          <div className="rounded-lg border border-border bg-card overflow-hidden">
            <div className="px-3 py-2 border-b border-border-subtle bg-muted/40 text-xs font-medium text-foreground">
              {t("ops.calls.payloadVault.requestBody")}
            </div>
            <pre
              data-testid="payload-vault-request-body"
              className="p-3 text-[11px] leading-relaxed font-mono-tech text-foreground overflow-x-auto max-h-64 whitespace-pre-wrap break-all"
            >
              {requestText || t("ops.calls.payloadVault.empty")}
            </pre>
          </div>

          <div className="rounded-lg border border-border bg-card overflow-hidden">
            <div className="px-3 py-2 border-b border-border-subtle bg-muted/40 text-xs font-medium text-foreground">
              {t("ops.calls.payloadVault.responseBody")}
            </div>
            <pre
              data-testid="payload-vault-response-body"
              className="p-3 text-[11px] leading-relaxed font-mono-tech text-foreground overflow-x-auto max-h-64 whitespace-pre-wrap break-all"
            >
              {responseText || t("ops.calls.payloadVault.empty")}
            </pre>
          </div>
        </div>
      ) : null}
    </DetailSection>
  );
}

export interface PayloadVaultStepUpModalProps {
  open: boolean;
  onClose: () => void;
  onUnlocked: (remainingSecs: number) => void;
}

export function PayloadVaultStepUpModal({
  open,
  onClose,
  onUnlocked,
}: PayloadVaultStepUpModalProps) {
  const { t } = useT();
  const [code, setCode] = useState("");
  const [codeError, setCodeError] = useState<string | undefined>(undefined);
  const [submitting, setSubmitting] = useState(false);

  useEffect(() => {
    if (!open) {
      setCode("");
      setCodeError(undefined);
      setSubmitting(false);
    }
  }, [open]);

  const handleClose = () => {
    setCode("");
    setCodeError(undefined);
    onClose();
  };

  const handleSubmit = async () => {
    if (submitting) return;
    const trimmed = code.trim();
    if (!trimmed) {
      setCodeError(t("ops.calls.payloadVault.codeRequired"));
      return;
    }

    setSubmitting(true);
    setCodeError(undefined);
    try {
      const res = await stepUpPayloadVault(trimmed);
      setCode("");
      setCodeError(undefined);
      if (res.active && res.remaining_secs > 0) {
        onUnlocked(res.remaining_secs);
      }
      onClose();
    } catch (error) {
      const kind = classifyVaultStepUpError(error);
      if (kind === "forbidden") {
        setCode("");
        setCodeError(undefined);
        onClose();
        return;
      }
      if (kind === "reused") {
        setCodeError(t("ops.calls.payloadVault.codeReused"));
        return;
      }
      setCodeError(t("ops.calls.payloadVault.codeInvalid"));
    } finally {
      setSubmitting(false);
    }
  };

  return (
    <FormModal
      open={open}
      onClose={handleClose}
      onSubmit={handleSubmit}
      title={t("ops.calls.payloadVault.stepUpTitle")}
      size="sm"
      submitLabel={t("ops.calls.payloadVault.verifyAction")}
      cancelLabel={t("common.cancel")}
      submitting={submitting}
      testId="payload-vault-step-up-modal"
    >
      <FormField
        label={t("ops.calls.payloadVault.codeLabel")}
        htmlFor="payload-vault-totp-code"
        required
        error={codeError}
      >
        <Input
          id="payload-vault-totp-code"
          value={code}
          onChange={(e) => {
            setCode(e.target.value);
            setCodeError(undefined);
          }}
          placeholder="123456"
          autoComplete="one-time-code"
          autoFocus
        />
      </FormField>
    </FormModal>
  );
}

export interface PayloadVaultExportModalProps {
  open: boolean;
  exportTicket: string | null;
  requestId: string;
  attemptOrder: number;
  onClose: () => void;
}

export function PayloadVaultExportModal({
  open,
  exportTicket,
  requestId,
  attemptOrder,
  onClose,
}: PayloadVaultExportModalProps) {
  const { t } = useT();
  const [password, setPassword] = useState("");
  const [confirmPassword, setConfirmPassword] = useState("");
  const [passwordError, setPasswordError] = useState<string | undefined>(
    undefined,
  );
  const [confirmError, setConfirmError] = useState<string | undefined>(
    undefined,
  );
  const [submitting, setSubmitting] = useState(false);

  const wipeFormState = () => {
    setPassword("");
    setConfirmPassword("");
    setPasswordError(undefined);
    setConfirmError(undefined);
  };

  useEffect(() => {
    if (!open) {
      wipeFormState();
      setSubmitting(false);
    }
  }, [open]);

  const handleClose = () => {
    wipeFormState();
    onClose();
  };

  const handleSubmit = async () => {
    if (submitting || !exportTicket) return;
    const validation = validateExportPasswords(password, confirmPassword);
    if (validation.passwordError || validation.confirmError) {
      setPasswordError(
        validation.passwordError === "tooShort"
          ? t("ops.calls.payloadVault.passwordTooShort")
          : validation.passwordError === "tooLong"
            ? t("ops.calls.payloadVault.passwordTooLong")
            : undefined,
      );
      setConfirmError(
        validation.confirmError === "mismatch"
          ? t("ops.calls.payloadVault.passwordMismatch")
          : undefined,
      );
      return;
    }

    setSubmitting(true);
    setPasswordError(undefined);
    setConfirmError(undefined);
    try {
      const blob = await exportEncryptedPayloadZip({
        export_ticket: exportTicket,
        password,
      });
      downloadBinary(
        buildSafeExportZipFilename(requestId, attemptOrder),
        blob,
        blob.type || "application/zip",
      );
      wipeFormState();
      onClose();
    } catch (error) {
      const kind = classifyVaultExportError(error);
      if (kind === "ticket_expired") {
        setPasswordError(t("ops.calls.payloadVault.ticketExpired"));
      } else if (kind === "rate_limited") {
        setPasswordError(t("errorPolicy.rateLimited"));
      } else {
        setPasswordError(t("operations.monitoring.messages.exportFailed"));
      }
    } finally {
      setSubmitting(false);
    }
  };

  return (
    <FormModal
      open={open}
      onClose={handleClose}
      onSubmit={handleSubmit}
      title={t("ops.calls.payloadVault.encryptedExport")}
      size="sm"
      submitLabel={t("ops.calls.payloadVault.exportAction")}
      cancelLabel={t("common.cancel")}
      submitting={submitting}
      testId="payload-vault-export-modal"
    >
      <FormField
        label={t("ops.calls.payloadVault.zipPasswordLabel")}
        htmlFor="payload-vault-zip-password"
        required
        error={passwordError}
      >
        <PasswordInput
          id="payload-vault-zip-password"
          value={password}
          onChange={(e) => {
            setPassword(e.target.value);
            setPasswordError(undefined);
          }}
          placeholder="••••••••"
          autoComplete="new-password"
          autoFocus
        />
      </FormField>

      <FormField
        label={t("ops.calls.payloadVault.confirmPasswordLabel")}
        htmlFor="payload-vault-zip-confirm"
        required
        error={confirmError}
      >
        <PasswordInput
          id="payload-vault-zip-confirm"
          value={confirmPassword}
          onChange={(e) => {
            setConfirmPassword(e.target.value);
            setConfirmError(undefined);
          }}
          placeholder="••••••••"
          autoComplete="new-password"
        />
      </FormField>
    </FormModal>
  );
}
