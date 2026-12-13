import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import { createPortal } from "react-dom";
import {
  Check,
  ChevronDown,
  ChevronRight,
  Edit3,
  GripVertical,
  Plus,
  Trash2,
} from "lucide-react";
import { IconButton, cn } from "@/components/ui";
import { CodeEditor } from "@/components/ui/CodeEditor";
import { useT } from "@/locales";
import {
  duplicateKvKeys,
  emptyKvRow,
  isKvBlank,
  normalizeKvRow,
  parseKvBulk,
  serializeKvBulk,
  type KvRow,
} from "../engine/workbenchHelpers";
import { COMMON_HEADERS } from "../engine/hopp/commonHeaders";
import { WorkbenchEnvText } from "./WorkbenchEnvText";

export interface WorkbenchKvRowsProps {
  rows: Array<Partial<KvRow> & { key?: string; value?: string }>;
  onChange: (next: KvRow[]) => void;
  title: string;
  addTitle?: string;
  clearTitle?: string;
  helpTitle?: string;
  keyPlaceholder?: string;
  valuePlaceholder?: string;
  descPlaceholder?: string;
  env?: Record<string, string>;
  variant?: "default" | "headers" | "keys";
  secretValues?: boolean;
  requiredKeys?: string[];
  emptyCompact?: boolean;
  foldable?: boolean;
  disabled?: boolean;
  maskPreview?: boolean;
}

function HeaderKeyAutoComplete({
  value,
  onChange,
  placeholder,
  ariaLabel,
  disabled,
}: {
  value: string;
  onChange: (next: string) => void;
  placeholder: string;
  ariaLabel: string;
  disabled?: boolean;
}) {
  const inputRef = useRef<HTMLInputElement | null>(null);
  const [open, setOpen] = useState(false);
  const [activeIdx, setActiveIdx] = useState(0);
  const [pos, setPos] = useState<{
    top?: number;
    bottom?: number;
    left: number;
    minWidth: number;
    maxWidth: number;
  } | null>(null);

  const matches = useMemo(() => {
    const q = value.trim().toLowerCase();
    const list = q
      ? COMMON_HEADERS.filter((h) => h.toLowerCase().includes(q))
      : COMMON_HEADERS;
    return list.slice(0, 12);
  }, [value]);

  const measure = useCallback(() => {
    const el = inputRef.current;
    if (!el || typeof window === "undefined") return;
    const rect = el.getBoundingClientRect();
    const minWidth = Math.round(rect.width);
    const maxWidth = Math.max(
      minWidth,
      Math.min(320, Math.round(window.innerWidth - 16)),
    );
    const left = Math.max(
      8,
      Math.min(Math.round(rect.left), Math.max(8, window.innerWidth - minWidth - 8)),
    );
    const spaceBelow = window.innerHeight - rect.bottom - 8;
    const spaceAbove = rect.top - 8;
    const openUpward = spaceBelow < 180 && spaceAbove > spaceBelow;
    setPos(
      openUpward
        ? {
            bottom: Math.round(window.innerHeight - rect.top + 4),
            left,
            minWidth,
            maxWidth,
          }
        : {
            top: Math.round(rect.bottom + 4),
            left,
            minWidth,
            maxWidth,
          },
    );
  }, []);

  useEffect(() => {
    if (!open || disabled) return;
    measure();
    const onViewportChange = () => measure();
    window.addEventListener("resize", onViewportChange);
    window.addEventListener("scroll", onViewportChange, true);
    return () => {
      window.removeEventListener("resize", onViewportChange);
      window.removeEventListener("scroll", onViewportChange, true);
    };
  }, [open, disabled, measure]);

  const commit = (next: string) => {
    onChange(next);
    setOpen(false);
  };

  return (
    <>
      <input
        ref={inputRef}
        type="text"
        value={value}
        placeholder={placeholder}
        aria-label={ariaLabel}
        disabled={disabled}
        spellCheck={false}
        autoComplete="off"
        onFocus={() => {
          measure();
          setOpen(true);
          setActiveIdx(0);
        }}
        onBlur={() => setOpen(false)}
        onChange={(e) => {
          onChange(e.target.value);
          measure();
          setOpen(true);
          setActiveIdx(0);
        }}
        onKeyDown={(e) => {
          if (!open || matches.length === 0) return;
          if (e.key === "ArrowDown") {
            e.preventDefault();
            setActiveIdx((i) => (i + 1) % matches.length);
          } else if (e.key === "ArrowUp") {
            e.preventDefault();
            setActiveIdx((i) => (i - 1 + matches.length) % matches.length);
          } else if (e.key === "Enter" || e.key === "Tab") {
            const pick = matches[activeIdx];
            if (pick && pick.toLowerCase() !== value.trim().toLowerCase()) {
              e.preventDefault();
              commit(pick);
            }
          } else if (e.key === "Escape") {
            setOpen(false);
          }
        }}
        className="h-8 w-full min-w-0 rounded-md border border-control-border bg-control-bg px-2.5 text-xs text-foreground placeholder:text-muted-foreground/70 focus:placeholder:text-transparent outline-none transition-colors hover:border-border-hover focus:bg-card focus:border-xblue focus:ring-2 focus:ring-xblue/20 disabled:cursor-not-allowed disabled:opacity-50"
      />
      {open &&
        pos &&
        !disabled &&
        matches.length > 0 &&
        typeof document !== "undefined" &&
        createPortal(
          <div
            role="listbox"
            style={{
              position: "fixed",
              ...(pos.top !== undefined
                ? { top: `${pos.top}px` }
                : { bottom: `${pos.bottom}px` }),
              left: `${pos.left}px`,
              minWidth: `${pos.minWidth}px`,
              maxWidth: `${pos.maxWidth}px`,
              width: "max-content",
              zIndex: 90,
            }}
            className="max-h-52 overflow-y-auto rounded-lg border mazbri-glass-popover p-1"
          >
            {matches.map((item, idx) => (
              <button
                key={item}
                type="button"
                role="option"
                aria-selected={idx === activeIdx}
                onMouseDown={(e) => e.preventDefault()}
                onClick={() => commit(item)}
                className={cn(
                  "flex w-full items-center rounded-md px-2 py-1.5 text-left font-mono-tech text-xs whitespace-nowrap transition-colors cursor-pointer",
                  idx === activeIdx
                    ? "bg-primary-soft text-primary font-medium"
                    : "text-foreground hover:bg-hover-bg",
                )}
              >
                {item}
              </button>
            ))}
          </div>,
          document.body,
        )}
    </>
  );
}

