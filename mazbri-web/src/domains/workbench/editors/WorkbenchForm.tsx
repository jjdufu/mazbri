import { useState, type ReactNode } from "react";
import { ChevronDown, ChevronRight } from "lucide-react";
import { cn } from "@/components/ui";

export interface WorkbenchFieldRowProps {
  label: ReactNode;
  htmlFor?: string;
  required?: boolean;
  hint?: ReactNode;
  alignTop?: boolean;
  fullWidth?: boolean;
  children: ReactNode;
  className?: string;
}

export function WorkbenchFieldRow({
  label,
  htmlFor,
  required,
  hint,
  alignTop = false,
  fullWidth = false,
  children,
  className,
}: WorkbenchFieldRowProps) {
  const labelClass = cn(
    "min-w-0 text-xs font-medium text-muted-foreground",
    alignTop && "sm:pt-1.5",
  );

  return (
    <div
      className={cn(
        "grid grid-cols-1 sm:grid-cols-[var(--wb-label-col)_minmax(0,1fr)] gap-x-3 gap-y-1 py-1.5",
        !fullWidth && "max-w-[var(--wb-form-max)]",
        alignTop ? "items-start" : "items-center",
        className,
      )}
    >
      {htmlFor ? (
        <label htmlFor={htmlFor} className={labelClass}>
          {label}
          {required && <span className="ml-0.5 text-danger-fg">*</span>}
        </label>
      ) : (
        <div className={labelClass}>
          {label}
          {required && <span className="ml-0.5 text-danger-fg">*</span>}
        </div>
      )}
      <div className="min-w-0 space-y-1">
        {children}
        {hint && (
          <div className="text-[11px] leading-snug text-muted-foreground">
            {hint}
          </div>
        )}
      </div>
    </div>
  );
}

export interface WorkbenchTopFieldProps {
  label: ReactNode;
  htmlFor?: string;
  required?: boolean;
  hint?: ReactNode;
  children: ReactNode;
  className?: string;
}

export function WorkbenchTopField({
  label,
  htmlFor,
  required,
  hint,
  children,
  className,
}: WorkbenchTopFieldProps) {
  const labelClass = "text-xs font-medium text-muted-foreground";

  return (
    <div className={cn("flex min-w-0 flex-col gap-1.5", className)}>
      {htmlFor ? (
        <label htmlFor={htmlFor} className={labelClass}>
          {label}
          {required && <span className="ml-0.5 text-danger-fg">*</span>}
        </label>
      ) : (
        <div className={labelClass}>
          {label}
          {required && <span className="ml-0.5 text-danger-fg">*</span>}
        </div>
      )}
      <div className="min-w-0 space-y-1">
        {children}
        {hint && (
          <div className="text-[11px] leading-snug text-muted-foreground">
            {hint}
          </div>
        )}
      </div>
    </div>
  );
}

export interface WorkbenchFieldSectionProps {
  title: ReactNode;
  collapsible?: boolean;
  defaultOpen?: boolean;
  open?: boolean;
  onOpenChange?: (open: boolean) => void;
  divider?: boolean;
  actions?: ReactNode;
  children: ReactNode;
  className?: string;
}

export function WorkbenchFieldSection({
  title,
  collapsible = false,
  defaultOpen = true,
  open,
  onOpenChange,
  divider = false,
  actions,
  children,
  className,
}: WorkbenchFieldSectionProps) {
  const [internalOpen, setInternalOpen] = useState(defaultOpen);
  const isOpen = collapsible ? (open ?? internalOpen) : true;

  const toggle = () => {
    const next = !isOpen;
    if (open === undefined) setInternalOpen(next);
    onOpenChange?.(next);
  };

  return (
    <section
      className={cn(
        "flex flex-col gap-3",
        divider && "border-t border-border-subtle/60 pt-4",
        className,
      )}
    >
      <div className="flex min-h-7 items-center justify-between gap-2">
        {collapsible ? (
          <button
            type="button"
            onClick={toggle}
            aria-expanded={isOpen}
            className="group inline-flex min-w-0 items-center gap-1.5 text-left text-xs font-semibold text-foreground cursor-pointer"
          >
            <span className="inline-flex min-w-0 items-center gap-1.5 truncate">
              {title}
            </span>
            <span className="inline-flex h-4 w-4 shrink-0 items-center justify-center text-muted-foreground transition-colors group-hover:text-foreground">
              {isOpen ? (
                <ChevronDown className="h-3.5 w-3.5" />
              ) : (
                <ChevronRight className="h-3.5 w-3.5" />
              )}
            </span>
          </button>
        ) : (
          <div className="inline-flex min-w-0 items-center gap-1.5 truncate text-xs font-semibold text-foreground">
            {title}
          </div>
        )}
        {actions && (
          <div className="flex shrink-0 items-center gap-2">{actions}</div>
        )}
      </div>
      {isOpen && <div className="flex flex-col gap-3">{children}</div>}
    </section>
  );
}

export function WorkbenchFieldFull({
  children,
  className,
}: {
  children: ReactNode;
  className?: string;
}) {
  return <div className={cn("w-full min-w-0", className)}>{children}</div>;
}
