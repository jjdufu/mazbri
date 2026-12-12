import React, {
  useCallback,
  useEffect,
  useLayoutEffect,
  useMemo,
  useRef,
  useState,
} from "react";
import { createPortal } from "react-dom";
import { Check, ChevronDown, Search } from "lucide-react";
import { cn } from "../cn";
import { useUiTx } from "../tx";

export interface SelectOptionItem {
  readonly value: string;
  readonly label: React.ReactNode;
  readonly text: string;
  readonly disabled?: boolean;
  readonly dotColor?: string;
  readonly icon?: React.ReactNode;
  readonly group?: string;
}

function flattenNodeText(node: React.ReactNode): string {
  if (node === null || node === undefined || typeof node === "boolean") {
    return "";
  }
  if (typeof node === "string" || typeof node === "number") {
    return String(node);
  }
  if (Array.isArray(node)) {
    return node.map(flattenNodeText).join("");
  }
  if (React.isValidElement<{ children?: React.ReactNode }>(node)) {
    return flattenNodeText(node.props.children);
  }
  return "";
}

interface ParsedOptionElementProps {
  value?: string | number;
  disabled?: boolean;
  label?: string;
  children?: React.ReactNode;
  "data-dot"?: string;
}

function parseSelectChildren(
  children: React.ReactNode,
  group?: string,
): SelectOptionItem[] {
  const out: SelectOptionItem[] = [];
  React.Children.forEach(children, (child) => {
    if (!React.isValidElement<ParsedOptionElementProps>(child)) {
      return;
    }
    if (child.type === React.Fragment) {
      out.push(...parseSelectChildren(child.props.children, group));
      return;
    }
    if (child.type === "optgroup") {
      const nextGroup =
        typeof child.props.label === "string" ? child.props.label : group;
      out.push(...parseSelectChildren(child.props.children, nextGroup));
      return;
    }
    if (child.type === "option") {
      const text = flattenNodeText(child.props.children).trim();
      const rawValue =
        child.props.value !== undefined ? String(child.props.value) : text;
      out.push({
        value: rawValue,
        label: child.props.children ?? rawValue,
        text: text || rawValue,
        disabled: Boolean(child.props.disabled),
        dotColor: child.props["data-dot"],
        group,
      });
    }
  });
  return out;
}

export interface CustomSelectProps
  extends Omit<
    React.SelectHTMLAttributes<HTMLSelectElement>,
    "multiple" | "size"
  > {
  options?: readonly SelectOptionItem[];
  searchable?: boolean;
  matchTriggerWidth?: boolean;
  placeholder?: string;
  "data-testid"?: string;
}

