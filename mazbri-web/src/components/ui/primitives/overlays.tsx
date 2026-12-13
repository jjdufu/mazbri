import type React from "react";
import { useCallback, useEffect, useLayoutEffect, useRef, useState } from "react";
import { createPortal } from "react-dom";
import { AlertTriangle, Info, X } from "lucide-react";
import { cn } from "../cn";
import { useUiTx } from "../tx";
import { Button, IconButton } from "./buttons";
import { Card } from "./surfaces";

function useOverlayEscapeAndLock(open: boolean, onClose: () => void): void {
  useEffect(() => {
    if (!open || typeof document === "undefined") return;
    const prevOverflow = document.body.style.overflow;
    document.body.style.overflow = "hidden";
    const onKey = (ev: KeyboardEvent) => {
      if (ev.key === "Escape") {
        ev.stopPropagation();
        onClose();
      }
    };
    window.addEventListener("keydown", onKey);
    return () => {
      document.body.style.overflow = prevOverflow;
      window.removeEventListener("keydown", onKey);
    };
  }, [open, onClose]);
}

function useScrollEdges(open: boolean) {
  const ref = useRef<HTMLDivElement | null>(null);
  const [edges, setEdges] = useState({ top: false, bottom: false });

  const update = useCallback(() => {
    const el = ref.current;
    if (!el) return;
    const top = el.scrollTop > 2;
    const bottom = el.scrollHeight - el.clientHeight - el.scrollTop > 2;
    setEdges((prev) =>
      prev.top === top && prev.bottom === bottom ? prev : { top, bottom },
    );
  }, []);

  useEffect(() => {
    if (!open) {
      setEdges({ top: false, bottom: false });
      return;
    }
    const rafId = requestAnimationFrame(() => update());
    const el = ref.current;
    let ro: ResizeObserver | null = null;
    if (typeof ResizeObserver !== "undefined" && el) {
      ro = new ResizeObserver(() => update());
      ro.observe(el);
    }
    window.addEventListener("resize", update);
    return () => {
      cancelAnimationFrame(rafId);
      ro?.disconnect();
      window.removeEventListener("resize", update);
    };
  }, [open, update]);

  return { ref, edges, onScroll: update };
}

const MODAL_SIZE_CLASSES = {
  xs: "max-w-[380px]",
  sm: "max-w-[440px]",
  md: "max-w-[560px]",
  lg: "max-w-[740px]",
} as const;

const DRAWER_SIZE_CLASSES = {
  sm: "max-w-[460px]",
  md: "max-w-[580px]",
  lg: "max-w-[760px]",
} as const;

export function Modal({
  open,
  onClose,
  title,
  subtitle,
  footer,
  children,
  size = "md",
  closeOnBackdrop = true,
  testId,
  closeTestId,
}: {
  open: boolean;
  onClose: () => void;
  title: React.ReactNode;
  subtitle?: React.ReactNode;
  footer?: React.ReactNode;
  children: React.ReactNode;
  size?: "xs" | "sm" | "md" | "lg";
  closeOnBackdrop?: boolean;
  testId?: string;
  closeTestId?: string;
}) {
  const { tx } = useUiTx();
  useOverlayEscapeAndLock(open, onClose);
  const scroll = useScrollEdges(open);
  if (!open || typeof document === "undefined") return null;

  return createPortal(
    <div
      role="dialog"
      aria-modal="true"
      data-slot="modal"
      data-testid={testId}
      onMouseDown={(e) => {
        if (closeOnBackdrop && e.target === e.currentTarget) onClose();
      }}
      className="fixed inset-0 z-50 flex items-center justify-center mazbri-glass-backdrop mazbri-backdrop-enter p-4"
    >
      <Card
        className={cn(
          "w-full max-h-[88vh] rounded-lg flex flex-col overflow-hidden mazbri-glass-dialog mazbri-modal-enter",
          MODAL_SIZE_CLASSES[size],
        )}
      >
        <div
          className={cn(
            "flex items-start justify-between gap-3 px-5 pt-4 pb-2.5 shrink-0 transition-colors",
            scroll.edges.top && "border-b border-border-subtle/55",
          )}
        >
          <div className="min-w-0 space-y-0.5">
            <div className="text-sm font-semibold flex items-center gap-2 min-w-0 truncate text-foreground">
              {title}
            </div>
            {subtitle && (
              <div className="text-xs text-muted-foreground truncate">
                {subtitle}
              </div>
            )}
          </div>
          <IconButton
            size="sm"
            onClick={onClose}
            data-testid={closeTestId}
            aria-label={tx("关闭", "Close")}
            title={tx("关闭", "Close")}
          >
            <X className="h-4 w-4" />
          </IconButton>
        </div>
        <div
          ref={scroll.ref}
          onScroll={scroll.onScroll}
          className="flex-1 overflow-y-auto px-5 py-3 space-y-4 text-xs"
        >
          {children}
        </div>
        {footer && (
          <div
            className={cn(
              "flex items-center justify-end gap-2 px-5 pt-2.5 pb-4 shrink-0 transition-colors",
              scroll.edges.bottom && "border-t border-border-subtle/55",
            )}
          >
            {footer}
          </div>
        )}
      </Card>
    </div>,
    document.body,
  );
}

