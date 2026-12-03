import { lazy, type ReactNode } from "react";
import { Navigate, type RouteObject } from "react-router";
import { useAuthStore } from "@/stores/auth";
import type { AdminRole } from "@/types/api";
import { ROLES_ALL, canAccessRoles } from "@/utils/ops/roles";

const TenantListPage = lazy(() =>
  import("./TenantListPage").then((m) => ({ default: m.TenantListPage })),
);
const TenantDetailPage = lazy(() =>
  import("./TenantDetailPage").then((m) => ({ default: m.TenantDetailPage })),
);

function RequireTenantRole({
  allowedRoles,
  children,
}: {
  allowedRoles: readonly AdminRole[];
  children: ReactNode;
}) {
  const role = useAuthStore((s) => s.info.role);
  if (!canAccessRoles(role, allowedRoles)) {
    return <Navigate to="/403" replace />;
  }
  return <>{children}</>;
}

export const tenantsRoutes: RouteObject[] = [
  {
    path: "/operations/tenants",
    element: (
      <RequireTenantRole allowedRoles={ROLES_ALL}>
        <TenantListPage />
      </RequireTenantRole>
    ),
  },
  {
    path: "/operations/tenants/:code",
    element: (
      <RequireTenantRole allowedRoles={ROLES_ALL}>
        <TenantDetailPage />
      </RequireTenantRole>
    ),
  },
];
