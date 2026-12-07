import React, { useState } from "react";
import { Eye, EyeOff, Minus, Plus } from "lucide-react";
import { cn } from "../cn";
import { useUiTx } from "../tx";

export function Input({
  className,
  id,
  ...props
}: React.ComponentPropsWithRef<"input">) {
  const autoId = React.useId();
  return (
    <input
      id={id ?? autoId}
      className={cn(
        "flex h-8 w-full rounded-md border border-control-border bg-control-bg px-2.5 py-1 text-xs text-foreground placeholder:text-muted-foreground transition-[background-color,border-color,box-shadow,color] duration-150 hover:bg-control-hover hover:border-border-hover focus:outline-none focus:bg-card focus:border-xblue focus:ring-2 focus:ring-xblue/25 disabled:opacity-50",
        className,
      )}
      {...props}
    />
  );
}

export function PasswordInput({
  className,
  ...props
}: Omit<React.ComponentPropsWithRef<"input">, "type">) {
  const [visible, setVisible] = useState(false);
  const { tx } = useUiTx();
  const toggleLabel = visible
    ? tx("隐藏密码", "Hide password")
    : tx("显示密码", "Show password");
  return (
    <div className="relative flex items-center w-full">
      <Input
        {...props}
        type={visible ? "text" : "password"}
        className={cn("pr-9", className)}
      />
      <button
        type="button"
        tabIndex={-1}
        onClick={() => setVisible((v) => !v)}
        aria-label={toggleLabel}
        title={toggleLabel}
        className="absolute right-1.5 inline-flex h-6 w-6 items-center justify-center rounded-md text-muted-foreground hover:text-foreground hover:bg-hover-bg active:bg-active-bg cursor-pointer transition-colors"
      >
        {visible ? (
          <EyeOff className="h-3.5 w-3.5" />
        ) : (
          <Eye className="h-3.5 w-3.5" />
        )}
      </button>
    </div>
  );
}

export function NumberInput({
  value,
  onChange,
  min,
  max,
  step = 1,
  disabled,
  id,
  name,
  className,
  "aria-label": ariaLabel,
  "data-testid": testId,
}: {
  value: number;
  onChange: (next: number) => void;
  min?: number;
  max?: number;
  step?: number;
  disabled?: boolean;
  id?: string;
  name?: string;
  className?: string;
  "aria-label"?: string;
  "data-testid"?: string;
}) {
  const autoId = React.useId();
  const clamp = (n: number): number => {
    let next = n;
    if (min !== undefined && next < min) next = min;
    if (max !== undefined && next > max) next = max;
    return next;
  };

  return (
    <div
      className={cn(
        "flex w-full min-w-0 h-8 items-center rounded-md border border-control-border bg-control-bg overflow-hidden hover:bg-control-hover hover:border-border-hover focus-within:bg-card focus-within:border-xblue focus-within:ring-2 focus-within:ring-xblue/25 transition-all duration-150",
        disabled && "opacity-50 pointer-events-none",
        className,
      )}
    >
      <button
        type="button"
        tabIndex={-1}
        disabled={disabled || (min !== undefined && value <= min)}
        onClick={() => onChange(clamp(Number((value - step).toFixed(6))))}
        className="inline-flex h-full w-6 items-center justify-center text-muted-foreground hover:bg-hover-bg hover:text-foreground enabled:active:bg-active-bg disabled:opacity-35 cursor-pointer shrink-0 transition-colors"
      >
        <Minus className="h-3 w-3" />
      </button>
      <input
        id={id ?? autoId}
        name={name}
        type="number"
        aria-label={ariaLabel}
        data-testid={testId}
        disabled={disabled}
        min={min}
        max={max}
        step="any"
        value={Number.isFinite(value) ? value : 0}
        onChange={(e) => {
          const parsed = Number(e.target.value);
          if (Number.isFinite(parsed)) {
            onChange(clamp(parsed));
          }
        }}
        className="w-full min-w-0 flex-1 bg-transparent px-1 text-center text-xs font-mono-tech tabular-nums text-foreground focus:outline-none"
      />
      <button
        type="button"
        tabIndex={-1}
        disabled={disabled || (max !== undefined && value >= max)}
        onClick={() => onChange(clamp(Number((value + step).toFixed(6))))}
        className="inline-flex h-full w-6 items-center justify-center text-muted-foreground hover:bg-hover-bg hover:text-foreground enabled:active:bg-active-bg disabled:opacity-35 cursor-pointer shrink-0 transition-colors"
      >
        <Plus className="h-3 w-3" />
      </button>
    </div>
  );
}

export function Switch({
  checked,
  onCheckedChange,
  disabled,
  id,
  "aria-label": ariaLabel,
  "data-testid": testId,
}: {
  checked: boolean;
  onCheckedChange: (next: boolean) => void;
  disabled?: boolean;
  id?: string;
  "aria-label"?: string;
  "data-testid"?: string;
}) {
  return (
    <button
      id={id}
      type="button"
      role="switch"
      aria-checked={checked}
      aria-label={ariaLabel}
      data-testid={testId}
      disabled={disabled}
      onClick={() => onCheckedChange(!checked)}
      className={cn(
        "group/switch relative inline-flex h-5 w-9 shrink-0 items-center rounded-full transition-colors duration-200 focus:outline-none focus:ring-2 focus:ring-primary/40 disabled:opacity-45 disabled:pointer-events-none cursor-pointer",
        checked
          ? "bg-primary hover:bg-primary-hover"
          : "bg-[var(--switch-track-off)] hover:bg-[var(--switch-track-off-hover)]",
      )}
    >
      <span
        className={cn(
          "inline-block h-3.5 w-3.5 rounded-full bg-white shadow-[0_1px_2px_rgba(0,0,0,0.28)] transition-[transform,scale] duration-200 ease-[cubic-bezier(0.22,1,0.36,1)] group-enabled/switch:group-hover/switch:scale-106 group-enabled/switch:group-active/switch:scale-x-115 group-enabled/switch:group-active/switch:scale-y-92",
          checked ? "translate-x-4.5" : "translate-x-0.5",
        )}
      />
    </button>
  );
}

export function Textarea({
  className,
  id,
  ...props
}: React.ComponentPropsWithRef<"textarea">) {
  const autoId = React.useId();
  return (
    <textarea
      id={id ?? autoId}
      className={cn(
        "flex w-full rounded-md border border-control-border bg-control-bg px-3 py-2 text-xs text-foreground placeholder:text-muted-foreground transition-all duration-150 hover:bg-control-hover hover:border-border-hover focus:outline-none focus:bg-card focus:border-xblue focus:ring-2 focus:ring-xblue/25 disabled:opacity-50",
        className,
      )}
      {...props}
    />
  );
}
