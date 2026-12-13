import { useEffect, useRef, useState, type KeyboardEvent } from "react";
import { Loader2, Plus, X } from "lucide-react";
import { cn } from "@/components/ui";
import { useT } from "@/locales";
import { useAuthStore } from "@/stores/auth";
import { canWriteUpstreamConnector } from "@/utils/ops/roles";
import type { ConnectorEndpoint } from "@/api/upstream-connectors";
import { displayMethodBadge } from "../engine/workbenchHelpers";
import {
  selectGateView,
  selectOpenTabs,
  useWorkbenchStore,
} from "../store";
import { methodTextClasses } from "./methodStyles";
import { InlineRenameInput } from "./InlineRenameInput";

function shortAdapterBadge(adapter: string): string {
  switch (adapter) {
    case "http_envelope":
      return "ENV";
    case "sign_form":
      return "SIGN";
    case "jsonrpc":
      return "RPC";
    case "graphql":
      return "GQL";
    case "grpc":
      return "gRPC";
    case "soap_xml":
      return "SOAP";
    case "ws_unary":
      return "WS";
    case "job_poll":
      return "JOB";
    default:
      return adapter.toUpperCase();
  }
}

export function WorkbenchTabStrip() {
  const { t } = useT();
  const role = useAuthStore((s) => s.info.role);
  const canWrite = canWriteUpstreamConnector(role);

  const tabs = useWorkbenchStore(selectOpenTabs);
  const activeTabId = useWorkbenchStore((s) => s.activeTabId);
  const gate = useWorkbenchStore(selectGateView);
  const openEndpointTab = useWorkbenchStore((s) => s.openEndpointTab);
  const closeEndpointTab = useWorkbenchStore((s) => s.closeEndpointTab);
  const addEndpoint = useWorkbenchStore((s) => s.addEndpoint);
  const updateEndpointAt = useWorkbenchStore((s) => s.updateEndpointAt);
  const [renamingId, setRenamingId] = useState<string | null>(null);
  const stripRef = useRef<HTMLDivElement>(null);
  const tablistRef = useRef<HTMLDivElement>(null);
  const [stripWidth, setStripWidth] = useState(0);
  const activeTag =
    (tabs.find((tab) => tab.id === activeTabId)?.ep.tag || "").trim();

  useEffect(() => {
    const el = stripRef.current;
    if (!el || typeof ResizeObserver === "undefined") return;
    const update = () => setStripWidth(el.clientWidth);
    update();
    const ro = new ResizeObserver(update);
    ro.observe(el);
    return () => ro.disconnect();
  }, []);

  // Chrome-style progressive density based on real available width per tab
  const availableWidth = Math.max(0, stripWidth - (canWrite ? 32 : 0));
  const avgTabWidth =
    availableWidth > 0 && tabs.length > 0 ? availableWidth / tabs.length : 180;
  const compact = avgTabWidth < 120;
  const ultraCompact = avgTabWidth < 84;

  // Keep active tab in view when adding/switching under extreme tab counts
  useEffect(() => {
    const host = tablistRef.current;
    if (!host || !activeTabId) return;
    const activeEl = host.querySelector<HTMLElement>(
      `[data-tab-id="${CSS.escape(activeTabId)}"]`,
    );
    activeEl?.scrollIntoView({ block: "nearest", inline: "nearest" });
  }, [activeTabId, tabs.length]);

  // Translate vertical wheel gestures to smooth horizontal scrolling when overflowing
  useEffect(() => {
    const host = tablistRef.current;
    if (!host) return;
    const onWheel = (ev: WheelEvent) => {
      if (host.scrollWidth <= host.clientWidth) return;
      if (Math.abs(ev.deltaY) > Math.abs(ev.deltaX)) {
        ev.preventDefault();
        host.scrollLeft += ev.deltaY;
      }
    };
    host.addEventListener("wheel", onWheel, { passive: false });
    return () => host.removeEventListener("wheel", onWheel);
  }, []);

  const gateDotClass = (ep: ConnectorEndpoint) => {
    if (ep.gate === false) {
      return "bg-transparent border border-muted-foreground/60";
    }
    const hit = gate.items.find((g) => g.id === ep.id || g.name === ep.name);
    return hit?.ok ? "bg-success-fg" : "bg-warning-fg";
  };

  const handleTabKeyDown = (
    ev: KeyboardEvent<HTMLDivElement>,
    idx: number,
  ) => {
    if (renamingId) return;
    if (tabs.length === 0) return;
    if (ev.key === "ArrowRight") {
      ev.preventDefault();
      const next = tabs[(idx + 1) % tabs.length];
      if (next) openEndpointTab(next.id);
    } else if (ev.key === "ArrowLeft") {
      ev.preventDefault();
      const prev = tabs[(idx - 1 + tabs.length) % tabs.length];
      if (prev) openEndpointTab(prev.id);
    } else if (ev.key === "Enter" || ev.key === " ") {
      ev.preventDefault();
      const cur = tabs[idx];
      if (cur) openEndpointTab(cur.id);
    }
  };

  return (
    <div
      ref={stripRef}
      className="flex h-[30px] shrink-0 items-stretch border-b border-border-subtle/45 bg-[var(--wb-tabstrip-bg)] md:rounded-tl-xl"
    >
      <div
        ref={tablistRef}
        role="tablist"
        className="no-scrollbar flex min-w-0 items-stretch overflow-x-auto md:rounded-tl-xl"
      >
        {tabs.map((item, idx) => {
          const isActive = item.id === activeTabId;
          const isFirst = idx === 0;
          const renaming = renamingId === item.id;
          const label =
            item.ep.name || item.ep.path || `endpoint-${item.index + 1}`;
          const methodBadge = displayMethodBadge(item.ep.method);
          const showCompactInactive = ultraCompact && !isActive && !renaming;
          return (
            <div
              key={item.id}
              data-tab-id={item.id}
              role="tab"
              tabIndex={0}
              aria-selected={isActive}
              title={`${methodBadge} ${label}`}
              onClick={() => openEndpointTab(item.id)}
              onDoubleClick={() => {
                if (canWrite) setRenamingId(item.id);
              }}
              onKeyDown={(e) => handleTabKeyDown(e, idx)}
              data-testid={`wb-tab-${item.id}`}
              className={cn(
                "group relative inline-flex h-full items-center text-[11.5px] select-none transition-colors cursor-pointer border-r border-border-subtle/45 focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-inset focus-visible:ring-primary/45",
                renaming
                  ? "min-w-[168px] shrink-0 px-2.5 gap-1.5"
                  : cn(
                      "flex-initial max-w-[200px]",
                      showCompactInactive
                        ? "min-w-[48px] px-1.5 gap-1"
                        : isActive
                          ? cn(
                              "min-w-[104px]",
                              compact ? "px-2 gap-1" : "px-2.5 gap-1.5",
                            )
                          : cn(
                              "min-w-[68px]",
                              compact ? "px-2 gap-1" : "px-2.5 gap-1.5",
                            ),
                    ),
                isFirst && "md:rounded-tl-xl",
                isActive
                  ? "z-10 bg-[var(--wb-tab-active-bg)] text-primary font-semibold shadow-[0_1px_0_0_var(--wb-tab-active-bg)]"
                  : "bg-transparent text-muted-foreground hover:bg-[var(--wb-tab-hover-bg)] hover:text-foreground",
              )}
            >
              {showCompactInactive ? (
                <>
                  {item.runtime.running ? (
                    <Loader2 className="h-2.5 w-2.5 shrink-0 animate-spin text-primary" />
                  ) : (
                    <span
                      className={cn(
                        "h-1.5 w-1.5 shrink-0 rounded-full",
                        gateDotClass(item.ep),
                      )}
                    />
                  )}
                  <span className="min-w-0 flex-1 truncate">{label}</span>
                  {tabs.length > 1 && (
                    <button
                      type="button"
                      title={t("upstreamConnector.closeTab")}
                      aria-label={t("upstreamConnector.closeTab")}
                      onClick={(e) => {
                        e.stopPropagation();
                        closeEndpointTab(item.id);
                      }}
                      className="absolute right-1 top-1/2 -translate-y-1/2 inline-flex h-4 w-4 items-center justify-center rounded-md bg-[var(--wb-tab-hover-bg)] text-muted-foreground opacity-0 backdrop-blur-xs group-hover:opacity-90 hover:bg-active-bg hover:text-foreground hover:!opacity-100 transition-opacity cursor-pointer"
                    >
                      <X className="h-3 w-3" />
                    </button>
                  )}
                </>
              ) : (
                <>
                  <span
                    className={cn(
                      "shrink-0 font-mono-tech font-bold uppercase",
                      compact ? "text-[10px]" : "text-[10.5px]",
                      methodTextClasses(item.ep.method),
                    )}
                  >
                    {methodBadge}
                  </span>

                  {renaming ? (
                    <InlineRenameInput
                      value={item.ep.name || ""}
                      placeholder={
                        item.ep.path || `endpoint-${item.index + 1}`
                      }
                      ariaLabel={t("upstreamConnector.rename")}
                      className="w-28 min-w-0 flex-1"
                      onCommit={(next) => {
                        setRenamingId(null);
                        updateEndpointAt(item.index, (ep) => ({
                          ...ep,
                          name: next,
                        }));
                      }}
                      onCancel={() => setRenamingId(null)}
                    />
                  ) : (
                    <span className="min-w-0 flex-1 truncate">{label}</span>
                  )}

                  {!compact &&
                    item.ep.adapter &&
                    item.ep.adapter !== "http_json" && (
                      <span className="shrink-0 rounded-md bg-muted px-1 py-0 text-[9.5px] font-mono-tech font-semibold text-muted-foreground">
                        {shortAdapterBadge(item.ep.adapter)}
                      </span>
                    )}

                  {isActive ? (
                    <>
                      {item.runtime.running ? (
                        <Loader2 className="h-3 w-3 shrink-0 animate-spin text-primary" />
                      ) : (
                        <span
                          className={cn(
                            "h-1.5 w-1.5 shrink-0 rounded-full",
                            gateDotClass(item.ep),
                          )}
                        />
                      )}
                      {tabs.length > 1 && (
                        <button
                          type="button"
                          title={t("upstreamConnector.closeTab")}
                          aria-label={t("upstreamConnector.closeTab")}
                          onClick={(e) => {
                            e.stopPropagation();
                            closeEndpointTab(item.id);
                          }}
                          className="inline-flex h-4 w-4 shrink-0 items-center justify-center rounded-md text-muted-foreground opacity-75 hover:bg-active-bg hover:text-foreground hover:opacity-100 transition-opacity cursor-pointer"
                        >
                          <X className="h-3 w-3" />
                        </button>
                      )}
                    </>
                  ) : (
                    <span className="relative inline-flex h-4 w-4 shrink-0 items-center justify-center">
                      {item.runtime.running ? (
                        <Loader2
                          className={cn(
                            "h-3 w-3 animate-spin text-primary transition-opacity",
                            tabs.length > 1 && "group-hover:opacity-0",
                          )}
                        />
                      ) : (
                        <span
                          className={cn(
                            "h-1.5 w-1.5 rounded-full transition-opacity",
                            gateDotClass(item.ep),
                            tabs.length > 1 && "group-hover:opacity-0",
                          )}
                        />
                      )}
                      {tabs.length > 1 && (
                        <button
                          type="button"
                          title={t("upstreamConnector.closeTab")}
                          aria-label={t("upstreamConnector.closeTab")}
                          onClick={(e) => {
                            e.stopPropagation();
                            closeEndpointTab(item.id);
                          }}
                          className="absolute inset-0 inline-flex items-center justify-center rounded-md text-muted-foreground opacity-0 group-hover:opacity-80 hover:bg-active-bg hover:text-foreground hover:!opacity-100 transition-opacity cursor-pointer"
                        >
                          <X className="h-3 w-3" />
                        </button>
                      )}
                    </span>
                  )}
                </>
              )}
            </div>
          );
        })}
      </div>

      {canWrite && (
        <button
          type="button"
          onClick={() => addEndpoint(activeTag)}
          title={t("upstreamConnector.newEndpoint")}
          aria-label={t("upstreamConnector.newEndpoint")}
          data-testid="wb-tab-add"
          className="my-auto mx-1 inline-flex h-6 w-6 shrink-0 items-center justify-center rounded-md text-muted-foreground hover:bg-[var(--wb-tab-hover-bg)] hover:text-foreground transition-colors cursor-pointer"
        >
          <Plus className="h-3.5 w-3.5" />
        </button>
      )}
    </div>
  );
}
