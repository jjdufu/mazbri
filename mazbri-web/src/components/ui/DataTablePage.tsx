import React, { useCallback, useEffect, useId, useMemo, useRef, useState } from "react";
import {
  flexRender,
  rowSelectionFeature,
  tableFeatures,
  useTable,
  type ColumnDef,
  type RowData,
  type RowSelectionState,
  type Updater,
} from "@tanstack/react-table";
import { ArrowDown, ArrowUp, ArrowUpDown, ChevronLeft, ChevronRight, Loader2 } from "lucide-react";
import { PageHeaderActions } from "@/components/layout/PageHeaderActions";
import { cn } from "./cn";
import { TableCellAutoCopy } from "./CopyableText";
import {
  Card,
  DEFAULT_PAGE_SIZE,
  EmptyState,
  PageHeader,
  Pagination,
} from "./primitives";
import {
  computeAdaptiveColumnWidths,
  measureVisualChars,
  percentile90,
  type AdaptiveColumnSpec,
} from "./tableColumnLayout";
import {
  DataTableLiveContext,
  compareSortableValues,
  nextSortState,
  type TableSortOrder,
  type TableSortState,
} from "./tableSort";
import { useUiTx } from "./tx";

const dataTableFeatures = tableFeatures({
  rowSelectionFeature,
});

type DataTableFeatures = typeof dataTableFeatures;

export interface SortableHeaderLabelProps {
  readonly children: React.ReactNode;
  readonly sortOrder: TableSortOrder | null;
  readonly align?: "left" | "center" | "right";
}

export function SortableHeaderLabel({
  children,
  sortOrder,
  align = "left",
}: SortableHeaderLabelProps) {
  return (
    <span
      className={cn(
        "inline-flex items-center gap-1 max-w-full",
        align === "right" && "justify-end",
        align === "center" && "justify-center",
      )}
    >
      <span className="truncate">{children}</span>
      {sortOrder === "asc" ? (
        <ArrowUp className="h-3 w-3 shrink-0 text-primary" />
      ) : sortOrder === "desc" ? (
        <ArrowDown className="h-3 w-3 shrink-0 text-primary" />
      ) : (
        <ArrowUpDown className="h-3 w-3 shrink-0 opacity-0 group-hover/th:opacity-45 transition-opacity" />
      )}
    </span>
  );
}

export interface DataTableColumn<T> {
  readonly id: string;
  readonly header: React.ReactNode;
  readonly accessorKey?: keyof T & string;
  readonly accessorFn?: (row: T) => unknown;
  /** Optional plain-text extractor for adaptive column width measurement when using custom `cell`. */
  readonly textValue?: (row: T) => string;
  /** Whether clicking the column header sorts by this column (defaults to true for data columns). */
  readonly sortable?: boolean;
  /** Optional raw value extractor used for sorting when `cell` renders custom JSX. */
  readonly sortValue?: (row: T) => string | number | boolean | null | undefined;
  readonly cell?: (row: T, index: number) => React.ReactNode;
  readonly align?: "left" | "center" | "right";
  readonly width?: string | number;
  readonly minWidth?: string | number;
  readonly maxWidth?: number;
  readonly className?: string;
  readonly headerClassName?: string;
  readonly mono?: boolean;
}

