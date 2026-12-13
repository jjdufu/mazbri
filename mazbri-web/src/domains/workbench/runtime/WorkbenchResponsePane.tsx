import { useMemo, useState } from "react";
import {
  Check,
  ChevronDown,
  ChevronsDownUp,
  ChevronsUpDown,
  Code2,
  Download,
  Columns2,
  Rows2,
  Loader2,
  Search,
  Sparkles,
  X,
} from "lucide-react";
import type { StageResult } from "@/api/upstream-connectors";
import { useT } from "@/locales";
import {
  Badge,
  Button,
  CopyIconButton,
  CopyableText,
  cn,
  EmptyState,
  IconButton,
  Tooltip,
} from "@/components/ui";
import { CodeEditor, type CodeLanguage } from "@/components/ui/CodeEditor";
import {
  detectResponseBodyKind,
  extractRunResponse,
  jsonTreeFits,
  prettyJson,
  tryParseJsonValue,
} from "../engine/workbenchHelpers";
import {
  selectActiveEp,
  selectActiveRuntime,
  useWorkbenchStore,
  type ResponseSubTabId,
} from "../store";
import { WorkbenchJsonTree } from "./WorkbenchJsonTree";
import { WorkbenchPipeline } from "./WorkbenchPipeline";
import { WorkbenchRunStatusSummary } from "../layout/WorkbenchStatusBar";

export interface WorkbenchResponsePaneProps {
  className?: string;
}

function formatDiffVal(v: unknown): string {
  if (v === undefined) return "—";
  if (v === null) return "null";
  if (typeof v === "string") return v;
  try {
    return JSON.stringify(v);
  } catch {
    return String(v);
  }
}

