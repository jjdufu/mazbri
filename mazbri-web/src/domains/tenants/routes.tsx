import { lazy } from "react";
import type { RouteObject } from "react-router";
import { RequireRoles } from "@/components/layout/RequireRoles";
import { ROLES_ALL } from "@/utils/ops/roles";

const TenantListPage = lazy(() =>
  import("./TenantListPage").then((m) => ({ default: m.TenantListPage })),
);
const TenantDetailPage = lazy(() =>
  import("./TenantDetailPage").then((m) => ({ default: m.TenantDetailPage })),
);

export const tenantsRoutes: RouteObject[] = [
  {
    path: "/operations/tenants",
    element: (
      <RequireRoles allow={ROLES_ALL}>
        <TenantListPage />
      </RequireRoles>
    ),
  },
  {
    path: "/operations/tenants/:code",
    element: (
      <RequireRoles allow={ROLES_ALL}>
        <TenantDetailPage />
      </RequireRoles>
    ),
  },
];
