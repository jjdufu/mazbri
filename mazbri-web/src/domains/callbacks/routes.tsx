import { lazy } from "react";
import type { RouteObject } from "react-router";
import { RequireRoles } from "@/components/layout/RequireRoles";
import { ROLES_ALL } from "@/utils/ops/roles";

const CallbacksPage = lazy(() =>
  import("./CallbacksPage").then((m) => ({ default: m.CallbacksPage })),
);

export const callbacksRoutes: RouteObject[] = [
  {
    path: "/operations/callbacks",
    element: (
      <RequireRoles allow={ROLES_ALL}>
        <CallbacksPage />
      </RequireRoles>
    ),
  },
];
