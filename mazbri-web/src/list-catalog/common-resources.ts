import type { ResourceFilterCatalog } from "@/types/list-query";
import {
  DATETIME_OPS,
  ENUM_OPS,
  NUMBER_OPS,
  STRING_OPS,
} from "@/types/list-query";

export const productsCatalog: ResourceFilterCatalog = {
  resource: "products",
  max_filters: 16,
  fields: [
    {
      field: "product_id",
      value_type: "string",
      ops: ["eq", "contains"],
      in_q: true,
      label_key: "product.columns.productId",
    },
    {
      field: "name",
      value_type: "string",
      ops: STRING_OPS,
      in_q: true,
      label_key: "product.columns.name",
    },
    {
      field: "timeout_secs",
      value_type: "int",
      ops: NUMBER_OPS,
      label_key: "product.fields.timeout",
      unit: "s",
    },
    {
      field: "cb_pro_enabled",
      value_type: "bool",
      ops: ["eq"],
      label_key: "product.fields.cbProEnabled",
    },
    {
      field: "enabled",
      value_type: "bool",
      ops: ["eq"],
      label_key: "product.columns.enabled",
    },
    {
      field: "created_at",
      value_type: "datetime",
      ops: DATETIME_OPS,
      label_key: "common.fields.createdAt",
    },
  ],
};

export const suppliersCatalog: ResourceFilterCatalog = {
  resource: "suppliers",
  max_filters: 16,
  fields: [
    {
      field: "name",
      value_type: "string",
      ops: STRING_OPS,
      in_q: true,
      label_key: "common.fields.name",
    },
    {
      field: "supplier_code",
      value_type: "string",
      ops: ["eq", "contains"],
      in_q: true,
      label_key: "listFilters.fields.supplierCode",
    },
    {
      field: "upstream_url",
      value_type: "string",
      ops: ["eq", "contains"],
      in_q: true,
      label_key: "supplier.fields.upstreamUrl",
    },
    {
      field: "upstream_type",
      value_type: "enum",
      ops: ENUM_OPS,
      label_key: "supplier.fields.upstreamType",
      enum_values: ["microservice", "transparent"],
      enum_label_keys: [
        "supplier.upstreamOptions.microservice",
        "supplier.upstreamOptions.transparent",
      ],
    },
    {
      field: "status",
      value_type: "enum",
      ops: ENUM_OPS,
      label_key: "common.fields.status",
      enum_values: ["active", "inactive", "suspended"],
      enum_label_keys: [
        "common.status.active",
        "common.status.disabled",
        "common.status.suspended",
      ],
    },
  ],
};

export const channelsCatalog: ResourceFilterCatalog = {
  resource: "channels",
  max_filters: 16,
  fields: [
    {
      field: "name",
      value_type: "string",
      ops: STRING_OPS,
      in_q: true,
      label_key: "channels.fields.name",
    },
    {
      field: "channel_code",
      value_type: "string",
      ops: ["eq", "contains"],
      in_q: true,
      label_key: "channels.fields.channelCode",
    },
    {
      field: "supplier_code",
      value_type: "string",
      ops: ["eq", "contains"],
      in_q: true,
      label_key: "listFilters.fields.supplierCode",
    },
    {
      field: "supplier_name",
      value_type: "string",
      ops: ["eq", "contains"],
      in_q: true,
      label_key: "listFilters.fields.supplierName",
    },
    {
      field: "status",
      value_type: "enum",
      ops: ENUM_OPS,
      label_key: "common.fields.status",
      enum_values: ["active", "inactive", "suspended"],
      enum_label_keys: [
        "common.status.active",
        "common.status.disabled",
        "common.status.suspended",
      ],
    },
    {
      field: "cost_price",
      value_type: "decimal",
      ops: NUMBER_OPS,
      label_key: "channels.fields.costPrice",
    },
    {
      field: "qps_limit",
      value_type: "int",
      ops: NUMBER_OPS,
      label_key: "channels.fields.qpsLimit",
    },
  ],
};

export const authorizationsCatalog: ResourceFilterCatalog = {
  resource: "authorizations",
  max_filters: 16,
  fields: [
    {
      field: "tenant_code",
      value_type: "string",
      ops: STRING_OPS,
      in_q: true,
      label_key: "authorization.list.tenantCode",
    },
    {
      field: "tenant_name",
      value_type: "string",
      ops: STRING_OPS,
      in_q: true,
      label_key: "authorization.list.tenantName",
    },
    {
      field: "product_code",
      value_type: "string",
      ops: STRING_OPS,
      in_q: true,
      label_key: "authorization.list.productCode",
    },
    {
      field: "product_name",
      value_type: "string",
      ops: STRING_OPS,
      in_q: true,
      label_key: "authorization.list.productName",
    },
    {
      field: "unit_price",
      value_type: "decimal",
      ops: NUMBER_OPS,
      label_key: "authorization.list.unitPrice",
    },
    {
      field: "cb_pro_fallback",
      value_type: "bool",
      ops: ["eq"],
      label_key: "authorization.config.cbProFallback",
    },
    {
      field: "created_at",
      value_type: "datetime",
      ops: DATETIME_OPS,
      label_key: "authorization.list.createdAt",
    },
  ],
};

