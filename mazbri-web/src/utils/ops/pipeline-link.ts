import type { RouteLocationRaw } from "@/types/router";

/** 计费管线监控页。 */
export const PIPELINE_PATH = "/ops/pipeline";

export type PipelineTabId = "billing";

export interface PipelineLinkOptions {
  tab?: PipelineTabId;
}

export function buildPipelineRoute(
  options: PipelineLinkOptions = {},
): RouteLocationRaw {
  const query: Record<string, string> = {};
  if (options.tab) query.tab = options.tab;
  return { path: PIPELINE_PATH, query };
}
