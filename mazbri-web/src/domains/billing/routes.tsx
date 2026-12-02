import { lazy, type ReactNode } from "react";
import { Navigate, type RouteObject } from "react-router";
import { useAuthStore } from "@/stores/auth";
import type { AdminRole } from "@/types/api";
import { ROLES_BIZ, canAccessRoles } from "@/utils/ops/roles";

const BillingHubPage = lazy(() =>
  import("./BillingHubPage").then((m) => ({ default: m.BillingHubPage })),
);

function RequireBillingRole({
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

export const billingRoutes: RouteObject[] = [
  {
    path: "/operations/bills",
    element: (
      <RequireBillingRole allowedRoles={ROLES_BIZ}>
        <BillingHubPage />
      </RequireBillingRole>
    ),
  },
];