export const billsCatalog: ResourceFilterCatalog = {
  resource: "bills",
  max_filters: 16,
  fields: [
    {
      field: "tenant_code",
      value_type: "string",
      ops: STRING_OPS,
      in_q: true,
      label_key: "billing.columns.tenantCode",
    },
    {
      field: "tenant_name",
      value_type: "string",
      ops: STRING_OPS,
      in_q: true,
      label_key: "billing.columns.tenantName",
    },
    {
      field: "bill_kind",
      value_type: "enum",
      ops: ENUM_OPS,
      in_q: true,
      label_key: "billing.columns.billKind",
      enum_values: ["customer", "upstream"],
    },
    {
      field: "status",
      value_type: "enum",
      ops: ENUM_OPS,
      in_q: true,
      label_key: "billing.columns.status",
      enum_values: ["pending", "processing", "paid", "overdue", "cancelled"],
      enum_label_keys: [
        "billing.status.pending",
        "billing.status.processing",
        "billing.status.paid",
        "billing.status.overdue",
        "billing.status.cancelled",
      ],
    },
    {
      field: "total",
      value_type: "decimal",
      ops: NUMBER_OPS,
      label_key: "billing.columns.total",
    },
    {
      field: "period_start",
      value_type: "datetime",
      ops: DATETIME_OPS,
      label_key: "billing.columns.periodStart",
    },
    {
      field: "period_end",
      value_type: "datetime",
      ops: DATETIME_OPS,
      label_key: "billing.columns.periodEnd",
    },
  ],
};

export const reconciliationCatalog: ResourceFilterCatalog = {
  resource: "usage_reconciliation",
  max_filters: 16,
  fields: [
    {
      field: "reconciliation_date",
      value_type: "datetime",
      ops: DATETIME_OPS,
      in_q: true,
      label_key: "billing.reconciliation.columns.date",
    },
    {
      field: "status",
      value_type: "enum",
      ops: ENUM_OPS,
      in_q: true,
      label_key: "billing.reconciliation.columns.status",
      enum_values: ["ok", "flagged", "error", "acknowledged", "resolved"],
    },
    {
      field: "billable_call_count",
      value_type: "int",
      ops: NUMBER_OPS,
      label_key: "billing.reconciliation.columns.oltp",
    },
    {
      field: "gateway_call_count",
      value_type: "int",
      ops: NUMBER_OPS,
      label_key: "billing.reconciliation.columns.gateway",
    },
    {
      field: "upstream_preagg_call_count",
      value_type: "int",
      ops: NUMBER_OPS,
      label_key: "billing.reconciliation.columns.olap",
    },
    {
      field: "discrepancy_ratio",
      value_type: "decimal",
      ops: NUMBER_OPS,
      label_key: "billing.reconciliation.columns.ratio",
    },
  ],
};

export const usersCatalog: ResourceFilterCatalog = {
  resource: "admins",
  max_filters: 16,
  fields: [
    {
      field: "username",
      value_type: "string",
      ops: STRING_OPS,
      in_q: true,
      label_key: "userManagement.list.columns.username",
    },
    {
      field: "display_name",
      value_type: "string",
      ops: STRING_OPS,
      in_q: true,
      label_key: "userManagement.list.columns.displayName",
    },
    {
      field: "email",
      value_type: "string",
      ops: STRING_OPS,
      in_q: true,
      label_key: "userManagement.list.columns.email",
    },
    {
      field: "role",
      value_type: "enum",
      ops: ENUM_OPS,
      label_key: "userManagement.list.columns.role",
      enum_values: ["R_ADMIN", "R_FINANCE", "R_VIEWER"],
    },
    {
      field: "status",
      value_type: "enum",
      ops: ENUM_OPS,
      label_key: "userManagement.list.columns.status",
      enum_values: ["active", "inactive"],
      enum_label_keys: [
        "userManagement.status.active",
        "userManagement.status.inactive",
      ],
    },
    {
      field: "mfa_enabled",
      value_type: "bool",
      ops: ["eq"],
      label_key: "userManagement.list.columns.mfa",
    },
    {
      field: "last_login_at",
      value_type: "datetime",
      ops: DATETIME_OPS,
      label_key: "userManagement.list.columns.lastLogin",
    },
  ],
};