export function Drawer({
  open,
  onClose,
  title,
  subtitle,
  footer,
  children,
  size = "md",
  closeOnBackdrop = true,
  testId,
  closeTestId,
  closeAriaLabel,
}: {
  open: boolean;
  onClose: () => void;
  title: React.ReactNode;
  subtitle?: React.ReactNode;
  footer?: React.ReactNode;
  children: React.ReactNode;
  size?: "sm" | "md" | "lg";
  closeOnBackdrop?: boolean;
  testId?: string;
  closeTestId?: string;
  closeAriaLabel?: string;
}) {
  const { tx } = useUiTx();
  useOverlayEscapeAndLock(open, onClose);
  const scroll = useScrollEdges(open);
  if (!open || typeof document === "undefined") return null;
  const closeLabel = closeAriaLabel ?? tx("关闭", "Close");

  return createPortal(
    <div
      role="dialog"
      aria-modal="true"
      data-slot="drawer"
      data-testid={testId}
      onMouseDown={(e) => {
        if (closeOnBackdrop && e.target === e.currentTarget) onClose();
      }}
      className="fixed inset-0 z-50 flex justify-end mazbri-glass-backdrop mazbri-backdrop-enter"
    >
      <div
        className={cn(
          "w-full h-full mazbri-glass-dialog mazbri-drawer-enter text-card-foreground border-l flex flex-col",
          DRAWER_SIZE_CLASSES[size],
        )}
      >
        <div
          className={cn(
            "flex items-start justify-between gap-3 px-5 pt-4 pb-2.5 shrink-0 transition-colors",
            scroll.edges.top && "border-b border-border-subtle/55",
          )}
        >
          <div className="min-w-0 space-y-0.5">
            <div className="text-sm font-semibold flex items-center gap-2 min-w-0 truncate text-foreground">
              {title}
            </div>
            {subtitle && (
              <div className="text-xs text-muted-foreground truncate">
                {subtitle}
              </div>
            )}
          </div>
          <IconButton
            size="sm"
            onClick={onClose}
            data-testid={closeTestId}
            aria-label={closeLabel}
            title={closeLabel}
          >
            <X className="h-4 w-4" />
          </IconButton>
        </div>
        <div
          ref={scroll.ref}
          onScroll={scroll.onScroll}
          className="flex-1 overflow-y-auto px-5 py-3 space-y-3 text-xs"
        >
          {children}
        </div>
        {footer && (
          <div
            className={cn(
              "flex items-center justify-end gap-2 px-5 pt-2.5 pb-4 shrink-0 transition-colors",
              scroll.edges.bottom && "border-t border-border-subtle/55",
            )}
          >
            {footer}
          </div>
        )}
      </div>
    </div>,
    document.body,
  );
}

export interface PopoverProps {
  open: boolean;
  onOpenChange: (open: boolean) => void;
  trigger: React.ReactNode;
  children: React.ReactNode;
  align?: "left" | "right";
  matchTriggerWidth?: boolean;
  anchorRef?: React.RefObject<HTMLElement | null>;
  className?: string;
  contentClassName?: string;
  contentTestId?: string;
}

