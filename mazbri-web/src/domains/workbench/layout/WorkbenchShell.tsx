import { useMemo } from "react";
import type React from "react";
import { FolderTree, History, ShieldCheck } from "lucide-react";
import { ResizableWorkspace, cn } from "@/components/ui";
import { useT } from "@/locales";
import {
  extractRunResponse,
  prettyJson,
} from "../engine/workbenchHelpers";
import {
  selectActiveRuntime,
  selectGateView,
  useWorkbenchStore,
  type SidebarPanelId,
} from "../store";
import { EndpointTreePanel } from "../tree";
import { WorkbenchStatusBar } from "./WorkbenchStatusBar";
import { WorkbenchTabStrip } from "./WorkbenchTabStrip";
import { WorkbenchTopBar } from "./WorkbenchTopBar";

export interface WorkbenchShellProps {
  editorPane: React.ReactNode;
  responsePane: React.ReactNode;
  gatePanel: React.ReactNode;
  historyPanel: React.ReactNode;
  onBack: () => void;
  onOpenEnvDrawer: () => void;
}

export function WorkbenchShell({
  editorPane,
  responsePane,
  gatePanel,
  historyPanel,
  onBack,
  onOpenEnvDrawer,
}: WorkbenchShellProps) {
  const { t } = useT();

  const activeSidebarPanel = useWorkbenchStore((s) => s.activeSidebarPanel);
  const sidebarCollapsed = useWorkbenchStore((s) => s.sidebarCollapsed);
  const responseCollapsed = useWorkbenchStore((s) => s.responseCollapsed);
  const activeRuntime = useWorkbenchStore(selectActiveRuntime);
  const endpointsCount = useWorkbenchStore((s) => s.endpoints.length);
  const runsCount = useWorkbenchStore((s) => s.runs.length);
  const gate = useWorkbenchStore(selectGateView);

  const setSidebarPanel = useWorkbenchStore((s) => s.setSidebarPanel);
  const setSidebarCollapsed = useWorkbenchStore((s) => s.setSidebarCollapsed);

  const effectivePanel: Exclude<SidebarPanelId, "env"> =
    activeSidebarPanel === "gate" || activeSidebarPanel === "history"
      ? activeSidebarPanel
      : "endpoints";

  const railItems: Array<{
    id: Exclude<SidebarPanelId, "env">;
    icon: React.ReactNode;
    label: string;
    badge: string;
  }> = [
    {
      id: "endpoints",
      icon: <FolderTree className="h-4 w-4" />,
      label: t("upstreamConnector.sidebarEndpoints"),
      badge: endpointsCount ? String(endpointsCount) : "",
    },
    {
      id: "gate",
      icon: <ShieldCheck className="h-4 w-4" />,
      label: t("upstreamConnector.sidebarGate"),
      badge: gate.total ? `${gate.ok}/${gate.total}` : "",
    },
    {
      id: "history",
      icon: <History className="h-4 w-4" />,
      label: t("upstreamConnector.sidebarHistory"),
      badge: runsCount ? String(runsCount) : "",
    },
  ];

  const handleRailClick = (id: Exclude<SidebarPanelId, "env">) => {
    setSidebarPanel(id);
    if (sidebarCollapsed) setSidebarCollapsed(false);
  };

  const sidebarContent =
    effectivePanel === "gate" ? (
      gatePanel
    ) : effectivePanel === "history" ? (
      historyPanel
    ) : (
      <EndpointTreePanel />
    );

  const hasRunOutput = Boolean(activeRuntime.lastRun || activeRuntime.running);
  const showResponse = !responseCollapsed && hasRunOutput;
  const showCollapsedStatusBar = responseCollapsed && hasRunOutput;

  const adaptiveResponsePct = useMemo(() => {
    const run = activeRuntime.lastRun;
    if (!run) return 24;
    if (
      activeRuntime.resTab === "pipeline" ||
      activeRuntime.resTab === "assertions"
    ) {
      return 42;
    }
    const view = extractRunResponse(run);
    const body = (view.body || "").trim();
    const formatted = body ? prettyJson(body) : "";
    const lines = formatted ? formatted.split("\n").length : 3;
    const estPct = Math.round(14 + lines * 2.4);
    return Math.min(45, Math.max(22, estPct));
  }, [activeRuntime.lastRun, activeRuntime.resTab]);

  const mainWorkspace = (
    <div className="flex h-full w-full min-h-0 min-w-0 flex-col overflow-hidden md:py-1.5 md:pr-1.5">
      <div className="flex h-full w-full min-h-0 min-w-0 flex-col overflow-hidden mazbri-canvas-surface mazbri-inset-sheet md:rounded-xl">
        <WorkbenchTabStrip />
        <div className="flex-1 min-h-0 min-w-0 overflow-hidden">
          {!showResponse ? (
            <div className="flex h-full w-full min-h-0 min-w-0 flex-col overflow-hidden">
              <div className="min-h-0 flex-1 overflow-hidden">{editorPane}</div>
              {showCollapsedStatusBar && <WorkbenchStatusBar />}
            </div>
          ) : (
            <ResizableWorkspace
              key={`workbench-inner-v3-${activeRuntime.lastRun?.id ?? "loading"}`}
              storageKey="workbench-inner-v3"
              direction="vertical"
              panes={[
                {
                  id: "request",
                  defaultSize: 100 - adaptiveResponsePct,
                  minSize: 30,
                  className: "bg-transparent",
                  children: editorPane,
                },
                {
                  id: "response",
                  defaultSize: adaptiveResponsePct,
                  minSize: 18,
                  minPx: 140,
                  className: "bg-transparent border-t border-border-subtle/60",
                  children: responsePane,
                },
              ]}
            />
          )}
        </div>
      </div>
    </div>
  );

  const sidebarBody = (
    <div className="flex h-full w-full min-h-0 min-w-0 flex-col bg-transparent">
      <nav
        aria-label={t("upstreamConnector.workbenchTitle")}
        className="grid shrink-0 grid-cols-3 gap-0.5 px-2 pt-1.5 pb-1"
      >
        {railItems.map((item) => {
          const active = effectivePanel === item.id;
          return (
            <button
              key={item.id}
              type="button"
              title={item.label}
              aria-label={item.label}
              aria-pressed={active}
              data-testid={`wb-rail-${item.id}`}
              onClick={() => handleRailClick(item.id)}
              className={cn(
                "inline-flex h-7 min-w-0 items-center justify-center gap-1 rounded-md px-1.5 text-[11px] font-medium transition-colors cursor-pointer",
                active
                  ? "bg-white/95 text-xblue font-semibold shadow-[0_1px_2px_rgba(15,23,42,0.06)] dark:bg-white/[0.08] dark:shadow-none"
                  : "text-sidebar-muted hover:bg-sidebar-hover hover:text-sidebar-fg",
              )}
            >
              <span className="shrink-0 [&>svg]:h-3.5 [&>svg]:w-3.5">
                {item.icon}
              </span>
              {item.badge && (
                <span className="truncate font-mono-tech text-[10px] tabular-nums leading-none">
                  {item.badge}
                </span>
              )}
            </button>
          );
        })}
      </nav>
      <div className="min-h-0 flex-1 overflow-hidden">{sidebarContent}</div>
    </div>
  );

  return (
    <div
      data-testid="wb-shell"
      className="connector-workbench-page flex h-screen w-full flex-col overflow-hidden mazbri-frame-surface text-foreground"
    >
      <WorkbenchTopBar onBack={onBack} onOpenEnvDrawer={onOpenEnvDrawer} />

      <main className="flex flex-1 min-h-0 min-w-0 overflow-hidden">
        <div className="flex flex-1 min-h-0 min-w-0 overflow-hidden">
          {sidebarCollapsed ? (
            <div className="flex h-full w-full min-h-0 min-w-0 md:pl-1.5">
              {mainWorkspace}
            </div>
          ) : (
            <ResizableWorkspace
              storageKey="workbench-outer-v2"
              direction="horizontal"
              panes={[
                {
                  id: "sidebar",
                  defaultSize: 15,
                  defaultPx: 204,
                  minSize: 12,
                  minPx: 172,
                  maxSize: 30,
                  className: "bg-transparent",
                  children: sidebarBody,
                },
                {
                  id: "main",
                  defaultSize: 85,
                  minSize: 55,
                  children: mainWorkspace,
                },
              ]}
            />
          )}
        </div>
      </main>
    </div>
  );
}
