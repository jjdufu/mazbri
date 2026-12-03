import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import {
  Award,
  ChevronDown,
  Download,
  FileKey2,
  FileText,
  Loader2,
  Upload,
  X,
} from "lucide-react";
import {
  exportLicenseRequest,
  fetchLicenseStatus,
  importLicense,
} from "@/api/authorizations";
import {
  Button,
  Card,
  ConfirmDialog,
  DetailKeyValueGrid,
  EmptyState,
  StatusBadge,
  cn,
} from "@/components/ui";
import { useT } from "@/locales";
import type { LicenseStatus } from "@/types/api/authorizations";
import { getStatusLabel } from "@/utils/display-labels";
import { EMPTY_PLACEHOLDER, formatBytes, formatDateTime } from "@/utils/format";
import { getUserFacingErrorMessage } from "@/utils/http/error";
import { isMfaStepUpCancelled } from "@/utils/http/mfa-cancelled";
import { logger } from "@/utils/sys/logger";
import {
  showErrorToast,
  showSuccessToast,
  showWarningToast,
} from "@/utils/ui/message-guard";

const ACCEPTED_EXT_RE = /\.(jws|txt)$/i;

function mapLicenseStatusBadge(status: string): string {
  if (status === "active") return "ACTIVE";
  if (status === "grace" || status === "pending") return "WARNING";
  if (status === "expired") return "EXPIRED";
  if (status === "invalid") return "ERROR";
  return status.toUpperCase();
}

export interface PlatformLicenseTabProps {
  expanded?: boolean;
  onExpandedChange?: (expanded: boolean) => void;
}

