import type { ReactNode } from "react";
import { cn } from "@/components/ui";

export interface WorkbenchPanelHeaderProps {
  icon: ReactNode;
  title: string;
  count?: ReactNode;
  actions?: ReactNode;
  className?: string;
}

export function WorkbenchPanelHeader({
  icon,
  title,
  count,
  actions,
  className,
}: WorkbenchPanelHeaderProps) {
  return (
    <div
      className={cn(
        "flex h-9 shrink-0 items-center justify-between gap-2 px-3",
        className,
      )}
    >
      <span className="inline-flex min-w-0 items-center gap-1.5 text-xs font-semibold text-foreground">
        <span className="shrink-0 text-muted-foreground">{icon}</span>
        <span className="truncate">{title}</span>
      </span>
      <div className="flex shrink-0 items-center gap-1.5">
        {count !== undefined &&
          count !== null &&
          (typeof count === "number" || typeof count === "string" ? (
            <span className="font-mono-tech text-[11px] tabular-nums text-muted-foreground">
              {count}
            </span>
          ) : (
            count
          ))}
        {actions}
      </div>
    </div>
  );
}
