export interface AdaptiveColumnSpec {
  readonly id: string;
  /** Base pixel width for compact columns (checkbox, status, code, date, actions). */
  readonly width?: number;
  /** Minimum pixel width (mainly for fluid columns). */
  readonly minWidth?: number;
  /** Optional upper bound in pixels for fluid columns. */
  readonly maxWidth?: number;
  /** Header text length heuristic (visual chars). */
  readonly headerChars: number;
  /** P90 sample cell text visual length across current rows. */
  readonly sampleP90Chars: number;
  /** Monospace font uses slightly wider glyphs per char. */
  readonly mono?: boolean;
}

export interface AdaptiveLayoutResult {
  readonly tableWidth: number;
  readonly colWidths: number[];
  readonly overflowsX: boolean;
}

const ANCHOR_COLUMN_IDS = new Set([
  "__select__",
  "__expand__",
  "operations",
  "actions",
  "operation",
]);

function isAnchorColumn(id: string): boolean {
  return ANCHOR_COLUMN_IDS.has(id);
}

/**
 * Estimates visual character units of a string (CJK / full-width = 1.9, ASCII = 1.0).
 */
export function measureVisualChars(raw: string): number {
  const s = raw.trim();
  if (!s) return 0;
  let units = 0;
  for (let i = 0; i < s.length; i += 1) {
    const code = s.charCodeAt(i);
    if (
      (code >= 0x2e80 && code <= 0x9fff) ||
      (code >= 0xf900 && code <= 0xfaff) ||
      (code >= 0xff00 && code <= 0xffef) ||
      (code >= 0x3000 && code <= 0x303f)
    ) {
      units += 1.9;
    } else {
      units += 1;
    }
  }
  return units;
}

/**
 * Computes P90 value of an array of non-negative numbers.
 */
export function percentile90(values: readonly number[]): number {
  if (values.length === 0) return 0;
  const sorted = [...values].sort((a, b) => a - b);
  const idx = Math.min(
    sorted.length - 1,
    Math.max(0, Math.ceil(sorted.length * 0.9) - 1),
  );
  return sorted[idx];
}

/**
 * Computes deterministic, visually balanced column widths in three stages:
 * 1. Content-Fit: Anchor columns (`__select__`, `operations`) stay locked; compact columns
 *    keep their declared base width; fluid columns expand up to their P90 content target so
 *    normal cell text is never unnecessarily truncated and horizontal overflow is avoided.
 * 2. Uniform Breathing Gutter: Once every column fits its content, ~82% of remaining canvas
 *    surplus is shared equally across ALL data columns (both compact and fluid) so visual
 *    inter-column spacing stays uniform from left to right instead of bunching compact
 *    columns tightly on the right while creating huge blank canyons in the middle.
 * 3. Mild Fluid Tilt: The remaining ~18% surplus goes proportionally to fluid columns (within
 *    any declared `maxWidth`) to give long names/URLs extra breathing room.
 */
