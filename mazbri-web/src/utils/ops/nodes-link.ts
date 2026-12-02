import type { RouteLocationRaw } from "@/types/router";
import { INFRA_PATH } from "./infra-link";

/** 应用节点已合并入节点设施（/ops/infra 默认 Tab）。 */
export const NODES_PATH = INFRA_PATH;

export interface NodesLinkOptions {
  service?: string;
}

export function buildNodesRoute(
  options: NodesLinkOptions = {},
): RouteLocationRaw {
  const query: Record<string, string> = {};
  if (options.service) query.service = options.service;
  return { path: NODES_PATH, query };
}
