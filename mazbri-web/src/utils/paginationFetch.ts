export interface PageFetchResult<T> {
  items: T[];
  total?: number;
}

export interface FetchAllPagesOptions {
  pageSize?: number;
  maxPages?: number;
  signal?: AbortSignal;
}

/**
 * Iteratively fetches paginated reference catalogs until all items are loaded
 * (or `maxPages` safety cap is reached), preventing 100-item hard truncation in selectors.
 */
export async function fetchAllPages<T>(
  fetchPage: (
    page: number,
    pageSize: number,
    signal?: AbortSignal,
  ) => Promise<PageFetchResult<T>>,
  options?: FetchAllPagesOptions,
): Promise<T[]> {
  const pageSize = options?.pageSize ?? 100;
  const maxPages = options?.maxPages ?? 20;
  const signal = options?.signal;
  const all: T[] = [];

  for (let page = 1; page <= maxPages; page += 1) {
    if (signal?.aborted) break;
    const { items, total } = await fetchPage(page, pageSize, signal);
    if (items.length > 0) {
      all.push(...items);
    }
    if (items.length < pageSize) break;
    if (typeof total === "number" && all.length >= total) break;
  }

  return all;
}
