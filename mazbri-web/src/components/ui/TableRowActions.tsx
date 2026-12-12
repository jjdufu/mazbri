import React, { useState } from "react";
import { MoreHorizontal } from "lucide-react";
import { cn } from "./cn";
import { Button, IconButton, Popover, Tooltip } from "./primitives";
import { useUiTx } from "./tx";

export interface TableRowActionItem {
  readonly key: string;
  readonly label: React.ReactNode;
  readonly icon?: React.ReactNode;
  readonly onClick: () => void;
  readonly disabled?: boolean;
  readonly disabledReason?: React.ReactNode;
  readonly loading?: boolean;
  readonly tone?: "default" | "warning" | "success" | "danger";
  readonly danger?: boolean;
  readonly testId?: string;
}

export interface TableRowActionsProps {
  /** Primary action kept directly visible in the row (e.g. "详情" / "编辑"). */
  primary?: TableRowActionItem | null;
  /** Secondary & destructive actions folded cleanly into a "…" glass popover menu. */
  secondary?: readonly (TableRowActionItem | null | undefined | false)[];
  className?: string;
}

export function TableRowActions({
  primary,
  secondary = [],
  className,
}: TableRowActionsProps) {
  const { tx } = useUiTx();
  const [menuOpen, setMenuOpen] = useState(false);

  const items = secondary.filter((item): item is TableRowActionItem =>
    Boolean(item),
  );
  const normalItems = items.filter((item) => !item.danger && item.tone !== "danger");
  const dangerItems = items.filter((item) => item.danger || item.tone === "danger");

  const renderPrimary = () => {
    if (!primary) return null;
    const btn = (
      <Button
        type="button"
        variant="link"
        size="xs"
        loading={primary.loading}
        disabled={primary.disabled}
        data-testid={primary.testId}
        onClick={(e) => {
          e.stopPropagation();
          primary.onClick();
        }}
      >
        {primary.label}
      </Button>
    );
    if (primary.disabled && primary.disabledReason) {
      return <Tooltip content={primary.disabledReason}>{btn}</Tooltip>;
    }
    return btn;
  };

  const renderMenuItem = (item: TableRowActionItem) => {
    const isDanger = Boolean(item.danger || item.tone === "danger");
    const toneClass = isDanger
      ? "text-danger-fg hover:bg-[var(--status-err-bg)]"
      : item.tone === "warning"
        ? "text-warning-fg hover:bg-[var(--status-warn-bg)]"
        : item.tone === "success"
          ? "text-success-fg hover:bg-[var(--status-ok-bg)]"
          : "text-foreground hover:bg-hover-bg";

    const btn = (
      <button
        key={item.key}
        type="button"
        role="menuitem"
        disabled={Boolean(item.disabled || item.loading)}
        data-testid={item.testId}
        onClick={(e) => {
          e.stopPropagation();
          if (item.disabled || item.loading) return;
          setMenuOpen(false);
          item.onClick();
        }}
        className={cn(
          "flex w-full items-center gap-2 rounded-md px-2.5 py-1.5 text-left text-xs font-medium whitespace-nowrap transition-colors cursor-pointer disabled:opacity-45 disabled:pointer-events-none",
          toneClass,
        )}
      >
        {item.icon && <span className="shrink-0 opacity-85">{item.icon}</span>}
        <span>{item.label}</span>
      </button>
    );

    if (item.disabled && item.disabledReason) {
      return (
        <Tooltip key={item.key} content={item.disabledReason} side="left" className="w-full">
          <span className="block w-full">{btn}</span>
        </Tooltip>
      );
    }
    return btn;
  };

  return (
    <div
      className={cn("inline-flex items-center justify-end gap-0.5", className)}
      onClick={(e) => e.stopPropagation()}
    >
      {renderPrimary()}

      {items.length > 0 && (
        <Popover
          open={menuOpen}
          onOpenChange={setMenuOpen}
          align="right"
          contentClassName="w-max min-w-[88px] max-w-[240px] p-1"
          trigger={
            <IconButton
              size="sm"
              active={menuOpen}
              aria-label={tx("更多操作", "More actions")}
              title={tx("更多操作", "More actions")}
              data-testid="row-more-actions-btn"
              onClick={(e) => {
                e.stopPropagation();
                setMenuOpen((v) => !v);
              }}
              className="h-6 w-6 text-muted-foreground hover:text-foreground"
            >
              <MoreHorizontal className="h-3.5 w-3.5" />
            </IconButton>
          }
        >
          <div role="menu" className="flex flex-col gap-0.5">
            {normalItems.map(renderMenuItem)}
            {normalItems.length > 0 && dangerItems.length > 0 && (
              <div className="my-1 border-t border-border-subtle" />
            )}
            {dangerItems.map(renderMenuItem)}
          </div>
        </Popover>
      )}
    </div>
  );
}