export function Popover({
  open,
  onOpenChange,
  trigger,
  children,
  align = "right",
  matchTriggerWidth = false,
  anchorRef,
  className,
  contentClassName,
  contentTestId,
}: PopoverProps) {
  const rootRef = useRef<HTMLDivElement | null>(null);
  const contentRef = useRef<HTMLDivElement | null>(null);
  const [coords, setCoords] = useState<{
    top: number;
    left?: number;
    right?: number;
    triggerWidth: number;
    maxWidth: number;
  } | null>(null);

  const updateCoords = useCallback(() => {
    const el = anchorRef?.current ?? rootRef.current;
    if (!el || typeof window === "undefined") return;
    const rect = el.getBoundingClientRect();
    const contentEl = contentRef.current;
    const contentHeight = contentEl?.offsetHeight ?? 0;
    const contentWidth = contentEl?.offsetWidth ?? 0;
    const triggerWidth = Math.round(rect.width);
    const maxWidth = Math.max(triggerWidth, Math.round(window.innerWidth - 16));

    let top = Math.round(rect.bottom + 6);
    if (contentHeight > 0 && top + contentHeight > window.innerHeight - 8) {
      const flipped = Math.round(rect.top - contentHeight - 6);
      top =
        flipped >= 8
          ? flipped
          : Math.max(8, Math.round(window.innerHeight - contentHeight - 8));
    }

    if (align === "right") {
      const maxRight =
        contentWidth > 0 ? Math.max(8, window.innerWidth - contentWidth - 8) : Infinity;
      const right = Math.min(
        maxRight,
        Math.max(8, Math.round(window.innerWidth - rect.right)),
      );
      setCoords((prev) =>
        prev &&
        prev.top === top &&
        prev.right === right &&
        prev.left === undefined &&
        prev.triggerWidth === triggerWidth &&
        prev.maxWidth === maxWidth
          ? prev
          : { top, right, triggerWidth, maxWidth },
      );
    } else {
      const maxLeft =
        contentWidth > 0 ? Math.max(8, window.innerWidth - contentWidth - 8) : Infinity;
      const left = Math.min(maxLeft, Math.max(8, Math.round(rect.left)));
      setCoords((prev) =>
        prev &&
        prev.top === top &&
        prev.left === left &&
        prev.right === undefined &&
        prev.triggerWidth === triggerWidth &&
        prev.maxWidth === maxWidth
          ? prev
          : { top, left, triggerWidth, maxWidth },
      );
    }
  }, [align, anchorRef]);

  const coordsMounted = coords !== null;

  useLayoutEffect(() => {
    if (!open) {
      setCoords(null);
      return;
    }
    updateCoords();
  }, [open, coordsMounted, updateCoords]);

  useEffect(() => {
    if (!open) return;
    const rafId = requestAnimationFrame(() => updateCoords());
    let ro: ResizeObserver | null = null;
    if (typeof ResizeObserver !== "undefined" && contentRef.current) {
      ro = new ResizeObserver(() => updateCoords());
      ro.observe(contentRef.current);
    }
    const onDown = (ev: MouseEvent) => {
      const target = ev.target as Node | null;
      if (
        target &&
        !rootRef.current?.contains(target) &&
        !contentRef.current?.contains(target)
      ) {
        onOpenChange(false);
      }
    };
    const onKey = (ev: KeyboardEvent) => {
      if (ev.key === "Escape") {
        ev.stopPropagation();
        onOpenChange(false);
      }
    };
    const onViewportChange = () => updateCoords();
    window.addEventListener("mousedown", onDown);
    window.addEventListener("keydown", onKey);
    window.addEventListener("resize", onViewportChange);
    window.addEventListener("scroll", onViewportChange, true);
    return () => {
      cancelAnimationFrame(rafId);
      ro?.disconnect();
      window.removeEventListener("mousedown", onDown);
      window.removeEventListener("keydown", onKey);
      window.removeEventListener("resize", onViewportChange);
      window.removeEventListener("scroll", onViewportChange, true);
    };
  }, [open, coordsMounted, onOpenChange, updateCoords]);

  const portalContent =
    open && coords && typeof document !== "undefined"
      ? createPortal(
          <div
            ref={contentRef}
            data-testid={contentTestId}
            style={{
              position: "fixed",
              top: coords.top,
              left: coords.left,
              right: coords.right,
              ...(matchTriggerWidth
                ? {
                    minWidth: coords.triggerWidth,
                    maxWidth: coords.maxWidth,
                    width: "max-content",
                  }
                : {}),
            }}
            className={cn(
              "z-[60] rounded-lg border mazbri-glass-popover text-card-foreground",
              contentClassName,
            )}
          >
            {children}
          </div>,
          document.body,
        )
      : null;

  return (
    <div ref={rootRef} className={cn("relative inline-flex", className)}>
      {trigger}
      {portalContent}
    </div>
  );
}

