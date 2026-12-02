import { lazy } from "react";
import type { RouteObject } from "react-router";
import { AdminRouteGuard } from "./shared/AdminRouteGuard";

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
      <AdminRouteGuard>
        <UsersPage />
      </AdminRouteGuard>
    ),
  },
  {
    path: "/control-panel/certificates",
    element: (
      <AdminRouteGuard>
        <CertificatesPage />
      </AdminRouteGuard>
    ),
  },
  {
    path: "/control-panel/system",
    element: (
      <AdminRouteGuard>
        <SystemSettingsPage />
      </AdminRouteGuard>
    ),
  },
  {
    path: "/control-panel/audit-logs",
    element: (
      <AdminRouteGuard>
        <AuditLogsPage />
      </AdminRouteGuard>
    ),
  },
  {
    path: "/control-panel/config-center",
    element: (
      <AdminRouteGuard>
        <ConfigCenterPage />
      </AdminRouteGuard>
    ),
  },
];
