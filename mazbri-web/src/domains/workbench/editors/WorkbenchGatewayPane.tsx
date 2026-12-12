import type { ConnectorEndpoint } from "@/api/upstream-connectors";
import { Input, Switch, Tooltip } from "@/components/ui";
import { useT } from "@/locales";
import { suggestChannelCode } from "../engine/workbenchHelpers";
import { WorkbenchFieldRow } from "./WorkbenchForm";

export interface WorkbenchGatewayPaneProps {
  endpoint: ConnectorEndpoint;
  activeIndex: number;
  canWrite: boolean;
  onUpdateEndpoint: (
    updater: (ep: ConnectorEndpoint) => ConnectorEndpoint,
  ) => void;
}

export function WorkbenchGatewayPane({
  endpoint,
  activeIndex,
  canWrite,
  onUpdateEndpoint,
}: WorkbenchGatewayPaneProps) {
  const { t } = useT();
  const gateOn = endpoint.gate !== false;

  return (
    <div className="flex w-full max-w-[var(--wb-form-max)] flex-col">
      <WorkbenchFieldRow
        label={t("upstreamConnector.fields.channelCode")}
        htmlFor="wb-gw-channel"
      >
        <Input
          id="wb-gw-channel"
          type="text"
          value={endpoint.channel_code || ""}
          disabled={!canWrite}
          placeholder={suggestChannelCode(endpoint, activeIndex)}
          spellCheck={false}
          className="font-mono-tech"
          onChange={(e) => {
            const val = e.target.value;
            onUpdateEndpoint((ep) => ({ ...ep, channel_code: val }));
          }}
        />
      </WorkbenchFieldRow>

      <WorkbenchFieldRow
        label={
          <Tooltip
            content={t("upstreamConnector.pathPrefixTooltip")}
            side="top"
          >
            <label
              htmlFor="wb-gw-prefix"
              className="w-max cursor-help underline decoration-dashed decoration-border underline-offset-2"
            >
              {t("upstreamConnector.gatewayPrefixLabel")}
            </label>
          </Tooltip>
        }
      >
        <Input
          id="wb-gw-prefix"
          type="text"
          value={endpoint.path_prefix || ""}
          disabled={!canWrite}
          placeholder={endpoint.path || "/"}
          spellCheck={false}
          className="font-mono-tech"
          onChange={(e) => {
            const val = e.target.value;
            onUpdateEndpoint((ep) => ({ ...ep, path_prefix: val }));
          }}
        />
      </WorkbenchFieldRow>

      <WorkbenchFieldRow label={t("upstreamConnector.gate")}>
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
          <span className="text-xs text-muted-foreground">
            {gateOn
              ? t("upstreamConnector.gateOnHint")
              : t("upstreamConnector.gateOffHint")}
          </span>
        </div>
      </WorkbenchFieldRow>
    </div>
  );
}
