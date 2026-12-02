import React from "react";
import { ChevronRight } from "lucide-react";
import { cn } from "./cn";
import { InfoHint } from "./primitives";

export interface DetailFieldItem {
  readonly key?: string;
  readonly label: React.ReactNode;
  readonly value: React.ReactNode;
  /** Span across both columns in a 2-column grid (useful for long URLs, UA, descriptions). */
  readonly span?: 1 | 2;
  readonly mono?: boolean;
  /** Optional click handler turning the row into a navigable interactive item (variant="between"). */
  readonly onClick?: () => void;
  readonly className?: string;
  readonly valueClassName?: string;
}

export interface DetailSectionProps {
  title?: React.ReactNode;
  info?: React.ReactNode;
  extra?: React.ReactNode;
  children: React.ReactNode;
  /** Show a subtle top hairline separating from the previous section. */
  divider?: boolean;
  className?: string;
  testId?: string;
}

/**
 * Borderless detail section aligned with Mazbri's open crystalline-glass surface.
 * Uses clean whitespace and an optional subtle top hairline instead of boxed grids.
 */
export function DetailSection({
  title,
  info,
  extra,
  children,
  divider = false,
  className,
  testId,
}: DetailSectionProps) {
  return (
    <section
      data-testid={testId}
      className={cn(
        "space-y-2.5",
        divider && "pt-3.5 border-t border-border-subtle/55",
        className,
      )}
    >
      {(title || extra) && (
        <div className="flex items-center justify-between gap-2">
          {title && (
            <div className="inline-flex items-center gap-1.5 min-w-0">
              <h4 className="text-xs font-semibold text-foreground">{title}</h4>
              {info && <InfoHint content={info} />}
            </div>
          )}
          {extra && <div className="shrink-0">{extra}</div>}
        </div>
      )}
      {children}
    </section>
  );
}

export interface DetailKeyValueGridProps {
  items: readonly (DetailFieldItem | null | undefined | false)[];
  /**
   * - `grid`: airy 2-column borderless label-over-value layout (default for Drawers)
   * - `rows`: 4:8 left-label / left-aligned-value rows separated by ultra-light hairlines
   * - `between`: label on left, value cluster flush-right separated by ultra-light hairlines (supports clickable rows)
   */
  variant?: "grid" | "rows" | "between";
  columns?: 1 | 2 | 3;
  className?: string;
}

export function DetailKeyValueGrid({
  items,
  variant = "grid",
  columns = 2,
  className,
}: DetailKeyValueGridProps) {
  const validItems = items.filter((item): item is DetailFieldItem =>
    Boolean(item),
  );
  if (validItems.length === 0) return null;

  if (variant === "between") {
    return (
      <div className={cn("divide-y divide-border-subtle/50 text-xs", className)}>
        {validItems.map((item, idx) => {
          if (item.onClick) {
            return (
              <div key={item.key ?? idx} className="py-0.5 first:pt-0 last:pb-0">
                <button
                  type="button"
                  onClick={item.onClick}
                  className={cn(
                    "group w-full flex items-center justify-between gap-3 rounded-md px-2 py-2 -mx-2 text-left transition-colors hover:bg-hover-bg cursor-pointer",
                    item.className,
                  )}
                >
                  <span className="text-muted-foreground shrink-0">
                    {item.label}
                  </span>
                  <span
                    className={cn(
                      "inline-flex items-center gap-2 min-w-0 text-foreground",
                      item.mono && "font-mono-tech tabular-nums",
                      item.valueClassName,
                    )}
                  >
                    {item.value}
                    <ChevronRight className="h-3.5 w-3.5 shrink-0 text-muted-foreground opacity-45 group-hover:opacity-100 transition-opacity" />
                  </span>
                </button>
              </div>
            );
          }
          return (
            <div
              key={item.key ?? idx}
              className={cn(
                "flex items-center justify-between gap-3 py-2 first:pt-0.5 last:pb-0.5",
                item.className,
              )}
            >
              <span className="text-muted-foreground shrink-0">
                {item.label}
              </span>
              <span
                className={cn(
                  "min-w-0 text-right text-foreground break-words",
                  item.mono && "font-mono-tech tabular-nums",
                  item.valueClassName,
                )}
              >
                {item.value}
              </span>
            </div>
          );
        })}
      </div>
    );
  }

  if (variant === "rows") {
    return (
      <dl
        className={cn(
          "divide-y divide-border-subtle/55 text-xs",
          className,
        )}
      >
        {validItems.map((item, idx) => (
          <div
            key={item.key ?? idx}
            className={cn(
              "grid grid-cols-12 items-start gap-3 py-2 first:pt-0.5 last:pb-0.5",
              item.className,
            )}
          >
            <dt className="col-span-4 text-muted-foreground break-words">
              {item.label}
            </dt>
            <dd
              className={cn(
                "col-span-8 min-w-0 text-foreground break-words",
                item.mono && "font-mono-tech",
                item.valueClassName,
              )}
            >
              {item.value}
            </dd>
          </div>
        ))}
      </dl>
    );
  }

  return (
    <dl
      className={cn(
        "grid gap-x-6 gap-y-3.5 text-xs",
        columns === 3
          ? "grid-cols-1 sm:grid-cols-2 lg:grid-cols-3"
          : columns === 2
            ? "grid-cols-1 sm:grid-cols-2"
            : "grid-cols-1",
        className,
      )}
    >
      {validItems.map((item, idx) => (
        <div
          key={item.key ?? idx}
          className={cn(
            "min-w-0 space-y-1",
            columns === 2 && item.span === 2 && "sm:col-span-2",
            item.className,
          )}
        >
          <dt className="text-[11px] text-muted-foreground">{item.label}</dt>
          <dd
            className={cn(
              "min-w-0 text-foreground break-words leading-snug",
              item.mono && "font-mono-tech",
              item.valueClassName,
            )}
          >
            {item.value}
          </dd>
        </div>
      ))}
    </dl>
  );
}

export interface DetailActionRowItem {
  readonly key: string;
  readonly title: React.ReactNode;
  readonly description?: React.ReactNode;
  readonly control: React.ReactNode;
  readonly danger?: boolean;
}

/**
 * Soft-surface borderless action list for Drawer settings/governance controls
 * (replaces boxed bordered rows with a gentle translucent tint + subtle horizontal hairlines).
 */
export function DetailActionList({
  items,
  className,
}: {
  items: readonly (DetailActionRowItem | null | undefined | false)[];
  className?: string;
}) {
  const validItems = items.filter((item): item is DetailActionRowItem =>
    Boolean(item),
  );
  if (validItems.length === 0) return null;

  return (
    <div
      className={cn(
        "rounded-lg bg-muted/35 divide-y divide-border-subtle/55",
        className,
      )}
    >
      {validItems.map((item) => (
        <div
          key={item.key}
          className="flex items-center justify-between gap-3 px-3.5 py-2.5"
        >
          <div className="min-w-0 flex items-center gap-1.5">
            <div
              className={cn(
                "text-xs font-medium",
                item.danger ? "text-danger-fg" : "text-foreground",
              )}
            >
              {item.title}
            </div>
            {item.description && <InfoHint content={item.description} />}
          </div>
          <div className="shrink-0">{item.control}</div>
        </div>
      ))}
    </div>
  );
}
