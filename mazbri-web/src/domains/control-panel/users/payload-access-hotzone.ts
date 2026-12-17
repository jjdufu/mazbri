import type { AdminRole } from "@/types/api/admin";
import { isAdminRole } from "@/utils/ops/roles";

export const HOTZONE_WINDOW_MS = 2000;
export const HOTZONE_REQUIRED_CLICKS = 5;

export function canUsePayloadAccessHotzone(params: {
  currentUserRole: string | null | undefined;
  targetRole: AdminRole | string | null | undefined;
  mfaRequired: boolean;
}): boolean {
  return (
    isAdminRole(params.currentUserRole) &&
    params.targetRole !== "R_ADMIN" &&
    params.mfaRequired === true
  );
}

export function recordHotzoneClick(
  timestamps: readonly number[],
  now: number,
  windowMs = HOTZONE_WINDOW_MS,
  requiredClicks = HOTZONE_REQUIRED_CLICKS,
): { triggered: boolean; nextTimestamps: number[] } {
  const recent = timestamps.filter((ts) => now >= ts && now - ts <= windowMs);
  recent.push(now);
  if (recent.length >= requiredClicks) {
    return { triggered: true, nextTimestamps: [] };
  }
  return { triggered: false, nextTimestamps: recent };
}

export function resolveEditPayloadAccessPatch(params: {
  currentUserRole: string | null | undefined;
  isSuperAdminTarget: boolean;
  initialPayloadAccess: boolean | undefined;
  currentPayloadAccess: boolean | undefined;
  mfaRequired: boolean;
  modified: boolean;
}): boolean | undefined {
  if (!isAdminRole(params.currentUserRole) || params.isSuperAdminTarget) {
    return undefined;
  }
  if (params.initialPayloadAccess === undefined && !params.modified) {
    return undefined;
  }
  return params.mfaRequired ? Boolean(params.currentPayloadAccess) : false;
}
