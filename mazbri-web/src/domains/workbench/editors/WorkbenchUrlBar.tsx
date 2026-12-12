import React, { useEffect, useRef, useState } from "react";
import { ChevronDown, Send, X } from "lucide-react";
import { Button, CopyIconButton, Popover, Tooltip, cn } from "@/components/ui";
import { useT } from "@/locales";
import {
  HTTP_METHODS,
  HTTP_METHOD_PRESETS,
  displayMethodBadge,
  methodColorVar,
  sanitizeHttpMethod,
  tryParseCurlPaste,
  type ParsedImport,
} from "../engine/workbenchHelpers";
import {
  WorkbenchEnvText,
  type WorkbenchEnvTextHandle,
} from "./WorkbenchEnvText";

export interface WorkbenchUrlBarProps {
  method: string;
  urlDraft: string;
  urlMissing: boolean;
  running: boolean;
  canWrite: boolean;
  env: Record<string, string>;
  unresolved: string[];
  staticCaptureWarnings: string[];
  urlInputRef?: React.RefObject<WorkbenchEnvTextHandle | null>;
  /** Rendered left of the URL box (request-mode chip). */
  leading?: React.ReactNode;
  onMethodChange: (method: string) => void;
  onUrlFocus: () => void;
  onUrlInput: (raw: string) => void;
  onUrlBlur: () => void;
  onCurlPaste: (parsed: ParsedImport) => void;
  onSend: () => void;
  onCancel: () => void;
  onCopyCurl: () => void | Promise<void>;
}

