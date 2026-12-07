import { lazy } from "react";
import type { RouteObject } from "react-router";
import { RequireRoles } from "@/components/layout/RequireRoles";
import { ROLES_ALL } from "@/utils/ops/roles";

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

export const upstreamSupplyRoutes: RouteObject[] = [
  {
    path: "/operations/upstream-supply",
    element: (
      <RequireRoles allow={ROLES_ALL}>
        <UpstreamSupplyPage />
      </RequireRoles>
    ),
  },
  {
    path: "/operations/upstream-supply/suppliers/:id",
    element: (
      <RequireRoles allow={ROLES_ALL}>
        <SupplierDetailPage />
      </RequireRoles>
    ),
  },
];
