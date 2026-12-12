import { useEffect, useMemo, useRef, useState, type DragEvent } from "react";
import {
  Check,
  ChevronDown,
  ChevronRight,
  Copy,
  FolderInput,
  FolderPlus,
  FolderTree,
  Layers,
  MoreVertical,
  Pencil,
  ShieldCheck,
  Trash2,
  X,
} from "lucide-react";
import { Popover, cn } from "@/components/ui";
import { useT } from "@/locales";
import { useAuthStore } from "@/stores/auth";
import { canWriteUpstreamConnector } from "@/utils/ops/roles";
import type { ConnectorEndpoint } from "@/api/upstream-connectors";
import {
  displayMethodBadge,
  groupEndpointsByTag,
  type EndpointTagGroup,
} from "../engine/workbenchHelpers";
import {
  selectActiveEpIdx,
  selectGateView,
  useWorkbenchStore,
} from "../store";
import {
  WorkbenchPanelHeader,
  WorkbenchPanelSearch,
  methodTextClasses,
} from "../layout";
import { InlineRenameInput } from "../layout/InlineRenameInput";

const DRAG_MIME = "application/x-mazbri-endpoint-index";
const MENU_ITEM =
  "flex w-full items-center gap-2 rounded-md px-2 py-1.5 text-xs text-foreground whitespace-nowrap hover:bg-hover-bg cursor-pointer";

type Editing =
  | { kind: "session"; index: number }
  | { kind: "group"; tag: string }
  | { kind: "newGroup"; moveIndex: number | null }
  | null;