export interface DataTablePageProps<T> {
  title?: React.ReactNode;
  subtitle?: React.ReactNode;
  headerBadges?: React.ReactNode;
  headerActions?: React.ReactNode;
  columns: readonly DataTableColumn<T>[];
  data: readonly T[];
  getRowId?: (row: T, index: number) => string;
  loading?: boolean;
  emptyText?: React.ReactNode;
  emptyAction?: React.ReactNode;
  filters?: React.ReactNode;
  actions?: React.ReactNode;
  batchActions?:
    | React.ReactNode
    | ((selectedIds: string[], clearSelection: () => void) => React.ReactNode);
  selectable?: boolean;
  selectedKeys?: readonly string[];
  onSelectionChange?: (keys: string[]) => void;
  page?: number;
  pageSize?: number;
  total?: number;
  hasMore?: boolean;
  onPageChange?: (page: number) => void;
  pageSizeOptions?: readonly number[];
  onPageSizeChange?: (pageSize: number) => void;
  /** Enable automatic client-side pagination when `onPageChange` is omitted and `data.length >= 20` (default true). */
  paginated?: boolean;
  sortBy?: string | null;
  sortOrder?: TableSortOrder | null;
  onSortChange?: (sortBy: string | null, sortOrder: TableSortOrder | null) => void;
  onRowClick?: (row: T) => void;
  rowClassName?: (row: T) => string;
  /** Controlled set of expanded row IDs (matched against `getRowId`). */
  expandedRowIds?: ReadonlySet<string>;
  /** Renders full-width sub-row content below each expanded row. */
  renderExpandedRow?: (row: T) => React.ReactNode;
  /** Wraps the entire table surface inside its own Card. */
  framed?: boolean;
  /** Table is embedded inside an external Card / EntityDetailCard (applies card inner padding & flat header without double card border). */
  embedded?: boolean;
  toolbarInHeader?: boolean;
  className?: string;
  tableClassName?: string;
  testId?: string;
}

function parsePixelWidth(val: string | number | undefined): number | undefined {
  if (typeof val === "number" && Number.isFinite(val) && val > 0) return val;
  if (typeof val === "string") {
    const trimmed = val.trim();
    if (trimmed.endsWith("px")) {
      const n = Number.parseFloat(trimmed);
      if (Number.isFinite(n) && n > 0) return n;
    }
  }
  return undefined;
}

function extractNodeText(node: React.ReactNode): string {
  if (node === null || node === undefined || typeof node === "boolean") return "";
  if (typeof node === "string" || typeof node === "number") return String(node);
  if (Array.isArray(node)) return node.map(extractNodeText).join(" ");
  if (React.isValidElement<{ children?: React.ReactNode }>(node)) {
    return extractNodeText(node.props.children);
  }
  return "";
}

function IndeterminateCheckbox({
  checked,
  indeterminate,
  onChange,
  ariaLabel,
}: {
  checked: boolean;
  indeterminate?: boolean;
  onChange: (e: React.ChangeEvent<HTMLInputElement>) => void;
  ariaLabel: string;
}) {
  const ref = useRef<HTMLInputElement | null>(null);
  const autoId = useId();
  useEffect(() => {
    if (ref.current) {
      ref.current.indeterminate = Boolean(!checked && indeterminate);
    }
  }, [checked, indeterminate]);

  return (
    <input
      ref={ref}
      id={autoId}
      name={autoId}
      type="checkbox"
      checked={checked}
      onChange={onChange}
      onClick={(e) => e.stopPropagation()}
      aria-label={ariaLabel}
    />
  );
}

