import { lazy, type ReactNode } from "react";
import { Navigate, type RouteObject } from "react-router";
import { useAuthStore } from "@/stores/auth";
import type { AdminRole } from "@/types/api";
import { ROLES_ALL, canAccessRoles } from "@/utils/ops/roles";

const UpstreamSupplyPage = lazy(() =>
  import("./UpstreamSupplyPage").then((m) => ({
    default: m.UpstreamSupplyPage,
  })),
);
const SupplierDetailPage = lazy(() =>
  import("./SupplierDetailPage").then((m) => ({
    default: m.SupplierDetailPage,
  })),
);

function RequireUpstreamSupplyRole({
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

export const upstreamSupplyRoutes: RouteObject[] = [
  {
    path: "/operations/upstream-supply",
    element: (
      <RequireUpstreamSupplyRole allowedRoles={ROLES_ALL}>
        <UpstreamSupplyPage />
      </RequireUpstreamSupplyRole>
    ),
  },
  {
    path: "/operations/upstream-supply/suppliers/:id",
    element: (
      <RequireUpstreamSupplyRole allowedRoles={ROLES_ALL}>
        <SupplierDetailPage />
      </RequireUpstreamSupplyRole>
    ),
  },
];