export function WorkbenchKvRows({
  rows: rawRows,
  onChange,
  title,
  addTitle = "",
  clearTitle = "",
  helpTitle: _helpTitle = "",
  keyPlaceholder = "",
  valuePlaceholder = "",
  descPlaceholder = "",
  env = {},
  variant = "default",
  secretValues = false,
  requiredKeys = [],
  emptyCompact = false,
  foldable = false,
  disabled = false,
  maskPreview = false,
}: WorkbenchKvRowsProps) {
  const { t } = useT();
  const [bulkOpen, setBulkOpen] = useState(false);
  const [bulkText, setBulkText] = useState("");
  const bulkInitTextRef = useRef("");
  const bulkMinRowsRef = useRef(0);
  const [forceShow, setForceShow] = useState(false);
  const [userFolded, setUserFolded] = useState<boolean | null>(null);
  const [dragIdx, setDragIdx] = useState<number | null>(null);

  const isKeys = variant === "keys";
  const isHeaderKey = variant === "headers" || variant === "keys";

  const keyPh = keyPlaceholder || t("upstreamConnector.kvPhKey");
  const valuePh = valuePlaceholder || t("upstreamConnector.kvPhValue");
  const descPh = descPlaceholder || t("upstreamConnector.kvPhDesc");

  const rows = useMemo(
    () => (Array.isArray(rawRows) ? rawRows.map(normalizeKvRow) : []),
    [rawRows],
  );

  const filledCount = useMemo(
    () => rows.filter((r) => !isKvBlank(r)).length,
    [rows],
  );
  const hasData = filledCount > 0;

  const folded = useMemo(() => {
    if (!foldable) return false;
    if (userFolded !== null) return userFolded;
    return !hasData;
  }, [foldable, userFolded, hasData]);

  const foldSummary = hasData
    ? t("upstreamConnector.sectionItemCount", { n: filledCount })
    : t("upstreamConnector.sectionUnconfigured");

  const canClear = rows.length > 0;
  const dupKeys = useMemo(() => duplicateKvKeys(rows), [rows]);

  const tableVisible = useMemo(() => {
    if (rows.length === 0) return false;
    if (!emptyCompact) return true;
    if (forceShow) return true;
    return hasData;
  }, [rows.length, emptyCompact, forceShow, hasData]);

  useEffect(() => {
    if (secretValues && bulkOpen) {
      setBulkOpen(false);
      setBulkText("");
    }
  }, [secretValues, bulkOpen]);

  const emitRows = (next: KvRow[]) => {
    onChange(next.map(normalizeKvRow));
  };

  const afterEdit = (next: KvRow[]) => {
    let edited = next.map(normalizeKvRow);
    if (edited.length === 0) {
      emitRows([]);
      return;
    }
    const last = edited[edited.length - 1]!;
    if (!isKvBlank(last)) {
      edited = [...edited, emptyKvRow()];
    } else {
      while (
        edited.length > 1 &&
        isKvBlank(edited[edited.length - 1]!) &&
        isKvBlank(edited[edited.length - 2]!)
      ) {
        edited = edited.slice(0, -1);
      }
    }
    emitRows(edited);
  };

  const patchRow = (idx: number, patch: Partial<KvRow>) => {
    const base = rows.map((r) => ({ ...r }));
    if (idx < 0 || idx >= base.length) return;
    base[idx] = normalizeKvRow({ ...base[idx], ...patch });
    afterEdit(base);
  };

  const add = () => {
    setBulkOpen(false);
    setForceShow(true);
    if (foldable) setUserFolded(false);
    if (emptyCompact && (rows.length === 0 || rows.every(isKvBlank))) {
      emitRows([emptyKvRow()]);
      return;
    }
    emitRows([...rows, emptyKvRow()]);
  };

  const remove = (idx: number) => {
    emitRows(rows.filter((_, i) => i !== idx));
  };

  const clear = () => {
    if (!canClear) return;
    setForceShow(false);
    emitRows([]);
  };

  const toggleEnabled = (idx: number) => {
    emitRows(
      rows.map((row, i) =>
        i === idx
          ? normalizeKvRow({ ...row, enabled: row.enabled === false })
          : row,
      ),
    );
  };

  const mergeBulkRows = (text: string, minRows: number): KvRow[] => {
    const parsed = parseKvBulk(text);
    const targetLen = Math.max(
      parsed.length > 0 ? parsed.length + 1 : 0,
      minRows,
      1,
    );
    const out = [...parsed];
    while (out.length < targetLen) {
      out.push(emptyKvRow());
    }
    return out;
  };

  const handleBulkChange = (nextText: string) => {
    setBulkText(nextText);
    if (nextText !== bulkInitTextRef.current) {
      emitRows(mergeBulkRows(nextText, bulkMinRowsRef.current));
    }
  };

  const toggleBulk = () => {
    if (secretValues) return;
    if (foldable) setUserFolded(false);
    if (bulkOpen) {
      if (bulkText !== bulkInitTextRef.current) {
        emitRows(mergeBulkRows(bulkText, bulkMinRowsRef.current));
      }
      setBulkOpen(false);
      return;
    }
    const serialized = serializeKvBulk(rows);
    bulkInitTextRef.current = serialized;
    bulkMinRowsRef.current = rows.length;
    setBulkText(serialized);
    setBulkOpen(true);
  };

  const isRowRequiredInvalid = (row: KvRow): boolean => {
    const key = row.key.trim();
    if (!key || !requiredKeys.includes(key)) return false;
    return !row.value.trim();
  };

  const canReorder = !disabled && rows.length > 1;

  const handleDrop = (targetIdx: number) => {
    if (!canReorder || dragIdx === null || dragIdx === targetIdx) {
      setDragIdx(null);
      return;
    }
    const next = [...rows];
    const [moved] = next.splice(dragIdx, 1);
    if (moved) {
      next.splice(targetIdx, 0, moved);
      emitRows(next);
    }
    setDragIdx(null);
  };

  return (
    <div className="flex flex-col min-h-0">
      <div
        onClick={() => {
          if (foldable) setUserFolded(!folded);
        }}
        className={cn(
          "flex items-center justify-between gap-2 min-h-8 pb-1.5 shrink-0",
          foldable && "cursor-pointer select-none",
          folded && "pb-0",
        )}
      >
        <div className="flex items-center gap-1.5 min-w-0">
          <span className="text-xs font-medium text-muted-foreground truncate">
            {title}
          </span>
          {foldable && (
            <span className="inline-flex h-4 w-4 shrink-0 items-center justify-center text-muted-foreground">
              {folded ? (
                <ChevronRight className="h-3.5 w-3.5" />
              ) : (
                <ChevronDown className="h-3.5 w-3.5" />
              )}
            </span>
          )}
          {foldable && folded && (
            <span className="text-[11px] text-muted-foreground/80 whitespace-nowrap">
              {foldSummary}
            </span>
          )}
        </div>

        <div
          className="flex items-center gap-0.5 shrink-0"
          onClick={(e) => e.stopPropagation()}
        >
          <IconButton
            size="sm"
            disabled={disabled}
            title={addTitle || title}
            aria-label={addTitle || title}
            onClick={add}
          >
            <Plus className="h-3.5 w-3.5" />
          </IconButton>

          {!secretValues && (
            <IconButton
              size="sm"
              active={bulkOpen}
              disabled={disabled}
              title={t("upstreamConnector.kvBulk")}
              aria-label={t("upstreamConnector.kvBulk")}
              onClick={toggleBulk}
            >
              <Edit3 className="h-3.5 w-3.5" />
            </IconButton>
          )}

          <IconButton
            size="sm"
            disabled={!canClear || disabled}
            title={clearTitle || t("upstreamConnector.clearKv")}
            aria-label={clearTitle || t("upstreamConnector.clearKv")}
            onClick={clear}
            className="hover:text-danger-fg"
          >
            <Trash2 className="h-3.5 w-3.5" />
          </IconButton>
        </div>
      </div>

      {!secretValues && !folded && bulkOpen ? (
        <CodeEditor
          value={bulkText}
          onChange={handleBulkChange}
          language="text"
          readOnly={disabled}
          minHeight={180}
          placeholder={t("upstreamConnector.kvBulkHint")}
        />
      ) : !folded && tableVisible ? (
        <div className="w-full space-y-2">
          {rows.map((row, idx) => {
            const isOff = row.enabled === false;
            const isInvalid = isRowRequiredInvalid(row);
            return (
              <div
                key={row.uid || idx}
                draggable={canReorder}
                onDragStart={() => setDragIdx(idx)}
                onDragOver={(e) => {
                  if (canReorder) e.preventDefault();
                }}
                onDrop={() => handleDrop(idx)}
                onDragEnd={() => setDragIdx(null)}
                className={cn(
                  "group grid items-center gap-2 rounded-md transition-colors",
                  canReorder
                    ? isKeys
                      ? "grid-cols-[18px_minmax(0,1fr)_28px_28px]"
                      : "grid-cols-[18px_minmax(0,1fr)_minmax(0,1fr)_minmax(0,1fr)_28px_28px]"
                    : isKeys
                      ? "grid-cols-[minmax(0,1fr)_28px_28px]"
                      : "grid-cols-[minmax(0,1fr)_minmax(0,1fr)_minmax(0,1fr)_28px_28px]",
                  isInvalid && "bg-danger-fg/6",
                  dragIdx === idx && "opacity-60",
                )}
              >
                {canReorder && (
                  <div className="flex items-center justify-center">
                    <span
                      title={t("upstreamConnector.kvDrag")}
                      className="inline-flex h-6 w-4 items-center justify-center text-muted-foreground opacity-50 group-hover:opacity-100 group-hover:text-foreground cursor-grab active:cursor-grabbing transition-[opacity,color]"
                    >
                      <GripVertical className="h-3.5 w-3.5" />
                    </span>
                  </div>
                )}

                <div
                  className={cn(
                    "min-w-0",
                    isOff && "opacity-50",
                  )}
                >
                  {isHeaderKey ? (
                    <HeaderKeyAutoComplete
                      value={row.key}
                      onChange={(next) => patchRow(idx, { key: next })}
                      placeholder={keyPh}
                      ariaLabel={`${title} ${keyPh}`}
                      disabled={disabled}
                    />
                  ) : (
                    <input
                      type="text"
                      value={row.key}
                      placeholder={keyPh}
                      aria-label={`${title} ${keyPh}`}
                      disabled={disabled}
                      spellCheck={false}
                      autoComplete="off"
                      onChange={(e) => patchRow(idx, { key: e.target.value })}
                      className="h-8 w-full min-w-0 rounded-md border border-control-border bg-control-bg px-2.5 text-xs text-foreground placeholder:text-muted-foreground/70 focus:placeholder:text-transparent outline-none transition-colors hover:border-border-hover focus:bg-card focus:border-xblue focus:ring-2 focus:ring-xblue/20 disabled:cursor-not-allowed disabled:opacity-50"
                    />
                  )}
                </div>

                {!isKeys && (
                  <>
                    <div
                      className={cn(
                        "min-w-0",
                        isOff && "opacity-50",
                      )}
                    >
                      <WorkbenchEnvText
                        value={row.value}
                        onChange={(next) => patchRow(idx, { value: next })}
                        env={env}
                        placeholder={valuePh}
                        ariaLabel={`${title} ${valuePh}`}
                        disabled={disabled}
                        secret={secretValues}
                        maskPreview={maskPreview}
                        className="h-8 rounded-md border border-control-border bg-control-bg transition-colors hover:border-border-hover focus-within:bg-card focus-within:border-xblue focus-within:ring-2 focus-within:ring-xblue/20"
                      />
                    </div>
                    <div
                      className={cn(
                        "min-w-0",
                        isOff && "opacity-50",
                      )}
                    >
                      <input
                        type="text"
                        value={row.desc}
                        placeholder={descPh}
                        aria-label={`${title} ${descPh}`}
                        disabled={disabled}
                        spellCheck={false}
                        autoComplete="off"
                        onChange={(e) =>
                          patchRow(idx, { desc: e.target.value })
                        }
                        className="h-8 w-full min-w-0 rounded-md border border-control-border bg-control-bg px-2.5 text-xs text-foreground placeholder:text-muted-foreground/70 focus:placeholder:text-transparent outline-none transition-colors hover:border-border-hover focus:bg-card focus:border-xblue focus:ring-2 focus:ring-xblue/20 disabled:cursor-not-allowed disabled:opacity-50"
                      />
                    </div>
                  </>
                )}

                <div className="flex items-center justify-center">
                  <button
                    type="button"
                    disabled={disabled}
                    onClick={() => toggleEnabled(idx)}
                    title={
                      isOff
                        ? t("upstreamConnector.kvEnable")
                        : t("upstreamConnector.kvDisable")
                    }
                    aria-label={
                      isOff
                        ? t("upstreamConnector.kvEnable")
                        : t("upstreamConnector.kvDisable")
                    }
                    className={cn(
                      "inline-flex h-6 w-6 items-center justify-center rounded-md transition-colors hover:bg-hover-bg disabled:opacity-40 cursor-pointer",
                      isOff ? "text-muted-foreground/50" : "text-success-fg",
                    )}
                  >
                    <Check className="h-3.5 w-3.5" />
                  </button>
                </div>

                <div className="flex items-center justify-center">
                  <button
                    type="button"
                    disabled={disabled}
                    onClick={() => remove(idx)}
                    title={t("common.actions.delete")}
                    aria-label={t("common.actions.delete")}
                    className="inline-flex h-6 w-6 items-center justify-center rounded-md text-danger-fg transition-colors hover:bg-danger-fg/10 disabled:opacity-40 cursor-pointer"
                  >
                    <Trash2 className="h-3.5 w-3.5" />
                  </button>
                </div>
              </div>
            );
          })}
        </div>
      ) : null}

      {!folded && dupKeys.length > 0 && (
        <p className="mt-1.5 text-xs text-warning-fg">
          {t("upstreamConnector.kvDupWarn", { keys: dupKeys.join(", ") })}
        </p>
      )}
    </div>
  );
}
