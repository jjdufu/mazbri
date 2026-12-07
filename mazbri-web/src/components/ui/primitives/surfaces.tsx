import type React from "react";
import { cn } from "../cn";

export function AutoThemeIcon({
  className,
  ...props
}: React.SVGProps<SVGSVGElement>) {
  return (
    <svg
      viewBox="0 0 24 24"
      fill="none"
      stroke="currentColor"
      strokeWidth={1.85}
      strokeLinecap="round"
      strokeLinejoin="round"
      aria-hidden="true"
      className={cn("h-4 w-4 shrink-0", className)}
      {...props}
    >
      <path d="M12 2.2L14.8 5H19V9.2L21.8 12L19 14.8V19H14.8L12 21.8L9.2 19H5V14.8L2.2 12L5 9.2V5H9.2L12 2.2Z" />
      <path d="M9.4 15.3L12 8.3L14.6 15.3" />
      <path d="M10.25 13.35H13.75" />
    </svg>
  );
}

export function Card({
  className,
  ...props
}: React.HTMLAttributes<HTMLDivElement>) {
  return (
    <div
      className={cn(
        "rounded-lg border border-border mazbri-card text-card-foreground",
        className,
      )}
      {...props}
    />
  );
}

export interface PageHeaderProps {
  title: React.ReactNode;
  subtitle?: React.ReactNode;
  tabs?: React.ReactNode;
  badges?: React.ReactNode;
  actions?: React.ReactNode;
  className?: string;
}

export function PageHeader({
  title,
  subtitle,
  tabs,
  badges,
  actions,
  className,
}: PageHeaderProps) {
  return (
    <div
      className={cn(
        "flex flex-wrap items-center justify-between gap-x-4 gap-y-2 pb-1",
        className,
      )}
    >
      <div className="min-w-0 space-y-0.5">
        <div className="flex flex-wrap items-center gap-x-4 gap-y-1.5">
          <h1 className="text-base font-semibold tracking-tight text-foreground shrink-0">
            {title}
          </h1>
          {tabs}
          {badges}
        </div>
        {subtitle && (
          <p className="text-xs text-muted-foreground">{subtitle}</p>
        )}
      </div>
      {actions && (
        <div className="flex flex-wrap items-center justify-end gap-2 ml-auto min-w-0">
          {actions}
        </div>
      )}
    </div>
  );
}

export function EmptyState({
  title,
  action,
  className,
}: {
  title: React.ReactNode;
  action?: React.ReactNode;
  className?: string;
}) {
  return (
    <div
      className={cn(
        "py-12 px-4 text-center space-y-3",
        className,
      )}
    >
      <div className="text-xs text-muted-foreground">{title}</div>
      {action && <div className="flex justify-center">{action}</div>}
    </div>
  );
}
