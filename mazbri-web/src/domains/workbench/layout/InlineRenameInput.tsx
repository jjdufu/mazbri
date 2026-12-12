import { useEffect, useRef, useState } from "react";
import { cn } from "@/components/ui";

export interface InlineRenameInputProps {
  value: string;
  placeholder?: string;
  ariaLabel: string;
  className?: string;
  onCommit: (next: string) => void;
  onCancel: () => void;
}

/** Inline editor shared by tab titles, session rows and group headers. Enter/blur commits, Esc cancels. */
export function InlineRenameInput({
  value,
  placeholder,
  ariaLabel,
  className,
  onCommit,
  onCancel,
}: InlineRenameInputProps) {
  const [draft, setDraft] = useState(value);
  const inputRef = useRef<HTMLInputElement | null>(null);
  const doneRef = useRef(false);

  useEffect(() => {
    inputRef.current?.focus();
    inputRef.current?.select();
  }, []);

  const finish = (commit: boolean) => {
    if (doneRef.current) return;
    doneRef.current = true;
    if (commit) onCommit(draft.trim());
    else onCancel();
  };

  return (
    <input
      ref={inputRef}
      type="text"
      value={draft}
      placeholder={placeholder}
      aria-label={ariaLabel}
      spellCheck={false}
      onChange={(e) => setDraft(e.target.value)}
      onClick={(e) => e.stopPropagation()}
      onDoubleClick={(e) => e.stopPropagation()}
      onKeyDown={(e) => {
        e.stopPropagation();
        if (e.key === "Enter") {
          e.preventDefault();
          finish(true);
        } else if (e.key === "Escape") {
          e.preventDefault();
          finish(false);
        }
      }}
      onBlur={() => finish(true)}
      className={cn(
        "h-6 min-w-0 w-full rounded-md border border-xblue bg-control-bg px-1.5 text-xs text-foreground outline-none ring-2 ring-xblue/20",
        className,
      )}
    />
  );
}
