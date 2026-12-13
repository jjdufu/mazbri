import { useMemo, useState } from "react";
import {
  AlertTriangle,
  CircleAlert,
  CircleCheck,
  CircleDashed,
  CircleOff,
  CircleX,
  RefreshCcwDot,
  ShieldCheck,
} from "lucide-react";
import { useT } from "@/locales";
import { Badge, Button, cn, EmptyState, Tooltip } from "@/components/ui";
import {
  displayMethodBadge,
  methodTone,
  type GateEpStatus,
} from "../engine/workbenchHelpers";
import { WorkbenchPanelHeader, WorkbenchPanelSearch } from "../layout";
import {
  selectActiveEp,
  selectGateView,
  selectLeftoverTokens,
  useWorkbenchStore,
} from "../store";

export interface WorkbenchGatePanelProps {
  className?: string;
  onAfterSelect?: () => void;
}

function gateStatusIcon(item: GateEpStatus) {
  if (!item.gated) {
    return <CircleOff className="h-3.5 w-3.5 shrink-0 text-muted-foreground/60" />;
  }
  if (item.ok) {
    return <CircleCheck className="h-3.5 w-3.5 shrink-0 text-success-fg" />;
  }
  switch (item.reason) {
    case "spec_changed":
      return <RefreshCcwDot className="h-3.5 w-3.5 shrink-0 text-warning-fg" />;
    case "unresolved_vars":
      return <CircleAlert className="h-3.5 w-3.5 shrink-0 text-warning-fg" />;
    case "spec_invalid":
      return <CircleX className="h-3.5 w-3.5 shrink-0 text-danger-fg" />;
    default:
      return <CircleDashed className="h-3.5 w-3.5 shrink-0 text-muted-foreground" />;
  }
}

export function WorkbenchGatePanel({
  className,
  onAfterSelect,
}: WorkbenchGatePanelProps) {
  const { t } = useT();
  const state = useWorkbenchStore();
  const gate = useMemo(() => selectGateView(state), [state]);
  const leftoverTokens = useMemo(() => selectLeftoverTokens(state), [state]);
  const activeEp = useMemo(() => selectActiveEp(state), [state]);

  const [query, setQuery] = useState("");
  const [onlyPending, setOnlyPending] = useState(false);

  const gateReasonText = (item: GateEpStatus): string => {
    if (!item.gated) return t("upstreamConnector.gateOffHint");
    if (item.ok) return t("upstreamConnector.runOk");
    switch (item.reason) {
      case "spec_changed":
        return t("upstreamConnector.gateReasonSpecChanged");
      case "unresolved_vars":
        return t("upstreamConnector.gateReasonUnresolved");
      case "spec_invalid":
        return t("upstreamConnector.gateReasonSpecInvalid");
      default:
        return t("upstreamConnector.gateReasonNotRun");
    }
  };

  const filteredItems = useMemo(() => {
    const q = query.trim().toLowerCase();
    return gate.items
      .map((item, idx) => ({ item, idx }))
      .filter(({ item }) => {
        if (onlyPending && (item.ok || !item.gated)) return false;
        if (!q) return true;
        return (
          item.name.toLowerCase().includes(q) ||
          item.method.toLowerCase().includes(q)
        );
      });
  }, [gate.items, query, onlyPending]);

  const allMet = gate.total > 0 && gate.ok === gate.total;

  return (
    <div
      className={cn(
        "flex flex-col h-full min-h-0 bg-transparent text-foreground",
        className,
      )}
    >
      <WorkbenchPanelHeader
        icon={<ShieldCheck className="h-3.5 w-3.5" />}
        title={t("upstreamConnector.sidebarGate")}
        count={
          <Badge
            variant={allMet ? "success" : gate.total > 0 ? "warning" : "neutral"}
            className="font-mono-tech tabular-nums"
          >
            {gate.ok}/{gate.total}
          </Badge>
        }
      />

      <WorkbenchPanelSearch
        value={query}
        onChange={setQuery}
        placeholder={t("upstreamConnector.searchGate")}
      />

      <div className="flex items-center gap-1 px-2 pb-1.5">
        <button
          type="button"
          onClick={() => setOnlyPending(false)}
          className={cn(
            "h-6 rounded-md px-2 text-[11px] font-medium transition-colors cursor-pointer",
            !onlyPending
              ? "bg-sidebar-active text-xblue"
              : "text-sidebar-muted hover:bg-sidebar-hover hover:text-sidebar-fg",
          )}
        >
          {t("common.all")}
        </button>
        <button
          type="button"
          onClick={() => setOnlyPending(true)}
          className={cn(
            "h-6 rounded-md px-2 text-[11px] font-medium transition-colors cursor-pointer",
            onlyPending
              ? "bg-sidebar-active text-xblue"
              : "text-sidebar-muted hover:bg-sidebar-hover hover:text-sidebar-fg",
          )}
        >
          {t("upstreamConnector.gateFilterPending")}
        </button>
      </div>

      <div className="flex-1 min-h-0 overflow-auto px-1.5 pb-2 space-y-2">
        {leftoverTokens.length > 0 && (
          <div className="rounded-lg border border-warning-border bg-warning-bg p-2.5 space-y-2">
            <div className="flex items-start gap-1.5 text-[11px] leading-snug text-warning-fg">
              <AlertTriangle className="h-3.5 w-3.5 shrink-0 mt-0.5" />
              <span>
                {t("upstreamConnector.staticTokenHint", {
                  headers: leftoverTokens.join(", "),
                })}
              </span>
            </div>
            <Button
              type="button"
              variant="warning"
              size="xs"
              onClick={() => {
                state.setReqTab("auth");
                onAfterSelect?.();
              }}
            >
              {t("upstreamConnector.authTab")}
            </Button>
          </div>
        )}

        {filteredItems.length === 0 ? (
          <EmptyState title={t("upstreamConnector.noEndpoints")} />
        ) : (
          <div className="space-y-0.5">
            {filteredItems.map(({ item, idx }) => {
              const isActive = activeEp?.id === item.id;
              return (
                <div
                  key={item.id}
                  role="button"
                  tabIndex={0}
                  onClick={() => {
                    state.switchEndpointByIndex(idx);
                    onAfterSelect?.();
                  }}
                  onKeyDown={(e) => {
                    if (e.key === "Enter" || e.key === " ") {
                      e.preventDefault();
                      state.switchEndpointByIndex(idx);
                      onAfterSelect?.();
                    }
                  }}
                  className={cn(
                    "flex h-8 items-center gap-1.5 rounded-md px-2 text-left transition-colors cursor-pointer",
                    isActive
                      ? "bg-sidebar-active text-xblue font-semibold"
                      : "text-sidebar-fg hover:bg-sidebar-hover",
                  )}
                >
                  <span
                    className="w-9 shrink-0 font-mono-tech text-[10px] font-bold uppercase tracking-tight"
                    style={{
                      color: `var(--wb-method-${methodTone(item.method)}, var(--foreground))`,
                    }}
                  >
                    {displayMethodBadge(item.method)}
                  </span>

                  <Tooltip content={gateReasonText(item)} side="right">
                    <span className="inline-flex shrink-0 items-center justify-center">
                      {gateStatusIcon(item)}
                    </span>
                  </Tooltip>

                  <span className="min-w-0 flex-1 truncate text-xs font-medium text-foreground">
                    {item.name}
                  </span>
                </div>
              );
            })}
          </div>
        )}
      </div>
    </div>
  );
}
