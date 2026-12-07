import type { ReactNode } from "react";
import { Navigate } from "react-router";
import { useAuthStore } from "@/stores/auth";
import type { AdminRole } from "@/types/api";
import { canAccessRoles } from "@/utils/ops/roles";

export interface RequireRolesProps {
  allow: readonly AdminRole[];
  children: ReactNode;
}

export function RequireRoles({ allow, children }: RequireRolesProps) {
  const role = useAuthStore((s) => s.info.role);
  if (!canAccessRoles(role, allow)) {
    return <Navigate to="/403" replace />;
  }
  return <>{children}</>;
}
