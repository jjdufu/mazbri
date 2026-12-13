import { useEffect, useRef, type ReactNode } from "react";
import { ChevronLeft, ChevronRight } from "lucide-react";
import { cn } from "../cn";
import { useUiTx } from "../tx";
import { Button } from "./buttons";
import { Select, type SelectOptionItem } from "./select";

export interface TabOption<K extends string = string> {
  readonly key: K;
  readonly label: ReactNode;
  readonly icon?: ReactNode;
  readonly count?: number;
  readonly disabled?: boolean;
  readonly testId?: string;
}

export type TabsVariant = "default" | "inline";
export type TabsAlign = "left" | "right";

export function Tabs<K extends string>({
  items,
  value,
  onChange,
  variant = "default",
  align = "left",
  className,
}: {
  items: readonly TabOption<K>[];
  value: K;
  onChange: (next: K) => void;
  variant?: TabsVariant;
  align?: TabsAlign;
  className?: string;
}) {
  const isInline = variant === "inline";
  const isRight = align === "right";
  const listRef = useRef<HTMLDivElement>(null);

  useEffect(() => {
    const host = listRef.current;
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

  return (
    <div
      ref={listRef}
      role="tablist"
      className={cn(
        isInline
          ? "no-scrollbar inline-flex max-w-full items-center gap-1 overflow-x-auto"
          : "no-scrollbar flex items-center gap-1 border-b border-border-subtle overflow-x-auto",
        isRight && (isInline ? "ml-auto justify-end" : "justify-end"),
        className,
      )}
    >
      {items.map((item) => {
        const active = item.key === value;
        return (
          <button
            key={item.key}
            type="button"
            role="tab"
            aria-selected={active}
            disabled={item.disabled}
            data-testid={item.testId}
            onClick={() => onChange(item.key)}
            className={cn(
              "inline-flex items-center gap-1.5 rounded-t-md border-b-2 text-xs font-medium whitespace-nowrap shrink-0 select-none transition-[background-color,border-color,color,opacity] duration-150 disabled:opacity-40 disabled:pointer-events-none cursor-pointer -mb-px [&_svg]:transition-colors",
              isInline ? "px-2.5 py-1.5" : "px-2.5 py-2",
              active
                ? "border-xblue text-xblue font-semibold"
                : "border-transparent text-muted-foreground hover:text-foreground hover:bg-nav-hover-bg hover:border-border-hover hover:[&_svg]:text-xblue",
            )}
          >
            {item.icon}
            <span>{item.label}</span>
            {typeof item.count === "number" && (
              <span
                className={cn(
                  "rounded-full px-1.5 py-0.2 text-[10px] font-mono-tech tabular-nums",
                  active
                    ? "bg-primary-soft text-primary"
                    : "bg-muted text-muted-foreground",
                )}
              >
                {item.count}
              </span>
            )}
          </button>
        );
      })}
    </div>
  );
}

export function SegmentedControl<K extends string>({
  items,
  value,
  onChange,
  size = "md",
  fullWidth = false,
  className,
}: {
  items: readonly TabOption<K>[];
  value: K;
  onChange: (next: K) => void;
  size?: "sm" | "md";
  fullWidth?: boolean;
  className?: string;
}) {
  return (
    <div
      role="tablist"
      className={cn(
        "inline-flex items-center gap-0.5 rounded-md bg-muted/85 p-0.5",
        size === "sm" ? "h-7" : "h-8",
        className,
      )}
    >
      {items.map((item) => {
        const active = item.key === value;
        return (
          <button
            key={item.key}
            type="button"
            role="tab"
            aria-selected={active}
            disabled={item.disabled}
            data-testid={item.testId}
            onClick={() => onChange(item.key)}
            className={cn(
              "inline-flex h-full items-center justify-center gap-1 rounded-md text-xs whitespace-nowrap select-none transition-[background-color,color,box-shadow,opacity] duration-150 ease-out disabled:opacity-40 cursor-pointer [&_svg]:transition-colors",
              fullWidth ? "flex-1 min-w-0 px-1.5" : "shrink-0 px-2.5",
              active
                ? "bg-card text-foreground font-semibold shadow-[0_1px_2px_rgba(15,23,42,0.08)] dark:bg-control-hover [&_svg]:text-xblue"
                : "font-medium text-muted-foreground hover:text-foreground hover:bg-nav-hover-bg enabled:active:bg-active-bg hover:[&_svg]:text-xblue",
            )}
          >
            {item.icon}
            <span>{item.label}</span>
            {typeof item.count === "number" && (
              <span className="text-[10px] font-mono-tech tabular-nums opacity-85">
                {item.count}
              </span>
            )}
          </button>
        );
      })}
    </div>
  );
}

export const DEFAULT_PAGE_SIZE = 20;
export const DEFAULT_PAGE_SIZE_OPTIONS = [20, 50, 100] as const;

export function Pagination({
  page,
  pageSize,
  total,
  hasMore,
  onPageChange,
  pageSizeOptions = DEFAULT_PAGE_SIZE_OPTIONS,
  onPageSizeChange,
  className,
}: {
  page: number;
  pageSize: number;
  total: number;
  hasMore?: boolean;
  onPageChange: (nextPage: number) => void;
  pageSizeOptions?: readonly number[];
  onPageSizeChange?: (nextPageSize: number) => void;
  className?: string;
}) {
  const { tx } = useUiTx();
  const safeSize = Math.max(1, pageSize);
  const totalPages = Math.max(1, Math.ceil(total / safeSize));
  const formattedTotal = total.toLocaleString();
  const hasMoreMode = hasMore === true;
  const approxTotal = Math.max(total - 1, page * safeSize).toLocaleString();

  if (total < 20 && !hasMoreMode && page <= 1) return null;

  const sizeItems: SelectOptionItem[] | null =
    pageSizeOptions && onPageSizeChange
      ? pageSizeOptions.map((n) => ({
          value: String(n),
          label: tx(`${n} 条/页`, `${n} / page`),
          text: tx(`${n} 条/页`, `${n} / page`),
        }))
      : null;

  const nextDisabled = hasMore !== undefined ? !hasMore : page >= totalPages;

  return (
    <div
      className={cn(
        "flex flex-wrap items-center justify-between gap-2 text-xs text-muted-foreground",
        className,
      )}
    >
      <span className="tabular-nums">
        {hasMoreMode
          ? tx(
              `共 ${approxTotal}+ 条 · 第 ${page} 页`,
              `${approxTotal}+ items · Page ${page}`,
            )
          : tx(
              `共 ${formattedTotal} 条 · 第 ${page} / ${totalPages} 页`,
              `${formattedTotal} items · Page ${page} of ${totalPages}`,
            )}
      </span>
      <div className="flex items-center gap-1.5">
        {sizeItems && onPageSizeChange && (
          <Select
            value={String(pageSize)}
            options={sizeItems}
            onChange={(e) => {
              const nextSize = Number(e.target.value);
              if (Number.isFinite(nextSize) && nextSize > 0) {
                onPageSizeChange(nextSize);
              }
            }}
            aria-label={tx("每页条数", "Page size")}
            className="w-26"
          />
        )}
        <Button
          type="button"
          variant="outline"
          size="md"
          disabled={page <= 1}
          onClick={() => onPageChange(page - 1)}
        >
          <ChevronLeft className="h-3.5 w-3.5" />
          {tx("上一页", "Prev")}
        </Button>
        <Button
          type="button"
          variant="outline"
          size="md"
          disabled={nextDisabled}
          onClick={() => onPageChange(page + 1)}
        >
          {tx("下一页", "Next")}
          <ChevronRight className="h-3.5 w-3.5" />
        </Button>
      </div>
    </div>
  );
}
