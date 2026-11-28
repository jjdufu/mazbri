import type {
  CallStageAccessRow,
  CallStageEntry,
} from "@/types/api/call-monitor";

export interface StageBar {
  key: string;
  label: string;
  us: number;
  /** Visual bar width percentage (0..100, minimum 2% when us > 0). */
  percent: number;
  /** Share of total gateway latency rounded to 1 decimal place (0..100). */
  share: number;
  statusCode: number;
  errorCode: string;
  error: boolean;
}

export interface StageSummaryBar {
  us: number;
  statusCode: number;
  errorCode: string;
  error: boolean;
}

export interface StageBreakdownModel {
  summaryBar: StageSummaryBar | null;
  subBars: StageBar[];
  totalUs: number;
  unsampledSubStages: boolean;
}

export interface ComputeStageBreakdownOptions {
  calls?: CallStageAccessRow[] | null;
  totalDurationUs?: number | null;
}

const PLATFORM_SUMMARY_STAGE = "platform_summary";

function findGatewayCallDurationUs(
  calls: CallStageAccessRow[] | null | undefined,
): number | undefined {
  if (!calls?.length) return undefined;
  const gatewayRow = calls.find(
    (c) => c.target === "gateway" || c.service === "mazbri-gateway",
  );
  if (gatewayRow && gatewayRow.duration_us > 0) {
    return gatewayRow.duration_us;
  }
  const maxCallUs = calls.reduce(
    (acc, c) => Math.max(acc, Number.isFinite(c.duration_us) ? c.duration_us : 0),
    0,
  );
  return maxCallUs > 0 ? maxCallUs : undefined;
}

export function computeStageBreakdown(
  rows: CallStageEntry[],
  options?: ComputeStageBreakdownOptions,
): StageBreakdownModel {
  const summaryRows = rows.filter(
    (row) => row.stage_name === PLATFORM_SUMMARY_STAGE,
  );
  const subRows = rows.filter(
    (row) => row.stage_name !== PLATFORM_SUMMARY_STAGE,
  );

  const summaryPrimary =
    summaryRows.length > 0
      ? summaryRows.reduce((best, cur) =>
          cur.stage_us > best.stage_us ? cur : best,
        )
      : null;

  const summaryUs =
    summaryPrimary && summaryPrimary.stage_us > 0
      ? summaryPrimary.stage_us
      : undefined;
  const gatewayCallUs = findGatewayCallDurationUs(options?.calls);
  const propTotalUs =
    options?.totalDurationUs && options.totalDurationUs > 0
      ? options.totalDurationUs
      : undefined;
  const maxSubUs = subRows.reduce(
    (acc, row) => Math.max(acc, Math.max(0, row.stage_us)),
    0,
  );

  const totalUs =
    summaryUs ?? gatewayCallUs ?? propTotalUs ?? Math.max(maxSubUs, 1);

  const summaryBar: StageSummaryBar | null = summaryPrimary
    ? {
        us: Math.max(0, summaryPrimary.stage_us),
        statusCode: summaryPrimary.status_code ?? 0,
        errorCode: summaryPrimary.error_code ?? "",
        error:
          Boolean(summaryPrimary.error_code) ||
          (summaryPrimary.status_code ?? 0) >= 400,
      }
    : null;

  const subBars: StageBar[] = subRows.map((row, index) => {
    const us = Math.max(0, row.stage_us);
    const rawPct = totalUs > 0 ? (us / totalUs) * 100 : 0;
    const clampedPct = Math.min(100, Math.max(0, rawPct));
    const share = Number(clampedPct.toFixed(1));
    const percent = clampedPct > 0 ? Math.max(2, share) : 0;
    return {
      key: `${row.request_id}-${row.attempt_order}-${row.stage_name}-${index}`,
      label:
        row.attempt_order > 0
          ? `${row.service}/${row.stage_name} #${row.attempt_order}`
          : `${row.service}/${row.stage_name}`,
      us,
      percent,
      share,
      statusCode: row.status_code ?? 0,
      errorCode: row.error_code ?? "",
      error: Boolean(row.error_code) || (row.status_code ?? 0) >= 400,
    };
  });

  return {
    summaryBar,
    subBars,
    totalUs,
    unsampledSubStages: summaryBar !== null && subBars.length === 0,
  };
}

export function formatStageShare(share: number): string {
  return Number.isInteger(share) ? `${share}%` : `${share.toFixed(1)}%`;
}

export function formatUsAsMs(us: number | null | undefined): string {
  if (us === null || us === undefined || !Number.isFinite(us) || us < 0) {
    return "0.00 ms";
  }
  return `${(us / 1000).toFixed(2)} ms`;
}