export function DataTablePage<T extends RowData>({
  title,
  subtitle,
  headerBadges,
  headerActions,
  columns,
  data,
  getRowId,
  loading = false,
  emptyText,
  emptyAction,
  filters,
  actions,
  batchActions,
  selectable = false,
  selectedKeys,
  onSelectionChange,
  page,
  pageSize,
  total,
  hasMore,
  onPageChange,
  pageSizeOptions,
  onPageSizeChange,
  paginated = true,
  sortBy,
  sortOrder,
  onSortChange,
  onRowClick,
  rowClassName,
  expandedRowIds,
  renderExpandedRow,
  framed = false,
  embedded = false,
  toolbarInHeader = false,
  className,
  tableClassName,
  testId,
}: DataTablePageProps<T>) {
  const { tx } = useUiTx();
  const scrollContainerRef = useRef<HTMLDivElement | null>(null);
  const [containerWidth, setContainerWidth] = useState(0);
  const [hScroll, setHScroll] = useState({ left: false, right: false });
  const [internalSelection, setInternalSelection] = useState<RowSelectionState>(
    {},
  );
  const isCardSurface = framed || embedded;

  useEffect(() => {
    const el = scrollContainerRef.current;
    if (!el || typeof window === "undefined") return;
    const sync = () => {
      const next = Math.floor(el.clientWidth);
      setContainerWidth((prev) => (Math.abs(prev - next) <= 1 ? prev : next));
    };
    sync();
    if (typeof ResizeObserver === "undefined") {
      window.addEventListener("resize", sync, { passive: true });
      return () => window.removeEventListener("resize", sync);
    }
    const ro = new ResizeObserver(sync);
    ro.observe(el);
    return () => ro.disconnect();
  }, []);

  const rowSelection = useMemo<RowSelectionState>(() => {
    if (selectedKeys === undefined) return internalSelection;
    const map: RowSelectionState = {};
    for (const k of selectedKeys) {
      map[k] = true;
    }
    return map;
  }, [selectedKeys, internalSelection]);

  const handleRowSelectionChange = useCallback(
    (updater: Updater<RowSelectionState>) => {
      const next =
        typeof updater === "function" ? updater(rowSelection) : updater;
      if (selectedKeys === undefined) {
        setInternalSelection(next);
      }
      if (onSelectionChange) {
        const ids = Object.keys(next).filter((k) => Boolean(next[k]));
        onSelectionChange(ids);
      }
    },
    [rowSelection, selectedKeys, onSelectionChange],
  );

  const selectedIds = useMemo(
    () => Object.keys(rowSelection).filter((k) => Boolean(rowSelection[k])),
    [rowSelection],
  );

  const clearSelection = useCallback(() => {
    handleRowSelectionChange({});
  }, [handleRowSelectionChange]);

  const [internalSort, setInternalSort] = useState<TableSortState | null>(null);
  const [internalPage, setInternalPage] = useState(1);
  const [internalPageSize, setInternalPageSize] = useState(
    pageSize ?? DEFAULT_PAGE_SIZE,
  );

  const isControlledPagination = typeof onPageChange === "function";
  const isControlledSort = typeof onSortChange === "function";
  const activeSort = useMemo<TableSortState | null>(() => {
    if (isControlledSort) {
      return sortBy && sortOrder ? { id: sortBy, order: sortOrder } : null;
    }
    if (!internalSort) return null;
    return columns.some((c) => c.id === internalSort.id) ? internalSort : null;
  }, [isControlledSort, sortBy, sortOrder, internalSort, columns]);

  const isColumnSortable = useCallback(
    (col: DataTableColumn<T>): boolean => {
      if (typeof col.sortable === "boolean") return col.sortable;
      if (isControlledPagination && !isControlledSort) return false;
      if (
        col.id === "actions" ||
        col.id === "operations" ||
        col.id === "action" ||
        col.id === "ops"
      ) {
        return false;
      }
      return extractNodeText(col.header).trim().length > 0;
    },
    [isControlledPagination, isControlledSort],
  );

  const handleHeaderSort = useCallback(
    (col: DataTableColumn<T>) => {
      if (!isColumnSortable(col)) return;
      const next = nextSortState(activeSort, col.id);
      if (isControlledSort) {
        onSortChange?.(next?.id ?? null, next?.order ?? null);
      } else {
        setInternalSort(next);
        if (!isControlledPagination) {
          setInternalPage(1);
        }
      }
    },
    [
      activeSort,
      isColumnSortable,
      isControlledPagination,
      isControlledSort,
      onSortChange,
    ],
  );

  const sortedData = useMemo(() => {
    const copy = [...data];
    if (!activeSort || isControlledSort) return copy;
    const col = columns.find((c) => c.id === activeSort.id);
    if (!col) return copy;

    const indexed = copy.map((row, index) => {
      let val: unknown;
      if (col.sortValue) {
        val = col.sortValue(row);
      } else if (col.accessorFn) {
        val = col.accessorFn(row);
      } else if (col.accessorKey) {
        val = (row as Record<string, unknown>)[col.accessorKey];
      } else {
        const direct = (row as Record<string, unknown>)[col.id];
        if (direct !== undefined && typeof direct !== "object") {
          val = direct;
        } else if (col.textValue) {
          val = col.textValue(row);
        } else if (col.cell) {
          val = extractNodeText(col.cell(row, index));
        } else {
          val = direct;
        }
      }
      return { row, index, val };
    });

    indexed.sort((a, b) => {
      const cmp = compareSortableValues(a.val, b.val, activeSort.order);
      return cmp !== 0 ? cmp : a.index - b.index;
    });

    return indexed.map((item) => item.row);
  }, [data, activeSort, isControlledSort, columns]);

  const useAutoClientPagination =
    !isControlledPagination && paginated && sortedData.length >= 20;

  const safeClientPage = useMemo(() => {
    if (!useAutoClientPagination) return 1;
    const maxPage = Math.max(
      1,
      Math.ceil(sortedData.length / Math.max(1, internalPageSize)),
    );
    return Math.min(Math.max(1, internalPage), maxPage);
  }, [useAutoClientPagination, sortedData.length, internalPage, internalPageSize]);

  const tableData = useMemo(() => {
    if (!useAutoClientPagination) return sortedData;
    const start = (safeClientPage - 1) * internalPageSize;
    return sortedData.slice(start, start + internalPageSize);
  }, [useAutoClientPagination, sortedData, safeClientPage, internalPageSize]);

  const liveContextValue = useMemo(
    () => ({
      data: data as unknown as readonly Record<string, unknown>[],
      columnIds: columns.map((c) => c.id),
    }),
    [data, columns],
  );

  const columnDefs = useMemo<ColumnDef<DataTableFeatures, T, unknown>[]>(() => {
    const defs: ColumnDef<DataTableFeatures, T, unknown>[] = [];
    if (selectable) {
      defs.push({
        id: "__select__",
        header: ({ table }) => (
          <IndeterminateCheckbox
            checked={table.getIsAllRowsSelected()}
            indeterminate={table.getIsSomeRowsSelected()}
            onChange={table.getToggleAllRowsSelectedHandler()}
            ariaLabel={tx("全选", "Select all")}
          />
        ),
        cell: ({ row }) => (
          <IndeterminateCheckbox
            checked={row.getIsSelected()}
            indeterminate={row.getIsSomeSelected()}
            onChange={row.getToggleSelectedHandler()}
            ariaLabel={tx("选择行", "Select row")}
          />
        ),
      });
    }

    for (const col of columns) {
      defs.push({
        id: col.id,
        header: () => col.header,
        accessorFn: col.accessorFn
          ? (row) => col.accessorFn?.(row)
          : col.accessorKey
            ? (row) => (row as Record<string, unknown>)[col.accessorKey!]
            : undefined,
        cell: ({ row, getValue }) => {
          if (col.cell) {
            return col.cell(row.original, row.index);
          }
          const val = getValue();
          if (val === null || val === undefined || val === "") {
            return <span className="text-muted-foreground">—</span>;
          }
          const str = String(val);
          return (
            <span className="block truncate" title={str}>
              {str}
            </span>
          );
        },
      });
    }
    return defs;
  }, [columns, selectable, tx]);

  const colMetaById = useMemo(() => {
    const map = new Map<string, DataTableColumn<T>>();
    for (const col of columns) {
      map.set(col.id, col);
    }
    return map;
  }, [columns]);

  const table = useTable(
    {
      features: dataTableFeatures,
      data: tableData,
      columns: columnDefs,
      enableRowSelection: selectable,
      getRowId: (row, index) => (getRowId ? getRowId(row, index) : String(index)),
      state: {
        rowSelection,
      },
      onRowSelectionChange: handleRowSelectionChange,
    },
    (state) => ({
      rowSelection: state.rowSelection,
    }),
  );

  const hasSelection = selectable && selectedIds.length > 0;
  const resolvedBatchActions =
    hasSelection && batchActions
      ? typeof batchActions === "function"
        ? batchActions(selectedIds, clearSelection)
        : batchActions
      : null;

  const hasHeaderToolbar = toolbarInHeader && Boolean(filters || actions);
  const showInlineToolbar = !toolbarInHeader && Boolean(filters || actions || resolvedBatchActions);
  const showBatchStrip = toolbarInHeader && Boolean(hasSelection || resolvedBatchActions);
  const effectivePage = isControlledPagination ? page : safeClientPage;
  const effectivePageSize = isControlledPagination ? pageSize : internalPageSize;
  const effectiveTotal = isControlledPagination ? total : sortedData.length;
  const effectiveOnPageChange = isControlledPagination
    ? onPageChange
    : useAutoClientPagination
      ? setInternalPage
      : undefined;
  const effectiveOnPageSizeChange = isControlledPagination
    ? onPageSizeChange
    : useAutoClientPagination
      ? (nextSize: number) => {
          setInternalPageSize(nextSize);
          setInternalPage(1);
        }
      : undefined;

  const showPagination =
    paginated &&
    typeof effectivePage === "number" &&
    typeof effectivePageSize === "number" &&
    typeof effectiveTotal === "number" &&
    typeof effectiveOnPageChange === "function" &&
    tableData.length > 0 &&
    (hasMore === true ||
      effectivePage > 1 ||
      (effectiveTotal >= 20 &&
        tableData.length >= Math.min(20, Math.max(1, effectivePageSize))));

  const rows = table.getRowModel().rows;
  const headerGroups = table.getHeaderGroups();

  const adaptiveLayout = useMemo(() => {
    const specs: AdaptiveColumnSpec[] = [];
    if (selectable) {
      specs.push({
        id: "__select__",
        width: 40,
        headerChars: 2,
        sampleP90Chars: 2,
      });
    }
    const sampleRows = tableData.slice(0, 50);
    for (const col of columns) {
      const widthPx = parsePixelWidth(col.width);
      const minWidthPx = parsePixelWidth(col.minWidth);
      const headerChars = measureVisualChars(extractNodeText(col.header)) + (isColumnSortable(col) ? 2 : 0);
      let sampleP90Chars = 0;
      if (widthPx === undefined && sampleRows.length > 0) {
        const samples: number[] = [];
        for (const row of sampleRows) {
          let raw = "";
          if (col.textValue) {
            raw = col.textValue(row) ?? "";
          } else if (col.accessorFn) {
            const v = col.accessorFn(row);
            raw = v === null || v === undefined ? "" : String(v);
          } else if (col.accessorKey) {
            const v = (row as Record<string, unknown>)[col.accessorKey];
            raw = v === null || v === undefined ? "" : String(v);
          } else {
            const v = (row as Record<string, unknown>)[col.id];
            if (typeof v === "string" || typeof v === "number") {
              raw = String(v);
            }
          }
          if (raw) {
            samples.push(measureVisualChars(raw));
          }
        }
        sampleP90Chars = percentile90(samples);
      }
      specs.push({
        id: col.id,
        width: widthPx,
        minWidth: minWidthPx,
        maxWidth: col.maxWidth,
        headerChars,
        sampleP90Chars,
        mono: col.mono,
      });
    }
    return computeAdaptiveColumnWidths(specs, containerWidth);
  }, [columns, selectable, tableData, containerWidth, isColumnSortable]);


  const syncHorizontalEdges = useCallback(() => {
    const el = scrollContainerRef.current;
    if (!el) return;
    const left = el.scrollLeft > 2;
    const right = el.scrollLeft + el.clientWidth < el.scrollWidth - 2;
    setHScroll((prev) =>
      prev.left === left && prev.right === right ? prev : { left, right },
    );
  }, []);

  useEffect(() => {
    syncHorizontalEdges();
  }, [adaptiveLayout.tableWidth, containerWidth, rows.length, syncHorizontalEdges]);

  useEffect(() => {
    const el = scrollContainerRef.current;
    if (!el || !adaptiveLayout.overflowsX) return;
    const onWheel = (ev: WheelEvent) => {
      if (!ev.shiftKey) return;
      if (el.scrollWidth <= el.clientWidth) return;
      if (Math.abs(ev.deltaY) > Math.abs(ev.deltaX)) {
        ev.preventDefault();
        el.scrollLeft += ev.deltaY;
      }
    };
    el.addEventListener("wheel", onWheel, { passive: false });
    return () => el.removeEventListener("wheel", onWheel);
  }, [adaptiveLayout.overflowsX]);

  const panHorizontal = useCallback((dir: -1 | 1) => {
    const el = scrollContainerRef.current;
    if (!el) return;
    const step = Math.max(180, Math.round(el.clientWidth * 0.45));
    el.scrollBy({ left: dir * step, behavior: "smooth" });
  }, []);

  const scrollTableToTop = useCallback(() => {
    const el = scrollContainerRef.current;
    if (!el) return;
    if (el.scrollTop > 0) {
      el.scrollTo({ top: 0, behavior: "smooth" });
      return;
    }
    const rect = el.getBoundingClientRect();
    if (rect.top < 72) {
      el.scrollIntoView({ block: "start", behavior: "smooth" });
    }
  }, []);

  const surfaceBody = (
    <>
      {showInlineToolbar && (
        <div
          className={cn(
            "flex flex-wrap items-center justify-between gap-2.5 shrink-0",
            isCardSurface ? "px-4 pt-3.5 pb-2.5" : "pb-3",
          )}
        >
          <div className="flex flex-wrap items-center gap-2 min-w-0">
            {filters}
            {hasSelection && (
              <span className="inline-flex items-center gap-1.5 rounded-md bg-primary-soft px-2 py-1 text-xs font-medium text-primary">
                {tx(
                  `已选 ${selectedIds.length} 项`,
                  `${selectedIds.length} selected`,
                )}
              </span>
            )}
            {resolvedBatchActions}
          </div>
          {actions && (
            <div className="flex flex-wrap items-center gap-2 shrink-0 ml-auto">
              {actions}
            </div>
          )}
        </div>
      )}

      {showBatchStrip && (
        <div
          className={cn(
            "flex flex-wrap items-center gap-2 shrink-0",
            isCardSurface ? "px-4 pt-3 pb-2" : "pb-2.5",
          )}
        >
          {hasSelection && (
            <span className="inline-flex items-center gap-1.5 rounded-md bg-primary-soft px-2 py-1 text-xs font-medium text-primary">
              {tx(
                `已选 ${selectedIds.length} 项`,
                `${selectedIds.length} selected`,
              )}
            </span>
          )}
          {resolvedBatchActions}
        </div>
      )}

      <div
        className={cn(
          "relative flex flex-col min-h-0",
          !isCardSurface && "flex-1",
        )}
      >
        {loading && rows.length > 0 && (
          <div className="absolute inset-0 z-20 flex items-center justify-center bg-canvas-bg/55 backdrop-blur-[2px]">
            <Loader2 className="h-5 w-5 animate-spin text-primary" />
          </div>
        )}

        {adaptiveLayout.overflowsX && hScroll.left && (
          <>
            <div
              aria-hidden="true"
              className="pointer-events-none absolute inset-y-0 left-0 z-10 w-5 bg-gradient-to-r from-card/90 to-transparent"
            />
            <button
              type="button"
              onClick={() => panHorizontal(-1)}
              aria-label={tx("向左滚动", "Scroll left")}
              className="absolute left-1 top-1.5 z-20 inline-flex h-6 w-6 items-center justify-center rounded-full mazbri-btn-tonal text-muted-foreground hover:text-foreground transition-colors cursor-pointer"
            >
              <ChevronLeft className="h-3.5 w-3.5" />
            </button>
          </>
        )}
        {adaptiveLayout.overflowsX && hScroll.right && (
          <>
            <div
              aria-hidden="true"
              className="pointer-events-none absolute inset-y-0 right-0 z-10 w-5 bg-gradient-to-l from-card/90 to-transparent"
            />
            <button
              type="button"
              onClick={() => panHorizontal(1)}
              aria-label={tx("向右滚动", "Scroll right")}
              className="absolute right-1 top-1.5 z-20 inline-flex h-6 w-6 items-center justify-center rounded-full mazbri-btn-tonal text-muted-foreground hover:text-foreground transition-colors cursor-pointer"
            >
              <ChevronRight className="h-3.5 w-3.5" />
            </button>
          </>
        )}

        <div
          ref={scrollContainerRef}
          onScroll={adaptiveLayout.overflowsX ? syncHorizontalEdges : undefined}
          data-table-scroll-container="true"
          className={cn(
            "min-h-0",
            adaptiveLayout.overflowsX
              ? "overflow-auto no-scrollbar"
              : "overflow-x-hidden overflow-y-auto",
            !isCardSurface && "flex-1",
          )}
        >
          {loading && rows.length === 0 ? (
            <div className="flex min-h-[200px] items-center justify-center gap-2 py-14 text-xs text-muted-foreground">
              <Loader2 className="h-4 w-4 animate-spin text-primary" />
              <span>{tx("加载中…", "Loading…")}</span>
            </div>
          ) : rows.length === 0 ? (
            <div className="flex min-h-[200px] items-center justify-center p-4">
              <EmptyState
                title={emptyText ?? tx("暂无数据", "No data")}
                action={emptyAction}
              />
            </div>
          ) : (
            <table
              style={
                containerWidth > 0 && adaptiveLayout.colWidths.length > 0
                  ? {
                      width: `${adaptiveLayout.tableWidth}px`,
                      tableLayout: "fixed",
                    }
                  : undefined
              }
              className={cn(
                "w-full border-separate border-spacing-0 text-xs text-foreground",
                tableClassName,
              )}
            >
              {containerWidth > 0 && adaptiveLayout.colWidths.length > 0 && (
                <colgroup>
                  {adaptiveLayout.colWidths.map((w, idx) => (
                    <col key={idx} style={{ width: `${w}px` }} />
                  ))}
                </colgroup>
              )}
              <thead className={embedded ? undefined : "sticky top-0 z-10"}>
                {headerGroups.map((headerGroup) => (
                  <tr key={headerGroup.id} className="text-muted-foreground">
                    {headerGroup.headers.map((header, headerIdx) => {
                      const colId = header.column.id;
                      const meta = colMetaById.get(colId);
                      const isSelectCol = colId === "__select__";
                      const align = meta?.align ?? "left";
                      const isFirst = headerIdx === 0;
                      const isLast = headerIdx === headerGroup.headers.length - 1;
                      const sortable = Boolean(meta && !isSelectCol && isColumnSortable(meta));
                      const colSortOrder =
                        sortable && activeSort?.id === colId ? activeSort.order : null;
                      return (
                        <th
                          key={header.id}
                          aria-sort={
                            colSortOrder === "asc"
                              ? "ascending"
                              : colSortOrder === "desc"
                                ? "descending"
                                : sortable
                                  ? "none"
                                  : undefined
                          }
                          onClick={
                            sortable && meta
                              ? () => handleHeaderSort(meta)
                              : undefined
                          }
                          style={
                            containerWidth > 0
                              ? undefined
                              : {
                                  width: isSelectCol ? 40 : meta?.width,
                                  minWidth: meta?.minWidth,
                                }
                          }
                          className={cn(
                            "group/th h-9 px-3 font-medium whitespace-nowrap select-none border-b border-border-subtle/55",
                            embedded
                              ? "bg-transparent"
                              : framed
                                ? "bg-[var(--table-thead-card-bg)]"
                                : "bg-[var(--table-thead-bg)]",
                            !isCardSurface && isFirst && "rounded-l-lg",
                            !isCardSurface && isLast && "rounded-r-lg",
                            isSelectCol && "w-10 text-center px-3",
                            !isSelectCol && align === "left" && "text-left",
                            !isSelectCol && align === "center" && "text-center",
                            !isSelectCol &&
                              align === "right" &&
                              "text-right pr-4",
                            sortable &&
                              "cursor-pointer transition-colors hover:text-foreground",
                            colSortOrder && "text-foreground",
                            meta?.headerClassName,
                          )}
                        >
                          {header.isPlaceholder ? null : sortable ? (
                            <SortableHeaderLabel
                              sortOrder={colSortOrder}
                              align={align}
                            >
                              {flexRender(
                                header.column.columnDef.header,
                                header.getContext(),
                              )}
                            </SortableHeaderLabel>
                          ) : (
                            flexRender(
                              header.column.columnDef.header,
                              header.getContext(),
                            )
                          )}
                        </th>
                      );
                    })}
                  </tr>
                ))}
              </thead>
              <tbody className="[&>tr:not(:last-child)>td]:border-b [&>tr:not(:last-child)>td]:border-border-subtle/50">
                {rows.map((row) => {
                  const selected = selectable && row.getIsSelected();
                  const expanded = Boolean(
                    renderExpandedRow && expandedRowIds?.has(row.id),
                  );
                  const cells = row.getAllCells();
                  return (
                    <React.Fragment key={row.id}>
                      <tr
                        onClick={
                          onRowClick ? () => onRowClick(row.original) : undefined
                        }
                        className={cn(
                          "group/row transition-colors hover:bg-row-hover",
                          selected && "bg-xblue-soft/65 hover:bg-xblue-soft",
                          onRowClick && "cursor-pointer",
                          rowClassName?.(row.original),
                        )}
                      >
                        {cells.map((cell) => {
                          const colId = cell.column.id;
                          const meta = colMetaById.get(colId);
                          const isSelectCol = colId === "__select__";
                          const align = meta?.align ?? "left";
                          return (
                            <td
                              key={cell.id}
                              className={cn(
                                "px-3 py-3 align-middle overflow-hidden",
                                isSelectCol && "w-10 text-center px-3",
                                !isSelectCol && align === "left" && "text-left",
                                !isSelectCol &&
                                  align === "center" &&
                                  "text-center",
                                !isSelectCol &&
                                  align === "right" &&
                                  "text-right pr-4 tabular-nums",
                                meta?.mono && "font-mono-tech tabular-nums",
                                meta?.className,
                              )}
                            >
                              {isSelectCol ||
                              colId === "__expand__" ||
                              colId === "expand" ||
                              colId === "actions" ||
                              colId === "operations" ||
                              colId === "action" ||
                              colId === "ops" ? (
                                flexRender(
                                  cell.column.columnDef.cell,
                                  cell.getContext(),
                                )
                              ) : (
                                <TableCellAutoCopy
                                  align={align}
                                  fullText={() => {
                                    if (meta?.textValue) {
                                      return meta.textValue(row.original);
                                    }
                                    if (meta?.accessorKey) {
                                      const raw = (
                                        row.original as Record<string, unknown>
                                      )[meta.accessorKey];
                                      if (
                                        typeof raw === "string" ||
                                        typeof raw === "number"
                                      ) {
                                        return String(raw);
                                      }
                                    }
                                    return undefined;
                                  }}
                                >
                                  {flexRender(
                                    cell.column.columnDef.cell,
                                    cell.getContext(),
                                  )}
                                </TableCellAutoCopy>
                              )}
                            </td>
                          );
                        })}
                      </tr>
                      {expanded && renderExpandedRow && (
                        <tr data-expanded-row="true">
                          <td
                            colSpan={cells.length}
                            className="px-4 py-2 bg-muted/20"
                          >
                            {renderExpandedRow(row.original)}
                          </td>
                        </tr>
                      )}
                    </React.Fragment>
                  );
                })}
              </tbody>
            </table>
          )}

          {showPagination && (
            <div
              className={cn(
                "sticky left-0 border-t border-border-subtle/55",
                isCardSurface ? "px-4 py-2.5" : "pt-3 pb-1",
              )}
            >
              <Pagination
                page={effectivePage!}
                pageSize={effectivePageSize!}
                total={effectiveTotal!}
                hasMore={isControlledPagination ? hasMore : undefined}
                onPageChange={(nextPage) => {
                  scrollTableToTop();
                  effectiveOnPageChange?.(nextPage);
                }}
                pageSizeOptions={pageSizeOptions}
                onPageSizeChange={
                  effectiveOnPageSizeChange
                    ? (nextSize) => {
                        scrollTableToTop();
                        effectiveOnPageSizeChange(nextSize);
                      }
                    : undefined
                }
              />
            </div>
          )}
        </div>
      </div>
    </>
  );

  return (
    <DataTableLiveContext.Provider value={liveContextValue}>
    <div
      data-testid={testId}
      className={cn("flex flex-col flex-1 min-h-0 space-y-3 min-w-0", className)}
    >
      {title && (
        <PageHeader
          title={title}
          subtitle={subtitle}
          badges={headerBadges}
          actions={headerActions}
        />
      )}

      {hasHeaderToolbar && (
        <PageHeaderActions>
          <div className="flex flex-1 flex-wrap items-center justify-between gap-2 min-w-0">
            <div className="flex flex-wrap items-center gap-2 min-w-0 empty:hidden">
              {filters}
            </div>
            <div className="flex flex-wrap items-center justify-end gap-2 ml-auto shrink-0 empty:hidden">
              {actions}
            </div>
          </div>
        </PageHeaderActions>
      )}

      {framed ? (
        <Card className="flex flex-col flex-initial min-h-0 overflow-hidden">
          {surfaceBody}
        </Card>
      ) : (
        <div className="flex flex-col flex-1 min-h-0 overflow-hidden">
          {surfaceBody}
        </div>
      )}
    </div>
    </DataTableLiveContext.Provider>
  );
}
