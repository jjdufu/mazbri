import { useMemo, useState, type DragEvent } from "react";
import {
  Check,
  ChevronDown,
  ChevronRight,
  Copy,
  FolderInput,
  FolderPlus,
  Layers,
  MoreHorizontal,
  MoreVertical,
  Pencil,
  Plus,
  Search,
  ShieldCheck,
  Trash2,
  X,
} from "lucide-react";
import { Input, Popover, cn } from "@/components/ui";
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
import { methodTextClasses } from "../layout/methodStyles";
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
  const addEndpoint = useWorkbenchStore((s) => s.addEndpoint);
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
  const [editing, setEditing] = useState<Editing>(null);
  const [dropTag, setDropTag] = useState<string | null>(null);
  // Empty groups only live in the UI until a session is moved in (groups are derived from endpoint tags).
  const [pendingGroups, setPendingGroups] = useState<string[]>([]);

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

  const deleteGroup = (tag: string) => {
    endpoints.forEach((ep, i) => {
      if ((ep.tag || "").trim() === tag) {
        updateEndpointAt(i, (cur) => ({ ...cur, tag: "" }));
      }
    });
    setPendingGroups((prev) => prev.filter((g) => g !== tag));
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
      </div>

      <div className="flex-1 min-h-0 overflow-y-auto px-1.5 pb-2">
        {groups.length === 0 ? (
          <div className="px-3 py-8 text-center text-xs text-muted-foreground">
            {t("upstreamConnector.noEndpoints")}
          </div>
        ) : (
          groups.map((group, groupIdx) => {
            const folderKey = group.tag || "__default__";
            const open = isFolderOpen(group.tag);
            const groupMenuId = `group:${folderKey}`;
            const groupMenuOpen = openMenuId === groupMenuId;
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
                      <Popover
                        open={groupMenuOpen}
                        onOpenChange={(next) =>
                          setOpenMenuId(next ? groupMenuId : null)
                        }
                        align="right"
                        trigger={
                          <button
                            type="button"
                            aria-label={t("upstreamConnector.sessionActions")}
                            onClick={() =>
                              setOpenMenuId(groupMenuOpen ? null : groupMenuId)
                            }
                            className={cn(
                              "inline-flex h-5 w-5 shrink-0 items-center justify-center rounded-md text-sidebar-muted hover:bg-sidebar-hover hover:text-foreground cursor-pointer transition-opacity",
                              groupMenuOpen
                                ? "opacity-100"
                                : "opacity-0 group-hover/folder:opacity-100 focus-visible:opacity-100",
                            )}
                          >
                            <MoreHorizontal className="h-3 w-3" />
                          </button>
                        }
                        contentClassName="w-max min-w-[120px] max-w-[220px] p-1 space-y-0.5"
                      >
                        <button
                          type="button"
                          onClick={() => {
                            setOpenMenuId(null);
                            addEndpoint(group.tag);
                          }}
                          className={MENU_ITEM}
                        >
                          <Plus className="h-3.5 w-3.5 text-muted-foreground" />
                          <span>{t("upstreamConnector.newEndpoint")}</span>
                        </button>
                        {group.tag && (
                          <>
                            <button
                              type="button"
                              onClick={() => {
                                setOpenMenuId(null);
                                setEditing({ kind: "group", tag: group.tag });
                              }}
                              className={MENU_ITEM}
                            >
                              <Pencil className="h-3.5 w-3.5 text-muted-foreground" />
                              <span>{t("upstreamConnector.rename")}</span>
                            </button>
                            <div className="my-1 h-px bg-border" />
                            <button
                              type="button"
                              onClick={() => {
                                setOpenMenuId(null);
                                deleteGroup(group.tag);
                              }}
                              className="flex w-full items-center gap-2 rounded-md px-2 py-1.5 text-xs text-danger-fg whitespace-nowrap hover:bg-danger-fg/10 cursor-pointer"
                            >
                              <Trash2 className="h-3.5 w-3.5" />
                              <span>{t("upstreamConnector.deleteGroup")}</span>
                            </button>
                          </>
                        )}
                      </Popover>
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
                            "group relative flex items-center gap-1.5 rounded-md pl-2 pr-1.5 py-1.5 text-xs transition-colors cursor-pointer select-none",
                            isActive
                              ? "bg-sidebar-active text-xblue font-semibold shadow-[0_1px_2px_rgba(15,23,42,0.05)] dark:shadow-none before:absolute before:left-0.5 before:top-1.5 before:bottom-1.5 before:w-[2.5px] before:rounded-full before:bg-primary"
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
                            <div className="truncate font-mono-tech text-[10.5px] text-muted-foreground leading-tight mt-0.5">
                              {ep.path || "/"}
                            </div>
                          </div>

                          {canWrite && !renaming && (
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
                                contentClassName="w-max min-w-[140px] max-w-[240px] p-1 space-y-0.5"
                              >
                                <button
                                  type="button"
                                  onClick={(e) => {
                                    e.stopPropagation();
                                    setOpenMenuId(null);
                                    setEditing({ kind: "session", index });
                                  }}
                                  className={MENU_ITEM}
                                >
                                  <Pencil className="h-3.5 w-3.5 text-muted-foreground" />
                                  <span>{t("upstreamConnector.rename")}</span>
                                </button>
                                <button
                                  type="button"
                                  onClick={(e) => {
                                    e.stopPropagation();
                                    setOpenMenuId(null);
                                    duplicateEndpoint(index);
                                  }}
                                  className={MENU_ITEM}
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
                                  className={MENU_ITEM}
                                >
                                  <ShieldCheck className="h-3.5 w-3.5 text-muted-foreground" />
                                  <span>{t("upstreamConnector.gateShort")}</span>
                                </button>

                                <div className="my-1 h-px bg-border" />
                                <div className="flex items-center gap-2 px-2 pt-0.5 pb-1 text-[11px] text-muted-foreground">
                                  <FolderInput className="h-3.5 w-3.5" />
                                  <span>{t("upstreamConnector.moveTo")}</span>
                                </div>
                                {allTags.map((tag) => (
                                  <button
                                    key={tag || "__default__"}
                                    type="button"
                                    onClick={(e) => {
                                      e.stopPropagation();
                                      setOpenMenuId(null);
                                      if (tag !== currentTag) moveToGroup(index, tag);
                                    }}
                                    className={cn(MENU_ITEM, "pl-7")}
                                  >
                                    <span className="min-w-0 flex-1 truncate">
                                      {groupLabel(tag)}
                                    </span>
                                    {tag === currentTag && (
                                      <Check className="h-3.5 w-3.5 text-primary" />
                                    )}
                                  </button>
                                ))}
                                <button
                                  type="button"
                                  onClick={(e) => {
                                    e.stopPropagation();
                                    setOpenMenuId(null);
                                    setEditing({ kind: "newGroup", moveIndex: index });
                                  }}
                                  className={cn(MENU_ITEM, "pl-7 text-muted-foreground")}
                                >
                                  <FolderPlus className="h-3.5 w-3.5" />
                                  <span>{t("upstreamConnector.newGroup")}</span>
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
