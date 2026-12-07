import { lazy } from "react";
import type { RouteObject } from "react-router";
import { RequireRoles } from "@/components/layout/RequireRoles";
import { ROLES_BIZ } from "@/utils/ops/roles";

const BillingHubPage = lazy(() =>
  import("./BillingHubPage").then((m) => ({ default: m.BillingHubPage })),
);

export const billingRoutes: RouteObject[] = [
  {
    path: "/operations/bills",
    element: (
      <RequireRoles allow={ROLES_BIZ}>
        <BillingHubPage />
      </RequireRoles>
    ),
  },
];