export function computeAdaptiveColumnWidths(
  specs: readonly AdaptiveColumnSpec[],
  containerWidth: number,
): AdaptiveLayoutResult {
  if (specs.length === 0) {
    return {
      tableWidth: Math.max(0, containerWidth),
      colWidths: [],
      overflowsX: false,
    };
  }

  const pxPerChar = (mono?: boolean) => (mono ? 7.6 : 7.0);
  const cellPadding = 28;

  const isAnchor: boolean[] = [];
  const isFluid: boolean[] = [];
  const headerMins: number[] = [];
  const mins: number[] = [];
  const maxs: number[] = [];
  const targets: number[] = [];

  for (const spec of specs) {
    const anchor = isAnchorColumn(spec.id);
    isAnchor.push(anchor);
    const headerMin = Math.ceil(spec.headerChars * 7.2 + cellPadding);
    headerMins.push(headerMin);

    if (anchor) {
      isFluid.push(false);
      const locked = Math.max(spec.width ?? 40, spec.minWidth ?? 0);
      mins.push(locked);
      maxs.push(locked);
      targets.push(locked);
    } else if (
      typeof spec.width === "number" &&
      Number.isFinite(spec.width) &&
      spec.width > 0
    ) {
      isFluid.push(false);
      const base = Math.max(spec.width, spec.minWidth ?? 0, headerMin);
      const cap =
        typeof spec.maxWidth === "number" && spec.maxWidth > 0
          ? Math.max(base, spec.maxWidth)
          : Infinity;
      mins.push(base);
      maxs.push(cap);
      targets.push(base);
    } else {
      isFluid.push(true);
      const declaredMin = spec.minWidth ?? 110;
      const minW = Math.max(declaredMin, headerMin);
      const contentDesired =
        spec.sampleP90Chars > 0
          ? Math.ceil(
              spec.sampleP90Chars * pxPerChar(spec.mono) + cellPadding + 16,
            )
          : minW + 40;
      const maxW =
        typeof spec.maxWidth === "number" && spec.maxWidth > 0
          ? Math.max(minW, spec.maxWidth)
          : Infinity;
      const desired = Math.min(maxW, Math.max(minW, contentDesired));
      mins.push(minW);
      maxs.push(maxW);
      targets.push(desired);
    }
  }

  const totalMin = mins.reduce((a, b) => a + b, 0);
  const safeContainer =
    Number.isFinite(containerWidth) && containerWidth > 0
      ? Math.floor(containerWidth)
      : totalMin;

  // Mild narrow viewport (<=15% deficit): gently squeeze non-anchor columns down to safe floor
  // without ever clipping column headers.
  if (safeContainer > 0 && safeContainer < totalMin && totalMin <= safeContainer * 1.15) {
    const floors = mins.map((m, idx) =>
      isAnchor[idx] ? m : Math.max(68, headerMins[idx], Math.round(m * 0.84)),
    );
    const flexSlack = mins.map((m, idx) => Math.max(0, m - floors[idx]));
    const totalSlack = flexSlack.reduce((a, b) => a + b, 0);
    const deficit = totalMin - safeContainer;
    if (totalSlack >= deficit) {
      const squeezed = [...mins];
      let shaved = 0;
      const flexIndices = flexSlack
        .map((s, idx) => (s > 0 ? idx : -1))
        .filter((idx) => idx >= 0);
      flexIndices.forEach((idx, pos) => {
        const cut =
          pos === flexIndices.length - 1
            ? Math.min(flexSlack[idx], deficit - shaved)
            : Math.min(
                flexSlack[idx],
                Math.round((deficit * flexSlack[idx]) / totalSlack),
              );
        squeezed[idx] -= cut;
        shaved += cut;
      });
      // Trim any leftover 1-2px rounding residual
      for (const idx of flexIndices) {
        if (shaved >= deficit) break;
        const extra = Math.min(squeezed[idx] - floors[idx], deficit - shaved);
        if (extra > 0) {
          squeezed[idx] -= extra;
          shaved += extra;
        }
      }
      if (shaved >= deficit) {
        return {
          tableWidth: safeContainer,
          colWidths: squeezed.map((w) => Math.round(w)),
          overflowsX: false,
        };
      }
    }
  }

  // Narrow viewport: cannot fit all column minimums without horizontal scrolling
  if (safeContainer <= totalMin) {
    return {
      tableWidth: totalMin,
      colWidths: mins.map((w) => Math.round(w)),
      overflowsX: safeContainer > 0 && totalMin > safeContainer,
    };
  }

  const widths = [...mins];
  let remaining = safeContainer - totalMin;

  const fluidIndices = specs
    .map((_, idx) => idx)
    .filter((idx) => isFluid[idx]);
  const dataIndices = specs
    .map((_, idx) => idx)
    .filter((idx) => !isAnchor[idx]);

  // Stage 1: Satisfy fluid columns' measured P90 content targets first
  if (fluidIndices.length > 0 && remaining > 0) {
    const desiredDeltas = fluidIndices.map((idx) =>
      Math.max(0, targets[idx] - mins[idx]),
    );
    const totalDesiredDelta = desiredDeltas.reduce((a, b) => a + b, 0);

    if (totalDesiredDelta > 0) {
      if (remaining <= totalDesiredDelta) {
        let used = 0;
        fluidIndices.forEach((idx, pos) => {
          const d = desiredDeltas[pos];
          const grant =
            pos === fluidIndices.length - 1
              ? remaining - used
              : Math.round((remaining * d) / totalDesiredDelta);
          widths[idx] += grant;
          used += grant;
        });
        remaining = 0;
      } else {
        fluidIndices.forEach((idx, pos) => {
          widths[idx] += desiredDeltas[pos];
        });
        remaining -= totalDesiredDelta;
      }
    }
  }

  const distributeEqually = (indices: number[], budget: number): number => {
    let left = budget;
    let guard = 0;
    while (left > 0 && guard < 6) {
      guard += 1;
      const active = indices.filter((idx) => widths[idx] < maxs[idx] - 0.5);
      if (active.length === 0) break;
      let distributed = 0;
      for (let p = 0; p < active.length; p += 1) {
        const idx = active[p];
        const remainingSlots = active.length - p;
        const share = Math.round((left - distributed) / remainingSlots);
        const cap = maxs[idx] - widths[idx];
        const grant = Math.min(
          share,
          Number.isFinite(cap) ? Math.floor(cap) : share,
        );
        if (grant > 0) {
          widths[idx] += grant;
          distributed += grant;
        }
      }
      if (distributed <= 0) break;
      left -= distributed;
    }
    return left;
  };

  const distributeWeighted = (indices: number[], budget: number): number => {
    let left = budget;
    let guard = 0;
    while (left > 0 && guard < 6) {
      guard += 1;
      const active = indices.filter((idx) => widths[idx] < maxs[idx] - 0.5);
      if (active.length === 0) break;
      const weightSum = active.reduce(
        (sum, idx) => sum + Math.max(60, targets[idx]),
        0,
      );
      let distributed = 0;
      for (let p = 0; p < active.length; p += 1) {
        const idx = active[p];
        const weight = Math.max(60, targets[idx]);
        const share =
          p === active.length - 1
            ? left - distributed
            : Math.round((left * weight) / Math.max(1, weightSum));
        const cap = maxs[idx] - widths[idx];
        const grant = Math.min(
          share,
          Number.isFinite(cap) ? Math.floor(cap) : share,
        );
        if (grant > 0) {
          widths[idx] += grant;
          distributed += grant;
        }
      }
      if (distributed <= 0) break;
      left -= distributed;
    }
    return left;
  };

  // Stage 2 & 3: Uniform breathing gutter across ALL data columns + mild tilt to fluid columns
  if (remaining > 0 && dataIndices.length > 0) {
    const hasUncappedFluid = fluidIndices.some(
      (idx) => widths[idx] < maxs[idx] - 0.5,
    );
    if (hasUncappedFluid) {
      const uniformBudget = Math.round(remaining * 0.82);
      const fluidBudget = remaining - uniformBudget;
      const uniformLeft = distributeEqually(dataIndices, uniformBudget);
      const fluidLeft = distributeWeighted(
        fluidIndices,
        fluidBudget + uniformLeft,
      );
      if (fluidLeft > 0) {
        distributeEqually(dataIndices, fluidLeft);
      }
    } else {
      distributeEqually(dataIndices, remaining);
    }
  }

  const finalSum = widths.reduce((a, b) => a + b, 0);
  return {
    tableWidth: Math.max(safeContainer, finalSum),
    colWidths: widths.map((w) => Math.round(w)),
    overflowsX: false,
  };
}
