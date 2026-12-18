import { useCallback, useEffect, useState } from "react";
import { useNavigate } from "react-router";
import { Loader2, Pencil } from "lucide-react";
import {
  fetchChannelById,
  type Channel,
  type ChannelBoundRoute,
} from "@/api/route-management";
import {
  Badge,
  Button,
  CopyableText,
  DetailKeyValueGrid,
  DetailSection,
  Drawer,
  EmptyState,
  StatusBadge,
} from "@/components/ui";
import { $t, useT } from "@/locales";
import { useAuthStore } from "@/stores/auth";
import { EMPTY_PLACEHOLDER, formatDateTime } from "@/utils/format";
import { isMfaStepUpCancelled } from "@/utils/http/mfa-cancelled";
import {
  isRequestCancelled,
  useAbortableRequest,
} from "@/utils/http/useAbortableRequest";
import { isBizRole } from "@/utils/ops/roles";
import { logger } from "@/utils/sys/logger";
import { showErrorToast } from "@/utils/ui/message-guard";
import { formatCostPrice } from "./costPrice";

export interface ChannelDetailDrawerProps {
  open: boolean;
  channelId: string;
  reloadToken?: number;
  onClose: () => void;
  onEdit: (channel: Channel) => void;
}

function formatRouteProduct(row: ChannelBoundRoute) {
  if (row.product_name && row.product_code) {
    return `${row.product_name} (${row.product_code})`;
  }
  return row.product_code || row.product_name || row.product_uuid;
}

function formatRouteTenant(row: ChannelBoundRoute) {
  if (row.tenant_name && row.tenant_code) {
    return `${row.tenant_name} (${row.tenant_code})`;
  }
  return row.tenant_code || row.tenant_name || row.tenant_id || EMPTY_PLACEHOLDER;
}

function formatSwitchCondition(cond: Record<string, unknown> | undefined) {
  const timeout =
    typeof cond?.timeout_ms === "number" ? `${cond.timeout_ms}ms` : EMPTY_PLACEHOLDER;
  const retries =
    typeof cond?.max_retries === "number" ? `${cond.max_retries}` : EMPTY_PLACEHOLDER;
  return `${timeout} / ${retries}`;
}

function statusKey(status: string): string {
  if (status === "active") return "ACTIVE";
  if (status === "suspended") return "SUSPENDED";
  return "DISABLED";
}

