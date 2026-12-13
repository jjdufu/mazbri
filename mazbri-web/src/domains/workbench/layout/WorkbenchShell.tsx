import { useMemo } from "react";
import type React from "react";
import {
  ChevronsLeft,
  ChevronsRight,
  FolderTree,
  History,
  ShieldCheck,
} from "lucide-react";
import { IconButton, ResizableWorkspace, Tooltip, cn } from "@/components/ui";
import { useT } from "@/locales";
import {
  extractRunResponse,
  prettyJson,
} from "../engine/workbenchHelpers";
import {
  selectActiveRuntime,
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
}

export function WorkbenchShell({
  editorPane,
  responsePane,
  gatePanel,
  historyPanel,
  onBack,
}: WorkbenchShellProps) {
  const { t } = useT();

  const activeSidebarPanel = useWorkbenchStore((s) => s.activeSidebarPanel);
  const sidebarCollapsed = useWorkbenchStore((s) => s.sidebarCollapsed);
  const responseCollapsed = useWorkbenchStore((s) => s.responseCollapsed);
  const responseSplitDir = useWorkbenchStore((s) => s.responseSplitDir);
  const activeRuntime = useWorkbenchStore(selectActiveRuntime);

  const setSidebarPanel = useWorkbenchStore((s) => s.setSidebarPanel);
  const setSidebarCollapsed = useWorkbenchStore((s) => s.setSidebarCollapsed);

  const effectivePanel: SidebarPanelId =
    activeSidebarPanel === "gate" || activeSidebarPanel === "history"
      ? activeSidebarPanel
      : "endpoints";

  const railItems: Array<{
    id: SidebarPanelId;
    icon: React.ReactNode;
    label: string;
  }> = [
    {
      id: "endpoints",
      icon: <FolderTree className="h-4 w-4" />,
      label: t("upstreamConnector.sidebarEndpoints"),
    },
    {
      id: "gate",
      icon: <ShieldCheck className="h-4 w-4" />,
      label: t("upstreamConnector.sidebarGate"),
    },
    {
      id: "history",
      icon: <History className="h-4 w-4" />,
      label: t("upstreamConnector.sidebarHistory"),
    },
  ];

  const handleRailClick = (id: SidebarPanelId) => {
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
              key={`workbench-inner-v4-${responseSplitDir}-${activeRuntime.lastRun?.id ?? "loading"}`}
              storageKey={`workbench-inner-v4-${responseSplitDir}`}
              direction={responseSplitDir}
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
                  className: cn(
                    "bg-transparent",
                    responseSplitDir === "horizontal"
                      ? "border-l border-border-subtle/60"
                      : "border-t border-border-subtle/60",
                  ),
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
                "inline-flex h-7 min-w-0 items-center justify-center rounded-md px-1.5 text-[11px] font-medium transition-colors cursor-pointer",
                active
                  ? "bg-sidebar-active text-xblue font-semibold shadow-[0_1px_2px_rgba(15,23,42,0.06)] dark:shadow-none"
                  : "text-sidebar-muted hover:bg-sidebar-hover hover:text-sidebar-fg",
              )}
            >
              <span className="shrink-0 [&>svg]:h-3.5 [&>svg]:w-3.5">
                {item.icon}
              </span>
            </button>
          );
        })}
      </nav>
      <div className="min-h-0 flex-1 overflow-hidden">{sidebarContent}</div>
      <div className="flex h-8 shrink-0 items-center justify-end px-2">
        <Tooltip
          content={t("upstreamConnector.collapseSidebar")}
          side="right"
        >
          <IconButton
            size="sm"
            onClick={() => setSidebarCollapsed(true)}
            aria-label={t("upstreamConnector.collapseSidebar")}
            data-testid="wb-sidebar-collapse"
          >
            <ChevronsLeft className="h-3.5 w-3.5" />
          </IconButton>
        </Tooltip>
      </div>
    </div>
  );

  return (
    <div
      data-testid="wb-shell"
      className="connector-workbench-page flex h-screen w-full flex-col overflow-hidden mazbri-frame-surface text-foreground"
    >
      <WorkbenchTopBar onBack={onBack} />

      <main className="flex flex-1 min-h-0 min-w-0 overflow-hidden">
        <div className="flex flex-1 min-h-0 min-w-0 overflow-hidden">
          {sidebarCollapsed ? (
            <div className="flex h-full w-full min-h-0 min-w-0">
              <aside
                data-testid="wb-sidebar-rail-collapsed"
                className="flex h-full w-[52px] shrink-0 flex-col items-center justify-between bg-transparent px-1.5 py-2 select-none"
              >
                <nav
                  aria-label={t("upstreamConnector.workbenchTitle")}
                  className="flex flex-col items-center gap-1"
                >
                  {railItems.map((item) => {
                    const active = effectivePanel === item.id;
                    return (
                      <Tooltip key={item.id} content={item.label} side="right">
                        <button
                          type="button"
                          aria-label={item.label}
                          aria-pressed={active}
                          data-testid={`wb-rail-${item.id}`}
                          onClick={() => handleRailClick(item.id)}
                          className={cn(
                            "inline-flex h-8 w-8 items-center justify-center rounded-md transition-colors cursor-pointer",
                            active
                              ? "bg-sidebar-active text-xblue font-semibold"
                              : "text-sidebar-muted hover:bg-sidebar-hover hover:text-sidebar-fg",
                          )}
                        >
                          <span className="shrink-0 [&>svg]:h-4 [&>svg]:w-4">
                            {item.icon}
                          </span>
                        </button>
                      </Tooltip>
                    );
                  })}
                </nav>
                <Tooltip
                  content={t("upstreamConnector.expandSidebar")}
                  side="right"
                >
                  <IconButton
                    size="sm"
                    onClick={() => setSidebarCollapsed(false)}
                    aria-label={t("upstreamConnector.expandSidebar")}
                    data-testid="wb-sidebar-expand"
                  >
                    <ChevronsRight className="h-3.5 w-3.5" />
                  </IconButton>
                </Tooltip>
              </aside>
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
