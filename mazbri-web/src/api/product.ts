import request from "@/utils/http";
import type {
  Product,
  ProductListResponse,
  ProductListQuery,
  CreateProductRequest,
  UpdateProductRequest,
  ProductTenantListQuery,
  ProductTenantListResponse,
  ProductIdReservation,
  AuthorizationListQuery,
  AuthorizationListResponse,
} from "@/types/api/product";
import { API_BASE_PATH, API_PATHS } from "@/config/api";
const BASE_PATH = `${API_BASE_PATH}${API_PATHS.PRODUCTS}`;
const AUTH_BASE_PATH = `${API_BASE_PATH}${API_PATHS.AUTHORIZATIONS}`;
export function fetchProductList(
  params?: ProductListQuery,
  signal?: AbortSignal,
) {
  return request.get<ProductListResponse>({
    url: BASE_PATH,
    params,
    signal,
  });
}
export function fetchProductById(id: string, signal?: AbortSignal) {
  return request.get<Product>({
    url: `${BASE_PATH}/${id}`,
    signal,
  });
}
export function createProduct(data: CreateProductRequest) {
  const payload = {
    ...data,
  };
  return request.post<Product>({
    url: BASE_PATH,
    params: payload,
  });
}
export function createProductReservation() {
  return request.post<ProductIdReservation>({
    url: `${BASE_PATH}/reservations`,
  });
}
export function releaseProductReservation(id: string) {
  return request.del<{
    released: boolean;
  }>({
    url: `${BASE_PATH}/reservations/${id}`,
  });
}
export function updateProduct(id: string, data: UpdateProductRequest) {
  const payload: UpdateProductRequest = {
    ...data,
  };
  return request.put<Product>({
    url: `${BASE_PATH}/${id}`,
    params: payload,
  });
}
export function deleteProduct(id: string) {
  return request.del<void>({
    url: `${BASE_PATH}/${id}`,
  });
}
export function fetchProductTenants(
  id: string,
  params?: ProductTenantListQuery,
  signal?: AbortSignal,
) {
  return request.get<ProductTenantListResponse>({
    url: `${BASE_PATH}/${id}/tenants`,
    params,
    signal,
  });
}
export function fetchAuthorizations(
  params?: AuthorizationListQuery,
  signal?: AbortSignal,
) {
  return request.get<AuthorizationListResponse>({
    url: AUTH_BASE_PATH,
    params,
    signal,
  });
}