export function ChannelDetailDrawer({
  open,
  channelId,
  reloadToken = 0,
  onClose,
  onEdit,
}: ChannelDetailDrawerProps) {
  const { t } = useT();
  const navigate = useNavigate();
  const role = useAuthStore((s) => s.info.role);
  const canWrite = isBizRole(role);

  const [loading, setLoading] = useState(false);
  const [channel, setChannel] = useState<Channel | null>(null);
  const detailReq = useAbortableRequest();

  const loadDetail = useCallback(async () => {
    if (!channelId) {
      detailReq.abort();
      setChannel(null);
      return;
    }
    const { signal, isCurrent } = detailReq.begin();
    setLoading(true);
    try {
      const data = await fetchChannelById(channelId, signal);
      if (!isCurrent()) return;
      setChannel(data);
    } catch (error) {
      if (isRequestCancelled(error) || isMfaStepUpCancelled(error)) return;
      logger.error("Failed to load channel detail:", error);
      showErrorToast($t("channels.detail.loadFailed"));
    } finally {
      if (isCurrent()) setLoading(false);
    }
  }, [channelId, detailReq]);

  useEffect(() => {
    if (open && channelId) {
      void loadDetail();
    } else {
      detailReq.abort();
    }
  }, [open, channelId, reloadToken, loadDetail, detailReq]);

  const channelStatusLabel = (s: string) => {
    if (s === "active") return t("channels.status.active");
    if (s === "inactive") return t("channels.status.inactive");
    if (s === "suspended") return t("channels.status.suspended");
    return s || EMPTY_PLACEHOLDER;
  };

  const boundRoutes = channel?.routes ?? [];
  const hasCustomConfig = Boolean(
    channel?.config && Object.keys(channel.config).length > 0,
  );

  return (
    <Drawer
      open={open}
      onClose={onClose}
      title={
        <span className="inline-flex items-center gap-2 min-w-0">
          <span className="truncate">
            {channel?.name || t("channels.detail.pageTitle")}
          </span>
          {channel && (
            <StatusBadge
              status={statusKey(channel.status)}
              label={channelStatusLabel(channel.status)}
            />
          )}
        </span>
      }
      subtitle={channel?.channel_code || ""}
      size="md"
      testId="channel-detail-drawer"
      footer={
        canWrite && channel ? (
          <Button
            type="button"
            variant="primary"
            size="md"
            onClick={() => onEdit(channel)}
          >
            <Pencil className="h-3.5 w-3.5" />
            {t("channels.actions.edit")}
          </Button>
        ) : undefined
      }
    >
      {loading && !channel ? (
        <div className="flex items-center justify-center py-12">
          <Loader2 className="h-5 w-5 animate-spin text-primary" />
        </div>
      ) : channel ? (
        <div className="space-y-5">
          <DetailSection title={t("channels.detail.basicInfoTitle")}>
            <DetailKeyValueGrid
              variant="between"
              items={[
                {
                  key: "channelCode",
                  label: t("channels.fields.channelCode"),
                  value: <CopyableText value={channel.channel_code} />,
                },
                {
                  key: "id",
                  label: t("channels.fields.id"),
                  value: <CopyableText value={channel.id} truncate />,
                },
                {
                  key: "supplier",
                  label: t("channels.fields.supplier"),
                  value: (
                    <span className="inline-flex items-center justify-end gap-2 flex-wrap">
                      <span>{channel.supplier_name || EMPTY_PLACEHOLDER}</span>
                      {channel.supplier_code && (
                        <span className="text-muted-foreground font-mono-tech">
                          ({channel.supplier_code})
                        </span>
                      )}
                      {channel.supplier_id && (
                        <Button
                          type="button"
                          variant="link"
                          size="xs"
                          onClick={() => {
                            onClose();
                            navigate(
                              `/operations/upstream-supply/suppliers/${channel.supplier_id}`,
                            );
                          }}
                        >
                          {t("channels.detail.viewSupplier")}
                        </Button>
                      )}
                    </span>
                  ),
                },
                {
                  key: "pathPrefix",
                  label: t("channels.fields.pathPrefix"),
                  mono: true,
                  value: channel.path_prefix || EMPTY_PLACEHOLDER,
                },
                {
                  key: "costPrice",
                  label: t("channels.fields.costPrice"),
                  mono: true,
                  value: formatCostPrice(channel.cost_price),
                },
                {
                  key: "qpsLimit",
                  label: t("channels.fields.qpsLimit"),
                  value:
                    channel.qps_limit > 0 ? (
                      <span className="font-mono-tech tabular-nums">
                        {channel.qps_limit} {t("channels.fields.qpsUnit")}
                      </span>
                    ) : (
                      <Badge variant="outline">
                        {t("channels.fields.qpsUnlimited")}
                      </Badge>
                    ),
                },
                {
                  key: "outboundMode",
                  label: t("channels.detail.egressMode"),
                  value: hasCustomConfig
                    ? t("channels.detail.egressConfigured")
                    : t("channels.detail.egressDefault"),
                },
                {
                  key: "createdAt",
                  label: t("common.fields.createdAt"),
                  mono: true,
                  value: formatDateTime(channel.created_at),
                },
                {
                  key: "updatedAt",
                  label: t("common.fields.updatedAt"),
                  mono: true,
                  value: formatDateTime(channel.updated_at),
                },
              ]}
            />
          </DetailSection>

          <DetailSection
            title={t("channels.detail.routesSectionTitle")}
            divider
          >
            {boundRoutes.length > 0 ? (
              <div className="space-y-2">
                {boundRoutes.map((r) => (
                  <div
                    key={r.binding_id}
                    className="rounded-lg border border-border-subtle bg-muted/20 px-3 py-2.5 space-y-1.5"
                  >
                    <div className="flex flex-wrap items-center justify-between gap-2">
                      <span className="font-medium text-foreground min-w-0 truncate">
                        {formatRouteProduct(r)}
                      </span>
                      {!r.tenant_id ? (
                        <Badge variant="outline">
                          {t("channels.detail.routeGlobal")}
                        </Badge>
                      ) : (
                        <span className="text-[11px] text-muted-foreground truncate max-w-[220px]">
                          {formatRouteTenant(r)}
                        </span>
                      )}
                    </div>
                    <div className="flex flex-wrap items-center gap-x-4 gap-y-1 text-[11px] text-muted-foreground">
                      <span>
                        {t("channels.detail.routePriority")}{" "}
                        <span className="font-mono-tech tabular-nums text-foreground">
                          {r.priority}
                        </span>
                      </span>
                      <span>
                        {t("channels.detail.routeOrder")}{" "}
                        <span className="font-mono-tech tabular-nums text-foreground">
                          #{r.channel_order}
                        </span>
                      </span>
                      <span>
                        {t("channels.detail.routeTimeout")}{" "}
                        <span className="font-mono-tech tabular-nums text-foreground">
                          {formatSwitchCondition(r.switch_condition)}
                        </span>
                      </span>
                    </div>
                  </div>
                ))}
              </div>
            ) : (
              <EmptyState title={t("channels.detail.routesEmpty")} />
            )}
          </DetailSection>
        </div>
      ) : null}
    </Drawer>
  );
}
