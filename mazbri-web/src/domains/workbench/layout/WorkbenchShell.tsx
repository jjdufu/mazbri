import type React from "react";
import { FolderTree, History, ShieldCheck } from "lucide-react";
import { ResizableWorkspace, cn } from "@/components/ui";
import { useT } from "@/locales";
import {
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
  const responseSplitDir = useWorkbenchStore((s) => s.responseSplitDir);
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
    if (!sidebarCollapsed && effectivePanel === id) {
      setSidebarCollapsed(true);
      return;
    }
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

  // Legacy semantics: "horizontal" = top/bottom stacked (ResizableWorkspace vertical),
  // "vertical" = side-by-side (ResizableWorkspace horizontal).
  const innerDirection =
    responseSplitDir === "vertical" ? "horizontal" : "vertical";

  const mainWorkspace = (
    <div className="flex h-full w-full min-h-0 min-w-0 flex-col overflow-hidden md:py-1.5 md:pr-1.5">
      <div className="flex h-full w-full min-h-0 min-w-0 flex-col overflow-hidden mazbri-canvas-surface mazbri-inset-sheet md:rounded-xl">
        <WorkbenchTabStrip />
        <div className="flex-1 min-h-0 min-w-0 overflow-hidden">
          {responseCollapsed ? (
            <div className="flex h-full w-full min-h-0 min-w-0 flex-col overflow-hidden">
              {editorPane}
            </div>
          ) : (
            <ResizableWorkspace
              key={`workbench-inner-${responseSplitDir}`}
              storageKey={`workbench-inner-${responseSplitDir}`}
              direction={innerDirection}
              panes={[
                {
                  id: "request",
                  defaultSize: 55,
                  minSize: 22,
                  className: "bg-card",
                  children: editorPane,
                },
                {
                  id: "response",
                  defaultSize: 45,
                  minSize: 18,
                  className:
                    innerDirection === "vertical"
                      ? "bg-card border-t border-border-subtle/60"
                      : "bg-card border-l border-border-subtle/60",
                  children: responsePane,
                },
              ]}
            />
          )}
        </div>
      </div>
    </div>
  );

  return (
    <div
      data-testid="wb-shell"
      className="connector-workbench-page flex h-screen w-full flex-col overflow-hidden mazbri-frame-surface text-foreground"
    >
      <WorkbenchTopBar onBack={onBack} onOpenEnvDrawer={onOpenEnvDrawer} />

      <main className="flex flex-1 min-h-0 min-w-0 overflow-hidden">
        {/* Left icon rail (Endpoints / Gate / History; Env lives exclusively in TopBar per A-12) */}
        <nav
          aria-label={t("upstreamConnector.workbenchTitle")}
          className="flex w-11 shrink-0 flex-col items-center gap-1 bg-sidebar-bg py-2"
        >
          {railItems.map((item) => {
            const active = !sidebarCollapsed && effectivePanel === item.id;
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
                  "relative inline-flex h-9 w-9 flex-col items-center justify-center gap-0.5 rounded-md transition-colors cursor-pointer",
                  active
                    ? "bg-sidebar-active text-sidebar-active-fg shadow-[0_1px_2px_rgba(15,23,42,0.06)] dark:shadow-none"
                    : "text-sidebar-muted hover:bg-sidebar-hover hover:text-sidebar-fg",
                )}
              >
                {active && (
                  <span
                    aria-hidden="true"
                    className="absolute inset-y-1.5 -left-1 w-0.5 rounded-full bg-primary"
                  />
                )}
                {item.icon}
                {item.badge && (
                  <span
                    className={cn(
                      "font-mono-tech text-[9px] font-semibold leading-none tabular-nums",
                      active ? "text-sidebar-active-fg" : "text-sidebar-muted",
                    )}
                  >
                    {item.badge}
                  </span>
                )}
              </button>
            );
          })}
        </nav>

        <div className="flex flex-1 min-h-0 min-w-0 overflow-hidden">
          {sidebarCollapsed ? (
            <div className="flex h-full w-full min-h-0 min-w-0 md:pl-1.5">
              {mainWorkspace}
            </div>
          ) : (
            <ResizableWorkspace
              storageKey="workbench-outer"
              direction="horizontal"
              panes={[
                {
                  id: "sidebar",
                  defaultSize: 22,
                  defaultPx: 260,
                  minSize: 14,
                  minPx: 200,
                  maxSize: 42,
                  className: "bg-sidebar-bg",
                  children: sidebarContent,
                },
                {
                  id: "main",
                  defaultSize: 78,
                  minSize: 45,
                  children: mainWorkspace,
                },
              ]}
            />
          )}
        </div>
      </main>

      <WorkbenchStatusBar />
    </div>
  );
}
