import { useState } from "react";
import { ChevronDown } from "lucide-react";
import type { ConnectorEndpoint } from "@/api/upstream-connectors";
import { Badge, Popover, cn } from "@/components/ui";
import { useT } from "@/locales";
import { EGRESS_ADAPTERS, resolvedBodyEncoding } from "../engine/workbenchHelpers";

export interface WorkbenchAdapterChipProps {
  endpoint: ConnectorEndpoint;
  canWrite: boolean;
  onSelectAdapter: (adapter: string) => void;
  onEditAdapter: () => void;
}

/** Request-mode switch shown left of the method box; it changes which editor tabs apply. */
export function WorkbenchAdapterChip({
  endpoint,
  canWrite,
  onSelectAdapter,
  onEditAdapter,
}: WorkbenchAdapterChipProps) {
  const { t } = useT();
  const [open, setOpen] = useState(false);

  const adapterCode = endpoint.adapter || "http_json";
  const encoding = resolvedBodyEncoding(endpoint);
  const isJobPoll = adapterCode === "job_poll";
  const isWsUnary = adapterCode === "ws_unary";

  const adapterLabel = (code: string): string => {
    const key = `upstreamConnector.adapterNames.${code}`;
    const label = t(key);
    return label === key ? code : label;
  };

  const displayName =
    adapterCode === "http_json" && encoding === "form"
      ? t("upstreamConnector.adapterEncodingForm")
      : adapterCode === "http_json" && encoding === "multipart"
        ? t("upstreamConnector.adapterEncodingMultipart")
        : adapterLabel(adapterCode);

  return (
    <Popover
      open={open}
      onOpenChange={setOpen}
      align="left"
      contentClassName="p-1 min-w-[180px]"
      trigger={
        <button
          type="button"
          aria-expanded={open}
          aria-label={`${displayName} (${adapterCode})`}
          title={`${displayName} (${adapterCode})`}
          onClick={() => setOpen((v) => !v)}
          data-testid="wb-adapter-chip"
          className={cn(
            "inline-flex h-8 max-w-[220px] shrink-0 items-center gap-1.5 rounded-md border px-2.5 text-[11.5px] font-semibold transition-colors cursor-pointer",
            isJobPoll
              ? "border-danger-fg/30 bg-danger-fg/12 text-danger-fg hover:bg-danger-fg/18"
              : isWsUnary
                ? "border-primary/30 bg-primary-soft text-primary hover:bg-primary-soft-hover"
                : "border-transparent bg-muted/85 dark:bg-white/[0.075] text-foreground hover:bg-active-bg dark:hover:bg-white/[0.13]",
          )}
        >
          <span className="truncate">{displayName}</span>
          {isJobPoll && (
            <Badge variant="danger" className="px-1.5 py-0 text-[10px]">
              {t("upstreamConnector.jobPollRiskTag")}
            </Badge>
          )}
          {isWsUnary && (
            <Badge variant="xblue" className="px-1.5 py-0 text-[10px]">
              {t("upstreamConnector.wsUnaryPoolTag")}
            </Badge>
          )}
          <ChevronDown className="h-3 w-3 shrink-0 opacity-75" />
        </button>
      }
    >
      <div className="flex flex-col gap-0.5">
        {EGRESS_ADAPTERS.map((item) => {
          const current = item === adapterCode;
          return (
            <button
              key={item}
              type="button"
              disabled={!canWrite}
              onClick={() => {
                setOpen(false);
                if (canWrite) onSelectAdapter(item);
              }}
              className={cn(
                "flex w-full items-center justify-between rounded-md px-2 py-1.5 text-left text-xs whitespace-nowrap transition-colors disabled:opacity-45 cursor-pointer",
                current
                  ? "bg-primary-soft text-primary font-semibold"
                  : "text-foreground hover:bg-hover-bg",
              )}
            >
              <span>{adapterLabel(item)}</span>
            </button>
          );
        })}
        <div className="my-1 h-px bg-border-subtle" />
        <button
          type="button"
          onClick={() => {
            setOpen(false);
            onEditAdapter();
          }}
          className="flex w-full items-center rounded-md px-2 py-1.5 text-left text-xs whitespace-nowrap text-muted-foreground hover:bg-hover-bg hover:text-foreground cursor-pointer"
        >
          {t("upstreamConnector.adapterChipHint")}
        </button>
      </div>
    </Popover>
  );
}