export function WorkbenchUrlBar({
  method,
  urlDraft,
  urlMissing,
  running,
  canWrite,
  env,
  unresolved,
  staticCaptureWarnings,
  urlInputRef,
  leading,
  onMethodChange,
  onUrlFocus,
  onUrlInput,
  onUrlBlur,
  onCurlPaste,
  onSend,
  onCancel,
  onCopyCurl,
}: WorkbenchUrlBarProps) {
  const { t } = useT();
  const [methodOpen, setMethodOpen] = useState(false);
  const customInputRef = useRef<HTMLInputElement | null>(null);
  const methodBoxRef = useRef<HTMLDivElement | null>(null);

  const upperMethod = (method || "GET").toUpperCase();
  const isCustomMethod =
    upperMethod === "CUSTOM" ||
    !(HTTP_METHOD_PRESETS as readonly string[]).includes(upperMethod);

  const [customDraft, setCustomDraft] = useState(() =>
    isCustomMethod && upperMethod !== "CUSTOM" ? upperMethod.slice(0, 16) : "",
  );

  useEffect(() => {
    if (isCustomMethod && upperMethod !== "CUSTOM") {
      setCustomDraft(upperMethod.slice(0, 16));
    }
  }, [isCustomMethod, upperMethod]);

  const shownMethod = displayMethodBadge(method);

  const handlePickMethod = (next: string) => {
    setMethodOpen(false);
    if (next === "CUSTOM") {
      onMethodChange("CUSTOM");
      setCustomDraft("");
      requestAnimationFrame(() => customInputRef.current?.focus());
      return;
    }
    onMethodChange(next);
  };

  const handleCustomTyped = (e: React.ChangeEvent<HTMLInputElement>) => {
    const raw = e.target.value.toUpperCase().slice(0, 16);
    setCustomDraft(raw);
    if (!raw) return;
    const valid = sanitizeHttpMethod(raw);
    if (valid) onMethodChange(valid);
  };

  const handlePaste = (ev: React.ClipboardEvent<HTMLInputElement>) => {
    const text = ev.clipboardData?.getData("text") ?? "";
    const parsed = tryParseCurlPaste(text);
    if (!parsed) return;
    ev.preventDefault();
    onCurlPaste(parsed);
  };

  return (
    <div className="flex flex-col gap-1.5 bg-transparent px-[var(--wb-pane-pad)] py-2.5 shrink-0">
      <div className="flex items-center gap-2">
        {leading}
        <div
          className={cn(
            "flex h-8 min-w-0 flex-1 items-center rounded-md border bg-control-bg transition-colors focus-within:bg-card focus-within:border-xblue focus-within:ring-2 focus-within:ring-xblue/25",
            urlMissing
              ? "border-danger-fg ring-2 ring-danger-fg/20"
              : "border-control-border hover:border-border-hover",
            !canWrite && "opacity-75",
          )}
        >
          <div
            ref={methodBoxRef}
            className="flex h-full w-24 shrink-0 items-center border-r border-border-subtle/60 pl-2.5 pr-1"
          >
            {isCustomMethod && (
              <input
                ref={customInputRef}
                type="text"
                value={customDraft}
                maxLength={16}
                disabled={!canWrite}
                spellCheck={false}
                autoComplete="off"
                aria-label={t("supplier.config.method")}
                style={{ color: methodColorVar(customDraft || "CUSTOM") }}
                onChange={handleCustomTyped}
                className="h-full min-w-0 flex-1 bg-transparent pr-1 text-xs font-semibold outline-none"
              />
            )}
            <Popover
              open={methodOpen}
              onOpenChange={(next) => {
                setMethodOpen(next);
                if (next) urlInputRef?.current?.blur();
              }}
              align="left"
              matchTriggerWidth
              anchorRef={methodBoxRef}
              className={cn(isCustomMethod ? "shrink-0" : "w-full")}
              contentClassName="p-1"
              trigger={
                <button
                  type="button"
                  disabled={!canWrite}
                  aria-expanded={methodOpen}
                  aria-haspopup="listbox"
                  aria-label={t("supplier.config.method")}
                  onClick={() => setMethodOpen((v) => !v)}
                  className="inline-flex h-7 w-full items-center justify-between gap-1 rounded-md px-1 text-xs font-semibold outline-none hover:bg-hover-bg disabled:pointer-events-none cursor-pointer"
                >
                  {!isCustomMethod && (
                    <span
                      className="truncate"
                      style={{ color: methodColorVar(method) }}
                    >
                      {shownMethod}
                    </span>
                  )}
                  <ChevronDown className="h-3 w-3 shrink-0 text-muted-foreground" />
                </button>
              }
            >
              <div className="flex flex-col gap-0.5" role="listbox">
                {HTTP_METHODS.map((m) => {
                  const selected = m === shownMethod;
                  return (
                    <button
                      key={m}
                      type="button"
                      role="option"
                      aria-selected={selected}
                      style={{ color: methodColorVar(m) }}
                      onClick={() => handlePickMethod(m)}
                      className={cn(
                        "flex w-full items-center rounded-md px-2 py-1.5 text-left text-xs font-semibold whitespace-nowrap transition-colors cursor-pointer",
                        selected ? "bg-primary-soft" : "hover:bg-hover-bg",
                      )}
                    >
                      {m}
                    </button>
                  );
                })}
              </div>
            </Popover>
          </div>

          <div className="min-w-0 flex-1 h-full">
            <WorkbenchEnvText
              ref={urlInputRef}
              compact
              value={urlDraft}
              env={env}
              maskPreview={!canWrite}
              disabled={!canWrite}
              placeholder="https://api.example.com/v1/orders"
              ariaLabel={t("upstreamConnector.fields.upstreamUrl")}
              onChange={onUrlInput}
              onFocus={onUrlFocus}
              onBlur={onUrlBlur}
              onPaste={handlePaste}
              onKeyDown={(ev) => {
                if (ev.key === "Enter") {
                  ev.preventDefault();
                  if (running) onCancel();
                  else onSend();
                }
              }}
            />
          </div>

          <CopyIconButton
            onCopy={onCopyCurl}
            tooltip={t("upstreamConnector.copyCurl")}
            side="bottom"
            className="mr-1"
          />
        </div>

        {canWrite && (
          <Tooltip
            content={t("upstreamConnector.sendProbeTooltip")}
            side="bottom"
          >
            <Button
              type="button"
              variant="primary"
              size="md"
              aria-label={
                running
                  ? t("upstreamConnector.sendCancel")
                  : t("upstreamConnector.runBusiness")
              }
              onClick={running ? onCancel : onSend}
              className="h-8 px-3.5"
            >
              {running ? (
                <X className="h-3.5 w-3.5 shrink-0" />
              ) : (
                <Send className="h-3.5 w-3.5 shrink-0" />
              )}
              <span>
                {running
                  ? t("upstreamConnector.sendCancel")
                  : t("upstreamConnector.send")}
              </span>
            </Button>
          </Tooltip>
        )}
      </div>

      {unresolved.length > 0 && (
        <div className="rounded-md border border-warning-border bg-warning-bg px-2.5 py-1 text-xs text-warning-fg">
          {t("upstreamConnector.unresolvedVars", {
            vars: unresolved.join(", "),
          })}
        </div>
      )}

      {staticCaptureWarnings.length > 0 && (
        <div className="rounded-md border border-warning-border bg-warning-bg px-2.5 py-1 text-xs text-warning-fg">
          {t("upstreamConnector.staticCaptureWarn", {
            vars: staticCaptureWarnings.join(", "),
          })}
        </div>
      )}
    </div>
  );
}
