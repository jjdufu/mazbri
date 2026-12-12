import { useMemo } from "react";
import { ChevronUp, Loader2, ScanLine } from "lucide-react";
import { Badge, Tooltip, cn } from "@/components/ui";
import { useT } from "@/locales";
import { extractRetryInfo } from "@/utils/authInvalidation";
import { statusGroupClass, statusPhrase } from "../engine/hopp/statusPhrases";
import {
  byteSizeOf,
  extractRunResponse,
  formatBytes,
} from "../engine/workbenchHelpers";
import { selectActiveRuntime, useWorkbenchStore } from "../store";

function statusToneClass(
  status: number | null | undefined,
  isEngineErr: boolean,
): string {
  if (isEngineErr) return "text-danger-fg";
  const grp = statusGroupClass(status);
  if (grp === "is-2xx") return "text-success-fg";
  if (grp === "is-3xx") return "text-warning-fg";
  if (grp === "is-4xx" || grp === "is-5xx") return "text-danger-fg";
  if (grp === "is-1xx") return "text-xblue";
  return "text-muted-foreground";
}

export function WorkbenchRunStatusSummary({
  className,
}: {
  className?: string;
}) {
  const { t } = useT();
  const activeRuntime = useWorkbenchStore(selectActiveRuntime);
  const { running, lastRun } = activeRuntime;

  const summary = useMemo(() => {
    if (!lastRun) return null;
    const view = extractRunResponse(lastRun);
    const isEngineErr = Boolean(
      lastRun.error_code &&
        lastRun.error_code !== "ASSERTION_FAILED" &&
        view.status == null,
    );
    const phrase = view.status != null ? statusPhrase(view.status) : "";
    const statusText =
      view.status == null
        ? lastRun.ok
          ? "OK"
          : "ERR"
        : phrase
          ? `${view.status} ${phrase}`
          : String(view.status);
    const bodyText =
      (view.body || "").trim() ||
      (lastRun.error_message || "").trim() ||
      (lastRun.error_code || "").trim();
    const bytes = byteSizeOf(bodyText);
    const stages = Array.isArray(lastRun.stages) ? lastRun.stages : [];
    const retryInfo = extractRetryInfo(stages);
    return {
      status: view.status,
      isEngineErr,
      statusText,
      bytes,
      retryInfo,
      errorCode: lastRun.error_code,
      latencyMs: lastRun.latency_ms,
      ok: lastRun.ok,
    };
  }, [lastRun]);

  if (running) {
    return (
      <span
        data-testid="wb-status-run"
        className={cn(
          "inline-flex items-center gap-1.5 text-[11.5px] text-muted-foreground tabular-nums",
          className,
        )}
      >
        <Loader2 className="h-3 w-3 animate-spin text-primary shrink-0" />
        <span>{t("upstreamConnector.requesting")}</span>
      </span>
    );
  }

  if (!summary) return null;

  return (
    <span
      data-testid="wb-status-run"
      className={cn(
        "inline-flex min-w-0 items-center gap-2 text-[11.5px] text-muted-foreground tabular-nums",
        className,
      )}
    >
      <span className="inline-flex items-center gap-1.5 shrink-0">
        <span
          className={cn(
            "h-1.5 w-1.5 rounded-full shrink-0",
            summary.ok ? "bg-success-fg" : "bg-danger-fg",
          )}
        />
        <span
          className={cn(
            "font-mono-tech font-semibold",
            statusToneClass(summary.status, summary.isEngineErr),
          )}
        >
          {summary.statusText}
        </span>
      </span>
      {summary.errorCode && (
        <Badge
          variant="danger"
          className="h-4 max-w-[160px] truncate px-1.5 py-0 font-mono-tech text-[10px]"
        >
          {summary.errorCode}
        </Badge>
      )}
      <span className="hidden sm:inline font-mono-tech text-foreground/85 shrink-0">
        {summary.latencyMs == null ? "—" : `${summary.latencyMs} ms`}
      </span>
      <span className="hidden md:inline font-mono-tech text-muted-foreground shrink-0">
        {formatBytes(summary.bytes)}
      </span>
      {summary.retryInfo && (
        <Tooltip
          content={`${t("upstreamConnector.probeRetryReasons")}: ${summary.retryInfo.reasons.join(", ")}`}
          side="top"
        >
          <Badge
            variant="warning"
            className="h-4 px-1.5 py-0 font-mono-tech text-[10px] tabular-nums shrink-0"
          >
            {t("upstreamConnector.probeInternalRetries")}:{" "}
            {summary.retryInfo.count}
          </Badge>
        </Tooltip>
      )}
    </span>
  );
}

export function WorkbenchStatusBar() {
  const { t } = useT();
  const capturedVars = useWorkbenchStore((s) => s.capturedVars);
  const toggleResponseCollapsed = useWorkbenchStore(
    (s) => s.toggleResponseCollapsed,
  );
  const setReqTab = useWorkbenchStore((s) => s.setReqTab);

  const capturedCount = Object.keys(capturedVars).length;

  return (
    <div
      role="button"
      tabIndex={0}
      data-testid="wb-statusbar"
      aria-label={t("upstreamConnector.expandResponse")}
      onClick={toggleResponseCollapsed}
      onKeyDown={(e) => {
        if (e.key === "Enter" || e.key === " ") {
          e.preventDefault();
          toggleResponseCollapsed();
        }
      }}
      className="flex h-8 shrink-0 items-center justify-between gap-2 border-t border-border-subtle/60 bg-transparent px-3 text-xs text-muted-foreground transition-colors hover:bg-hover-bg/50 cursor-pointer select-none"
    >
      <div className="flex min-w-0 items-center gap-2.5">
        <WorkbenchRunStatusSummary />
        {capturedCount > 0 && (
          <button
            type="button"
            onClick={(e) => {
              e.stopPropagation();
              setReqTab("captures");
            }}
            data-testid="wb-status-captures"
            className="inline-flex h-5 items-center gap-1 rounded-md px-1.5 text-[11px] text-success-fg hover:bg-hover-bg tabular-nums transition-colors cursor-pointer"
          >
            <ScanLine className="h-3 w-3" />
            <span>captures · {capturedCount}</span>
          </button>
        )}
      </div>

      <span className="inline-flex items-center gap-1 text-[11px] text-muted-foreground shrink-0">
        <ChevronUp className="h-3.5 w-3.5" />
      </span>
    </div>
  );
}
