import { useMemo } from "react";
import { AlertTriangle } from "lucide-react";
import type { ConnectorEndpoint } from "@/api/upstream-connectors";
import {
  Badge,
  Input,
  Switch,
  Textarea,
  Tooltip,
  cn,
} from "@/components/ui";
import { useT } from "@/locales";
import {
  validateTlsFormClient,
  type TlsFormState,
} from "../engine/workbenchHelpers";
import { WorkbenchFieldSection, WorkbenchTopField } from "./WorkbenchForm";

export interface WorkbenchTlsTimeoutPaneProps {
  endpoint: ConnectorEndpoint;
  supplierTimeoutMs: number;
  supplierTls: TlsFormState;
  endpointTls: TlsFormState;
  canWrite: boolean;
  isSuperAdmin: boolean;
  onUpdateEndpoint: (
    updater: (ep: ConnectorEndpoint) => ConnectorEndpoint,
  ) => void;
  onChangeSupplierTimeoutMs: (ms: number) => void;
  onChangeSupplierTls: (form: TlsFormState) => void;
  onChangeEndpointTls: (form: TlsFormState) => void;
}

function TlsCard({
  title,
  form,
  canWrite,
  isSuperAdmin,
  onChange,
}: {
  title: string;
  form: TlsFormState;
  canWrite: boolean;
  isSuperAdmin: boolean;
  onChange: (next: TlsFormState) => void;
}) {
  const { t } = useT();
  const issues = useMemo(() => validateTlsFormClient(form), [form]);

  return (
    <WorkbenchFieldSection title={title}>
      <WorkbenchTopField label={t("upstreamConnector.tlsEnable")}>
        <div className="flex items-center gap-2">
          <Switch
            checked={form.enabled}
            disabled={!canWrite}
            aria-label={`${title} ${t("upstreamConnector.tlsEnable")}`}
            onCheckedChange={(enabled) => onChange({ ...form, enabled })}
          />
        </div>
      </WorkbenchTopField>

      {form.enabled && (
        <>
          <WorkbenchTopField label={t("upstreamConnector.tlsInsecureSkip")}>
            <Tooltip
              content={
                isSuperAdmin ? "" : t("upstreamConnector.tlsInsecureAdminOnly")
              }
              disabled={isSuperAdmin}
              side="top"
            >
              <div className="inline-flex items-center gap-2">
                <Switch
                  checked={form.insecure_skip_verify}
                  disabled={!canWrite || !isSuperAdmin}
                  aria-label={t("upstreamConnector.tlsInsecureSkip")}
                  onCheckedChange={(insecure_skip_verify) =>
                    onChange({
                      ...form,
                      insecure_skip_verify,
                    })
                  }
                />
              </div>
            </Tooltip>
          </WorkbenchTopField>

          <WorkbenchTopField
            label={t("upstreamConnector.tlsCaCert")}
           
          >
            <Textarea
              rows={3}
              value={form.ca_cert}
              disabled={!canWrite}
              placeholder="-----BEGIN CERTIFICATE-----"
              spellCheck={false}
              className="font-mono-tech text-[11.5px] leading-snug"
              onChange={(e) => onChange({ ...form, ca_cert: e.target.value })}
            />
          </WorkbenchTopField>

          <WorkbenchTopField
            label={t("upstreamConnector.tlsClientCert")}
           
          >
            <Textarea
              rows={3}
              value={form.client_cert}
              disabled={!canWrite}
              placeholder="-----BEGIN CERTIFICATE-----"
              spellCheck={false}
              className="font-mono-tech text-[11.5px] leading-snug"
              onChange={(e) =>
                onChange({ ...form, client_cert: e.target.value })
              }
            />
          </WorkbenchTopField>

          <WorkbenchTopField
            label={
              <span className="inline-flex flex-wrap items-center gap-1.5">
                <span>{t("upstreamConnector.tlsClientKey")}</span>
                {form.has_saved_key && !form.client_key.trim() && (
                  <Badge variant="success">
                    {t("upstreamConnector.tlsKeySavedTag")}
                  </Badge>
                )}
              </span>
            }
           
          >
            <Textarea
              rows={3}
              value={form.client_key}
              disabled={!canWrite}
              placeholder={t("upstreamConnector.tlsKeyReplacePh")}
              spellCheck={false}
              className="font-mono-tech text-[11.5px] leading-snug"
              onChange={(e) =>
                onChange({ ...form, client_key: e.target.value })
              }
            />
          </WorkbenchTopField>

          {issues.length > 0 && (
            <div className="mt-1 rounded-md border border-warning-border bg-warning-bg px-2.5 py-2 space-y-1">
              {issues.map((code) => (
                <div
                  key={code}
                  className="flex items-center gap-1.5 text-xs text-warning-fg"
                >
                  <AlertTriangle className="h-3.5 w-3.5 shrink-0" />
                  <span>{t(`upstreamConnector.tlsErr.${code}`)}</span>
                </div>
              ))}
            </div>
          )}
        </>
      )}
    </WorkbenchFieldSection>
  );
}