export const routesCatalog: ResourceFilterCatalog = {
  resource: "routes",
  max_filters: 16,
  fields: [
    {
      field: "tenant_id",
      value_type: "uuid",
      ops: ["eq", "in"],
      in_q: true,
      label_key: "listFilters.fields.tenantId",
    },
    {
      field: "product_id",
      value_type: "uuid",
      ops: ["eq", "in"],
      in_q: true,
      label_key: "listFilters.fields.productId",
    },
    {
      field: "tenant_code",
      value_type: "string",
      ops: STRING_OPS,
      in_q: true,
      label_key: "authorization.list.tenantCode",
    },
    {
      field: "tenant_name",
      value_type: "string",
      ops: STRING_OPS,
      in_q: true,
      label_key: "authorization.list.tenantName",
    },
    {
      field: "product_code",
      value_type: "string",
      ops: STRING_OPS,
      in_q: true,
      label_key: "authorization.list.productCode",
    },
    {
      field: "product_name",
      value_type: "string",
      ops: STRING_OPS,
      in_q: true,
      label_key: "authorization.list.productName",
    },
    {
      field: "status",
      value_type: "enum",
      ops: ENUM_OPS,
      label_key: "routes.columns.status",
      enum_values: ["active", "inactive", "suspended"],
    },
    {
      field: "priority",
      value_type: "int",
      ops: NUMBER_OPS,
      label_key: "routes.columns.priority",
    },
    {
      field: "created_at",
      value_type: "datetime",
      ops: DATETIME_OPS,
      label_key: "common.fields.createdAt",
    },
  ],
};

export const configCenterCatalog: ResourceFilterCatalog = {
  resource: "config_center",
  max_filters: 16,
  fields: [
    {
      field: "service_name",
      value_type: "string",
      ops: ["eq", "contains"],
      in_q: true,
      label_key: "configCenter.columns.serviceName",
    },
    {
      field: "updated_by",
      value_type: "string",
      ops: ["contains"],
      in_q: true,
      label_key: "configCenter.columns.updatedBy",
    },
    {
      field: "updated_at",
      value_type: "datetime",
      ops: ["gte", "lte", "between"],
      label_key: "configCenter.columns.updatedAt",
    },
  ],
};

export const auditLogsCatalog: ResourceFilterCatalog = {
  resource: "audit_logs",
  max_filters: 16,
  fields: [
    {
      field: "actor_name",
      value_type: "string",
      ops: STRING_OPS,
      in_q: true,
      label_key: "auditLogs.columns.actorName",
    },
    {
      field: "action",
      value_type: "string",
      ops: STRING_OPS,
      in_q: true,
      label_key: "auditLogs.columns.action",
    },
    {
      field: "resource_type",
      value_type: "string",
      ops: STRING_OPS,
      in_q: true,
      label_key: "auditLogs.columns.resourceType",
    },
    {
      field: "status",
      value_type: "enum",
      ops: ENUM_OPS,
      label_key: "auditLogs.columns.status",
      enum_values: ["success", "failure", "denied", "error"],
    },
    {
      field: "ip_address",
      value_type: "string",
      ops: ["eq", "contains"],
      in_q: true,
      label_key: "auditLogs.columns.ipAddress",
    },
    {
      field: "timestamp",
      value_type: "datetime",
      ops: DATETIME_OPS,
      label_key: "auditLogs.columns.timestamp",
    },
  ],
};

export const alertEventsCatalog: ResourceFilterCatalog = {
  resource: "alert_events",
  max_filters: 8,
  fields: [
    {
      field: "rule_name",
      value_type: "string",
      ops: ["contains"],
      in_q: true,
      label_key: "ops.alerts.columns.rule",
    },
    {
      field: "status",
      value_type: "enum",
      ops: ["eq"],
      label_key: "ops.alerts.columns.status",
      enum_values: ["firing", "resolved"],
      enum_label_keys: [
        "ops.alerts.status.firing",
        "ops.alerts.status.resolved",
      ],
    },
    {
      field: "severity",
      value_type: "enum",
      ops: ["eq"],
      label_key: "ops.alerts.columns.severity",
      enum_values: ["critical", "warning", "info"],
      enum_label_keys: [
        "ops.alerts.severity.critical",
        "ops.alerts.severity.warning",
        "ops.alerts.severity.info",
      ],
    },
  ],
};

export const alertRulesCatalog: ResourceFilterCatalog = {
  resource: "alert_rules",
  max_filters: 8,
  fields: [
    {
      field: "name",
      value_type: "string",
      ops: STRING_OPS,
      in_q: true,
      label_key: "ops.alerts.rules.columns.name",
    },
    {
      field: "severity",
      value_type: "enum",
      ops: ["eq"],
      label_key: "ops.alerts.rules.columns.severity",
      enum_values: ["critical", "warning", "info"],
      enum_label_keys: [
        "ops.alerts.severity.critical",
        "ops.alerts.severity.warning",
        "ops.alerts.severity.info",
      ],
    },
    {
      field: "enabled",
      value_type: "enum",
      ops: ["eq"],
      label_key: "ops.alerts.columns.status",
      enum_values: ["enabled", "disabled"],
      enum_label_keys: ["common.status.enabled", "common.status.disabled"],
    },
  ],
};