export function PlatformLicenseTab({
  expanded = true,
  onExpandedChange,
}: PlatformLicenseTabProps) {
  const { t } = useT();
  const fileInputRef = useRef<HTMLInputElement | null>(null);

  const [packageFile, setPackageFile] = useState<File | null>(null);
  const [dragging, setDragging] = useState(false);

  const [summary, setSummary] = useState<LicenseStatus | null>(null);
  const [loadingStatus, setLoadingStatus] = useState(false);
  const [importing, setImporting] = useState(false);
  const [exporting, setExporting] = useState(false);
  const [confirmReplaceOpen, setConfirmReplaceOpen] = useState(false);

  const loadStatus = useCallback(
    async (withSpinner = true) => {
      if (withSpinner) setLoadingStatus(true);
      try {
        const res = await fetchLicenseStatus();
        setSummary(res);
      } catch (error) {
        logger.error("Failed to load license status:", error);
        showErrorToast(
          getUserFacingErrorMessage(error, t("httpMsg.requestFailed")),
        );
      } finally {
        if (withSpinner) setLoadingStatus(false);
      }
    },
    [t],
  );

  useEffect(() => {
    void loadStatus(true);
  }, [loadStatus]);

  const acceptFile = (file: File | null | undefined) => {
    if (!file) return;
    if (!ACCEPTED_EXT_RE.test(file.name)) {
      showWarningToast(
        t("certificate.authorizationManagement.filePicker.invalidType"),
      );
      return;
    }
    setPackageFile(file);
  };

  const executeImport = async () => {
    if (importing) return;
    const file = packageFile;
    if (!file) {
      showWarningToast(
        t("certificate.authorizationManagement.license.selectFile"),
      );
      return;
    }

    setImporting(true);
    try {
      await importLicense(file);
      setPackageFile(null);
      setConfirmReplaceOpen(false);
      await loadStatus(false);
      showSuccessToast(
        t("certificate.authorizationManagement.license.importSuccess"),
      );
    } catch (error) {
      if (!isMfaStepUpCancelled(error)) {
        logger.error("Failed to import license:", error);
      }
    } finally {
      setImporting(false);
    }
  };

  const handleImport = () => {
    if (importing) return;
    if (!packageFile) {
      showWarningToast(
        t("certificate.authorizationManagement.license.selectFile"),
      );
      return;
    }
    if (summary?.status === "active") {
      setConfirmReplaceOpen(true);
      return;
    }
    void executeImport();
  };

  const handleExportRequest = async () => {
    if (exporting) return;
    setExporting(true);
    try {
      const requestFile = await exportLicenseRequest();
      const blob = new Blob([JSON.stringify(requestFile, null, 2)], {
        type: "application/json",
      });
      const url = URL.createObjectURL(blob);
      const link = document.createElement("a");
      link.href = url;
      link.download = "mazbri-license-request.json";
      link.click();
      URL.revokeObjectURL(url);
      showSuccessToast(
        t("certificate.authorizationManagement.license.exportSuccess"),
      );
    } catch (error) {
      if (!isMfaStepUpCancelled(error)) {
        logger.error("Failed to export license request:", error);
      }
    } finally {
      setExporting(false);
    }
  };

  const formatSecondsToExpiry = useCallback(
    (value: number | null | undefined): string => {
      if (value == null) return EMPTY_PLACEHOLDER;
      const days = Math.ceil(Math.abs(Math.round(value)) / 86400);
      return value < 0
        ? t("certificate.authorizationManagement.license.expiredByDays", {
            count: days,
          })
        : t("certificate.authorizationManagement.license.expiresInDays", {
            count: days,
          });
    },
    [t],
  );

  const summaryRows = useMemo(() => {
    if (!summary || summary.sequence == null) return [];
    const statusLabel =
      summary.status === "active"
        ? t("certificate.authorizationManagement.status.active")
        : summary.status === "grace"
          ? t("certificate.authorizationManagement.status.grace")
          : summary.status === "expired"
            ? t("certificate.authorizationManagement.status.expired")
            : summary.status === "invalid"
              ? t("certificate.authorizationManagement.status.invalid")
              : summary.status === "pending"
                ? t("certificate.authorizationManagement.status.pending")
                : summary.status === "unconfigured"
                  ? t("certificate.authorizationManagement.status.unconfigured")
                  : getStatusLabel(summary.status);

    const rows: Array<{
      label: string;
      value: string;
      isStatus?: boolean;
      statusCode?: string;
      mono?: boolean;
    }> = [
      {
        label: t("certificate.authorizationManagement.license.status"),
        value: statusLabel,
        isStatus: true,
        statusCode: mapLicenseStatusBadge(summary.status),
      },

      {
        label: t("certificate.authorizationManagement.license.customerId"),
        value: summary.customerId || EMPTY_PLACEHOLDER,
        mono: true,
      },
      {
        label: t("certificate.authorizationManagement.license.expiresAt"),
        value: formatDateTime(summary.expiresAt),
        mono: true,
      },
      {
        label: t("certificate.authorizationManagement.license.graceUntil"),
        value: formatDateTime(summary.graceUntil),
        mono: true,
      },
      {
        label: t("certificate.authorizationManagement.license.remaining"),
        value: formatSecondsToExpiry(summary.secondsToExpiry),
      },
    ];

    if (summary.status === "grace") {
      const days = Math.ceil(
        Math.max(summary.secondsToGraceEnd ?? 0, 0) / 86400,
      );
      rows.push({
        label: t("certificate.authorizationManagement.license.notice"),
        value: t("certificate.authorizationManagement.license.graceNotice", {
          count: days,
        }),
      });
    } else if (summary.status === "expired") {
      rows.push({
        label: t("certificate.authorizationManagement.license.notice"),
        value: t("certificate.authorizationManagement.license.expiredNotice"),
      });
    }
    return rows;
  }, [summary, t, formatSecondsToExpiry]);

  const importDisabled = !packageFile || importing;

  const headerStatusLabel = summary
    ? summary.status === "active"
      ? t("certificate.authorizationManagement.status.active")
      : summary.status === "grace"
        ? t("certificate.authorizationManagement.status.grace")
        : summary.status === "expired"
          ? t("certificate.authorizationManagement.status.expired")
          : summary.status === "invalid"
            ? t("certificate.authorizationManagement.status.invalid")
            : summary.status === "pending"
              ? t("certificate.authorizationManagement.status.pending")
              : summary.status === "unconfigured"
                ? t("certificate.authorizationManagement.status.unconfigured")
                : getStatusLabel(summary.status)
    : null;

  return (
    <section
      data-testid="platform-license-tab"
    >
      <Card className="overflow-hidden">
        <button
          type="button"
          aria-expanded={expanded}
          data-testid="platform-license-toggle"
          onClick={() => onExpandedChange?.(!expanded)}
          className="flex w-full items-center justify-between gap-3 px-4 py-3.5 text-left transition-colors hover:bg-hover-bg cursor-pointer"
        >
          <div className="flex flex-wrap items-center gap-2.5 min-w-0">
            <Award className="h-4 w-4 text-primary shrink-0" />
            <h2 className="text-sm font-semibold text-foreground">
              {t("systemSettings.tabs.license")}
            </h2>
            {!expanded && summary && headerStatusLabel && (
              <StatusBadge
                status={mapLicenseStatusBadge(summary.status)}
                label={headerStatusLabel}
              />
            )}
            {!expanded && summary?.expiresAt && (
              <span className="text-xs font-mono-tech text-muted-foreground tabular-nums">
                {formatDateTime(summary.expiresAt)}
              </span>
            )}
          </div>
          <ChevronDown
            className={cn(
              "h-4 w-4 text-muted-foreground shrink-0 transition-transform duration-150",
              expanded && "rotate-180",
            )}
          />
        </button>

        {expanded && (
          <div className="border-t border-border-subtle grid grid-cols-1 md:grid-cols-2 md:divide-x divide-y md:divide-y-0 divide-border-subtle">
            <div className="p-4 flex flex-col justify-between gap-3.5">
              <div className="flex items-center gap-2 text-sm font-semibold text-foreground">
                <FileKey2 className="h-4 w-4 shrink-0 text-xblue" />
                <span>{t("certificate.authorizationManagement.sections.import")}</span>
              </div>

              <input
                ref={fileInputRef}
                id="platform-license-file-input"
                name="licenseFile"
                type="file"
                accept=".jws,.txt,text/plain,application/jose"
                className="hidden"
                onChange={(e) => {
                  acceptFile(e.target.files?.[0]);
                  e.target.value = "";
                }}
              />

              <div
                onDragOver={(e) => {
                  e.preventDefault();
                  setDragging(true);
                }}
                onDragLeave={() => setDragging(false)}
                onDrop={(e) => {
                  e.preventDefault();
                  setDragging(false);
                  acceptFile(e.dataTransfer.files?.[0]);
                }}
                onClick={() => fileInputRef.current?.click()}
                className={cn(
                  "flex flex-1 min-h-[112px] flex-col items-center justify-center gap-2 rounded-lg border border-dashed px-4 py-5 text-center transition-colors cursor-pointer",
                  dragging
                    ? "border-primary bg-primary-soft/50"
                    : "border-border bg-muted/20 hover:border-primary/60 hover:bg-hover-bg/60",
                )}
              >
                {packageFile ? (
                  <div className="flex items-center gap-2.5 text-xs">
                    <FileText className="h-5 w-5 text-primary shrink-0" />
                    <div className="text-left min-w-0">
                      <div className="font-medium text-foreground truncate max-w-[260px]">
                        {packageFile.name}
                      </div>
                      <div className="text-[11px] text-muted-foreground font-mono-tech">
                        {formatBytes(packageFile.size)}
                      </div>
                    </div>
                    <button
                      type="button"
                      aria-label={t("common.filePicker.remove")}
                      onClick={(e) => {
                        e.stopPropagation();
                        setPackageFile(null);
                      }}
                      className="inline-flex h-6 w-6 items-center justify-center rounded-md text-muted-foreground hover:text-foreground hover:bg-hover-bg cursor-pointer"
                    >
                      <X className="h-3.5 w-3.5" />
                    </button>
                  </div>
                ) : (
                  <>
                    <Upload className="h-5 w-5 text-muted-foreground" />
                    <div className="text-xs font-medium text-foreground">
                      {t("certificate.authorizationManagement.filePicker.title")}
                    </div>
                  </>
                )}
              </div>

              <div className="flex flex-wrap items-center gap-2 shrink-0">
                <Button
                  type="button"
                  variant="primary"
                  size="md"
                  loading={importing}
                  disabled={importDisabled}
                  onClick={handleImport}
                  data-testid="license-import-btn"
                >
                  <Upload className="h-3.5 w-3.5" />
                  {t("certificate.authorizationManagement.license.importLicense")}
                </Button>
                <Button
                  type="button"
                  variant="outline"
                  size="md"
                  loading={exporting}
                  onClick={() => void handleExportRequest()}
                  data-testid="license-export-request-btn"
                >
                  <Download className="h-3.5 w-3.5" />
                  {t("certificate.authorizationManagement.license.exportRequest")}
                </Button>
              </div>
            </div>

            <div className="p-4 flex flex-col gap-3.5">
              <div className="flex items-center gap-2 text-sm font-semibold text-foreground">
                <Award className="h-4 w-4 shrink-0 text-xblue" />
                <span>{t("certificate.authorizationManagement.sections.detail")}</span>
              </div>

              {loadingStatus && !summary ? (
                <div className="flex items-center justify-center py-12 text-xs text-muted-foreground gap-2">
                  <Loader2 className="h-4 w-4 animate-spin text-primary" />
                  <span>{t("layout.loading")}</span>
                </div>
              ) : summaryRows.length > 0 ? (
                <DetailKeyValueGrid
                  variant="rows"
                  items={summaryRows.map((row) => ({
                    key: row.label,
                    label: row.label,
                    mono: Boolean(row.mono),
                    valueClassName: row.mono ? "tabular-nums break-all" : "break-all",
                    value: row.isStatus ? (
                      <StatusBadge
                        status={row.statusCode ?? ""}
                        label={row.value}
                      />
                    ) : (
                      row.value
                    ),
                  }))}
                />
              ) : (
                <EmptyState
                  title={t(
                    "certificate.authorizationManagement.sections.emptyDetail",
                  )}
                />
              )}
            </div>
          </div>
        )}
      </Card>

      <ConfirmDialog
        open={confirmReplaceOpen}
        onClose={() => setConfirmReplaceOpen(false)}
        onConfirm={() => void executeImport()}
        title={t("certificate.authorizationManagement.license.importLicense")}
        description={t("certificate.authorizationManagement.license.replaceConfirm")}
        confirmLabel={t("common.confirm")}
        cancelLabel={t("common.cancel")}
        danger
        loading={importing}
      />
    </section>
  );
}
