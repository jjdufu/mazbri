import React, { useCallback, useEffect, useRef, useState } from "react";
import { Check, Copy } from "lucide-react";
import { copyWithFeedback } from "@/utils/ui/copy-feedback";
import { cn } from "./cn";
import { Tooltip } from "./primitives";
import { useUiTx } from "./tx";

const PLACEHOLDER_VALUES = new Set(["", "—", "-", "--", "N/A"]);

export function formatMiddleEllipsis(
  value: string,
  head = 8,
  tail = 8,
): string {
  const normalized = value.trim();
  const minShortenLen = head + tail + 4;
  if (normalized.length <= minShortenLen) return normalized;
  return `${normalized.slice(0, head)}...${normalized.slice(-tail)}`;
}

export interface FloatingCopyOverlayProps {
  readonly value: string;
  readonly copyTooltip?: string;
  readonly copiedTooltip?: string;
  readonly visibilityClass?: string;
  readonly onCopiedChange?: (copied: boolean) => void;
}

export function FloatingCopyOverlay({
  value,
  copyTooltip,
  copiedTooltip,
  visibilityClass,
  onCopiedChange,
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
    onCopiedChange?.(true);
    if (timerRef.current !== null) {
      window.clearTimeout(timerRef.current);
    }
    timerRef.current = window.setTimeout(() => {
      setCopied(false);
      onCopiedChange?.(false);
      timerRef.current = null;
    }, 1500);
  };

  const label = copied
    ? (copiedTooltip ?? tx("已复制", "Copied"))
    : (copyTooltip ?? tx("复制", "Copy"));

  return (
    <span
      className={cn(
        "absolute right-0 inset-y-0 z-10 inline-flex items-center justify-end pr-0.5 transition-opacity duration-150",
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
          className="inline-flex h-5 w-5 shrink-0 items-center justify-center rounded bg-transparent text-muted-foreground hover:text-primary active:scale-90 transition-[color,transform] duration-150 cursor-pointer"
        >
          {copied ? (
            <Check className="h-3.5 w-3.5 text-success-fg animate-mazbri-icon-pop" />
          ) : (
            <Copy className="h-3.5 w-3.5" />
          )}
        </button>
      </Tooltip>
    </span>
  );
}

export interface CopyIconButtonProps {
  readonly value?: string;
  readonly onCopy?: () => void | boolean | Promise<void | boolean>;
  readonly disabled?: boolean;
  readonly tooltip?: string;
  readonly copiedTooltip?: string;
  readonly side?: "top" | "bottom" | "left" | "right";
  readonly className?: string;
}

export function CopyIconButton({
  value,
  onCopy,
  disabled = false,
  tooltip,
  copiedTooltip,
  side = "top",
  className,
}: CopyIconButtonProps) {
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

  const isDisabled = disabled || (!onCopy && !(value ?? "").trim());

  const handleClick = async (e: React.MouseEvent<HTMLButtonElement>) => {
    e.stopPropagation();
    if (isDisabled) return;
    let ok = true;
    if (onCopy) {
      const res = await onCopy();
      if (res === false) ok = false;
    } else if (value) {
      ok = await copyWithFeedback(value);
    }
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
    : (tooltip ?? tx("复制", "Copy"));

  return (
    <Tooltip content={label} side={side}>
      <button
        type="button"
        disabled={isDisabled}
        aria-label={label}
        onClick={(e) => void handleClick(e)}
        className={cn(
          "inline-flex h-6 w-6 shrink-0 items-center justify-center rounded-md text-muted-foreground transition-colors hover:bg-hover-bg hover:text-foreground disabled:pointer-events-none disabled:opacity-40 cursor-pointer",
          className,
        )}
      >
        {copied ? (
          <Check className="h-3.5 w-3.5 text-success-fg animate-mazbri-icon-pop" />
        ) : (
          <Copy className="h-3.5 w-3.5" />
        )}
      </button>
    </Tooltip>
  );
}

export interface CopyableTextProps {
  value: string;
  displayText?: React.ReactNode;
  mono?: boolean;
  truncate?: boolean;
  /** Shorten long identifiers with middle ellipsis (`head...tail`) while preserving full copy value and hover title. */
  middleEllipsis?: boolean | { readonly head?: number; readonly tail?: number };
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
  middleEllipsis = false,
  maxWidthClass,
  copyTooltip,
  copiedTooltip,
  onTextClick,
  className,
  textClassName,
}: CopyableTextProps) {
  const [copied, setCopied] = useState(false);
  const trimmed = (value ?? "").trim();
  const isCopyable = Boolean(trimmed) && !PLACEHOLDER_VALUES.has(trimmed);
  const middleConfig =
    middleEllipsis === true
      ? { head: 8, tail: 8 }
      : middleEllipsis
        ? { head: middleEllipsis.head ?? 8, tail: middleEllipsis.tail ?? 8 }
        : null;
  const shortened =
    displayText === undefined && middleConfig
      ? formatMiddleEllipsis(trimmed, middleConfig.head, middleConfig.tail)
      : null;
  const isShortened = shortened !== null && shortened !== trimmed;
  const content =
    displayText !== undefined ? displayText : (shortened ?? value);
  const effectiveTruncate = truncate || Boolean(middleConfig);
  const effectiveTitle =
    effectiveTruncate || isShortened ? trimmed : undefined;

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

  if (displayText === "") {
    return (
      <span
        data-copyable-text="true"
        className={cn(
          "group/copy relative inline-flex h-5 w-5 items-center justify-center",
          className,
        )}
      >
        <FloatingCopyOverlay
          value={trimmed}
          copyTooltip={copyTooltip}
          copiedTooltip={copiedTooltip}
          visibilityClass="opacity-75 hover:opacity-100 pointer-events-auto"
        />
      </span>
    );
  }

  return (
    <span
      data-copyable-text="true"
      data-copy-mask-host="active"
      data-copied={copied ? "true" : undefined}
      className={cn(
        "group/copy relative inline-flex w-fit justify-self-start items-center min-w-0 max-w-full overflow-hidden align-middle",
        maxWidthClass,
        className,
      )}
    >
      {onTextClick ? (
        <button
          type="button"
          data-copy-mask-target=""
          onClick={onTextClick}
          title={effectiveTitle}
          className={cn(
            "min-w-0 max-w-full text-left text-primary hover:underline cursor-pointer",
            mono && "font-mono-tech",
            effectiveTruncate && "truncate",
            textClassName,
          )}
        >
          {content}
        </button>
      ) : (
        <span
          data-copy-mask-target=""
          className={cn(
            "min-w-0 max-w-full",
            mono && "font-mono-tech",
            effectiveTruncate && "truncate",
            textClassName,
          )}
          title={effectiveTitle}
        >
          {content}
        </span>
      )}
      <FloatingCopyOverlay
        value={trimmed}
        copyTooltip={copyTooltip}
        copiedTooltip={copiedTooltip}
        onCopiedChange={setCopied}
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

export function TableCellAutoCopy({
  children,
  fullText,
  align = "left",
  className,
}: TableCellAutoCopyProps) {
  const hostRef = useRef<HTMLDivElement | null>(null);
  const [overflowValue, setOverflowValue] = useState<string | null>(null);
  const [copied, setCopied] = useState(false);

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
      data-copy-mask-host={overflowValue ? "active" : undefined}
      data-copied={copied ? "true" : undefined}
      className={cn(
        "group/cellcopy relative min-w-0 max-w-full overflow-hidden",
        align === "right" && "ml-auto",
        align === "center" && "mx-auto",
        className,
      )}
    >
      <div data-copy-mask-target="" className="min-w-0 max-w-full">
        {children}
      </div>
      {overflowValue && (
        <FloatingCopyOverlay
          value={overflowValue}
          onCopiedChange={setCopied}
          visibilityClass="opacity-0 pointer-events-none group-hover/cellcopy:opacity-100 group-hover/cellcopy:pointer-events-auto focus-within:opacity-100 focus-within:pointer-events-auto"
        />
      )}
    </div>
  );
}
