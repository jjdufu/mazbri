/** Canonical list pagination object returned by mgmt list APIs. */
export interface ListPagination {
  page: number;
  page_size: number;
  total: number;
  total_pages: number;
}
export interface RequestOptions {
  signal?: AbortSignal;
}
export type AdminStatus = "active" | "inactive" | "suspended" | "pending";
export type CertificateStatus =
  | "valid"
  | "expiring_soon"
  | "expired"
  | "revoked";
export type ISODateString = string;
export type DecimalString = string;
export type AdminRole = "R_ADMIN" | "R_FINANCE" | "R_VIEWER";
export type { AdminUser } from "./admin";
