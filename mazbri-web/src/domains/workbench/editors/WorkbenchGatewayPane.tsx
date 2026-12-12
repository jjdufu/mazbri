import type { ConnectorEndpoint } from "@/api/upstream-connectors";
import { Switch, Tooltip } from "@/components/ui";
import { useT } from "@/locales";
import { suggestChannelCode } from "../engine/workbenchHelpers";

export interface WorkbenchGatewayPaneProps {
  endpoint: ConnectorEndpoint;
  activeIndex: number;
  canWrite: boolean;
  onUpdateEndpoint: (
    updater: (ep: ConnectorEndpoint) => ConnectorEndpoint,
  ) => void;
}

const INPUT_CLASS =
  "h-8 w-full max-w-md rounded-md border border-control-border bg-control-bg px-2.5 font-mono-tech text-xs text-foreground placeholder:text-muted-foreground/65 outline-none transition-colors hover:border-border-hover focus:border-xblue focus:bg-card focus:ring-2 focus:ring-xblue/20 disabled:opacity-60";

export function WorkbenchGatewayPane({
  endpoint,
  activeIndex,
  canWrite,
  onUpdateEndpoint,
}: WorkbenchGatewayPaneProps) {
  const { t } = useT();
  const gateOn = endpoint.gate !== false;

  return (
    <div className="grid max-w-2xl grid-cols-[var(--wb-label-col)_minmax(0,1fr)] items-center gap-x-3 gap-y-3 text-xs">
      <label htmlFor="wb-gw-channel" className="text-muted-foreground">
        {t("upstreamConnector.fields.channelCode")}
      </label>
      <input
        id="wb-gw-channel"
        type="text"
        value={endpoint.channel_code || ""}
        disabled={!canWrite}
        placeholder={suggestChannelCode(endpoint, activeIndex)}
        spellCheck={false}
        onChange={(e) => {
          const val = e.target.value;
          onUpdateEndpoint((ep) => ({ ...ep, channel_code: val }));
        }}
        className={INPUT_CLASS}
      />

      <Tooltip content={t("upstreamConnector.pathPrefixTooltip")} side="top">
        <label
          htmlFor="wb-gw-prefix"
          className="w-max cursor-help text-muted-foreground underline decoration-dashed decoration-border underline-offset-2"
        >
          {t("upstreamConnector.gatewayPrefixLabel")}
        </label>
      </Tooltip>
      <input
        id="wb-gw-prefix"
        type="text"
        value={endpoint.path_prefix || ""}
        disabled={!canWrite}
        placeholder={endpoint.path || "/"}
        spellCheck={false}
        onChange={(e) => {
          const val = e.target.value;
          onUpdateEndpoint((ep) => ({ ...ep, path_prefix: val }));
        }}
        className={INPUT_CLASS}
      />

      <span className="text-muted-foreground">{t("upstreamConnector.gate")}</span>
      <div className="flex items-center gap-2">
        <Switch
          checked={gateOn}
          disabled={!canWrite}
          aria-label={t("upstreamConnector.gate")}
          data-testid="wb-gateway-gate"
          onCheckedChange={(next) =>
            onUpdateEndpoint((ep) => ({ ...ep, gate: next }))
          }
        />
        <span className="text-muted-foreground">
          {gateOn
            ? t("upstreamConnector.gateOnHint")
            : t("upstreamConnector.gateOffHint")}
        </span>
      </div>
    </div>
  );
}
