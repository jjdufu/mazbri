import { Search, X } from "lucide-react";
import { Input, cn } from "@/components/ui";
import { useT } from "@/locales";

export interface WorkbenchPanelSearchProps {
  value: string;
  onChange: (value: string) => void;
  placeholder: string;
  className?: string;
}

export function WorkbenchPanelSearch({
  value,
  onChange,
  placeholder,
  className,
}: WorkbenchPanelSearchProps) {
  const { t } = useT();

  return (
    <div
      className={cn(
        "relative mx-2 mb-1.5 flex shrink-0 items-center",
        className,
      )}
    >
      <Search className="pointer-events-none absolute left-2.5 z-10 h-3.5 w-3.5 text-muted-foreground" />
      <Input
        type="text"
        value={value}
        onChange={(e) => onChange(e.target.value)}
        placeholder={placeholder}
        aria-label={placeholder}
        className="h-8 border-transparent bg-sidebar-hover/70 pl-8 pr-7 text-xs hover:border-border-hover focus:bg-card"
      />
      {value && (
        <button
          type="button"
          onClick={() => onChange("")}
          aria-label={t("upstreamConnector.clearKv")}
          className="absolute right-1.5 inline-flex h-5 w-5 items-center justify-center rounded-md text-muted-foreground hover:bg-hover-bg hover:text-foreground cursor-pointer"
        >
          <X className="h-3 w-3" />
        </button>
      )}
    </div>
  );
}
