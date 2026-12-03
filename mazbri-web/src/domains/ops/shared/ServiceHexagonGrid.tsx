import React from "react";
import { Tooltip, cn } from "@/components/ui";
import { useT } from "@/locales";

export type HexagonStatus = "healthy" | "degraded" | "down" | "unknown";

export interface HexagonNode {
  readonly id: string;
  readonly label: string;
  readonly shortLabel?: string;
  readonly status: HexagonStatus;
  readonly badge?: string;
  /** 节点实例数简写（如 "1/1"、"2/3"） */
  readonly meta?: string;
  readonly tooltipLines?: readonly string[];
}

export interface ServiceHexagonGridProps {
  nodes: readonly HexagonNode[];
  selectedId?: string | null;
  onSelect?: (id: string | null) => void;
  emptyText?: React.ReactNode;
  className?: string;
}

const HEX_CLIP = "polygon(50% 0%, 100% 25%, 100% 75%, 50% 100%, 0% 75%, 0% 25%)";

function shortName(name: string): string {
  return name
    .replace(/^mazbri-/, "")
    .replace(/-service$/, "")
    .replace(/-api$/, "")
    .replace(/-v\d+$/, "");
}

const STATUS_DOT_CLASS: Record<HexagonStatus, string> = {
  healthy: "bg-success-fg",
  degraded: "bg-warning-fg",
  down: "bg-danger-fg",
  unknown: "bg-muted-foreground",
};

const STATUS_BORDER_CLASS: Record<HexagonStatus, string> = {
  healthy: "bg-border group-hover:bg-border-hover",
  degraded: "bg-warning-fg/65",
  down: "bg-danger-fg/70",
  unknown: "bg-muted-foreground/45",
};

function badgeClassOf(status: HexagonStatus, active: boolean): string {
  switch (status) {
    case "healthy":
      return active
        ? "bg-xblue-soft-hover text-xblue"
        : "bg-xblue-soft text-xblue";
    case "degraded":
      return "bg-warning-bg text-warning-fg";
    case "down":
      return "bg-danger-fg/15 text-danger-fg";
    default:
      return "bg-muted text-muted-foreground";
  }
}

export function ServiceHexagonGrid({
  nodes,
  selectedId = null,
  onSelect,
  emptyText,
  className,
}: ServiceHexagonGridProps) {
  const { t } = useT();

  if (nodes.length === 0) {
    return (
      <div className="py-6 text-center text-xs text-muted-foreground">
        {emptyText ?? t("ops.services.empty")}
      </div>
    );
  }

  const legendItems: readonly { status: HexagonStatus; label: string }[] = [
    { status: "healthy", label: t("ops.components.statusName.healthy") },
    { status: "degraded", label: t("ops.components.statusName.degraded") },
    { status: "down", label: t("ops.components.statusName.down") },
    { status: "unknown", label: t("ops.components.statusName.unknown") },
  ];

  const desktopCols = Math.max(1, Math.min(nodes.length, 14));
  const fillSingleRow = nodes.length >= 10;

  return (
    <div className={cn("space-y-2.5", className)}>
      <div className="flex flex-wrap items-center gap-4 text-xs text-muted-foreground">
        {legendItems.map((item) => (
          <span key={item.status} className="inline-flex items-center gap-1.5">
            <span
              className={cn(
                "h-2 w-2 rounded-full shrink-0",
                STATUS_DOT_CLASS[item.status],
              )}
            />
            <span>{item.label}</span>
          </span>
        ))}
      </div>

      <div
        style={{ "--hex-cols": desktopCols } as React.CSSProperties}
        className={cn(
          "grid grid-cols-4 gap-1.5 py-0.5 sm:grid-cols-6 sm:gap-2",
          "lg:grid-cols-[repeat(var(--hex-cols),minmax(0,86px))]",
          fillSingleRow
            ? "lg:justify-between lg:gap-1.5 xl:gap-2"
            : "lg:justify-start lg:gap-2 xl:gap-3",
        )}
      >
        {nodes.map((node) => {
          const active = node.id === selectedId;
          const tooltipContent = node.tooltipLines?.length ? (
            <div className="space-y-0.5 text-[11px] leading-relaxed">
              {node.tooltipLines.map((line, i) => (
                <div key={i}>{line}</div>
              ))}
            </div>
          ) : (
            node.label
          );

          return (
            <Tooltip key={node.id} content={tooltipContent} side="top">
              <button
                type="button"
                onClick={() => onSelect?.(active ? null : node.id)}
                className={cn(
                  "group relative mx-auto aspect-[8/9] w-full max-w-[86px] p-0 border-0 bg-transparent cursor-pointer transition-transform duration-150 hover:-translate-y-0.5 focus-visible:outline-none",
                  active && "-translate-y-0.5",
                )}
                aria-pressed={active}
              >
                <div
                  style={{ clipPath: HEX_CLIP }}
                  className={cn(
                    "flex h-full w-full items-center justify-center transition-colors",
                    active ? "bg-xblue" : STATUS_BORDER_CLASS[node.status],
                  )}
                >
                  <div
                    style={{ clipPath: HEX_CLIP }}
                    className="relative flex h-[calc(100%-3px)] w-[calc(100%-3px)] flex-col items-center justify-center bg-card px-1 py-2.5"
                  >
                    <span
                      aria-hidden="true"
                      className={cn(
                        "pointer-events-none absolute inset-0 transition-colors",
                        active
                          ? "bg-xblue-soft"
                          : "group-hover:bg-hover-bg/80",
                      )}
                    />
                    <div className="relative z-10 flex w-full flex-col items-center justify-center gap-1">
                      <span className="inline-flex items-center gap-1 leading-none">
                        <span
                          className={cn(
                            "h-1.5 w-1.5 rounded-full shrink-0",
                            STATUS_DOT_CLASS[node.status],
                          )}
                        />
                        {node.meta && (
                          <span
                            className={cn(
                              "text-[10px] font-mono-tech tabular-nums leading-none",
                              active
                                ? "text-xblue font-semibold"
                                : "text-muted-foreground",
                            )}
                          >
                            {node.meta}
                          </span>
                        )}
                      </span>
                      <span
                        className={cn(
                          "w-full text-center text-[11px] font-semibold leading-tight text-balance line-clamp-2 break-words",
                          active ? "text-foreground" : "text-foreground",
                        )}
                      >
                        {node.shortLabel || shortName(node.label)}
                      </span>
                      {node.badge && (
                        <code
                          className={cn(
                            "max-w-[84%] truncate rounded-md px-1.5 py-0.5 text-[10px] font-medium font-mono-tech leading-none",
                            badgeClassOf(node.status, active),
                          )}
                        >
                          {node.badge}
                        </code>
                      )}
                    </div>
                  </div>
                </div>
              </button>
            </Tooltip>
          );
        })}
      </div>
    </div>
  );
}