export function WorkbenchTlsTimeoutPane({
  endpoint,
  supplierTimeoutMs,
  supplierTls,
  endpointTls,
  canWrite,
  isSuperAdmin,
  onUpdateEndpoint,
  onChangeSupplierTimeoutMs,
  onChangeSupplierTls,
  onChangeEndpointTls,
}: WorkbenchTlsTimeoutPaneProps) {
  const { t } = useT();

  const handleEndpointTimeout = (raw: string) => {
    const trimmed = raw.trim();
    if (!trimmed) {
      onUpdateEndpoint((ep) => ({ ...ep, timeout_ms: undefined }));
      return;
    }
    const n = Number(trimmed);
    if (Number.isFinite(n) && n > 0) {
      onUpdateEndpoint((ep) => ({ ...ep, timeout_ms: Math.round(n) }));
    }
  };

  const handleSupplierTimeout = (raw: string) => {
    const n = Number(raw);
    if (Number.isFinite(n) && n > 0) {
      onChangeSupplierTimeoutMs(Math.round(n));
    }
  };

  return (
    <div
      className={cn(
        "flex w-full max-w-[var(--wb-form-max)] flex-col gap-5",
        !canWrite && "pointer-events-none opacity-75",
      )}
    >
      <WorkbenchFieldSection title={t("upstreamConnector.tlsTab")}>
        <div className="grid grid-cols-1 gap-x-5 gap-y-3 md:grid-cols-2">
          <WorkbenchTopField label={t("upstreamConnector.timeoutEndpoint")}>
            <Input
              type="number"
              min={100}
              max={600000}
              disabled={!canWrite}
              value={endpoint.timeout_ms ?? ""}
              placeholder="15000"
              aria-label={t("upstreamConnector.timeoutEndpoint")}
              className="font-mono-tech tabular-nums"
              onChange={(e) => handleEndpointTimeout(e.target.value)}
            />
          </WorkbenchTopField>

          <WorkbenchTopField label={t("upstreamConnector.timeoutSupplier")}>
            <Input
              type="number"
              min={100}
              max={600000}
              disabled={!canWrite}
              value={supplierTimeoutMs}
              placeholder="15000"
              aria-label={t("upstreamConnector.timeoutSupplier")}
              className="font-mono-tech tabular-nums"
              onChange={(e) => handleSupplierTimeout(e.target.value)}
            />
          </WorkbenchTopField>

          <WorkbenchTopField label={t("upstreamConnector.endpointBaseUrl")}>
            <Input
              type="text"
              disabled={!canWrite}
              value={endpoint.base_url || ""}
              placeholder="https://api.example.com"
              aria-label={t("upstreamConnector.endpointBaseUrl")}
              spellCheck={false}
              className="font-mono-tech"
              onChange={(e) => {
                const val = e.target.value;
                onUpdateEndpoint((ep) => ({ ...ep, base_url: val }));
              }}
            />
          </WorkbenchTopField>

          <WorkbenchTopField label={t("upstreamConnector.requestIdHeader")}>
            <Input
              type="text"
              disabled={!canWrite}
              value={endpoint.request_id_header || ""}
              placeholder="X-Upstream-Req-Id"
              aria-label={t("upstreamConnector.requestIdHeader")}
              spellCheck={false}
              className="font-mono-tech"
              onChange={(e) => {
                const val = e.target.value;
                onUpdateEndpoint((ep) => ({ ...ep, request_id_header: val }));
              }}
            />
          </WorkbenchTopField>
        </div>
      </WorkbenchFieldSection>

      <TlsCard
        title={t("upstreamConnector.tlsSupplierSection")}
        form={supplierTls}
        canWrite={canWrite}
        isSuperAdmin={isSuperAdmin}
        onChange={onChangeSupplierTls}
      />
      <TlsCard
        title={t("upstreamConnector.tlsEndpointSection")}
        form={endpointTls}
        canWrite={canWrite}
        isSuperAdmin={isSuperAdmin}
        onChange={onChangeEndpointTls}
      />
    </div>
  );
}
