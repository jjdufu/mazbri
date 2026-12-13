import { useState } from "react";
import { ArrowRight, Check, Copy, Plus, Trash2 } from "lucide-react";
import type { CaptureSpec } from "@/api/upstream-connectors";
import { IconButton, Input, cn } from "@/components/ui";
import { JsonPathHelper } from "@/domains/upstream-supply/components/JsonPathHelper";
import { useT } from "@/locales";
import { normalizeCaptureRow } from "../engine/workbenchHelpers";

export interface WorkbenchCapturesEditorProps {
  captures: CaptureSpec[];
  capturedVars: Record<string, string>;
  seedJson?: string;
  disabled?: boolean;
  onChange: (next: CaptureSpec[]) => void;
}

export function WorkbenchCapturesEditor({
  captures,
  capturedVars,
  seedJson = "",
  disabled = false,
  onChange,
}: WorkbenchCapturesEditorProps) {
  const { t } = useT();
  const [copiedIdx, setCopiedIdx] = useState<number | null>(null);

  const addRow = () => {
    onChange([...captures, normalizeCaptureRow({ name: "", path: "" })]);
  };

  const patchRow = (idx: number, patch: Partial<CaptureSpec>) => {
    const next = captures.map((r, i) =>
      i === idx
        ? normalizeCaptureRow({ ...r, ...patch })
        : normalizeCaptureRow(r),
    );
    const last = next[next.length - 1];
    if (last && (last.name.trim() || last.path.trim())) {
      next.push(normalizeCaptureRow({ name: "", path: "" }));
    }
    onChange(next);
  };

  const removeRow = (idx: number) => {
    onChange(captures.filter((_, i) => i !== idx));
  };

  const clearRows = () => {
    onChange([]);
  };

  const copyRef = (idx: number, name: string) => {
    const expr = `{{captures.${name}}}`;
    void navigator.clipboard?.writeText(expr);
    setCopiedIdx(idx);
    window.setTimeout(() => {
      setCopiedIdx((cur) => (cur === idx ? null : cur));
    }, 1500);
  };

  return (
    <div className="flex flex-col gap-2">
      <div className="flex min-h-8 items-center justify-between gap-2 pb-0.5">
        <span className="text-xs font-medium text-muted-foreground">
          {t("upstreamConnector.captureSectionTitle")}
        </span>
        <div className="flex items-center gap-0.5">
          <IconButton
            size="sm"
            disabled={disabled}
            title={t("upstreamConnector.addCapture")}
            aria-label={t("upstreamConnector.addCapture")}
            onClick={addRow}
          >
            <Plus className="h-3.5 w-3.5" />
          </IconButton>
          <IconButton
            size="sm"
            disabled={!captures.length || disabled}
            title={t("upstreamConnector.clearKv")}
            aria-label={t("upstreamConnector.clearKv")}
            onClick={clearRows}
            className="hover:text-danger-fg"
          >
            <Trash2 className="h-3.5 w-3.5" />
          </IconButton>
        </div>
      </div>

      {captures.length === 0 ? (
        <div className="py-6 text-center text-xs text-muted-foreground">
          {t("upstreamConnector.captureEmpty")}
        </div>
      ) : (
        <div className="w-full space-y-2">
          {captures.map((row, idx) => {
            const trimmedName = row.name.trim();
            const liveVal = trimmedName ? capturedVars?.[trimmedName] : undefined;
            const isCopied = copiedIdx === idx;
            return (
              <div
                key={row.uid || idx}
                className="grid grid-cols-[minmax(0,1.25fr)_20px_minmax(0,1fr)_auto_28px] items-center gap-2"
              >
                <div
                  className={cn(
                    "flex h-8 w-full min-w-0 items-center rounded-md border border-control-border bg-control-bg transition-colors hover:border-border-hover focus-within:bg-card focus-within:border-xblue focus-within:ring-2 focus-within:ring-xblue/20",
                    disabled && "opacity-50",
                  )}
                >
                  <input
                    type="text"
                    value={row.path}
                    disabled={disabled}
                    placeholder={t("upstreamConnector.capturePathPh")}
                    aria-label="JSONPath"
                    spellCheck={false}
                    onChange={(e) => patchRow(idx, { path: e.target.value })}
                    className="min-w-0 flex-1 bg-transparent px-2.5 py-1 font-mono-tech text-xs text-foreground placeholder:text-muted-foreground/70 focus:placeholder:text-transparent outline-none"
                  />
                  <div className="flex shrink-0 items-center pr-1">
                    <JsonPathHelper
                      embedded
                      disabled={disabled}
                      seedJson={seedJson}
                      onSelect={(path) => patchRow(idx, { path })}
                    />
                  </div>
                </div>

                <div className="flex items-center justify-center text-muted-foreground/60">
                  <ArrowRight className="h-3.5 w-3.5" />
                </div>

                <div className="flex min-w-0 items-center gap-1.5">
                  <Input
                    value={row.name}
                    disabled={disabled}
                    placeholder={t("upstreamConnector.captureNamePh")}
                    aria-label={t("upstreamConnector.fields.envName")}
                    spellCheck={false}
                    onChange={(e) => patchRow(idx, { name: e.target.value })}
                    className="h-8 min-w-0 flex-1 font-mono-tech text-xs"
                  />
                  {liveVal !== undefined && (
                    <span
                      title={liveVal}
                      className="max-w-[140px] shrink-0 truncate rounded-md bg-success-fg/12 px-1.5 py-0.5 font-mono-tech text-[11px] text-success-fg"
                    >
                      = {liveVal}
                    </span>
                  )}
                </div>

                <button
                  type="button"
                  disabled={!trimmedName}
                  onClick={() => trimmedName && copyRef(idx, trimmedName)}
                  title={
                    trimmedName ? `{{captures.${trimmedName}}}` : undefined
                  }
                  className="inline-flex h-8 shrink-0 items-center gap-1 rounded-md bg-muted/85 dark:bg-white/[0.075] px-2.5 text-xs text-muted-foreground transition-colors hover:bg-active-bg dark:hover:bg-white/[0.13] hover:text-foreground disabled:cursor-not-allowed disabled:opacity-40 cursor-pointer"
                >
                  {isCopied ? (
                    <Check className="h-3 w-3 text-success-fg" />
                  ) : (
                    <Copy className="h-3 w-3" />
                  )}
                  <span>{t("upstreamConnector.copyCaptureRef")}</span>
                </button>

                <div className="flex items-center justify-center">
                  <button
                    type="button"
                    disabled={disabled}
                    title={t("common.actions.delete")}
                    aria-label={t("common.actions.delete")}
                    onClick={() => removeRow(idx)}
                    className="inline-flex h-6 w-6 items-center justify-center rounded-md text-danger-fg hover:bg-danger-fg/10 disabled:opacity-40 cursor-pointer"
                  >
                    <Trash2 className="h-3.5 w-3.5" />
                  </button>
                </div>
              </div>
            );
          })}
        </div>
      )}
    </div>
  );
}
