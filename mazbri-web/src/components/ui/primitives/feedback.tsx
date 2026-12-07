import type React from "react";
import { useCallback, useEffect, useRef, useState } from "react";
import { createPortal } from "react-dom";
import {
  AlertCircle,
  AlertTriangle,
  CheckCircle2,
  Info,
  RefreshCw,
  X,
} from "lucide-react";
import {
  installMessageGuard,
  registerToastSink,
  type ToastPayload,
  type ToastVariant,
} from "@/utils/ui/message-guard";
import { cn } from "../cn";
import { useUiTx } from "../tx";
import { IconButton, type IconButtonProps } from "./buttons";
import { InfoHint, Tooltip } from "./overlays";
import { Card } from "./surfaces";

export interface RefreshButtonProps
  extends Omit<IconButtonProps, "children" | "onClick"> {
  onRefresh?: () => void;
  loading?: boolean;
  testId?: string;
}

export function RefreshButton({
  onRefresh,
  loading = false,
  size = "md",
  disabled,
  className,
  testId,
  ...props
}: RefreshButtonProps) {
  const { tx } = useUiTx();
  if (!onRefresh) return null;
  const label = props["aria-label"] ?? tx("刷新", "Refresh");
  return (
    <Tooltip content={label}>
      <IconButton
        size={size}
        onClick={onRefresh}
        disabled={Boolean(disabled || loading)}
        aria-label={label}
        data-testid={testId}
        className={cn(
          "border border-control-border bg-control-bg shadow-[0_1px_2px_rgba(15,23,42,0.04)] dark:shadow-none hover:bg-control-hover hover:border-border-hover",
          className,
        )}
        {...props}
      >
        <RefreshCw className={cn("h-3.5 w-3.5", loading && "animate-spin")} />
      </IconButton>
    </Tooltip>
  );
}

const STAT_ICON_TONE_CLASSES = {
  primary: "bg-primary-soft text-xblue",
  success: "bg-[var(--status-ok-bg)] text-[var(--status-ok-fg)]",
  warning: "bg-warning-bg text-warning-fg",
  danger: "bg-[var(--status-err-bg)] text-[var(--status-err-fg)]",
} as const;

export function StatCard({
  label,
  info,
  value,
  hint,
  icon,
  iconTone,
  testId,
  className,
}: {
  label: React.ReactNode;
  info?: React.ReactNode;
  value: React.ReactNode;
  hint?: React.ReactNode;
  icon?: React.ReactNode;
  iconTone?: keyof typeof STAT_ICON_TONE_CLASSES;
  testId?: string;
  className?: string;
}) {
  return (
    <Card
      data-testid={testId}
      className={cn(
        "p-3.5 flex flex-col justify-between gap-1.5",
        className,
      )}
    >
      <div className="flex items-center justify-between gap-2 text-xs text-muted-foreground">
        <span className="inline-flex items-center gap-1 min-w-0">
          <span className="truncate">{label}</span>
          {info && <InfoHint content={info} />}
        </span>
        {icon &&
          (iconTone ? (
            <span
              className={cn(
                "inline-flex h-7 w-7 shrink-0 items-center justify-center rounded-md",
                STAT_ICON_TONE_CLASSES[iconTone],
              )}
            >
              {icon}
            </span>
          ) : (
            <span className="shrink-0 text-muted-foreground">{icon}</span>
          ))}
      </div>
      <div className="text-xl font-semibold font-mono-tech tabular-nums tracking-tight text-foreground">
        {value}
      </div>
      <div className="text-[11px] text-muted-foreground truncate">
        {hint ?? " "}
      </div>
    </Card>
  );
}

interface ToastItem {
  id: number;
  variant: ToastVariant;
  message: string;
}

export function ToastHost() {
  const { tx } = useUiTx();
  const [items, setItems] = useState<ToastItem[]>([]);
  const nextIdRef = useRef(1);
  const timersRef = useRef<Map<number, number>>(new Map());

  const dismiss = useCallback((id: number) => {
    const timer = timersRef.current.get(id);
    if (timer !== undefined) {
      window.clearTimeout(timer);
      timersRef.current.delete(id);
    }
    setItems((prev) => prev.filter((item) => item.id !== id));
  }, []);

  useEffect(() => {
    installMessageGuard();

    const sink = (payload: ToastPayload) => {
      const id = nextIdRef.current++;
      const duration = payload.duration ?? 3000;
      setItems((prev) => {
        const next = [
          ...prev,
          { id, variant: payload.variant, message: payload.message },
        ];
        return next.slice(-5);
      });
      if (duration > 0) {
        const timer = window.setTimeout(() => {
          dismiss(id);
        }, duration);
        timersRef.current.set(id, timer);
      }
    };

    const clearSink = (variant?: ToastVariant) => {
      setItems((prev) => {
        const kept: ToastItem[] = [];
        for (const item of prev) {
          if (!variant || item.variant === variant) {
            const timer = timersRef.current.get(item.id);
            if (timer !== undefined) {
              window.clearTimeout(timer);
              timersRef.current.delete(item.id);
            }
          } else {
            kept.push(item);
          }
        }
        return kept;
      });
    };

    registerToastSink(sink, clearSink);
    return () => {
      registerToastSink(null, null);
      for (const timer of timersRef.current.values()) {
        window.clearTimeout(timer);
      }
      timersRef.current.clear();
    };
  }, [dismiss]);

  if (items.length === 0 || typeof document === "undefined") return null;

  return createPortal(
    <div
      data-slot="toast-host"
      aria-live="polite"
      className="fixed bottom-4 right-4 z-[100] flex flex-col items-end gap-2 pointer-events-none max-w-[min(24rem,calc(100vw-2rem))]"
    >
      {items.map((item) => (
        <div
          key={item.id}
          role="status"
          data-toast-variant={item.variant}
          className={cn(
            "pointer-events-auto flex items-center gap-2.5 w-auto max-w-full rounded-lg border mazbri-glass-popover px-3.5 py-2.5 text-xs text-foreground",
            item.variant === "success" && "border-success-fg/40",
            item.variant === "error" && "border-danger-fg/45",
            item.variant === "warning" && "border-warning-border",
            item.variant === "info" && "border-primary/40",
          )}
        >
          {item.variant === "success" && (
            <CheckCircle2 className="h-4 w-4 shrink-0 text-success-fg" />
          )}
          {item.variant === "error" && (
            <AlertCircle className="h-4 w-4 shrink-0 text-danger-fg" />
          )}
          {item.variant === "warning" && (
            <AlertTriangle className="h-4 w-4 shrink-0 text-warning-fg" />
          )}
          {item.variant === "info" && (
            <Info className="h-4 w-4 shrink-0 text-primary" />
          )}
          <span className="leading-snug break-words">{item.message}</span>
          <button
            type="button"
            onClick={() => dismiss(item.id)}
            aria-label={tx("关闭", "Close")}
            className="ml-1 inline-flex h-5 w-5 items-center justify-center rounded-md text-muted-foreground hover:text-foreground hover:bg-hover-bg shrink-0 cursor-pointer transition-colors"
          >
            <X className="h-3.5 w-3.5" />
          </button>
        </div>
      ))}
    </div>,
    document.body,
  );
}
