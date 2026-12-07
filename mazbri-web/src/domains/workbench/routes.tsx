import { Suspense, lazy } from "react";
import type { RouteObject } from "react-router";
import { RequireRoles } from "@/components/layout/RequireRoles";
import { ROLES_ALL } from "@/utils/ops/roles";

const WorkbenchPage = lazy(() =>
  import("./WorkbenchPage").then((m) => ({ default: m.WorkbenchPage })),
);

export const workbenchRoutes: RouteObject[] = [
  {
    path: "/operations/upstream-supply/workbench",
    element: (
      <RequireRoles allow={ROLES_ALL}>
        <Suspense fallback={<div className="min-h-screen bg-canvas-bg" />}>
          <WorkbenchPage />
        </Suspense>
      </RequireRoles>
    ),
  },
];
