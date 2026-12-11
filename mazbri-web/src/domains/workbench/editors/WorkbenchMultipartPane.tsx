import { useMemo, useRef, useState } from "react";
import { SlidersHorizontal, Trash2, Upload, X } from "lucide-react";
import type {
  ConnectorEndpoint,
  MultipartPartKind,
  MultipartPartSpec,
} from "@/api/upstream-connectors";
import {
  IconButton,
  Input,
  Popover,
  Select,
  Tooltip,
  cn,
  type SelectOptionItem,
} from "@/components/ui";
import { CodeEditor } from "@/components/ui/CodeEditor";
import { useT } from "@/locales";
import { showWarningToast } from "@/utils/ui/message-guard";
import {
  MAX_MULTIPART_FILE_BYTES,
  estimateBase64DecodedBytes,
  fileToBase64,
  getByObjectFieldPath,
  setByObjectFieldPath,
  validateObjectFieldPath,
} from "../engine/workbenchHelpers";

export interface WorkbenchMultipartPaneProps {
  endpoint: ConnectorEndpoint;
  viewMode: "parts" | "json";
  disabled?: boolean;
  onUpdateEndpoint: (
    updater: (ep: ConnectorEndpoint) => ConnectorEndpoint,
  ) => void;
}

const INVALID_NAME_RE = /[\x00-\x1f\x7f"\\\r\n]/;

function formatMultipartBytes(bytes: number): string {
  if (bytes < 1024) return `${bytes} B`;
  if (bytes < 1024 * 1024) return `${(bytes / 1024).toFixed(2)} KB`;
  return `${(bytes / (1024 * 1024)).toFixed(2)} MiB`;
}

function buildSanitizedMultipartJson(
  body: unknown,
  parts: MultipartPartSpec[],
): string {
  if (body == null) return "{}";
  let sanitized: unknown = body;
  for (const part of parts) {
    if (part.kind !== "file_base64" || !part.source_field?.trim()) continue;
    const raw = getByObjectFieldPath(sanitized, part.source_field);
    if (typeof raw === "string" && raw.length > 256) {
      const approx = formatMultipartBytes(estimateBase64DecodedBytes(raw));
      sanitized = setByObjectFieldPath(
        sanitized,
        part.source_field,
        `<base64: ${raw.length} chars, ~${approx}>`,
      );
    }
  }
  try {
    return JSON.stringify(
      sanitized,
      (_key, value: unknown) => {
        if (typeof value === "string" && value.length > 2048) {
          const approx = formatMultipartBytes(estimateBase64DecodedBytes(value));
          return `<base64: ${value.length} chars, ~${approx}>`;
        }
        return value;
      },
      2,
    );
  } catch {
    return "{}";
  }
}

export function WorkbenchMultipartPane({
  endpoint,
  viewMode,
  disabled = false,
  onUpdateEndpoint,
}: WorkbenchMultipartPaneProps) {
  const { t } = useT();
  const fileInputRefs = useRef<Record<string, HTMLInputElement | null>>({});
  const [openFileOptKey, setOpenFileOptKey] = useState<string | null>(null);

  const parts: MultipartPartSpec[] = useMemo(
    () =>
      Array.isArray(endpoint.multipart_parts)
        ? endpoint.multipart_parts.map((p, i) => ({
            ...p,
            uid: p.uid || `mp-${i}`,
          }))
        : [],
    [endpoint.multipart_parts],
  );

  const duplicateNames = useMemo(() => {
    const counts = new Map<string, number>();
    for (const p of parts) {
      if (p.name) counts.set(p.name, (counts.get(p.name) || 0) + 1);
    }
    const dups = new Set<string>();
    for (const [k, c] of counts) {
      if (c > 1) dups.add(k);
    }
    return dups;
  }, [parts]);

  const kindOptions: SelectOptionItem[] = useMemo(
    () => [
      {
        value: "text",
        label: t("upstreamConnector.multipartKindText"),
        text: t("upstreamConnector.multipartKindText"),
      },
      {
        value: "file_base64",
        label: t("upstreamConnector.multipartKindFile"),
        text: t("upstreamConnector.multipartKindFile"),
      },
    ],
    [t],
  );

  const sanitizedJsonText = useMemo(
    () =>
      viewMode === "json"
        ? buildSanitizedMultipartJson(endpoint.body, parts)
        : "",
    [viewMode, endpoint.body, parts],
  );

  const updatePartAt = (
    idx: number,
    updater: (prev: MultipartPartSpec) => MultipartPartSpec,
  ) => {
    onUpdateEndpoint((ep) => {
      const list = Array.isArray(ep.multipart_parts)
        ? [...ep.multipart_parts]
        : [];
      const cur = list[idx];
      if (!cur) return ep;
      list[idx] = updater(cur);
      return { ...ep, multipart_parts: list };
    });
  };

  const handleRemovePart = (idx: number) => {
    if (disabled) return;
    onUpdateEndpoint((ep) => {
      const list = Array.isArray(ep.multipart_parts)
        ? [...ep.multipart_parts]
        : [];
      list.splice(idx, 1);
      return { ...ep, multipart_parts: list };
    });
  };

  const handleFilePicked = async (
    idx: number,
    part: MultipartPartSpec,
    file: File | null,
  ) => {
    if (!file || disabled) return;
    if (file.size > MAX_MULTIPART_FILE_BYTES) {
      showWarningToast(t("upstreamConnector.multipartFileTooLarge"));
      return;
    }
    const b64 = await fileToBase64(file);
    onUpdateEndpoint((ep) => {
      const list = Array.isArray(ep.multipart_parts)
        ? [...ep.multipart_parts]
        : [];
      const cur = list[idx] || part;
      let nextBody =
        ep.body && typeof ep.body === "object" && !Array.isArray(ep.body)
          ? (ep.body as Record<string, unknown>)
          : {};
      if (cur.source_field && validateObjectFieldPath(cur.source_field)) {
        nextBody = setByObjectFieldPath(nextBody, cur.source_field, b64);
      }
      if (cur.filename_field && validateObjectFieldPath(cur.filename_field)) {
        const existingName = getByObjectFieldPath(nextBody, cur.filename_field);
        if (typeof existingName !== "string" || !existingName.trim()) {
          nextBody = setByObjectFieldPath(
            nextBody,
            cur.filename_field,
            file.name,
          );
        }
      }
      if (!cur.default_filename?.trim()) {
        list[idx] = { ...cur, default_filename: file.name };
      }
      return { ...ep, body: nextBody, multipart_parts: list };
    });
  };

  const handleClearFile = (part: MultipartPartSpec) => {
    if (disabled || !part.source_field || !validateObjectFieldPath(part.source_field)) {
      return;
    }
    onUpdateEndpoint((ep) => ({
      ...ep,
      body: setByObjectFieldPath(ep.body, part.source_field, ""),
    }));
  };

  if (viewMode === "json") {
    return (
      <CodeEditor
        value={sanitizedJsonText}
        onChange={() => {}}
        language="json"
        readOnly
        minHeight={240}
        placeholder="{}"
      />
    );
  }

  return (
    <div className="flex flex-col gap-1.5">
      {parts.length === 0 ? (
        <div className="flex min-h-[108px] items-center justify-center rounded-md bg-muted/20 px-4 py-6 text-xs text-muted-foreground">
          {t("upstreamConnector.multipartEmptyParts")}
        </div>
      ) : (
        <div className="w-full space-y-2">
          <div className="hidden md:grid md:grid-cols-[84px_minmax(120px,1fr)_minmax(130px,1.1fr)_minmax(220px,1.6fr)_104px] items-center gap-2 text-[11px] font-medium text-muted-foreground/85">
            <span className="px-0.5">{t("upstreamConnector.multipartPartKind")}</span>
            <span className="px-0.5">{t("upstreamConnector.multipartPartName")}</span>
            <span className="px-0.5">{t("upstreamConnector.multipartSourceField")}</span>
            <span className="px-0.5">{t("upstreamConnector.multipartDebugValue")}</span>
            <span />
          </div>

          {parts.map((part, idx) => {
            const rowKey = part.uid || `mp-${idx}`;
            const nameInvalid =
              !part.name.trim() ||
              INVALID_NAME_RE.test(part.name) ||
              duplicateNames.has(part.name);
            const sourceInvalid = !validateObjectFieldPath(
              part.source_field || "",
            );
            const filenameFieldInvalid =
              part.kind === "file_base64" &&
              Boolean(part.filename_field?.trim()) &&
              !validateObjectFieldPath(part.filename_field || "");

            const rawVal = part.source_field
              ? getByObjectFieldPath(endpoint.body, part.source_field)
              : undefined;
            const textSample =
              rawVal == null
                ? ""
                : typeof rawVal === "string"
                  ? rawVal
                  : String(rawVal);

            const fileB64 = typeof rawVal === "string" ? rawVal.trim() : "";
            const hasFile = fileB64.length > 0;
            const dynFilename =
              part.kind === "file_base64" && part.filename_field
                ? getByObjectFieldPath(endpoint.body, part.filename_field)
                : undefined;
            const displayFilename =
              (typeof dynFilename === "string" && dynFilename.trim()) ||
              part.default_filename?.trim() ||
              "file.bin";
            const fileApproxSize = hasFile
              ? formatMultipartBytes(estimateBase64DecodedBytes(fileB64))
              : "";

            const isRequired = part.required !== false;
            const fileOptOpen = openFileOptKey === rowKey;
            const fileOptConfigured = Boolean(
              part.filename_field?.trim() ||
                part.default_filename?.trim() ||
                part.content_type?.trim(),
            );
            const fileOptSummary = [
              part.filename_field?.trim(),
              part.default_filename?.trim(),
              part.content_type?.trim(),
            ]
              .filter(Boolean)
              .join(" · ");

            return (
              <div
                key={rowKey}
                className="group grid grid-cols-1 gap-2 md:grid-cols-[84px_minmax(120px,1fr)_minmax(130px,1.1fr)_minmax(220px,1.6fr)_104px] md:items-center"
              >
                <div className="min-w-0">
                  <span className="mb-1 block text-[11px] font-medium text-muted-foreground md:hidden">
                    {t("upstreamConnector.multipartPartKind")}
                  </span>
                  <Select
                    value={part.kind}
                    options={kindOptions}
                    disabled={disabled}
                    matchTriggerWidth
                    aria-label={t("upstreamConnector.multipartPartKind")}
                    className="h-8 w-full text-xs"
                    onChange={(e) => {
                      const nextKind: MultipartPartKind =
                        e.target.value === "file_base64"
                          ? "file_base64"
                          : "text";
                      if (nextKind === "text" && fileOptOpen) {
                        setOpenFileOptKey(null);
                      }
                      updatePartAt(idx, (cur) =>
                        nextKind === "text"
                          ? {
                              uid: cur.uid,
                              name: cur.name,
                              source_field: cur.source_field,
                              kind: "text",
                              required: cur.required,
                            }
                          : {
                              ...cur,
                              kind: "file_base64",
                            },
                      );
                    }}
                  />
                </div>

                <div className="min-w-0">
                  <span className="mb-1 block text-[11px] font-medium text-muted-foreground md:hidden">
                    {t("upstreamConnector.multipartPartName")}
                  </span>
                  <Input
                    value={part.name}
                    disabled={disabled}
                    placeholder="image"
                    aria-label={t("upstreamConnector.multipartPartName")}
                    spellCheck={false}
                    autoComplete="off"
                    className={cn(
                      "h-8 font-mono-tech text-xs",
                      nameInvalid && "border-danger-fg focus:border-danger-fg",
                    )}
                    onChange={(e) => {
                      const val = e.target.value;
                      updatePartAt(idx, (cur) => ({ ...cur, name: val }));
                    }}
                  />
                </div>

                <div className="min-w-0">
                  <span className="mb-1 block text-[11px] font-medium text-muted-foreground md:hidden">
                    {t("upstreamConnector.multipartSourceField")}
                  </span>
                  <Input
                    value={part.source_field}
                    disabled={disabled}
                    placeholder="customBody.photo"
                    aria-label={t("upstreamConnector.multipartSourceField")}
                    spellCheck={false}
                    autoComplete="off"
                    className={cn(
                      "h-8 font-mono-tech text-xs",
                      sourceInvalid &&
                        "border-danger-fg focus:border-danger-fg",
                    )}
                    onChange={(e) => {
                      const val = e.target.value;
                      updatePartAt(idx, (cur) => ({
                        ...cur,
                        source_field: val,
                      }));
                    }}
                  />
                </div>

                <div className="min-w-0">
                  <span className="mb-1 block text-[11px] font-medium text-muted-foreground md:hidden">
                    {t("upstreamConnector.multipartDebugValue")}
                  </span>
                  {part.kind === "text" ? (
                    <Input
                      value={textSample}
                      disabled={disabled || sourceInvalid}
                      placeholder="sample"
                      aria-label={t("upstreamConnector.multipartDebugValue")}
                      spellCheck={false}
                      autoComplete="off"
                      className="h-8 font-mono-tech text-xs"
                      onChange={(e) => {
                        const val = e.target.value;
                        if (!validateObjectFieldPath(part.source_field)) return;
                        onUpdateEndpoint((ep) => ({
                          ...ep,
                          body: setByObjectFieldPath(
                            ep.body,
                            part.source_field,
                            val,
                          ),
                        }));
                      }}
                    />
                  ) : (
                    <div
                      className={cn(
                        "flex h-8 w-full min-w-0 items-center justify-between gap-2 rounded-md border border-control-border bg-control-bg pl-2.5 pr-1 transition-colors",
                        disabled && "opacity-50",
                      )}
                    >
                      <div className="min-w-0 flex-1 truncate">
                        {hasFile ? (
                          <span className="font-mono-tech text-xs text-primary">
                            {displayFilename} · {fileApproxSize}
                          </span>
                        ) : (
                          <span className="text-xs text-muted-foreground">
                            {t("upstreamConnector.multipartNoFile")}
                          </span>
                        )}
                      </div>
                      <input
                        ref={(el) => {
                          fileInputRefs.current[rowKey] = el;
                        }}
                        type="file"
                        className="hidden"
                        disabled={disabled}
                        onChange={(e) => {
                          const f = e.target.files?.[0] || null;
                          e.target.value = "";
                          void handleFilePicked(idx, part, f);
                        }}
                      />
                      <div className="flex shrink-0 items-center gap-0.5">
                        {hasFile && (
                          <button
                            type="button"
                            disabled={disabled}
                            title={t("upstreamConnector.multipartClearFile")}
                            aria-label={t(
                              "upstreamConnector.multipartClearFile",
                            )}
                            onClick={() => handleClearFile(part)}
                            className="inline-flex h-6 w-6 items-center justify-center rounded-md text-muted-foreground transition-colors hover:bg-hover-bg hover:text-foreground disabled:pointer-events-none disabled:opacity-40 cursor-pointer"
                          >
                            <X className="h-3.5 w-3.5" />
                          </button>
                        )}
                        <button
                          type="button"
                          disabled={disabled || sourceInvalid}
                          onClick={() =>
                            fileInputRefs.current[rowKey]?.click()
                          }
                          className="inline-flex h-6 items-center gap-1 rounded-md bg-muted px-2 text-xs font-medium text-foreground transition-colors hover:bg-hover-bg disabled:pointer-events-none disabled:opacity-45 cursor-pointer"
                        >
                          <Upload className="h-3 w-3 shrink-0" />
                          <span>
                            {t("upstreamConnector.multipartUploadFile")}
                          </span>
                        </button>
                      </div>
                    </div>
                  )}
                </div>

                <div className="flex items-center justify-end gap-1">
                  {part.kind === "file_base64" ? (
                    <Popover
                      open={fileOptOpen}
                      onOpenChange={(next) =>
                        setOpenFileOptKey(next ? rowKey : null)
                      }
                      align="right"
                      contentClassName="w-72 p-2.5"
                      trigger={
                        <Tooltip
                          content={
                            fileOptSummary ||
                            t("upstreamConnector.multipartFileOptions")
                          }
                          side="top"
                        >
                          <button
                            type="button"
                            aria-label={t(
                              "upstreamConnector.multipartFileOptions",
                            )}
                            aria-expanded={fileOptOpen}
                            onClick={() =>
                              setOpenFileOptKey(fileOptOpen ? null : rowKey)
                            }
                            className={cn(
                              "relative inline-flex h-7 w-7 shrink-0 items-center justify-center rounded-md transition-colors cursor-pointer",
                              filenameFieldInvalid
                                ? "bg-danger-fg/12 text-danger-fg"
                                : fileOptOpen || fileOptConfigured
                                  ? "bg-primary-soft text-primary hover:bg-primary-soft-hover"
                                  : "text-muted-foreground hover:bg-hover-bg hover:text-foreground",
                            )}
                          >
                            <SlidersHorizontal className="h-3.5 w-3.5" />
                          </button>
                        </Tooltip>
                      }
                    >
                      <div className="space-y-2">
                        <label
                          className={cn(
                            "flex h-8 items-center gap-2 rounded-md border bg-control-bg px-2.5 transition-colors focus-within:bg-card focus-within:border-xblue focus-within:ring-2 focus-within:ring-xblue/20",
                            filenameFieldInvalid
                              ? "border-danger-fg"
                              : "border-control-border hover:border-border-hover",
                            disabled && "opacity-50",
                          )}
                        >
                          <span className="w-16 shrink-0 whitespace-nowrap text-[11px] font-medium text-muted-foreground">
                            {t("upstreamConnector.multipartFilenameField")}
                          </span>
                          <input
                            type="text"
                            value={part.filename_field || ""}
                            disabled={disabled}
                            placeholder="filename"
                            aria-label={t(
                              "upstreamConnector.multipartFilenameField",
                            )}
                            spellCheck={false}
                            autoComplete="off"
                            className="min-w-0 flex-1 bg-transparent font-mono-tech text-xs text-foreground placeholder:text-muted-foreground/65 outline-none"
                            onChange={(e) => {
                              const val = e.target.value;
                              updatePartAt(idx, (cur) => ({
                                ...cur,
                                filename_field: val,
                              }));
                            }}
                          />
                        </label>
                        <label
                          className={cn(
                            "flex h-8 items-center gap-2 rounded-md border border-control-border bg-control-bg px-2.5 transition-colors hover:border-border-hover focus-within:bg-card focus-within:border-xblue focus-within:ring-2 focus-within:ring-xblue/20",
                            disabled && "opacity-50",
                          )}
                        >
                          <span className="w-16 shrink-0 whitespace-nowrap text-[11px] font-medium text-muted-foreground">
                            {t("upstreamConnector.multipartDefaultFilename")}
                          </span>
                          <input
                            type="text"
                            value={part.default_filename || ""}
                            disabled={disabled}
                            placeholder="portrait.jpg"
                            aria-label={t(
                              "upstreamConnector.multipartDefaultFilename",
                            )}
                            spellCheck={false}
                            autoComplete="off"
                            className="min-w-0 flex-1 bg-transparent font-mono-tech text-xs text-foreground placeholder:text-muted-foreground/65 outline-none"
                            onChange={(e) => {
                              const val = e.target.value;
                              updatePartAt(idx, (cur) => ({
                                ...cur,
                                default_filename: val,
                              }));
                            }}
                          />
                        </label>
                        <label
                          className={cn(
                            "flex h-8 items-center gap-2 rounded-md border border-control-border bg-control-bg px-2.5 transition-colors hover:border-border-hover focus-within:bg-card focus-within:border-xblue focus-within:ring-2 focus-within:ring-xblue/20",
                            disabled && "opacity-50",
                          )}
                        >
                          <span className="w-16 shrink-0 whitespace-nowrap text-[11px] font-medium text-muted-foreground">
                            {t("upstreamConnector.multipartPartMime")}
                          </span>
                          <input
                            type="text"
                            value={part.content_type || ""}
                            disabled={disabled}
                            placeholder="image/jpeg"
                            aria-label={t("upstreamConnector.multipartPartMime")}
                            spellCheck={false}
                            autoComplete="off"
                            className="min-w-0 flex-1 bg-transparent font-mono-tech text-xs text-foreground placeholder:text-muted-foreground/65 outline-none"
                            onChange={(e) => {
                              const val = e.target.value;
                              updatePartAt(idx, (cur) => ({
                                ...cur,
                                content_type: val,
                              }));
                            }}
                          />
                        </label>
                      </div>
                    </Popover>
                  ) : (
                    <span className="h-7 w-7 shrink-0" aria-hidden="true" />
                  )}

                  <button
                    type="button"
                    disabled={disabled}
                    aria-pressed={isRequired}
                    aria-label={t("upstreamConnector.multipartRequired")}
                    title={
                      isRequired
                        ? t("upstreamConnector.multipartRequired")
                        : t("upstreamConnector.multipartOptional")
                    }
                    onClick={() =>
                      updatePartAt(idx, (cur) => ({
                        ...cur,
                        required: cur.required === false,
                      }))
                    }
                    className={cn(
                      "inline-flex h-7 w-10 shrink-0 items-center justify-center rounded-md text-[11px] font-medium transition-colors disabled:pointer-events-none disabled:opacity-45 cursor-pointer",
                      isRequired
                        ? "bg-primary-soft/80 text-primary hover:bg-primary-soft-hover"
                        : "bg-muted/55 text-muted-foreground hover:bg-hover-bg hover:text-foreground",
                    )}
                  >
                    {isRequired
                      ? t("upstreamConnector.multipartRequired")
                      : t("upstreamConnector.multipartOptional")}
                  </button>

                  <IconButton
                    size="sm"
                    disabled={disabled}
                    aria-label={t("common.delete")}
                    onClick={() => handleRemovePart(idx)}
                    className="h-7 w-7 shrink-0 text-muted-foreground hover:bg-danger-fg/10 hover:text-danger-fg"
                  >
                    <Trash2 className="h-3.5 w-3.5" />
                  </IconButton>
                </div>
              </div>
            );
          })}
        </div>
      )}
    </div>
  );
}
