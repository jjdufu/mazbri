import { useMemo } from "react";
import { Eye } from "lucide-react";
import type { ConnectorEndpoint } from "@/api/upstream-connectors";
import { Button, Input, Select, type SelectOptionItem } from "@/components/ui";
import { useT } from "@/locales";
import {
  WRAP_OPTIONS,
  resolvedBodyEncoding,
  type KvRow,
} from "../engine/workbenchHelpers";
import { CryptoProfileEditor } from "./CryptoProfileEditor";
import {
  WorkbenchFieldFull,
  WorkbenchFieldSection,
  WorkbenchTopField,
} from "./WorkbenchForm";
import { WorkbenchKvRows } from "./WorkbenchKvRows";

export interface WorkbenchTransformPaneProps {
  endpoint: ConnectorEndpoint;
  gqlEnumRows: KvRow[];
  env?: Record<string, string>;
  disabled?: boolean;
  isSuperAdmin?: boolean;
  credentialKeys?: string[];
  maskPreview?: boolean;
  running?: boolean;
  onUpdateEndpoint: (
    updater: (ep: ConnectorEndpoint) => ConnectorEndpoint,
  ) => void;
  onCryptoProfileChange: (value: Record<string, unknown> | null) => void;
  onChangeGqlEnumRows: (rows: KvRow[]) => void;
  onTransformPreview?: () => void;
}

export function WorkbenchTransformPane({
  endpoint,
  gqlEnumRows,
  env = {},
  disabled = false,
  isSuperAdmin = false,
  credentialKeys = [],
  maskPreview = false,
  running = false,
  onUpdateEndpoint,
  onCryptoProfileChange,
  onChangeGqlEnumRows,
  onTransformPreview,
}: WorkbenchTransformPaneProps) {
  const { t } = useT();
  const adapter = endpoint.adapter || "http_json";

  const wrapOptions: SelectOptionItem[] = useMemo(
    () =>
      WRAP_OPTIONS.map((w) => {
        const key = `upstreamConnector.wrapNames.${w}`;
        const label = t(key);
        const text = label === key ? w : label;
        return { value: w, label: text, text };
      }),
    [t],
  );

  const isMultipart =
    adapter === "http_json" && resolvedBodyEncoding(endpoint) === "multipart";

  const showProtocolFields =
    adapter !== "http_json" ||
    adapter === "http_json";

  return (
    <div className="flex w-full max-w-[var(--wb-form-max)] flex-col gap-5">
      {showProtocolFields && (
        <WorkbenchFieldSection
          title={t("upstreamConnector.transformTab")}
          actions={
            onTransformPreview ? (
              <Button
                type="button"
                variant="outline"
                size="sm"
                loading={running}
                disabled={disabled || running}
                onClick={onTransformPreview}
              >
                {!running && <Eye className="h-3.5 w-3.5" />}
                {t("upstreamConnector.transformPreview")}
              </Button>
            ) : undefined
          }
        >
          <div className="grid grid-cols-1 gap-x-5 gap-y-3 md:grid-cols-2">
            {adapter !== "http_json" && (
              <WorkbenchTopField label={t("upstreamConnector.operation")}>
                <Input
                  value={endpoint.operation || ""}
                  disabled={disabled}
                  placeholder={t("upstreamConnector.operationHint")}
                  aria-label={t("upstreamConnector.operation")}
                  className="font-mono-tech"
                  onChange={(e) => {
                    const val = e.target.value;
                    onUpdateEndpoint((ep) => ({ ...ep, operation: val }));
                  }}
                />
              </WorkbenchTopField>
            )}

            {(adapter === "http_envelope" || adapter === "ws_unary") && (
              <WorkbenchTopField label={t("upstreamConnector.wrap")}>
                <Select
                  value={endpoint.wrap || "method_biz_content"}
                  options={wrapOptions}
                  disabled={disabled}
                  aria-label={t("upstreamConnector.wrap")}
                  className="w-full"
                  onChange={(e) => {
                    const val = e.target.value;
                    onUpdateEndpoint((ep) => ({ ...ep, wrap: val }));
                  }}
                />
              </WorkbenchTopField>
            )}

            {(adapter === "http_envelope" ||
              adapter === "http_json" ||
              adapter === "sign_form") && (
              <WorkbenchTopField label={t("upstreamConnector.unwrap")}>
                <Input
                  value={endpoint.unwrap || ""}
                  disabled={disabled}
                  placeholder="$.data"
                  aria-label={t("upstreamConnector.unwrap")}
                  className="font-mono-tech"
                  onChange={(e) => {
                    const val = e.target.value;
                    onUpdateEndpoint((ep) => ({ ...ep, unwrap: val }));
                  }}
                />
              </WorkbenchTopField>
            )}

            {(adapter === "http_json" || adapter === "http_envelope") && (
              <WorkbenchTopField label={t("upstreamConnector.egressContentType")}>
                <Input
                  value={isMultipart ? "" : endpoint.content_type || ""}
                  disabled={disabled || isMultipart}
                  placeholder={
                    isMultipart
                      ? "multipart/form-data; boundary=…"
                      : "application/json"
                  }
                  aria-label={t("upstreamConnector.egressContentType")}
                  className="font-mono-tech"
                  onChange={(e) => {
                    const val = e.target.value;
                    onUpdateEndpoint((ep) => ({ ...ep, content_type: val }));
                  }}
                />
              </WorkbenchTopField>
            )}
          </div>
        </WorkbenchFieldSection>
      )}

      <WorkbenchFieldSection
        title={t("upstreamConnector.cryptoSection")}
        divider
      >
        <CryptoProfileEditor
          value={isMultipart ? null : endpoint.crypto}
          onChange={onCryptoProfileChange}
          disabled={disabled || isMultipart}
          canToggleInsecure={isSuperAdmin}
          credentialKeys={credentialKeys}
        />
      </WorkbenchFieldSection>

      {adapter === "graphql" && (
        <WorkbenchFieldFull className="border-t border-border-subtle/60 pt-4">
          <WorkbenchKvRows
            rows={gqlEnumRows}
            onChange={onChangeGqlEnumRows}
            emptyCompact
            title={t("upstreamConnector.graphqlEnumMap")}
            addTitle={t("upstreamConnector.addQuery")}
            clearTitle={t("upstreamConnector.clearKv")}
            env={env}
            disabled={disabled}
            maskPreview={maskPreview}
          />
        </WorkbenchFieldFull>
      )}
    </div>
  );
}
