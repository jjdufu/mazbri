import type React from "react";
import { Loader2 } from "lucide-react";
import { cn } from "../cn";

export interface ButtonProps extends React.ComponentPropsWithRef<"button"> {
  variant?: "primary" | "outline" | "ghost" | "danger" | "warning" | "link";
  size?: "xs" | "sm" | "md";
  active?: boolean;
  loading?: boolean;
}

export function Button({
  variant = "primary",
  size = "md",
  active = false,
  loading = false,
  disabled,
  className,
  children,
  ...props
}: ButtonProps) {
  const isDisabled = Boolean(disabled || loading);
  return (
    <button
      disabled={isDisabled}
      className={cn(
        "inline-flex items-center justify-center gap-1.5 rounded-md font-medium whitespace-nowrap shrink-0 select-none transition-[background-color,border-color,color,box-shadow,opacity,transform] duration-150 ease-out focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-xblue/45 [&_svg]:shrink-0 disabled:pointer-events-none cursor-pointer",
        size === "xs" && "h-6 px-2 text-xs",
        size === "sm" && "h-7 px-2.5 text-xs",
        size === "md" && "h-8 px-3 text-xs",
        variant === "primary" &&
          "bg-primary text-primary-foreground border border-primary hover:bg-primary-hover enabled:active:scale-[0.98] enabled:active:shadow-[inset_0_1px_2px_rgba(0,0,0,0.18)] disabled:bg-muted disabled:text-muted-foreground disabled:border-border",
        variant === "outline" &&
          (active
            ? "border border-xblue/50 bg-xblue-soft text-xblue hover:bg-xblue-soft-hover enabled:active:scale-[0.98] disabled:opacity-45"
            : "border border-control-border bg-control-bg text-foreground shadow-[0_1px_2px_rgba(15,23,42,0.04)] dark:shadow-none hover:bg-control-hover hover:border-border-hover enabled:active:bg-active-bg enabled:active:scale-[0.98] enabled:active:shadow-none disabled:opacity-50"),
        variant === "ghost" &&
          (active
            ? "bg-xblue-soft text-xblue hover:bg-xblue-soft-hover enabled:active:scale-[0.98] disabled:opacity-45"
            : "text-foreground/75 hover:bg-hover-bg hover:text-foreground enabled:active:bg-active-bg disabled:opacity-45"),
        variant === "danger" &&
          "border border-[var(--status-err-border)] bg-[var(--status-err-bg)] text-[var(--status-err-fg)] hover:bg-[var(--status-err-bg)]/85 hover:border-danger-fg/60 enabled:active:scale-[0.98] disabled:opacity-45",
        variant === "warning" &&
          "border border-[var(--status-warn-border)] bg-[var(--status-warn-bg)] text-[var(--status-warn-fg)] hover:bg-[var(--status-warn-bg)]/85 hover:border-warning-fg/60 enabled:active:scale-[0.98] disabled:opacity-45",
        variant === "link" &&
          "bg-transparent text-xblue hover:bg-xblue-soft hover:text-xblue-hover enabled:active:bg-xblue-soft-hover disabled:opacity-45",
        className,
      )}
      {...props}
    >
      {loading && <Loader2 className="h-3.5 w-3.5 animate-spin shrink-0" />}
      {children}
    </button>
  );
}

export interface IconButtonProps
  extends React.ComponentPropsWithRef<"button"> {
  size?: "sm" | "md";
  active?: boolean;
}

export function IconButton({
  size = "md",
  active = false,
  className,
  ...props
}: IconButtonProps) {
  return (
    <button
      type="button"
      className={cn(
        "inline-flex items-center justify-center rounded-md select-none transition-[background-color,border-color,color,box-shadow,opacity] duration-150 ease-out shrink-0 focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-xblue/45 [&_svg]:shrink-0 disabled:pointer-events-none disabled:opacity-45 cursor-pointer",
        size === "sm" ? "h-7 w-7" : "h-8 w-8",
        active
          ? "bg-xblue-soft text-xblue hover:bg-xblue-soft-hover enabled:active:brightness-97"
          : "text-foreground/78 hover:text-foreground hover:bg-hover-bg enabled:active:bg-active-bg",
        className,
      )}
      {...props}
    />
  );
}

export interface ActionChipProps
  extends React.ButtonHTMLAttributes<HTMLButtonElement> {
  active?: boolean;
  size?: "xs" | "sm";
}

export function ActionChip({
  active = false,
  size = "sm",
  className,
  ...props
}: ActionChipProps) {
  return (
    <button
      type="button"
      className={cn(
        "inline-flex items-center gap-1.5 rounded-md border font-medium whitespace-nowrap shrink-0 select-none transition-[background-color,border-color,color,box-shadow,opacity] duration-150 ease-out focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-xblue/45 [&_svg]:shrink-0 disabled:pointer-events-none disabled:opacity-45 cursor-pointer",
        size === "xs" ? "h-6 px-2 text-[11px]" : "h-7 px-2.5 text-xs",
        active
          ? "border-xblue/45 bg-xblue-soft text-xblue hover:bg-xblue-soft-hover enabled:active:brightness-97"
          : "border-control-border bg-control-bg text-foreground/95 hover:bg-control-hover hover:border-border-hover hover:text-foreground enabled:active:bg-active-bg",
        className,
      )}
      {...props}
    />
  );
}
