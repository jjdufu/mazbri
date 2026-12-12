import React, { useEffect, useState } from "react";
import { AlertCircle, BarChart3, ChevronDown, ChevronUp, Loader2 } from "lucide-react";
import { Card, InfoHint, cn } from "@/components/ui";
import { useT } from "@/locales";

function readStoredCollapsed(
  storageKey: string | undefined,
  fallback: boolean,
): boolean {
  if (!storageKey || typeof localStorage === "undefined") return fallback;
  try {
    const raw = localStorage.getItem(storageKey);
    if (raw === "1") return true;
    if (raw === "0") return false;
  } catch {
    // Ignore storage errors in restricted contexts.
  }
  return fallback;
}

export interface ChartCardProps {
  title: React.ReactNode;
  unit?: React.ReactNode;
  icon?: React.ReactNode;
  info?: React.ReactNode;
  extra?: React.ReactNode;
  loading?: boolean;
  error?: string | null;
  empty?: boolean;
  emptyIcon?: React.ReactNode;
  emptyText?: React.ReactNode;
  height?: number | string;
  borderless?: boolean;
  compact?: boolean;
  collapsible?: boolean;
  collapsed?: boolean;
  defaultCollapsed?: boolean;
  storageKey?: string;
  onCollapsedChange?: (collapsed: boolean) => void;
  headerClassName?: string;
  className?: string;
  bodyClassName?: string;
  testId?: string;
  children: React.ReactNode;
}

export function ChartCard({
  title,
  unit,
  icon,
  info,
  extra,
  loading = false,
  error = null,
  empty = false,
  emptyIcon,
  emptyText,
  height = 220,
  borderless = false,
  compact = false,
  collapsible = false,
  collapsed,
  defaultCollapsed = false,
  storageKey,
  onCollapsedChange,
  headerClassName,
  className,
  bodyClassName,
  testId,
  children,
}: ChartCardProps) {
  const { t } = useT();
  const resolvedEmptyText = emptyText ?? t("ops.charts.empty");
  const styleHeight = typeof height === "number" ? `${height}px` : height;

  const isControlledCollapse = collapsed !== undefined;
  const [internalCollapsed, setInternalCollapsed] = useState<boolean>(() =>
    readStoredCollapsed(storageKey, defaultCollapsed),
  );

  useEffect(() => {
    if (isControlledCollapse) return;
    setInternalCollapsed(readStoredCollapsed(storageKey, defaultCollapsed));
  }, [isControlledCollapse, storageKey, defaultCollapsed]);

  const isCollapsed = collapsible
    ? isControlledCollapse
      ? Boolean(collapsed)
      : internalCollapsed
    : false;

  const toggleCollapsed = () => {
    const next = !isCollapsed;
    if (!isControlledCollapse) {
      setInternalCollapsed(next);
      if (storageKey && typeof localStorage !== "undefined") {
        try {
          localStorage.setItem(storageKey, next ? "1" : "0");
        } catch {
          // Ignore storage errors in restricted contexts.
        }
      }
    }
    onCollapsedChange?.(next);
  };

  const toggleLabel = isCollapsed
    ? t("ops.charts.expand")
    : t("ops.charts.collapse");

  const content = (
    <>
      <div
        className={cn(
          "flex flex-wrap items-center justify-between gap-2 shrink-0",
          compact
            ? isCollapsed
              ? "px-3.5 py-2"
              : "px-3.5 pt-2.5 pb-0.5"
            : isCollapsed
              ? "px-4 py-2.5"
              : icon
                ? "px-4 pt-4 pb-2"
                : "px-4 pt-3.5 pb-1",
          headerClassName,
        )}
      >
        <div
          className={cn(
            "flex items-center min-w-0 font-semibold text-foreground",
            icon ? "gap-2 text-sm" : "gap-1.5 text-xs",
          )}
        >
          {icon && <span className="shrink-0 text-xblue">{icon}</span>}
          <h3 className={cn("truncate", icon ? "text-sm font-semibold" : "text-xs font-semibold")}>
            {title}
          </h3>
          {unit && (
            <span className="text-[11px] font-normal text-muted-foreground shrink-0">
              {unit}
            </span>
          )}
          {info && <InfoHint content={info} />}
        </div>
        {(extra || collapsible) && (
          <div className="flex items-center gap-2 shrink-0 text-xs text-muted-foreground">
            {extra}
            {collapsible && (
              <button
                type="button"
                onClick={toggleCollapsed}
                aria-expanded={!isCollapsed}
                aria-label={toggleLabel}
                title={toggleLabel}
                className="inline-flex h-6 w-6 items-center justify-center rounded-md text-muted-foreground hover:bg-hover-bg hover:text-foreground transition-colors cursor-pointer"
              >
                {isCollapsed ? (
                  <ChevronDown className="h-3.5 w-3.5" />
                ) : (
                  <ChevronUp className="h-3.5 w-3.5" />
                )}
              </button>
            )}
          </div>
        )}
      </div>

      {!isCollapsed && (
        <div
          className={cn(
            "relative",
            compact ? "px-2.5 pb-2 pt-0.5" : "p-3",
            bodyClassName,
          )}
        >
          {error ? (
            <div
              style={{ height: styleHeight }}
              className="flex flex-col items-center justify-center gap-2 text-center text-xs text-danger-fg"
            >
              <AlertCircle className="h-5 w-5 shrink-0 opacity-80" />
              <span>{error}</span>
            </div>
          ) : loading && empty ? (
            <div
              style={{ height: styleHeight }}
              className="flex items-center justify-center gap-2 text-xs text-muted-foreground"
            >
              <Loader2 className="h-4 w-4 animate-spin text-primary" />
              <span>{t("layout.loading")}</span>
            </div>
          ) : empty ? (
            <div
              style={{ height: styleHeight }}
              className="flex flex-col items-center justify-center gap-2 text-center text-xs text-muted-foreground"
            >
              {emptyIcon ?? <BarChart3 className="h-4 w-4 opacity-45" />}
              <span>{resolvedEmptyText}</span>
            </div>
          ) : (
            <div className="relative">
              {loading && (
                <div className="absolute inset-0 z-10 flex items-center justify-center rounded-md bg-card/65 backdrop-blur-[2px]">
                  <Loader2 className="h-4 w-4 animate-spin text-primary" />
                </div>
              )}
              {children}
            </div>
          )}
        </div>
      )}
    </>
  );

  if (borderless) {
    return (
      <div
        data-testid={testId}
        className={cn(
          "rounded-lg border border-border mazbri-card text-card-foreground overflow-hidden",
          className,
        )}
      >
        {content}
      </div>
    );
  }

  return (
    <Card data-testid={testId} className={cn("overflow-hidden", className)}>
      {content}
    </Card>
  );
}