export function WorkbenchResponsePane({ className }: WorkbenchResponsePaneProps) {
  const { t } = useT();
  const state = useWorkbenchStore();
  const activeEp = useMemo(() => selectActiveEp(state), [state]);
  const runtime = useMemo(() => selectActiveRuntime(state), [state]);
  const urlMissing = state.urlMissing;
  const setResTab = state.setResTab;
  const responseSplitDir = state.responseSplitDir;
  const toggleSplitDirection = state.toggleSplitDirection;
  const abortActiveRun = state.abortActiveRun;
  const toggleResponseCollapsed = state.toggleResponseCollapsed;

  const run = runtime.lastRun;
  const loading = runtime.running;
  const activeTab = runtime.resTab;

  const [headerQuery, setHeaderQuery] = useState("");
  const [jsonFilter, setJsonFilter] = useState("");
  const [jsonExpandSignal, setJsonExpandSignal] = useState({
    version: 0,
    open: true,
  });

  const view = useMemo(() => extractRunResponse(run), [run]);
  const stages = useMemo<StageResult[]>(
    () => (Array.isArray(run?.stages) ? run.stages : []),
    [run],
  );
  const asserts = useMemo(
    () => (Array.isArray(run?.assertions) ? run.assertions : []),
    [run],
  );
  const passedAssertCount = useMemo(
    () => asserts.filter((a) => a.ok).length,
    [asserts],
  );
  const runCapturedEntries = useMemo(
    () => Object.entries(run?.response_preview?.captured || {}),
    [run],
  );

  const requestId = run?.response_preview?.request_id?.trim() || "";
  const upstreamRequestId =
    run?.response_preview?.upstream_request_id?.trim() || "";
  const traceId = run?.response_preview?.trace_id?.trim() || "";
  const hasTraceBar = Boolean(requestId || upstreamRequestId || traceId);

  const engineErrorText = useMemo(() => {
    if (!run) return "";
    if (run.error_code === "ASSERTION_FAILED" && view.status != null) {
      return "";
    }
    const msg = (run.error_message || "").trim();
    const code = (run.error_code || "").trim();
    if (msg && code && !msg.includes(code)) return `${code}: ${msg}`;
    return msg || code;
  }, [run, view.status]);

  const rawBody = useMemo(() => {
    const body = view.body || "";
    if (body.trim()) return body;
    return engineErrorText;
  }, [view.body, engineErrorText]);

  const responseContentType = useMemo(() => {
    const hdrs = view.headers || {};
    for (const [k, v] of Object.entries(hdrs)) {
      if (k.toLowerCase() === "content-type") return v;
    }
    return "";
  }, [view.headers]);

  const bodyKind = useMemo(
    () =>
      detectResponseBodyKind(
        rawBody,
        activeEp?.adapter,
        responseContentType,
      ),
    [rawBody, activeEp?.adapter, responseContentType],
  );

  const parsedJson = useMemo(() => tryParseJsonValue(rawBody), [rawBody]);
  const jsonTooLarge = useMemo(
    () =>
      bodyKind === "json" &&
      parsedJson.ok &&
      !jsonTreeFits(parsedJson.value),
    [bodyKind, parsedJson],
  );

  const displayBody = useMemo(
    () => (bodyKind === "json" ? prettyJson(rawBody) : rawBody),
    [bodyKind, rawBody],
  );

  const editorLang: CodeLanguage =
    bodyKind === "xml" ? "xml" : bodyKind === "json" ? "json" : "text";
  const downloadName =
    bodyKind === "xml"
      ? "response.xml"
      : bodyKind === "json"
        ? "response.json"
        : "response.txt";

  const headerEntries = useMemo(
    () => Object.entries(view.headers || {}),
    [view.headers],
  );
  const filteredHeaderEntries = useMemo(() => {
    const q = headerQuery.trim().toLowerCase();
    if (!q) return headerEntries;
    return headerEntries.filter(
      ([k, v]) => k.toLowerCase().includes(q) || v.toLowerCase().includes(q),
    );
  }, [headerEntries, headerQuery]);

  const showJsonTree =
    activeTab === "json" && bodyKind === "json" && parsedJson.ok && !jsonTooLarge;
  const showHeaderSearch = activeTab === "headers" && headerEntries.length > 0;

  const subTabs = useMemo(() => {
    const assertTotal = asserts.length + runCapturedEntries.length;
    const assertFailed = asserts.some((a) => !a.ok);
    return [
      {
        id: "json" as ResponseSubTabId,
        label: t("upstreamConnector.resJsonTreeTab"),
        badge: "",
        tone: "neutral" as const,
      },
      {
        id: "raw" as ResponseSubTabId,
        label: t("upstreamConnector.resRawTab"),
        badge: "",
        tone: "neutral" as const,
      },
      {
        id: "headers" as ResponseSubTabId,
        label: t("upstreamConnector.resHeadersTab"),
        badge: headerEntries.length ? String(headerEntries.length) : "",
        tone: "neutral" as const,
      },
      {
        id: "assertions" as ResponseSubTabId,
        label: t("upstreamConnector.resAssertCaptureTab"),
        badge: assertTotal
          ? asserts.length
            ? `${passedAssertCount}/${asserts.length}`
            : String(runCapturedEntries.length)
          : "",
        tone: assertFailed
          ? ("danger" as const)
          : asserts.length
            ? ("success" as const)
            : ("neutral" as const),
      },
      {
        id: "pipeline" as ResponseSubTabId,
        label: t("upstreamConnector.resPipelineTab"),
        badge: stages.length ? String(stages.length) : "",
        tone: "neutral" as const,
      },
    ];
  }, [
    asserts,
    headerEntries.length,
    passedAssertCount,
    runCapturedEntries.length,
    stages.length,
    t,
  ]);

  const handleDownload = () => {
    if (!displayBody) return;
    const blob = new Blob([displayBody], { type: "application/octet-stream" });
    const url = URL.createObjectURL(blob);
    const a = document.createElement("a");
    a.href = url;
    a.download = downloadName;
    a.click();
    URL.revokeObjectURL(url);
  };

  const inbound = activeEp
    ? { method: activeEp.method, path: activeEp.path, body: activeEp.body }
    : undefined;

  return (
    <div
      className={cn(
        "flex flex-col h-full min-h-0 bg-transparent text-foreground",
        className,
      )}
    >
      {loading ? (
        <div className="flex flex-1 flex-col items-center justify-center gap-3 p-6 text-center">
          <Loader2 className="h-5 w-5 animate-spin text-primary" />
          <p className="text-xs font-medium text-muted-foreground">
            {t("upstreamConnector.requesting")}
          </p>
          <Button
            type="button"
            variant="outline"
            size="sm"
            onClick={() => abortActiveRun()}
          >
            <X className="h-3.5 w-3.5" />
            {t("upstreamConnector.sendCancel")}
          </Button>
        </div>
      ) : !run ? (
        <div className="flex flex-1 flex-col items-center justify-center gap-2 p-6 text-center">
          <Code2 className="h-6 w-6 text-muted-foreground/70" />
          <p
            className={cn(
              "text-xs font-medium",
              urlMissing ? "text-danger-fg" : "text-foreground",
            )}
          >
            {urlMissing
              ? t("upstreamConnector.urlMissingSend")
              : t("upstreamConnector.responseIdle")}
          </p>


        </div>
      ) : (
        <>
          <div className="flex h-9 shrink-0 items-center justify-between gap-2 border-b border-border-subtle/60 bg-transparent px-[var(--wb-pane-pad)]">
            <div
              role="tablist"
              className="flex min-w-0 items-stretch gap-0.5 overflow-x-auto"
            >
              {subTabs.map((tab) => {
                const active = activeTab === tab.id;
                return (
                  <button
                    key={tab.id}
                    type="button"
                    role="tab"
                    aria-selected={active}
                    onClick={() => setResTab(tab.id)}
                    className={cn(
                      "relative inline-flex h-9 shrink-0 items-center gap-1.5 px-2.5 text-xs font-medium whitespace-nowrap transition-colors cursor-pointer",
                      active
                        ? "text-primary font-semibold"
                        : "text-muted-foreground hover:text-foreground hover:bg-hover-bg/60",
                    )}
                  >
                    <span>{tab.label}</span>
                    {tab.badge && (
                      <span
                        className={cn(
                          "rounded-full border px-1.5 py-0 text-[10px] font-mono-tech tabular-nums leading-4",
                          tab.tone === "success" &&
                            "border-success-fg/30 bg-success-fg/10 text-success-fg",
                          tab.tone === "danger" &&
                            "border-danger-fg/30 bg-danger-fg/10 text-danger-fg",
                          tab.tone === "neutral" &&
                            "border-border bg-card text-muted-foreground",
                        )}
                      >
                        {tab.badge}
                      </span>
                    )}
                    {active && (
                      <span className="absolute inset-x-1.5 bottom-0 h-0.5 rounded-full bg-primary" />
                    )}
                  </button>
                );
              })}
            </div>

            <div className="flex min-w-0 items-center gap-2 shrink-0">
              <WorkbenchRunStatusSummary className="hidden md:inline-flex" />

              {showJsonTree && (
                <div className="flex items-center gap-1">
                  <div className="flex h-6 w-full max-w-48 min-w-28 items-center gap-1 rounded-md border border-control-border bg-control-bg px-2 focus-within:border-xblue focus-within:ring-2 focus-within:ring-xblue/25">
                    <Search className="h-3 w-3 shrink-0 text-muted-foreground" />
                    <input
                      type="search"
                      value={jsonFilter}
                      onChange={(e) => setJsonFilter(e.target.value)}
                      placeholder={t("upstreamConnector.jsonFilterPlaceholder")}
                      aria-label={t("upstreamConnector.jsonFilterPlaceholder")}
                      spellCheck={false}
                      className="min-w-0 flex-1 bg-transparent text-xs text-foreground placeholder:text-muted-foreground/75 focus:outline-none"
                    />
                    {jsonFilter && (
                      <button
                        type="button"
                        onClick={() => setJsonFilter("")}
                        aria-label={t("upstreamConnector.clearKv")}
                        className="inline-flex h-4 w-4 shrink-0 items-center justify-center rounded-md text-muted-foreground hover:bg-hover-bg hover:text-foreground cursor-pointer"
                      >
                        <X className="h-3 w-3" />
                      </button>
                    )}
                  </div>
                  <IconButton
                    size="sm"
                    title={t("upstreamConnector.expandResponse")}
                    aria-label={t("upstreamConnector.expandResponse")}
                    onClick={() =>
                      setJsonExpandSignal((prev) => ({
                        version: prev.version + 1,
                        open: true,
                      }))
                    }
                    className="h-6 w-6"
                  >
                    <ChevronsUpDown className="h-3.5 w-3.5" />
                  </IconButton>
                  <IconButton
                    size="sm"
                    title={t("upstreamConnector.collapseResponse")}
                    aria-label={t("upstreamConnector.collapseResponse")}
                    onClick={() =>
                      setJsonExpandSignal((prev) => ({
                        version: prev.version + 1,
                        open: false,
                      }))
                    }
                    className="h-6 w-6"
                  >
                    <ChevronsDownUp className="h-3.5 w-3.5" />
                  </IconButton>
                </div>
              )}

              {showHeaderSearch && (
                <div className="flex h-6 w-full max-w-48 min-w-28 items-center gap-1 rounded-md border border-control-border bg-control-bg px-2 focus-within:border-xblue focus-within:ring-2 focus-within:ring-xblue/25">
                  <Search className="h-3 w-3 shrink-0 text-muted-foreground" />
                  <input
                    type="search"
                    value={headerQuery}
                    onChange={(e) => setHeaderQuery(e.target.value)}
                    placeholder={t("common.fields.search")}
                    aria-label={t("common.fields.search")}
                    className="min-w-0 flex-1 bg-transparent text-xs text-foreground placeholder:text-muted-foreground/75 focus:outline-none"
                  />
                  {headerQuery && (
                    <button
                      type="button"
                      onClick={() => setHeaderQuery("")}
                      aria-label={t("upstreamConnector.clearKv")}
                      className="inline-flex h-4 w-4 shrink-0 items-center justify-center rounded-md text-muted-foreground hover:bg-hover-bg hover:text-foreground cursor-pointer"
                    >
                      <X className="h-3 w-3" />
                    </button>
                  )}
                </div>
              )}

              <CopyIconButton
                value={displayBody}
                tooltip={t("common.actions.copy")}
                side="bottom"
              />
              <Tooltip content={t("upstreamConnector.downloadBody")} side="bottom">
                <IconButton
                  size="sm"
                  disabled={!displayBody}
                  aria-label={t("upstreamConnector.downloadBody")}
                  onClick={handleDownload}
                  className="h-6 w-6"
                >
                  <Download className="h-3.5 w-3.5" />
                </IconButton>
              </Tooltip>
              <Tooltip
                content={t("upstreamConnector.toggleSplitDir")}
                side="bottom"
              >
                <IconButton
                  size="sm"
                  aria-label={t("upstreamConnector.toggleSplitDir")}
                  onClick={toggleSplitDirection}
                  className="h-6 w-6"
                >
                  {responseSplitDir === "vertical" ? (
                    <Columns2 className="h-3.5 w-3.5" />
                  ) : (
                    <Rows2 className="h-3.5 w-3.5" />
                  )}
                </IconButton>
              </Tooltip>
              <Tooltip
                content={t("upstreamConnector.collapseResponse")}
                side="bottom"
              >
                <IconButton
                  size="sm"
                  aria-label={t("upstreamConnector.collapseResponse")}
                  data-testid="wb-status-toggle-response"
                  onClick={toggleResponseCollapsed}
                  className="h-6 w-6"
                >
                  <ChevronDown className="h-3.5 w-3.5" />
                </IconButton>
              </Tooltip>
            </div>
          </div>

          {hasTraceBar && (
            <div className="flex shrink-0 flex-wrap items-center gap-x-4 gap-y-1 border-b border-border-subtle/60 bg-muted/20 px-[var(--wb-pane-pad)] py-1 text-[11px]">
              {requestId && (
                <span className="inline-flex min-w-0 items-center gap-1.5">
                  <span className="shrink-0 text-muted-foreground">
                    {t("upstreamConnector.traceRequestId")}
                  </span>
                  <CopyableText
                    value={requestId}
                    truncate
                    maxWidthClass="max-w-[190px]"
                    className="text-[11px] text-foreground"
                  />
                </span>
              )}
              {upstreamRequestId && (
                <span className="inline-flex min-w-0 items-center gap-1.5">
                  <span className="shrink-0 text-muted-foreground">
                    {t("upstreamConnector.traceUpstreamId")}
                  </span>
                  <CopyableText
                    value={upstreamRequestId}
                    truncate
                    maxWidthClass="max-w-[190px]"
                    className="text-[11px] text-foreground"
                  />
                </span>
              )}
              {traceId && (
                <span className="inline-flex min-w-0 items-center gap-1.5">
                  <span className="shrink-0 text-muted-foreground">
                    {t("upstreamConnector.traceIdLabel")}
                  </span>
                  <CopyableText
                    value={traceId}
                    truncate
                    maxWidthClass="max-w-[190px]"
                    className="text-[11px] text-foreground"
                  />
                </span>
              )}
            </div>
          )}

          <div className="flex-1 min-h-0 flex flex-col overflow-hidden">
            {activeTab === "json" && (
              <div className="flex-1 min-h-0 flex flex-col gap-1.5 overflow-hidden">
                {runCapturedEntries.length > 0 && (
                  <div className="mx-[var(--wb-pane-pad)] mt-2 flex flex-wrap items-center gap-x-3 gap-y-1 rounded-md bg-success-fg/8 px-2.5 py-1.5 text-[11px] shrink-0">
                    <span className="inline-flex items-center gap-1 font-medium text-success-fg">
                      <Sparkles className="h-3 w-3" />
                      {t("upstreamConnector.capturesTab")}
                    </span>
                    {runCapturedEntries.map(([k, v]) => (
                      <span
                        key={k}
                        className="inline-flex min-w-0 items-center gap-1 font-mono-tech"
                      >
                        <CopyableText
                          value={`{{captures.${k}}}`}
                          className="text-[11px] text-success-fg"
                        />
                        <span className="text-muted-foreground">=</span>
                        <span className="max-w-[160px] truncate text-foreground">
                          {v}
                        </span>
                      </span>
                    ))}
                  </div>
                )}

                {jsonTooLarge && (
                  <p className="px-[var(--wb-pane-pad)] pt-2 text-[11px] text-muted-foreground shrink-0">
                    {t("upstreamConnector.jsonTooLarge")}
                  </p>
                )}

                {showJsonTree ? (
                  <WorkbenchJsonTree
                    value={parsedJson.value}
                    filterText={jsonFilter}
                    expandSignal={jsonExpandSignal}
                    hideToolbar
                    className="flex-1 min-h-0"
                  />
                ) : (
                  <div className="flex-1 min-h-0 overflow-hidden">
                    <CodeEditor
                      value={displayBody}
                      readOnly
                      variant="flush"
                      language={editorLang}
                    />
                  </div>
                )}
              </div>
            )}

            {activeTab === "raw" && (
              <div className="flex-1 min-h-0 overflow-hidden">
                <CodeEditor
                  value={displayBody}
                  readOnly
                  variant="flush"
                  language={editorLang}
                />
              </div>
            )}

            {activeTab === "headers" && (
              <div className="flex-1 min-h-0 flex flex-col p-[var(--wb-pane-pad)] overflow-hidden">
                <div className="flex-1 min-h-0 overflow-auto">
                  {filteredHeaderEntries.length === 0 ? (
                    <EmptyState title={t("common.feedback.noData")} />
                  ) : (
                    <div className="divide-y divide-border-subtle/60">
                      {filteredHeaderEntries.map(([k, v]) => (
                        <div
                          key={k}
                          className="grid grid-cols-[var(--wb-label-col)_minmax(0,1fr)] items-center gap-3 py-1.5 text-xs font-mono-tech hover:bg-hover-bg/50 transition-colors"
                        >
                          <span className="text-muted-foreground break-all">{k}</span>
                          <CopyableText
                            value={v}
                            truncate
                            className="w-full text-xs text-foreground"
                          />
                        </div>
                      ))}
                    </div>
                  )}
                </div>
              </div>
            )}

            {activeTab === "assertions" && (
              <div className="flex-1 min-h-0 overflow-auto p-[var(--wb-pane-pad)] space-y-4">
                <section className="space-y-2">
                  <header className="flex items-center justify-between text-xs font-semibold text-foreground">
                    <span>{t("upstreamConnector.assertions")}</span>
                    <span className="font-mono-tech text-muted-foreground tabular-nums">
                      {passedAssertCount}/{asserts.length}
                    </span>
                  </header>

                  {asserts.length === 0 ? (
                    <p className="text-xs text-muted-foreground">
                      {t("upstreamConnector.noAssertions")}
                    </p>
                  ) : (
                    <div className="space-y-2">
                      {asserts.map((a, i) => (
                        <div
                          key={`${a.name}-${i}`}
                          className={cn(
                            "rounded-lg border border-border border-l-3 mazbri-card p-2.5 space-y-1.5",
                            a.ok
                              ? "border-l-success-fg"
                              : "border-l-danger-fg",
                          )}
                        >
                          <div className="flex flex-wrap items-center gap-2 text-xs">
                            <Badge variant={a.ok ? "success" : "danger"}>
                              {a.ok ? (
                                <Check className="h-3 w-3" />
                              ) : (
                                <X className="h-3 w-3" />
                              )}
                            </Badge>
                            <span className="font-medium text-foreground">
                              {a.name}
                            </span>
                            {a.message && (
                              <span className="text-muted-foreground">
                                {a.message}
                              </span>
                            )}
                          </div>
                          {(a.expected !== undefined || a.actual !== undefined) && (
                            <div className="grid grid-cols-1 sm:grid-cols-2 gap-2 pt-1">
                              <div className="rounded-md bg-muted/50 px-2 py-1 text-[11px]">
                                <span className="text-muted-foreground mr-1.5">
                                  {t("upstreamConnector.assertExpected")}:
                                </span>
                                <code className="font-mono-tech text-foreground break-all">
                                  {formatDiffVal(a.expected)}
                                </code>
                              </div>
                              <div className="rounded-md bg-muted/50 px-2 py-1 text-[11px]">
                                <span className="text-muted-foreground mr-1.5">
                                  {t("upstreamConnector.assertActual")}:
                                </span>
                                <code className="font-mono-tech text-foreground break-all">
                                  {formatDiffVal(a.actual)}
                                </code>
                              </div>
                            </div>
                          )}
                        </div>
                      ))}
                    </div>
                  )}
                </section>

                <section className="space-y-2">
                  <header className="flex items-center justify-between text-xs font-semibold text-foreground">
                    <span>{t("upstreamConnector.capturesTab")}</span>
                    <span className="font-mono-tech text-muted-foreground tabular-nums">
                      {runCapturedEntries.length}
                    </span>
                  </header>

                  {runCapturedEntries.length === 0 ? (
                    <p className="text-xs text-muted-foreground">
                      {t("upstreamConnector.capturedEmpty")}
                    </p>
                  ) : (
                    <div className="divide-y divide-border-subtle/60">
                      {runCapturedEntries.map(([k, v]) => (
                        <div
                          key={k}
                          className="grid grid-cols-[var(--wb-label-col)_minmax(0,1fr)] items-center gap-3 py-1.5 text-xs font-mono-tech hover:bg-hover-bg/50 transition-colors"
                        >
                          <CopyableText
                            value={`{{captures.${k}}}`}
                            truncate
                            className="w-full text-xs text-success-fg"
                          />
                          <CopyableText
                            value={v}
                            truncate
                            className="w-full text-xs text-foreground"
                          />
                        </div>
                      ))}
                    </div>
                  )}
                </section>
              </div>
            )}

            {activeTab === "pipeline" && (
              <div className="flex-1 min-h-0 overflow-auto p-[var(--wb-pane-pad)]">
                <WorkbenchPipeline run={run} inbound={inbound} />
              </div>
            )}
          </div>
        </>
      )}
    </div>
  );
}
