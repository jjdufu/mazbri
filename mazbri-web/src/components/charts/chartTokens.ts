export interface ChartThemeTokens {
  readonly isDark: boolean;
  readonly textColor: string;
  readonly titleColor: string;
  readonly axisLineColor: string;
  readonly splitLineColor: string;
  readonly tooltipBg: string;
  readonly tooltipBorder: string;
  readonly tooltipText: string;
  readonly primaryColor: string;
  readonly successColor: string;
  readonly warningColor: string;
  readonly dangerColor: string;
  readonly palette: readonly string[];
}

export function getChartThemeTokens(isDark: boolean): ChartThemeTokens {
  return {
    isDark,
    textColor: isDark ? "#949ca9" : "#475569",
    titleColor: isDark ? "#eceff4" : "#0f172a",
    axisLineColor: isDark ? "rgba(255, 255, 255, 0.14)" : "#cbd5e1",
    splitLineColor: isDark ? "rgba(255, 255, 255, 0.08)" : "#e5ebf2",
    tooltipBg: isDark ? "#1b1f27" : "#ffffff",
    tooltipBorder: isDark ? "rgba(255, 255, 255, 0.14)" : "#cbd5e1",
    tooltipText: isDark ? "#eceff4" : "#0f172a",
    primaryColor: isDark ? "#6b9af2" : "#2563eb",
    successColor: isDark ? "#6ee7a8" : "#047857",
    warningColor: isDark ? "#eab84b" : "#d97706",
    dangerColor: isDark ? "#f08a83" : "#dc2626",
    palette: isDark
      ? [
          "#6b9af2",
          "#6ee7a8",
          "#eab84b",
          "#f08a83",
          "#a78bfa",
          "#5eead4",
          "#f59e0b",
          "#94a3b8",
        ]
      : [
          "#2563eb",
          "#0d9488",
          "#d97706",
          "#dc2626",
          "#7c3aed",
          "#0284c7",
          "#ea580c",
          "#059669",
        ],
  };
}
