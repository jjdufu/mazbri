import React, { useCallback, useEffect, useRef, useState } from "react";
import { Check, Copy } from "lucide-react";
import { copyWithFeedback } from "@/utils/ui/copy-feedback";
import { cn } from "./cn";
import { Tooltip } from "./primitives";
import { useUiTx } from "./tx";

const PLACEHOLDER_VALUES = new Set(["", "—", "-", "--", "N/A"]);

const MASK_GRADIENT_STYLE: React.CSSProperties = {
  background:
    "linear-gradient(to left, var(--card) 58%, color-mix(in srgb, var(--card) 88%, transparent) 80%, transparent)",
};

export interface FloatingCopyOverlayProps {
  readonly value: string;
  readonly copyTooltip?: string;
  readonly copiedTooltip?: string;
  readonly visibilityClass?: string;
}

export function FloatingCopyOverlay({
  value,
  copyTooltip,
  copiedTooltip,
  visibilityClass,
}: FloatingCopyOverlayProps) {
  const { tx } = useUiTx();
  const [copied, setCopied] = useState(false);
  const timerRef = useRef<number | null>(null);

  useEffect(() => {
    return () => {
      if (timerRef.current !== null) {
        window.clearTimeout(timerRef.current);
      }
    };
  }, []);

  const handleCopy = async (e: React.MouseEvent<HTMLButtonElement>) => {
    e.stopPropagation();
    e.preventDefault();
    const ok = await copyWithFeedback(value);
    if (!ok) return;
    setCopied(true);
    if (timerRef.current !== null) {
      window.clearTimeout(timerRef.current);
    }
    timerRef.current = window.setTimeout(() => {
      setCopied(false);
      timerRef.current = null;
    }, 1500);
  };

  const label = copied
    ? (copiedTooltip ?? tx("已复制", "Copied"))
    : (copyTooltip ?? tx("复制", "Copy"));

  return (
    <span
      style={MASK_GRADIENT_STYLE}
      className={cn(
        "absolute right-0 inset-y-0 z-10 inline-flex items-center pl-5 pr-0.5 transition-opacity duration-150",
        copied
          ? "opacity-100 pointer-events-auto"
          : (visibilityClass ??
              "opacity-0 pointer-events-none group-hover/copy:opacity-100 group-hover/copy:pointer-events-auto focus-within:opacity-100 focus-within:pointer-events-auto"),
      )}
    >
      <Tooltip content={label}>
        <button
          type="button"
          onClick={(e) => void handleCopy(e)}
          aria-label={label}
          className="inline-flex h-5 w-5 shrink-0 items-center justify-center rounded-md bg-card/90 text-muted-foreground shadow-2xs ring-1 ring-border-subtle/70 hover:bg-hover-bg hover:text-foreground active:bg-active-bg transition-colors cursor-pointer"
        >
          {copied ? (
            <Check className="h-3 w-3 text-success-fg animate-mazbri-icon-pop" />
          ) : (
            <Copy className="h-3 w-3" />
          )}
        </button>
      </Tooltip>
    </span>
  );
}

export interface CopyableTextProps {
  value: string;
  displayText?: React.ReactNode;
  mono?: boolean;
  truncate?: boolean;
  maxWidthClass?: string;
  copyTooltip?: string;
  copiedTooltip?: string;
  onTextClick?: (e: React.MouseEvent<HTMLElement>) => void;
  className?: string;
  textClassName?: string;
}