export function EndpointTreePanel() {
  const { t } = useT();
  const role = useAuthStore((s) => s.info.role);
  const canWrite = canWriteUpstreamConnector(role);

  const endpoints = useWorkbenchStore((s) => s.endpoints);
  const activeIndex = useWorkbenchStore(selectActiveEpIdx);
  const gate = useWorkbenchStore(selectGateView);
  const updateEndpointAt = useWorkbenchStore((s) => s.updateEndpointAt);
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
  const [moveSubmenuOpen, setMoveSubmenuOpen] = useState(false);
  const moveCloseTimerRef = useRef<number | null>(null);
  const [editing, setEditing] = useState<Editing>(null);
  const [dropTag, setDropTag] = useState<string | null>(null);
  // Empty groups only live in the UI until a session is moved in (groups are derived from endpoint tags).
  const [pendingGroups, setPendingGroups] = useState<string[]>([]);

  const clearMoveCloseTimer = () => {
    if (moveCloseTimerRef.current !== null) {
      window.clearTimeout(moveCloseTimerRef.current);
      moveCloseTimerRef.current = null;
    }
  };

  useEffect(() => () => clearMoveCloseTimer(), []);

  const closeMenu = () => {
    clearMoveCloseTimer();
    setMoveSubmenuOpen(false);
    setOpenMenuId(null);
  };

  const openMoveSubmenu = () => {
    clearMoveCloseTimer();
    setMoveSubmenuOpen(true);
  };

  const closeMoveSubmenuNow = () => {
    clearMoveCloseTimer();
    setMoveSubmenuOpen(false);
  };

  const scheduleCloseMoveSubmenu = () => {
    clearMoveCloseTimer();
    moveCloseTimerRef.current = window.setTimeout(() => {
      setMoveSubmenuOpen(false);
      moveCloseTimerRef.current = null;
    }, 120);
  };

  const usedTags = useMemo(() => {
    const s = new Set<string>();
    for (const ep of endpoints) s.add((ep.tag || "").trim());
    return s;
  }, [endpoints]);

  const groups = useMemo<EndpointTagGroup[]>(() => {
    const derived = groupEndpointsByTag(endpoints, search);
    if (search.trim()) return derived;
    const extra = pendingGroups
      .filter((tag) => !usedTags.has(tag))
      .map((tag) => ({ tag, items: [] }));
    return [...derived, ...extra];
  }, [endpoints, search, pendingGroups, usedTags]);

  const allTags = useMemo(() => {
    const tags = [""];
    for (const g of groupEndpointsByTag(endpoints)) if (g.tag) tags.push(g.tag);
    for (const tag of pendingGroups) if (!tags.includes(tag)) tags.push(tag);
    return tags;
  }, [endpoints, pendingGroups]);

  const groupLabel = (tag: string) => tag || t("upstreamConnector.untaggedGroup");
  const isFolderOpen = (tag: string) => !closedFolders[tag || "__default__"];
  const toggleFolder = (tag: string) => {
    const key = tag || "__default__";
    setClosedFolders((prev) => ({ ...prev, [key]: !prev[key] }));
  };

  const moveToGroup = (index: number, tag: string) => {
    updateEndpointAt(index, (ep) => ({ ...ep, tag }));
    setClosedFolders((prev) => ({ ...prev, [tag || "__default__"]: false }));
  };

  const renameGroup = (from: string, to: string) => {
    if (!to || to === from) return;
    endpoints.forEach((ep, i) => {
      if ((ep.tag || "").trim() === from) {
        updateEndpointAt(i, (cur) => ({ ...cur, tag: to }));
      }
    });
    setPendingGroups((prev) => prev.map((tag) => (tag === from ? to : tag)));
  };

  const createGroup = (name: string, moveIndex: number | null) => {
    if (!name) return;
    if (moveIndex !== null) moveToGroup(moveIndex, name);
    else if (!allTags.includes(name)) setPendingGroups((prev) => [...prev, name]);
  };

  const gateDotClass = (ep: ConnectorEndpoint) => {
    if (ep.gate === false) {
      return "bg-transparent border border-muted-foreground/60";
    }
    const hit = gate.items.find((g) => g.id === ep.id || g.name === ep.name);
    return hit?.ok ? "bg-success-fg" : "bg-warning-fg";
  };

  const dropHandlers = (tag: string) =>
    canWrite
      ? {
          onDragOver: (e: DragEvent) => {
            if (!e.dataTransfer.types.includes(DRAG_MIME)) return;
            e.preventDefault();
            e.dataTransfer.dropEffect = "move";
            if (dropTag !== tag) setDropTag(tag);
          },
          onDragLeave: (e: DragEvent) => {
            if (!e.currentTarget.contains(e.relatedTarget as Node | null)) {
              setDropTag((cur) => (cur === tag ? null : cur));
            }
          },
          onDrop: (e: DragEvent) => {
            e.preventDefault();
            setDropTag(null);
            const index = Number(e.dataTransfer.getData(DRAG_MIME));
            if (Number.isInteger(index) && endpoints[index]) {
              moveToGroup(index, tag);
            }
          },
        }
      : {};

  return (
    <div className="flex h-full w-full flex-col min-h-0 min-w-0 bg-transparent text-foreground">
      <WorkbenchPanelHeader
        icon={<FolderTree className="h-3.5 w-3.5" />}
        title={t("upstreamConnector.sidebarEndpoints")}
        count={endpoints.length}
      />

      <WorkbenchPanelSearch
        value={search}
        onChange={setSearch}
        placeholder={t("upstreamConnector.searchEndpoints")}
      />

      <div className="flex-1 min-h-0 overflow-y-auto px-1.5 pb-2">
        {groups.length === 0 ? (
          <div className="px-3 py-8 text-center text-xs text-muted-foreground">
            {t("upstreamConnector.noEndpoints")}
          </div>
        ) : (
          groups.map((group, groupIdx) => {
            const folderKey = group.tag || "__default__";
            const open = isFolderOpen(group.tag);
            const isDropTarget = dropTag === group.tag;
            const renamingGroup =
              editing?.kind === "group" && editing.tag === group.tag;
            return (
              <div
                key={folderKey}
                {...dropHandlers(group.tag)}
                className={cn(
                  "mb-1 last:mb-0 rounded-md transition-colors",
                  isDropTarget && "bg-primary-soft/60 ring-1 ring-primary/40",
                )}
              >
                <div className="group/folder flex h-6 items-center justify-between gap-1 px-1.5">
                  {renamingGroup ? (
                    <InlineRenameInput
                      value={group.tag}
                      ariaLabel={t("upstreamConnector.rename")}
                      onCommit={(next) => {
                        setEditing(null);
                        renameGroup(group.tag, next);
                      }}
                      onCancel={() => setEditing(null)}
                    />
                  ) : (
                    <button
                      type="button"
                      onClick={() => toggleFolder(group.tag)}
                      onDoubleClick={() => {
                        if (canWrite && group.tag) {
                          setEditing({ kind: "group", tag: group.tag });
                        }
                      }}
                      className="flex flex-1 min-w-0 items-center gap-1 text-left text-[11px] font-medium text-sidebar-muted hover:text-foreground cursor-pointer"
                    >
                      {open ? (
                        <ChevronDown className="h-3 w-3 shrink-0" />
                      ) : (
                        <ChevronRight className="h-3 w-3 shrink-0" />
                      )}
                      <Layers className="h-3 w-3 shrink-0 opacity-75" />
                      <span className="truncate">{groupLabel(group.tag)}</span>
                      <span className="ml-auto font-mono-tech text-[10px] tabular-nums text-sidebar-muted">
                        {group.items.length}
                      </span>
                    </button>
                  )}
                  {canWrite && !renamingGroup && (
                    <>
                      {group.items.length === 0 && group.tag && (
                        <button
                          type="button"
                          onClick={() =>
                            setPendingGroups((prev) =>
                              prev.filter((g) => g !== group.tag),
                            )
                          }
                          title={t("common.actions.delete")}
                          aria-label={t("common.actions.delete")}
                          data-testid="wb-tree-remove-empty-group"
                          className="inline-flex h-5 w-5 shrink-0 items-center justify-center rounded-md text-sidebar-muted hover:bg-sidebar-hover hover:text-danger-fg cursor-pointer"
                        >
                          <X className="h-3 w-3" />
                        </button>
                      )}
                      {groupIdx === 0 && (
                        <button
                          type="button"
                          onClick={() =>
                            setEditing({ kind: "newGroup", moveIndex: null })
                          }
                          title={t("upstreamConnector.newGroup")}
                          aria-label={t("upstreamConnector.newGroup")}
                          data-testid="wb-tree-add-group"
                          className="inline-flex h-5 w-5 shrink-0 items-center justify-center rounded-md text-sidebar-muted hover:bg-sidebar-hover hover:text-foreground cursor-pointer"
                        >
                          <FolderPlus className="h-3 w-3" />
                        </button>
                      )}
                    </>
                  )}
                </div>

                {open && group.items.length === 0 && (
                  <div className="mx-1.5 my-0.5 rounded-md border border-dashed border-border px-2 py-2 text-center text-[11px] text-muted-foreground">
                    {t("upstreamConnector.emptyGroupHint")}
                  </div>
                )}

                {open && group.items.length > 0 && (
                  <div className="py-0.5 space-y-0.5">
                    {group.items.map(({ ep, index }) => {
                      const epKey = ep.id || `ep-${index}`;
                      const isActive = index === activeIndex;
                      const menuOpen = openMenuId === epKey;
                      const renaming =
                        editing?.kind === "session" && editing.index === index;
                      const currentTag = (ep.tag || "").trim();
                      return (
                        <div
                          key={epKey}
                          role="button"
                          tabIndex={0}
                          draggable={canWrite && !renaming}
                          onDragStart={(e) => {
                            e.dataTransfer.setData(DRAG_MIME, String(index));
                            e.dataTransfer.effectAllowed = "move";
                          }}
                          onDragEnd={() => setDropTag(null)}
                          onClick={() => switchEndpointByIndex(index)}
                          onKeyDown={(e) => {
                            if (renaming) return;
                            if (e.key === "Enter" || e.key === " ") {
                              e.preventDefault();
                              switchEndpointByIndex(index);
                            } else if (e.key === "F2" && canWrite) {
                              e.preventDefault();
                              setEditing({ kind: "session", index });
                            }
                          }}
                          data-testid={`wb-ep-item-${index}`}
                          className={cn(
                            "group relative flex h-8 items-center gap-1.5 rounded-md pl-2 pr-1 text-xs transition-colors cursor-pointer select-none",
                            isActive
                              ? "bg-sidebar-active text-xblue font-semibold shadow-[0_1px_2px_rgba(15,23,42,0.05)] dark:shadow-none before:absolute before:left-0.5 before:top-2 before:bottom-2 before:w-[2.5px] before:rounded-full before:bg-primary"
                              : "text-sidebar-fg hover:bg-sidebar-hover",
                          )}
                        >
                          <span
                            title={
                              ep.gate === false
                                ? t("upstreamConnector.gateOffHint")
                                : t("upstreamConnector.gateOnHint")
                            }
                            className={cn(
                              "h-1.5 w-1.5 shrink-0 rounded-full",
                              gateDotClass(ep),
                            )}
                          />
                          <span
                            className={cn(
                              "w-9 shrink-0 font-mono-tech text-[10px] font-bold leading-none uppercase",
                              methodTextClasses(ep.method),
                            )}
                          >
                            {displayMethodBadge(ep.method)}
                          </span>

                          <div className="min-w-0 flex-1">
                            {renaming ? (
                              <InlineRenameInput
                                value={ep.name || ""}
                                placeholder={ep.path || `endpoint-${index + 1}`}
                                ariaLabel={t("upstreamConnector.rename")}
                                onCommit={(next) => {
                                  setEditing(null);
                                  updateEndpointAt(index, (cur) => ({
                                    ...cur,
                                    name: next,
                                  }));
                                }}
                                onCancel={() => setEditing(null)}
                              />
                            ) : (
                              <div
                                onDoubleClick={(e) => {
                                  if (!canWrite) return;
                                  e.stopPropagation();
                                  setEditing({ kind: "session", index });
                                }}
                                className={cn(
                                  "truncate text-xs leading-tight",
                                  isActive
                                    ? "font-semibold text-xblue"
                                    : "font-medium text-foreground",
                                )}
                              >
                                {ep.name || ep.path || `endpoint-${index + 1}`}
                              </div>
                            )}
                          </div>

                          {canWrite && !renaming && (
                            <div className="shrink-0">
                              <Popover
                                open={menuOpen}
                                onOpenChange={(next) => {
                                  if (!next) closeMenu();
                                  else {
                                    closeMoveSubmenuNow();
                                    setOpenMenuId(epKey);
                                  }
                                }}
                                align="right"
                                trigger={
                                  <button
                                    type="button"
                                    aria-label={t(
                                      "upstreamConnector.sessionActions",
                                    )}
                                    onClick={(e) => {
                                      e.stopPropagation();
                                      if (menuOpen) closeMenu();
                                      else {
                                        closeMoveSubmenuNow();
                                        setOpenMenuId(epKey);
                                      }
                                    }}
                                    className="inline-flex h-6 w-6 items-center justify-center rounded-md text-muted-foreground hover:bg-active-bg hover:text-foreground cursor-pointer"
                                  >
                                    <MoreVertical className="h-3.5 w-3.5" />
                                  </button>
                                }
                                contentClassName="w-max min-w-[140px] max-w-[240px] p-1 space-y-0.5"
                              >
                                <button
                                  type="button"
                                  onMouseEnter={closeMoveSubmenuNow}
                                  onClick={(e) => {
                                    e.stopPropagation();
                                    closeMenu();
                                    setEditing({ kind: "session", index });
                                  }}
                                  className={MENU_ITEM}
                                >
                                  <Pencil className="h-3.5 w-3.5 text-muted-foreground" />
                                  <span>{t("upstreamConnector.rename")}</span>
                                </button>
                                <button
                                  type="button"
                                  onMouseEnter={closeMoveSubmenuNow}
                                  onClick={(e) => {
                                    e.stopPropagation();
                                    closeMenu();
                                    duplicateEndpoint(index);
                                  }}
                                  className={MENU_ITEM}
                                >
                                  <Copy className="h-3.5 w-3.5 text-muted-foreground" />
                                  <span>{t("upstreamConnector.duplicate")}</span>
                                </button>
                                <button
                                  type="button"
                                  onMouseEnter={closeMoveSubmenuNow}
                                  onClick={(e) => {
                                    e.stopPropagation();
                                    closeMenu();
                                    toggleEndpointGate(index);
                                  }}
                                  className={MENU_ITEM}
                                >
                                  <ShieldCheck className="h-3.5 w-3.5 text-muted-foreground" />
                                  <span>{t("upstreamConnector.gateShort")}</span>
                                </button>

                                <div
                                  className="relative"
                                  onMouseEnter={openMoveSubmenu}
                                  onMouseLeave={scheduleCloseMoveSubmenu}
                                >
                                  <button
                                    type="button"
                                    aria-haspopup="menu"
                                    aria-expanded={moveSubmenuOpen}
                                    data-testid="wb-session-move-trigger"
                                    onClick={(e) => {
                                      e.stopPropagation();
                                      clearMoveCloseTimer();
                                      setMoveSubmenuOpen((v) => !v);
                                    }}
                                    onKeyDown={(e) => {
                                      if (e.key === "ArrowRight") {
                                        e.preventDefault();
                                        e.stopPropagation();
                                        openMoveSubmenu();
                                      } else if (e.key === "ArrowLeft") {
                                        e.preventDefault();
                                        e.stopPropagation();
                                        closeMoveSubmenuNow();
                                      }
                                    }}
                                    className={cn(
                                      MENU_ITEM,
                                      "justify-between",
                                      moveSubmenuOpen && "bg-hover-bg",
                                    )}
                                  >
                                    <span className="inline-flex items-center gap-2">
                                      <FolderInput className="h-3.5 w-3.5 text-muted-foreground" />
                                      <span>{t("upstreamConnector.moveTo")}</span>
                                    </span>
                                    <ChevronRight className="h-3.5 w-3.5 shrink-0 text-muted-foreground" />
                                  </button>

                                  {moveSubmenuOpen && (
                                    <div
                                      role="menu"
                                      data-testid="wb-session-move-submenu"
                                      onMouseEnter={openMoveSubmenu}
                                      onMouseLeave={scheduleCloseMoveSubmenu}
                                      className="absolute left-full -top-1 z-[70] pl-2.5"
                                    >
                                      <div className="min-w-[148px] max-w-[220px] max-h-60 overflow-y-auto rounded-lg border mazbri-glass-popover p-1 space-y-0.5 text-card-foreground">
                                        {allTags.map((tag) => (
                                          <button
                                            key={tag || "__default__"}
                                            type="button"
                                            role="menuitem"
                                            onClick={(e) => {
                                              e.stopPropagation();
                                              closeMenu();
                                              if (tag !== currentTag) {
                                                moveToGroup(index, tag);
                                              }
                                            }}
                                            className={MENU_ITEM}
                                          >
                                            <span className="min-w-0 flex-1 truncate text-left">
                                              {groupLabel(tag)}
                                            </span>
                                            {tag === currentTag && (
                                              <Check className="h-3.5 w-3.5 shrink-0 text-primary" />
                                            )}
                                          </button>
                                        ))}
                                        <div className="my-1 h-px bg-border" />
                                        <button
                                          type="button"
                                          role="menuitem"
                                          onClick={(e) => {
                                            e.stopPropagation();
                                            closeMenu();
                                            setEditing({
                                              kind: "newGroup",
                                              moveIndex: index,
                                            });
                                          }}
                                          className={cn(
                                            MENU_ITEM,
                                            "text-muted-foreground",
                                          )}
                                        >
                                          <FolderPlus className="h-3.5 w-3.5 shrink-0" />
                                          <span>
                                            {t("upstreamConnector.newGroup")}
                                          </span>
                                        </button>
                                      </div>
                                    </div>
                                  )}
                                </div>

                                {endpoints.length > 1 && (
                                  <>
                                    <div className="my-1 h-px bg-border" />
                                    <button
                                      type="button"
                                      onMouseEnter={closeMoveSubmenuNow}
                                      onClick={(e) => {
                                        e.stopPropagation();
                                        closeMenu();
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

        {editing?.kind === "newGroup" && (
          <div className="mt-1 flex h-7 items-center gap-1 px-1.5">
            <FolderPlus className="h-3 w-3 shrink-0 text-sidebar-muted" />
            <InlineRenameInput
              value=""
              placeholder={t("upstreamConnector.groupNamePlaceholder")}
              ariaLabel={t("upstreamConnector.newGroup")}
              onCommit={(name) => {
                const moveIndex = editing.moveIndex;
                setEditing(null);
                createGroup(name, moveIndex);
              }}
              onCancel={() => setEditing(null)}
            />
          </div>
        )}
      </div>
    </div>
  );
}
