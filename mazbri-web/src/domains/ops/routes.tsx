import { lazy } from "react";
import type { RouteObject } from "react-router";
import { RequireRoles } from "@/components/layout/RequireRoles";
import { ROLES_ADMIN, ROLES_ALL, ROLES_BIZ } from "@/utils/ops/roles";

const OverviewPage = lazy(() =>
  import("./overview/OverviewPage").then((m) => ({ default: m.OverviewPage })),
);
const TrafficPage = lazy(() =>
  import("./traffic/TrafficPage").then((m) => ({ default: m.TrafficPage })),
);
const TraceDetailPage = lazy(() =>
  import("./traces/TraceDetailPage").then((m) => ({
    default: m.TraceDetailPage,
  })),
);
const AlertsPage = lazy(() =>
  import("./alerts/AlertsPage").then((m) => ({ default: m.AlertsPage })),
);
const InfraPage = lazy(() =>
  import("./runtime/InfraPage").then((m) => ({ default: m.InfraPage })),
);
const PipelinePage = lazy(() =>
  import("./runtime/PipelinePage").then((m) => ({ default: m.PipelinePage })),
);

export const opsRoutes: RouteObject[] = [
  {
    path: "/dashboard",
    element: (
      <RequireRoles allow={ROLES_ALL}>
        <OverviewPage />
      </RequireRoles>
    ),
  },
  {
    path: "/ops/traffic",
    element: (
      <RequireRoles allow={ROLES_ALL}>
        <TrafficPage />
      </RequireRoles>
    ),
  },
  {
    path: "/ops/traces/:traceId",
    element: (
      <RequireRoles allow={ROLES_ADMIN}>
        <TraceDetailPage />
      </RequireRoles>
    ),
  },
  {
    path: "/ops/alerts",
    element: (
      <RequireRoles allow={ROLES_ALL}>
        <AlertsPage />
      </RequireRoles>
    ),
  },
  {
    path: "/ops/infra",
    element: (
      <RequireRoles allow={ROLES_ALL}>
        <InfraPage />
      </RequireRoles>
    ),
  },
  {
    path: "/ops/pipeline",
    element: (
      <RequireRoles allow={ROLES_BIZ}>
        <PipelinePage />
      </RequireRoles>
    ),
  },
];