export function CopyableText({
  value,
  displayText,
  mono = true,
  truncate = false,
  maxWidthClass,
  copyTooltip,
  copiedTooltip,
  onTextClick,
  className,
  textClassName,
}: CopyableTextProps) {
  const trimmed = (value ?? "").trim();
  const isCopyable = Boolean(trimmed) && !PLACEHOLDER_VALUES.has(trimmed);
  const content = displayText !== undefined ? displayText : value;

  if (!isCopyable) {
    return (
      <span
        className={cn(
          mono && "font-mono-tech",
          truncate && "truncate",
          maxWidthClass,
          textClassName,
          className,
        )}
      >
        {content || "—"}
      </span>
    );
  }

  // Fallback for explicit icon-only call sites (`displayText=""`)
  if (displayText === "") {
    return (
      <span
        data-copyable-text="true"
        className={cn("group/copy relative inline-flex h-5 w-5 items-center justify-center", className)}
      >
        <FloatingCopyOverlay
          value={trimmed}
          copyTooltip={copyTooltip}
          copiedTooltip={copiedTooltip}
          visibilityClass="opacity-75 hover:opacity-100 pointer-events-auto !pl-0 !bg-none"
        />
      </span>
    );
  }

  return (
    <span
      data-copyable-text="true"
      className={cn(
        "group/copy relative inline-flex items-center min-w-0 max-w-full overflow-hidden align-middle",
        maxWidthClass,
        className,
      )}
    >
      {onTextClick ? (
        <button
          type="button"
          onClick={onTextClick}
          title={truncate ? trimmed : undefined}
          className={cn(
            "min-w-0 max-w-full text-left text-primary hover:underline cursor-pointer",
            mono && "font-mono-tech",
            truncate && "truncate",
            textClassName,
          )}
        >
          {content}
        </button>
      ) : (
        <span
          className={cn(
            "min-w-0 max-w-full",
            mono && "font-mono-tech",
            truncate && "truncate",
            textClassName,
          )}
          title={truncate ? trimmed : undefined}
        >
          {content}
        </span>
      )}
      <FloatingCopyOverlay
        value={trimmed}
        copyTooltip={copyTooltip}
        copiedTooltip={copiedTooltip}
      />
    </span>
  );
}

export interface TableCellAutoCopyProps {
  readonly children: React.ReactNode;
  readonly fullText?: string | (() => string | undefined);
  readonly align?: "left" | "center" | "right";
  readonly className?: string;
}

function findTruncatedElement(root: HTMLElement): HTMLElement | null {
  if (root.scrollWidth > root.clientWidth + 1) {
    return root;
  }
  const walker = document.createTreeWalker(root, NodeFilter.SHOW_ELEMENT);
  let node = walker.nextNode() as HTMLElement | null;
  while (node) {
    if (node.scrollWidth > node.clientWidth + 1) {
      const style = window.getComputedStyle(node);
      if (
        style.overflowX === "hidden" ||
        style.overflowX === "clip" ||
        style.textOverflow === "ellipsis"
      ) {
        return node;
      }
    }
    node = walker.nextNode() as HTMLElement | null;
  }
  return null;
}

/**
 * Wraps a list table cell: zero cost at rest; on mouseenter checks whether
 * any text inside the cell is truncated (`scrollWidth > clientWidth`) and, if so,
 * floats a gradient-masked copy button over the trailing characters.
 */
export function TableCellAutoCopy({
  children,
  fullText,
  align = "left",
  className,
}: TableCellAutoCopyProps) {
  const hostRef = useRef<HTMLDivElement | null>(null);
  const [overflowValue, setOverflowValue] = useState<string | null>(null);

  const handleMouseEnter = useCallback(() => {
    const el = hostRef.current;
    if (!el) return;
    if (el.querySelector('[data-copyable-text="true"]')) {
      if (overflowValue !== null) setOverflowValue(null);
      return;
    }
    const truncatedEl = findTruncatedElement(el);
    if (!truncatedEl) {
      if (overflowValue !== null) setOverflowValue(null);
      return;
    }
    const explicit =
      typeof fullText === "function" ? fullText() : fullText;
    const candidate = (
      explicit ||
      truncatedEl.getAttribute("title") ||
      truncatedEl.textContent ||
      ""
    ).trim();
    if (!candidate || PLACEHOLDER_VALUES.has(candidate)) {
      if (overflowValue !== null) setOverflowValue(null);
      return;
    }
    if (overflowValue !== candidate) {
      setOverflowValue(candidate);
    }
  }, [fullText, overflowValue]);

  return (
    <div
      ref={hostRef}
      onMouseEnter={handleMouseEnter}
      className={cn(
        "group/cellcopy relative min-w-0 max-w-full overflow-hidden",
        align === "right" && "ml-auto",
        align === "center" && "mx-auto",
        className,
      )}
    >
      {children}
      {overflowValue && (
        <FloatingCopyOverlay
          value={overflowValue}
          visibilityClass="opacity-0 pointer-events-none group-hover/cellcopy:opacity-100 group-hover/cellcopy:pointer-events-auto focus-within:opacity-100 focus-within:pointer-events-auto"
        />
      )}
    </div>
  );
}
