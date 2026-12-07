import { lazy } from "react";
import type { RouteObject } from "react-router";
import { RequireRoles } from "@/components/layout/RequireRoles";
import { ROLES_ADMIN } from "@/utils/ops/roles";

const UsersPage = lazy(() =>
  import("./users/UsersPage").then((m) => ({ default: m.UsersPage })),
);
const CertificatesPage = lazy(() =>
  import("./certificates/CertificatesPage").then((m) => ({
    default: m.CertificatesPage,
  })),
);
const SystemSettingsPage = lazy(() =>
  import("./system/SystemSettingsPage").then((m) => ({
    default: m.SystemSettingsPage,
  })),
);
const AuditLogsPage = lazy(() =>
  import("./audit-logs/AuditLogsPage").then((m) => ({
    default: m.AuditLogsPage,
  })),
);
const ConfigCenterPage = lazy(() =>
  import("./config-center/ConfigCenterPage").then((m) => ({
    default: m.ConfigCenterPage,
  })),
);

export const controlPanelRoutes: RouteObject[] = [
  {
    path: "/control-panel/users",
    element: (
      <RequireRoles allow={ROLES_ADMIN}>
        <UsersPage />
      </RequireRoles>
    ),
  },
  {
    path: "/control-panel/certificates",
    element: (
      <RequireRoles allow={ROLES_ADMIN}>
        <CertificatesPage />
      </RequireRoles>
    ),
  },
  {
    path: "/control-panel/system",
    element: (
      <RequireRoles allow={ROLES_ADMIN}>
        <SystemSettingsPage />
      </RequireRoles>
    ),
  },
  {
    path: "/control-panel/audit-logs",
    element: (
      <RequireRoles allow={ROLES_ADMIN}>
        <AuditLogsPage />
      </RequireRoles>
    ),
  },
  {
    path: "/control-panel/config-center",
    element: (
      <RequireRoles allow={ROLES_ADMIN}>
        <ConfigCenterPage />
      </RequireRoles>
    ),
  },
];