export interface TooltipProps {
  content: React.ReactNode;
  disabled?: boolean;
  side?: "top" | "bottom" | "left" | "right";
  clickToToggle?: boolean;
  children: React.ReactNode;
  className?: string;
}

export function Tooltip({
  content,
  disabled = false,
  side = "top",
  clickToToggle = false,
  children,
  className,
}: TooltipProps) {
  const [hovered, setHovered] = useState(false);
  const [pinned, setPinned] = useState(false);
  const visible = hovered || pinned;
  const [effectiveSide, setEffectiveSide] = useState(side);
  const [coords, setCoords] = useState<{ top: number; left: number }>({
    top: 0,
    left: 0,
  });
  const anchorRef = useRef<HTMLSpanElement | null>(null);
  const tooltipRef = useRef<HTMLDivElement | null>(null);

  const updateCoords = useCallback(() => {
    const el = anchorRef.current;
    if (!el || typeof window === "undefined") return;
    const rect = el.getBoundingClientRect();
    const gap = 8;
    const resolvedSide =
      side === "top" && rect.top < 110
        ? "bottom"
        : side === "bottom" && window.innerHeight - rect.bottom < 110
          ? "top"
          : side;
    setEffectiveSide(resolvedSide);
    if (resolvedSide === "top") {
      setCoords({
        top: Math.round(rect.top - gap),
        left: Math.round(rect.left + rect.width / 2),
      });
    } else if (resolvedSide === "bottom") {
      setCoords({
        top: Math.round(rect.bottom + gap),
        left: Math.round(rect.left + rect.width / 2),
      });
    } else if (resolvedSide === "left") {
      setCoords({
        top: Math.round(rect.top + rect.height / 2),
        left: Math.round(rect.left - gap),
      });
    } else {
      setCoords({
        top: Math.round(rect.top + rect.height / 2),
        left: Math.round(rect.right + gap),
      });
    }
  }, [side]);

  useEffect(() => {
    if (disabled) {
      setHovered(false);
      setPinned(false);
    }
  }, [disabled]);

  useEffect(() => {
    if (!visible) return;
    window.addEventListener("scroll", updateCoords, true);
    window.addEventListener("resize", updateCoords);
    return () => {
      window.removeEventListener("scroll", updateCoords, true);
      window.removeEventListener("resize", updateCoords);
    };
  }, [visible, updateCoords]);

  useLayoutEffect(() => {
    if (!visible || (effectiveSide !== "top" && effectiveSide !== "bottom")) {
      return;
    }
    const tip = tooltipRef.current;
    const anchor = anchorRef.current;
    if (!tip || !anchor || typeof window === "undefined") return;
    const tipRect = tip.getBoundingClientRect();
    const pad = 12;
    const overlayBox = anchor.closest<HTMLElement>(
      "[data-slot=\"drawer\"] > div, [data-slot=\"modal\"] > div",
    );
    const overlayRect = overlayBox?.getBoundingClientRect();
    const minLeft = overlayRect
      ? Math.max(pad, overlayRect.left + pad)
      : pad;
    const maxRight = overlayRect
      ? Math.min(window.innerWidth - pad, overlayRect.right - pad)
      : window.innerWidth - pad;
    let nextLeft = coords.left;
    if (tipRect.left < minLeft) {
      nextLeft += minLeft - tipRect.left;
    } else if (tipRect.right > maxRight) {
      nextLeft -= tipRect.right - maxRight;
    }
    if (Math.abs(nextLeft - coords.left) >= 1) {
      setCoords((prev) => ({ ...prev, left: Math.round(nextLeft) }));
    }
  }, [visible, effectiveSide, coords.left, content]);

  useEffect(() => {
    if (!pinned) return;
    const onMouseDown = (ev: MouseEvent) => {
      const target = ev.target as Node | null;
      if (
        target &&
        !anchorRef.current?.contains(target) &&
        !tooltipRef.current?.contains(target)
      ) {
        setPinned(false);
      }
    };
    const onKeyDown = (ev: KeyboardEvent) => {
      if (ev.key === "Escape") {
        setPinned(false);
      }
    };
    window.addEventListener("mousedown", onMouseDown);
    window.addEventListener("keydown", onKeyDown);
    return () => {
      window.removeEventListener("mousedown", onMouseDown);
      window.removeEventListener("keydown", onKeyDown);
    };
  }, [pinned]);

  if (disabled || content === null || content === undefined || content === "") {
    return <>{children}</>;
  }

  const transformStyle =
    effectiveSide === "top"
      ? "translate(-50%, -100%)"
      : effectiveSide === "bottom"
        ? "translate(-50%, 0)"
        : effectiveSide === "left"
          ? "translate(-100%, -50%)"
          : "translate(0, -50%)";

  return (
    <>
      <span
        ref={anchorRef}
        onMouseEnter={() => {
          updateCoords();
          setHovered(true);
        }}
        onMouseLeave={() => setHovered(false)}
        onPointerDown={() => {
          if (!clickToToggle) {
            setHovered(false);
          }
        }}
        onClick={
          clickToToggle
            ? (e) => {
                e.stopPropagation();
                updateCoords();
                setPinned((prev) => !prev);
              }
            : undefined
        }
        onFocus={() => {
          updateCoords();
          setHovered(true);
        }}
        onBlur={() => setHovered(false)}
        className={cn("inline-flex items-center", className)}
      >
        {children}
      </span>
      {visible &&
        typeof document !== "undefined" &&
        createPortal(
          <div
            ref={tooltipRef}
            role="tooltip"
            data-slot="tooltip"
            style={{
              position: "fixed",
              top: `${coords.top}px`,
              left: `${coords.left}px`,
              transform: transformStyle,
              zIndex: 90,
            }}
            className="pointer-events-none w-max max-w-xs whitespace-pre-line rounded-md border mazbri-glass-popover px-2.5 py-1.5 text-xs text-foreground"
          >
            {content}
          </div>,
          document.body,
        )}
    </>
  );
}

