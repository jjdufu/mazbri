import { lazy } from "react";
import type { RouteObject } from "react-router";
import { RequireRoles } from "@/components/layout/RequireRoles";
import { ROLES_ALL } from "@/utils/ops/roles";

const ProductAuthorizationPage = lazy(() =>
  import("./ProductAuthorizationPage").then((m) => ({
    default: m.ProductAuthorizationPage,
  })),
);
const ProductDetailPage = lazy(() =>
  import("./ProductDetailPage").then((m) => ({ default: m.ProductDetailPage })),
);

export const productsRoutes: RouteObject[] = [
  {
    path: "/operations/product-authorization",
    element: (
      <RequireRoles allow={ROLES_ALL}>
        <ProductAuthorizationPage />
      </RequireRoles>
    ),
  },
  {
    path: "/operations/products/:id",
    element: (
      <RequireRoles allow={ROLES_ALL}>
        <ProductDetailPage />
      </RequireRoles>
    ),
  },
];
