import { useMemo, useState } from "react";
import {
  ChevronDown,
  ChevronRight,
  Copy,
  Layers,
  MoreVertical,
  Plus,
  Search,
  ShieldCheck,
  Trash2,
  X,
} from "lucide-react";
import { IconButton, Input, Popover, cn } from "@/components/ui";
import { useT } from "@/locales";
import { useAuthStore } from "@/stores/auth";
import { canWriteUpstreamConnector } from "@/utils/ops/roles";
import type { ConnectorEndpoint } from "@/api/upstream-connectors";
import {
  displayMethodBadge,
  groupEndpointsByTag,
} from "../engine/workbenchHelpers";
import {
  selectActiveEpIdx,
  selectGateView,
  useWorkbenchStore,
} from "../store";
import { methodTextClasses } from "../layout/methodStyles";

export function EndpointTreePanel() {
  const { t } = useT();
  const role = useAuthStore((s) => s.info.role);
  const canWrite = canWriteUpstreamConnector(role);

  const endpoints = useWorkbenchStore((s) => s.endpoints);
  const activeIndex = useWorkbenchStore(selectActiveEpIdx);
  const gate = useWorkbenchStore(selectGateView);
  const addEndpoint = useWorkbenchStore((s) => s.addEndpoint);
  const switchEndpointByIndex = useWorkbenchStore(
    (s) => s.switchEndpointByIndex,
  );
  const toggleEndpointGate = useWorkbenchStore((s) => s.toggleEndpointGate);
  const duplicateEndpoint = useWorkbenchStore((s) => s.duplicateEndpoint);
  const deleteEndpoint = useWorkbenchStore((s) => s.deleteEndpoint);

  const [search, setSearch] = useState("");
  const [closedFolders, setClosedFolders] = useState<Record<string, boolean>>(
    {},
  );
  const [openMenuId, setOpenMenuId] = useState<string | null>(null);

  const groupedEndpoints = useMemo(
    () => groupEndpointsByTag(endpoints, search),
    [endpoints, search],
  );

  const isFolderOpen = (tag: string) => !closedFolders[tag || "__default__"];

  const toggleFolder = (tag: string) => {
    const key = tag || "__default__";
    setClosedFolders((prev) => ({ ...prev, [key]: !prev[key] }));
  };

  const gateDotClass = (ep: ConnectorEndpoint) => {
    if (ep.gate === false) {
      return "bg-transparent border border-muted-foreground/60";
    }
    const hit = gate.items.find((g) => g.id === ep.id || g.name === ep.name);
    return hit?.ok ? "bg-success-fg" : "bg-warning-fg";
  };

  return (
    <div className="flex h-full w-full flex-col min-h-0 min-w-0 bg-sidebar-bg text-foreground">
      <div className="flex shrink-0 items-center gap-1 px-2 py-1.5">
        <div className="relative flex min-w-0 flex-1 items-center">
          <Search className="pointer-events-none absolute left-2 h-3.5 w-3.5 text-muted-foreground" />
          <Input
            type="text"
            value={search}
            onChange={(e) => setSearch(e.target.value)}
            placeholder={t("upstreamConnector.searchEndpoints")}
            aria-label={t("upstreamConnector.searchEndpoints")}
            className="h-7 pl-7 pr-6 text-xs"
          />
          {search && (
            <button
              type="button"
              onClick={() => setSearch("")}
              aria-label={t("upstreamConnector.clearKv")}
              className="absolute right-1 inline-flex h-5 w-5 items-center justify-center rounded-md text-muted-foreground hover:bg-hover-bg hover:text-foreground cursor-pointer"
            >
              <X className="h-3 w-3" />
            </button>
          )}
        </div>
        {canWrite && (
          <IconButton
            size="sm"
            onClick={() => addEndpoint("")}
            title={t("upstreamConnector.newEndpoint")}
            aria-label={t("upstreamConnector.newEndpoint")}
            data-testid="wb-tree-add-endpoint"
            className="h-7 w-7 shrink-0"
          >
            <Plus className="h-3.5 w-3.5" />
          </IconButton>
        )}
      </div>

      <div className="flex-1 min-h-0 overflow-y-auto px-1.5 pb-2">
        {groupedEndpoints.length === 0 ? (
          <div className="px-3 py-8 text-center text-xs text-muted-foreground">
            {t("upstreamConnector.noEndpoints")}
          </div>
        ) : (
          groupedEndpoints.map((group) => {
            const folderKey = group.tag || "__default__";
            const open = isFolderOpen(group.tag);
            return (
              <div key={folderKey} className="mb-1 last:mb-0">
                <div className="flex h-6 items-center justify-between gap-1 px-1.5">
                  <button
                    type="button"
                    onClick={() => toggleFolder(group.tag)}
                    className="flex flex-1 min-w-0 items-center gap-1 text-left text-[11px] font-medium text-sidebar-muted hover:text-foreground cursor-pointer"
                  >
                    {open ? (
                      <ChevronDown className="h-3 w-3 shrink-0" />
                    ) : (
                      <ChevronRight className="h-3 w-3 shrink-0" />
                    )}
                    <Layers className="h-3 w-3 shrink-0 opacity-75" />
                    <span className="truncate">
                      {group.tag || t("upstreamConnector.untaggedGroup")}
                    </span>
                    <span className="ml-auto font-mono-tech text-[10px] tabular-nums text-sidebar-muted">
                      {group.items.length}
                    </span>
                  </button>
                  {canWrite && (
                    <button
                      type="button"
                      onClick={() => addEndpoint(group.tag)}
                      title={t("upstreamConnector.newEndpoint")}
                      aria-label={t("upstreamConnector.newEndpoint")}
                      className="inline-flex h-5 w-5 shrink-0 items-center justify-center rounded-md text-sidebar-muted hover:bg-sidebar-hover hover:text-foreground cursor-pointer"
                    >
                      <Plus className="h-3 w-3" />
                    </button>
                  )}
                </div>

                {open && (
                  <div className="py-0.5 space-y-0.5">
                    {group.items.map(({ ep, index }) => {
                      const epKey = ep.id || `ep-${index}`;
                      const isActive = index === activeIndex;
                      const menuOpen = openMenuId === epKey;
                      return (
                        <div
                          key={epKey}
                          role="button"
                          tabIndex={0}
                          onClick={() => switchEndpointByIndex(index)}
                          onKeyDown={(e) => {
                            if (e.key === "Enter" || e.key === " ") {
                              e.preventDefault();
                              switchEndpointByIndex(index);
                            }
                          }}
                          data-testid={`wb-ep-item-${index}`}
                          className={cn(
                            "group relative flex items-center gap-1.5 rounded-md pl-2 pr-1.5 py-1.5 text-xs transition-colors cursor-pointer select-none",
                            isActive
                              ? "bg-white/95 text-xblue font-semibold shadow-[0_1px_2px_rgba(15,23,42,0.05)] dark:bg-white/[0.075] dark:shadow-none before:absolute before:left-0.5 before:top-1.5 before:bottom-1.5 before:w-[2.5px] before:rounded-full before:bg-primary"
                              : "text-sidebar-fg hover:bg-sidebar-hover",
                          )}
                        >
                          <div className="flex w-8 shrink-0 flex-col items-start gap-0.5">
                            <span
                              className={cn(
                                "font-mono-tech text-[10px] font-bold leading-none uppercase",
                                methodTextClasses(ep.method),
                              )}
                            >
                              {displayMethodBadge(ep.method)}
                            </span>
                            <span
                              title={
                                ep.gate === false
                                  ? t("upstreamConnector.gateOffHint")
                                  : t("upstreamConnector.gateOnHint")
                              }
                              className={cn(
                                "h-1.5 w-1.5 rounded-full",
                                gateDotClass(ep),
                              )}
                            />
                          </div>

                          <div className="min-w-0 flex-1">
                            <div
                              className={cn(
                                "truncate text-xs leading-tight",
                                isActive
                                  ? "font-semibold text-xblue"
                                  : "font-medium text-foreground",
                              )}
                            >
                              {ep.name || ep.path || `endpoint-${index + 1}`}
                            </div>
                            <div className="truncate font-mono-tech text-[10.5px] text-muted-foreground leading-tight mt-0.5">
                              {ep.path || "/"}
                            </div>
                          </div>

                          {canWrite && (
                            <div
                              className={cn(
                                "absolute right-1 top-1/2 -translate-y-1/2 transition-opacity",
                                menuOpen
                                  ? "opacity-100"
                                  : "opacity-0 pointer-events-none group-hover:opacity-100 group-hover:pointer-events-auto group-focus-within:opacity-100 group-focus-within:pointer-events-auto",
                              )}
                            >
                              <Popover
                                open={menuOpen}
                                onOpenChange={(next) =>
                                  setOpenMenuId(next ? epKey : null)
                                }
                                align="right"
                                trigger={
                                  <button
                                    type="button"
                                    aria-label={t(
                                      "upstreamConnector.sessionActions",
                                    )}
                                    onClick={(e) => {
                                      e.stopPropagation();
                                      setOpenMenuId(menuOpen ? null : epKey);
                                    }}
                                    className="inline-flex h-6 w-6 items-center justify-center rounded-md bg-sidebar-bg/90 text-muted-foreground hover:bg-active-bg hover:text-foreground cursor-pointer"
                                  >
                                    <MoreVertical className="h-3.5 w-3.5" />
                                  </button>
                                }
                                contentClassName="w-max min-w-[96px] max-w-[220px] p-1 space-y-0.5"
                              >
                                <button
                                  type="button"
                                  onClick={(e) => {
                                    e.stopPropagation();
                                    setOpenMenuId(null);
                                    duplicateEndpoint(index);
                                  }}
                                  className="flex w-full items-center gap-2 rounded-md px-2 py-1.5 text-xs text-foreground whitespace-nowrap hover:bg-hover-bg cursor-pointer"
                                >
                                  <Copy className="h-3.5 w-3.5 text-muted-foreground" />
                                  <span>{t("upstreamConnector.duplicate")}</span>
                                </button>
                                <button
                                  type="button"
                                  onClick={(e) => {
                                    e.stopPropagation();
                                    setOpenMenuId(null);
                                    toggleEndpointGate(index);
                                  }}
                                  className="flex w-full items-center gap-2 rounded-md px-2 py-1.5 text-xs text-foreground whitespace-nowrap hover:bg-hover-bg cursor-pointer"
                                >
                                  <ShieldCheck className="h-3.5 w-3.5 text-muted-foreground" />
                                  <span>{t("upstreamConnector.gateShort")}</span>
                                </button>
                                {endpoints.length > 1 && (
                                  <>
                                    <div className="my-1 h-px bg-border" />
                                    <button
                                      type="button"
                                      onClick={(e) => {
                                        e.stopPropagation();
                                        setOpenMenuId(null);
                                        deleteEndpoint(index);
                                      }}
                                      className="flex w-full items-center gap-2 rounded-md px-2 py-1.5 text-xs text-danger-fg whitespace-nowrap hover:bg-danger-fg/10 cursor-pointer"
                                    >
                                      <Trash2 className="h-3.5 w-3.5" />
                                      <span>{t("common.actions.delete")}</span>
                                    </button>
                                  </>
                                )}
                              </Popover>
                            </div>
                          )}
                        </div>
                      );
                    })}
                  </div>
                )}
              </div>
            );
          })
        )}
      </div>
    </div>
  );
}
