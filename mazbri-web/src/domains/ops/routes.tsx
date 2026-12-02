import React, { lazy, type ReactNode } from "react";
import { Navigate, type RouteObject } from "react-router";
import { useAuthStore } from "@/stores/auth";
import type { AdminRole } from "@/types/api";
import {
  ROLES_ADMIN,
  ROLES_ALL,
  ROLES_BIZ,
  canAccessRoles,
} from "@/utils/ops/roles";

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
const NodesPage = lazy(() =>
  import("./runtime/NodesPage").then((m) => ({ default: m.NodesPage })),
);
const InfraPage = lazy(() =>
  import("./runtime/InfraPage").then((m) => ({ default: m.InfraPage })),
);
const PipelinePage = lazy(() =>
  import("./runtime/PipelinePage").then((m) => ({ default: m.PipelinePage })),
);
const ServiceDetailPage = lazy(() =>
  import("./services/ServiceDetailPage").then((m) => ({
    default: m.ServiceDetailPage,
  })),
);

function RequireOpsRole({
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

export const opsRoutes: RouteObject[] = [
  {
    path: "/dashboard",
    element: (
      <RequireOpsRole allowedRoles={ROLES_ALL}>
        <OverviewPage />
      </RequireOpsRole>
    ),
  },
  {
    path: "/ops/traffic",
    element: (
      <RequireOpsRole allowedRoles={ROLES_ALL}>
        <TrafficPage />
      </RequireOpsRole>
    ),
  },
  {
    path: "/ops/traces/:traceId",
    element: (
      <RequireOpsRole allowedRoles={ROLES_ADMIN}>
        <TraceDetailPage />
      </RequireOpsRole>
    ),
  },
  {
    path: "/ops/alerts",
    element: (
      <RequireOpsRole allowedRoles={ROLES_ALL}>
        <AlertsPage />
      </RequireOpsRole>
    ),
  },
  {
    path: "/ops/nodes",
    element: (
      <RequireOpsRole allowedRoles={ROLES_ALL}>
        <NodesPage />
      </RequireOpsRole>
    ),
  },
  {
    path: "/ops/infra",
    element: (
      <RequireOpsRole allowedRoles={ROLES_ADMIN}>
        <InfraPage />
      </RequireOpsRole>
    ),
  },
  {
    path: "/ops/pipeline",
    element: (
      <RequireOpsRole allowedRoles={ROLES_BIZ}>
        <PipelinePage />
      </RequireOpsRole>
    ),
  },
  {
    path: "/ops/services/:service",
    element: (
      <RequireOpsRole allowedRoles={ROLES_ADMIN}>
        <ServiceDetailPage />
      </RequireOpsRole>
    ),
  },
];