export interface InfoHintProps {
  content?: React.ReactNode;
  side?: "top" | "bottom" | "left" | "right";
  tone?: "muted" | "warning";
  className?: string;
  testId?: string;
}

export function InfoHint({
  content,
  side = "top",
  tone = "muted",
  className,
  testId,
}: InfoHintProps) {
  if (content === null || content === undefined || content === "") {
    return null;
  }
  const ariaLabel = typeof content === "string" ? content : undefined;
  return (
    <Tooltip clickToToggle content={content} side={side}>
      <button
        type="button"
        aria-label={ariaLabel}
        data-testid={testId}
        onClick={(e) => e.preventDefault()}
        className={cn(
          "inline-flex h-6 w-6 -m-1 items-center justify-center shrink-0 align-middle rounded-md transition-colors cursor-pointer focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-xblue/45",
          tone === "warning"
            ? "text-warning-fg hover:opacity-85"
            : "text-muted-foreground hover:text-foreground",
          className,
        )}
      >
        {tone === "warning" ? (
          <AlertTriangle className="h-3.5 w-3.5" />
        ) : (
          <Info className="h-3.5 w-3.5" />
        )}
      </button>
    </Tooltip>
  );
}

export function ConfirmDialog({
  open,
  onClose,
  onConfirm,
  title,
  description,
  confirmLabel,
  cancelLabel,
  danger = true,
  loading = false,
}: {
  open: boolean;
  onClose: () => void;
  onConfirm: () => void;
  title: React.ReactNode;
  description: React.ReactNode;
  confirmLabel?: React.ReactNode;
  cancelLabel?: React.ReactNode;
  danger?: boolean;
  loading?: boolean;
}) {
  const { tx } = useUiTx();
  return (
    <Modal
      open={open}
      onClose={onClose}
      size="xs"
      title={
        <>
          <AlertTriangle
            className={cn(
              "h-4 w-4 shrink-0",
              danger ? "text-danger-fg" : "text-warning-fg",
            )}
          />
          <span>{title}</span>
        </>
      }
      footer={
        <>
          <Button
            variant="outline"
            type="button"
            onClick={onClose}
            disabled={loading}
          >
            {cancelLabel ?? tx("取消", "Cancel")}
          </Button>
          <Button
            variant={danger ? "danger" : "primary"}
            type="button"
            onClick={onConfirm}
            loading={loading}
          >
            {confirmLabel ??
              (danger ? tx("确认删除", "Delete") : tx("确定", "Confirm"))}
          </Button>
        </>
      }
    >
      <div className="text-muted-foreground leading-relaxed">{description}</div>
    </Modal>
  );
}
