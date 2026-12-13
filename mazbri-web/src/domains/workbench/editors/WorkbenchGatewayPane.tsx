import type { ConnectorEndpoint } from "@/api/upstream-connectors";
import { Input, Switch, Tooltip } from "@/components/ui";
import { useT } from "@/locales";
import { suggestChannelCode } from "../engine/workbenchHelpers";
import { WorkbenchFieldSection, WorkbenchTopField } from "./WorkbenchForm";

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
      <WorkbenchFieldSection
        title={t("upstreamConnector.gatewaySection")}
        actions={
          <label className="inline-flex items-center gap-2 text-xs text-muted-foreground cursor-pointer select-none">
            <Switch
              checked={gateOn}
              disabled={!canWrite}
              aria-label={t("upstreamConnector.gate")}
              data-testid="wb-gateway-gate"
              onCheckedChange={(next) =>
                onUpdateEndpoint((ep) => ({ ...ep, gate: next }))
              }
            />
            <span className="font-medium text-foreground">
              {t("upstreamConnector.gate")}
            </span>
          </label>
        }
      >
        <div className="grid grid-cols-1 gap-x-5 gap-y-3 md:grid-cols-2">
          <WorkbenchTopField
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
          </WorkbenchTopField>

          <WorkbenchTopField
            label={
              <Tooltip
                content={t("upstreamConnector.pathPrefixTooltip")}
                side="top"
              >
                <span className="w-max cursor-help underline decoration-dashed decoration-border underline-offset-2">
                  {t("upstreamConnector.gatewayPrefixLabel")}
                </span>
              </Tooltip>
            }
            htmlFor="wb-gw-prefix"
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
          </WorkbenchTopField>
        </div>
      </WorkbenchFieldSection>
    </div>
  );
}
