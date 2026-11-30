import React from "react";
import { cn } from "./cn";

export interface DetailFieldItem {
  readonly key?: string;
  readonly label: React.ReactNode;
  readonly value: React.ReactNode;
  /** Span across both columns in a 2-column grid (useful for long URLs, UA, descriptions). */
  readonly span?: 1 | 2;
  readonly mono?: boolean;
  readonly className?: string;
  readonly valueClassName?: string;
}

export interface DetailSectionProps {
  title?: React.ReactNode;
  extra?: React.ReactNode;
  children: React.ReactNode;
  /** Show a subtle top hairline separating from the previous section. */
  divider?: boolean;
  className?: string;
}

/**
 * Borderless detail section aligned with Mazbri's open crystalline-glass surface.
 * Uses clean whitespace and an optional subtle top hairline instead of boxed grids.
 */
export function DetailSection({
  title,
  extra,
  children,
  divider = false,
  className,
}: DetailSectionProps) {
  return (
    <section
      className={cn(
        "space-y-2.5",
        divider && "pt-4 border-t border-border-subtle/75",
        className,
      )}
    >
      {(title || extra) && (
        <div className="flex items-center justify-between gap-2">
          {title && (
            <h4 className="text-[11px] font-semibold tracking-wide text-muted-foreground">
              {title}
            </h4>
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
   * - `rows`: clean horizontal key-value rows separated only by ultra-light hairlines (no outer box, no vertical lines)
   */
  variant?: "grid" | "rows";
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

  if (variant === "rows") {
    return (
      <dl
        className={cn(
          "divide-y divide-border-subtle/60 text-xs",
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
        "rounded-lg bg-muted/35 divide-y divide-border-subtle/65",
        className,
      )}
    >
      {validItems.map((item) => (
        <div
          key={item.key}
          className="flex items-center justify-between gap-3 px-3.5 py-2.5"
        >
          <div className="min-w-0 space-y-0.5">
            <div
              className={cn(
                "text-xs font-medium",
                item.danger ? "text-danger-fg" : "text-foreground",
              )}
            >
              {item.title}
            </div>
            {item.description && (
              <div className="text-[11px] text-muted-foreground">
                {item.description}
              </div>
            )}
          </div>
          <div className="shrink-0">{item.control}</div>
        </div>
      ))}
    </div>
  );
}

export interface MetricStripItem {
  readonly key: string;
  readonly label: React.ReactNode;
  readonly value: React.ReactNode;
  readonly hint?: React.ReactNode;
  readonly mono?: boolean;
  readonly tone?: "default" | "primary" | "success" | "warning" | "danger";
}

export interface MetricStripProps {
  items: readonly (MetricStripItem | null | undefined | false)[];
  actions?: React.ReactNode;
  className?: string;
  testId?: string;
}

const METRIC_TONE_CLASS: Record<
  NonNullable<MetricStripItem["tone"]>,
  string
> = {
  default: "text-foreground",
  primary: "text-primary",
  success: "text-success-fg",
  warning: "text-warning-fg",
  danger: "text-danger-fg",
};

/**
 * Borderless horizontal KPI strip separated by ultra-light hairlines instead of nested card boxes.
 */
export function MetricStrip({
  items,
  actions,
  className,
  testId,
}: MetricStripProps) {
  const validItems = items.filter((item): item is MetricStripItem =>
    Boolean(item),
  );
  if (validItems.length === 0) return null;

  return (
    <div
      data-testid={testId}
      className={cn(
        "flex flex-wrap items-center justify-between gap-4 rounded-xl bg-muted/30 px-4 py-3.5",
        className,
      )}
    >
      <div className="flex flex-1 flex-wrap items-stretch gap-y-3 min-w-0">
        {validItems.map((item, idx) => (
          <div
            key={item.key}
            className={cn(
              "min-w-[132px] flex-1 space-y-1 pr-5",
              idx > 0 && "sm:border-l sm:border-border-subtle/75 sm:pl-5",
            )}
          >
            <div className="text-[11px] font-medium text-muted-foreground">
              {item.label}
            </div>
            <div
              className={cn(
                "text-base font-semibold tracking-tight leading-snug",
                item.mono !== false && "font-mono-tech tabular-nums",
                METRIC_TONE_CLASS[item.tone ?? "default"],
              )}
            >
              {item.value}
            </div>
            {item.hint && (
              <div className="text-[11px] text-muted-foreground leading-tight">
                {item.hint}
              </div>
            )}
          </div>
        ))}
      </div>
      {actions && (
        <div className="flex flex-wrap items-center gap-2 shrink-0">
          {actions}
        </div>
      )}
    </div>
  );
}

export interface DetailFormSectionProps {
  title: React.ReactNode;
  titleExtra?: React.ReactNode;
  divider?: boolean;
  children: React.ReactNode;
  className?: string;
  testId?: string;
}

/**
 * Full-width flat configuration section: 200px left section title + right content area.
 * Separated only by a subtle top hairline (no nested card boxes, no vertical sub-tabs).
 */
export function DetailFormSection({
  title,
  titleExtra,
  divider = false,
  children,
  className,
  testId,
}: DetailFormSectionProps) {
  return (
    <section
      data-testid={testId}
      className={cn(
        "grid grid-cols-1 gap-x-8 gap-y-3 md:grid-cols-[200px_minmax(0,1fr)] items-start",
        divider && "pt-6 border-t border-border-subtle/75",
        className,
      )}
    >
      <div className="flex items-center gap-1.5 pt-1 min-w-0">
        <h3 className="text-xs font-semibold text-foreground leading-snug">
          {title}
        </h3>
        {titleExtra && <div className="shrink-0">{titleExtra}</div>}
      </div>
      <div className="min-w-0 space-y-3.5">{children}</div>
    </section>
  );
}

export interface FormFieldRowProps {
  label: React.ReactNode;
  htmlFor?: string;
  required?: boolean;
  align?: "center" | "start";
  /** Optional unit suffix rendered inline immediately after the control(s). */
  unit?: React.ReactNode;
  children: React.ReactNode;
  className?: string;
}

/**
 * Compact horizontal form row: fixed 128px single-line label followed by intrinsic-width controls
 * and an optional trailing unit suffix.
 */
export function FormFieldRow({
  label,
  htmlFor,
  required = false,
  align = "center",
  unit,
  children,
  className,
}: FormFieldRowProps) {
  return (
    <div
      className={cn(
        "flex flex-wrap gap-x-4 gap-y-1.5 min-w-0",
        align === "start" ? "items-start" : "items-center",
        className,
      )}
    >
      <label
        htmlFor={htmlFor}
        className={cn(
          "w-32 shrink-0 whitespace-nowrap text-xs text-muted-foreground leading-snug",
          align === "start" && "pt-1.5",
        )}
      >
        <span>{label}</span>
        {required && (
          <span aria-hidden="true" className="ml-0.5 text-danger-fg">
            *
          </span>
        )}
      </label>
      <div className="flex flex-1 flex-wrap items-center gap-x-2.5 gap-y-2 min-w-0">
        {children}
        {unit && (
          <span className="shrink-0 whitespace-nowrap text-xs text-muted-foreground">
            {unit}
          </span>
        )}
      </div>
    </div>
  );
}