export function Select({
  className,
  children,
  options: explicitOptions,
  value,
  defaultValue,
  onChange,
  disabled,
  searchable,
  matchTriggerWidth = false,
  placeholder,
  id,
  name,
  title,
  "aria-label": ariaLabel,
  "data-testid": testId,
}: CustomSelectProps) {
  const { tx } = useUiTx();
  const autoSelectId = React.useId();
  const resolvedSelectId = id ?? autoSelectId;
  const parsedOptions = useMemo(
    () =>
      explicitOptions
        ? [...explicitOptions]
        : parseSelectChildren(children),
    [explicitOptions, children],
  );

  const [internalVal, setInternalVal] = useState<string>(() =>
    defaultValue !== undefined
      ? String(defaultValue)
      : (parsedOptions[0]?.value ?? ""),
  );

  const currentValue = value !== undefined ? String(value) : internalVal;

  const selectedOption =
    parsedOptions.find((o) => o.value === currentValue) ?? null;

  const [open, setOpen] = useState(false);
  const [query, setQuery] = useState("");
  const [activeIndex, setActiveIndex] = useState(0);
  const [menuPos, setMenuPos] = useState<{
    top?: number;
    bottom?: number;
    left: number;
    minWidth: number;
    maxWidth: number;
    listMaxHeight: number;
  } | null>(null);

  const triggerRef = useRef<HTMLButtonElement | null>(null);
  const menuRef = useRef<HTMLDivElement | null>(null);
  const searchInputRef = useRef<HTMLInputElement | null>(null);

  const enableSearch = searchable ?? parsedOptions.length > 10;

  const filteredOptions = useMemo(() => {
    const q = query.trim().toLowerCase();
    if (!q) return parsedOptions;
    return parsedOptions.filter(
      (opt) =>
        opt.text.toLowerCase().includes(q) ||
        opt.value.toLowerCase().includes(q),
    );
  }, [parsedOptions, query]);

  const updatePosition = useCallback(() => {
    const btn = triggerRef.current;
    if (!btn || typeof window === "undefined") return;
    const rect = btn.getBoundingClientRect();
    const viewportH = window.innerHeight;
    const viewportW = window.innerWidth;
    const margin = 16;
    const gap = 4;
    const searchBarH = enableSearch ? 38 : 0;
    const maxTotalCap = enableSearch ? 232 : 216;
    const spaceBelow = Math.max(0, viewportH - rect.bottom - gap - margin);
    const spaceAbove = Math.max(0, rect.top - gap - margin);
    const naturalTotal =
      searchBarH + Math.max(1, filteredOptions.length) * 32 + 8;
    const neededBelow = Math.min(maxTotalCap, naturalTotal);
    const openUpward = spaceBelow < neededBelow && spaceAbove > spaceBelow;
    const availableH = openUpward ? spaceAbove : spaceBelow;
    const cappedTotal = Math.max(108, Math.min(maxTotalCap, availableH));
    const listMaxHeight = Math.max(70, cappedTotal - searchBarH);

    const triggerW = Math.round(rect.width);
    const minWidth =
      enableSearch && !matchTriggerWidth ? Math.max(triggerW, 180) : triggerW;
    const maxWidth = matchTriggerWidth
      ? triggerW
      : Math.max(minWidth, Math.min(320, viewportW - margin * 2));
    const renderedW = menuRef.current
      ? Math.ceil(menuRef.current.getBoundingClientRect().width)
      : 0;
    const effectiveW = matchTriggerWidth
      ? triggerW
      : Math.min(maxWidth, Math.max(minWidth, renderedW));
    let left = Math.round(rect.left);
    if (left + effectiveW > viewportW - margin) {
      left = Math.round(rect.right - effectiveW);
    }
    left = Math.max(
      margin,
      Math.min(left, Math.max(margin, viewportW - effectiveW - margin)),
    );
    const nextPos = openUpward
      ? {
          top: undefined,
          bottom: Math.round(viewportH - rect.top + gap),
          left,
          minWidth,
          maxWidth,
          listMaxHeight,
        }
      : {
          top: Math.round(rect.bottom + gap),
          bottom: undefined,
          left,
          minWidth,
          maxWidth,
          listMaxHeight,
        };
    setMenuPos((prev) =>
      prev &&
      prev.top === nextPos.top &&
      prev.bottom === nextPos.bottom &&
      prev.left === nextPos.left &&
      prev.minWidth === nextPos.minWidth &&
      prev.maxWidth === nextPos.maxWidth &&
      prev.listMaxHeight === nextPos.listMaxHeight
        ? prev
        : nextPos,
    );
  }, [filteredOptions.length, enableSearch, matchTriggerWidth]);

  const commitValue = useCallback(
    (nextValue: string) => {
      if (value === undefined) {
        setInternalVal(nextValue);
      }
      setOpen(false);
      setQuery("");
      if (onChange) {
        const syntheticEvent = {
          target: { value: nextValue, name: name ?? "" },
          currentTarget: { value: nextValue, name: name ?? "" },
          preventDefault: () => {},
          stopPropagation: () => {},
        } as unknown as React.ChangeEvent<HTMLSelectElement>;
        onChange(syntheticEvent);
      }
    },
    [value, onChange, name],
  );

  const menuMounted = menuPos !== null;

  useLayoutEffect(() => {
    if (!open) {
      setMenuPos(null);
      return;
    }
    updatePosition();
  }, [open, menuMounted, updatePosition]);

  useEffect(() => {
    if (!open) return;
    const selectedIdx = filteredOptions.findIndex(
      (o) => o.value === currentValue,
    );
    setActiveIndex(selectedIdx >= 0 ? selectedIdx : 0);
    requestAnimationFrame(() => {
      if (enableSearch) {
        searchInputRef.current?.focus();
      }
      const selectedEl = menuRef.current?.querySelector<HTMLElement>(
        '[aria-selected="true"]',
      );
      selectedEl?.scrollIntoView({ block: "nearest" });
    });
    const onMouseDown = (ev: MouseEvent) => {
      const target = ev.target as Node | null;
      if (
        target &&
        !triggerRef.current?.contains(target) &&
        !menuRef.current?.contains(target)
      ) {
        setOpen(false);
        setQuery("");
      }
    };
    const onKeyDown = (ev: KeyboardEvent) => {
      if (ev.key === "Escape") {
        ev.stopPropagation();
        setOpen(false);
        setQuery("");
        triggerRef.current?.focus();
      }
    };
    const onViewportChange = () => updatePosition();
    window.addEventListener("mousedown", onMouseDown);
    window.addEventListener("keydown", onKeyDown, true);
    window.addEventListener("resize", onViewportChange);
    window.addEventListener("scroll", onViewportChange, true);
    return () => {
      window.removeEventListener("mousedown", onMouseDown);
      window.removeEventListener("keydown", onKeyDown, true);
      window.removeEventListener("resize", onViewportChange);
      window.removeEventListener("scroll", onViewportChange, true);
    };
  }, [open, updatePosition, enableSearch, filteredOptions, currentValue]);

  const handleKeyDown = (e: React.KeyboardEvent) => {
    if (disabled) return;
    if (!open) {
      if (e.key === "Enter" || e.key === " " || e.key === "ArrowDown") {
        e.preventDefault();
        setOpen(true);
      }
      return;
    }
    if (e.key === "ArrowDown") {
      e.preventDefault();
      setActiveIndex((prev) =>
        filteredOptions.length === 0 ? 0 : (prev + 1) % filteredOptions.length,
      );
    } else if (e.key === "ArrowUp") {
      e.preventDefault();
      setActiveIndex((prev) =>
        filteredOptions.length === 0
          ? 0
          : (prev - 1 + filteredOptions.length) % filteredOptions.length,
      );
    } else if (e.key === "Enter") {
      e.preventDefault();
      const targetOpt = filteredOptions[activeIndex];
      if (targetOpt && !targetOpt.disabled) {
        commitValue(targetOpt.value);
      }
    }
  };

  return (
    <>
      <button
        ref={triggerRef}
        id={resolvedSelectId}
        type="button"
        role="combobox"
        aria-expanded={open}
        aria-haspopup="listbox"
        aria-label={ariaLabel}
        title={title ?? selectedOption?.text}
        disabled={disabled}
        data-testid={testId}
        data-value={currentValue}
        onClick={() => {
          if (!disabled) {
            setOpen((v) => !v);
          }
        }}
        onKeyDown={handleKeyDown}
        className={cn(
          "inline-flex h-8 items-center justify-between gap-2 rounded-md border border-control-border bg-control-bg px-2.5 py-1 text-xs text-foreground select-none transition-[background-color,border-color,color,box-shadow] duration-150 hover:bg-control-hover hover:border-border-hover enabled:active:bg-active-bg focus:outline-none focus:bg-card focus:ring-2 focus:ring-xblue/25 disabled:opacity-50 disabled:pointer-events-none cursor-pointer text-left",
          open && "bg-card ring-2 ring-xblue/25 border-xblue",
          className,
        )}
      >
        <span className="inline-flex items-center gap-1.5 min-w-0 truncate">
          {selectedOption?.dotColor && (
            <span
              className="h-2 w-2 rounded-full shrink-0"
              style={{ backgroundColor: selectedOption.dotColor }}
            />
          )}
          {selectedOption?.icon && (
            <span className="shrink-0 text-muted-foreground">
              {selectedOption.icon}
            </span>
          )}
          <span className="truncate">
            {selectedOption ? (
              selectedOption.label
            ) : (
              <span className="text-muted-foreground">
                {placeholder ?? tx("请选择", "Select")}
              </span>
            )}
          </span>
        </span>
        <ChevronDown
          className={cn(
            "h-3.5 w-3.5 text-muted-foreground shrink-0 transition-transform",
            open && "rotate-180",
          )}
        />
      </button>

      {open &&
        menuPos &&
        typeof document !== "undefined" &&
        createPortal(
          <div
            ref={menuRef}
            role="listbox"
            aria-label={ariaLabel}
            data-testid={testId ? `${testId}-listbox` : undefined}
            style={{
              position: "fixed",
              ...(menuPos.top !== undefined
                ? { top: `${menuPos.top}px` }
                : { bottom: `${menuPos.bottom}px` }),
              left: `${menuPos.left}px`,
              minWidth: `${menuPos.minWidth}px`,
              maxWidth: `${menuPos.maxWidth}px`,
              width: matchTriggerWidth ? `${menuPos.minWidth}px` : "max-content",
              zIndex: 80,
            }}
            className="rounded-lg border mazbri-glass-popover text-card-foreground overflow-hidden"
          >
            {enableSearch && (
              <div className="flex items-center gap-1.5 border-b border-border-subtle/60 px-2.5 py-1.5 bg-muted/35">
                <Search className="h-3.5 w-3.5 text-muted-foreground shrink-0" />
                <input
                  ref={searchInputRef}
                  id={`${resolvedSelectId}-search`}
                  aria-label={tx("搜索", "Filter")}
                  type="text"
                  value={query}
                  onChange={(e) => {
                    setQuery(e.target.value);
                    setActiveIndex(0);
                  }}
                  onKeyDown={handleKeyDown}
                  placeholder={tx("搜索…", "Filter…")}
                  className="w-full bg-transparent text-xs text-foreground placeholder:text-muted-foreground focus:outline-none"
                />
              </div>
            )}
            <div
              style={{ maxHeight: `${menuPos.listMaxHeight}px` }}
              className="overflow-y-auto overscroll-contain p-1 space-y-0.5"
            >
              {filteredOptions.length === 0 ? (
                <div className="px-2.5 py-3 text-center text-xs text-muted-foreground">
                  {tx("无匹配项", "No matches")}
                </div>
              ) : (
                filteredOptions.map((opt, idx) => {
                  const selected = opt.value === currentValue;
                  const highlighted = idx === activeIndex;
                  const prevGroup =
                    idx > 0 ? filteredOptions[idx - 1]?.group : undefined;
                  const showGroup = opt.group && opt.group !== prevGroup;
                  return (
                    <React.Fragment key={`${opt.value}-${idx}`}>
                      {showGroup && (
                        <div className="px-2 pt-1.5 pb-0.5 text-[10px] font-semibold uppercase tracking-wider text-muted-foreground">
                          {opt.group}
                        </div>
                      )}
                      <button
                        type="button"
                        role="option"
                        aria-selected={selected}
                        disabled={opt.disabled}
                        data-option-value={opt.value}
                        onMouseEnter={() => setActiveIndex(idx)}
                        onClick={() => {
                          if (!opt.disabled) {
                            commitValue(opt.value);
                          }
                        }}
                        className={cn(
                          "w-full flex items-center justify-between gap-2 rounded-md px-2 py-1.5 text-xs text-left transition-colors disabled:opacity-40 disabled:pointer-events-none cursor-pointer",
                          selected
                            ? "bg-primary-soft text-primary font-medium hover:bg-primary-soft-hover"
                            : highlighted
                              ? "bg-hover-bg text-foreground"
                              : "text-foreground hover:bg-hover-bg",
                        )}
                      >
                        <span className="inline-flex items-center gap-1.5 min-w-0 truncate">
                          {opt.dotColor && (
                            <span
                              className="h-2 w-2 rounded-full shrink-0"
                              style={{ backgroundColor: opt.dotColor }}
                            />
                          )}
                          {opt.icon && (
                            <span className="shrink-0">{opt.icon}</span>
                          )}
                          <span className="truncate">{opt.label}</span>
                        </span>
                        {selected && (
                          <Check className="h-3.5 w-3.5 text-primary shrink-0" />
                        )}
                      </button>
                    </React.Fragment>
                  );
                })
              )}
            </div>
          </div>,
          document.body,
        )}
    </>
  );
}
