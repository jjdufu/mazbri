import { methodTone } from "../engine/workbenchHelpers";

/**
 * Semantic HTTP method badge color classes compatible with light and dark modes.
 */
export function methodBadgeClasses(method?: string): string {
  switch (methodTone(method)) {
    case "get":
      return "text-emerald-700 bg-emerald-500/12 dark:text-emerald-400 dark:bg-emerald-400/15";
    case "post":
      return "text-amber-700 bg-amber-500/12 dark:text-amber-400 dark:bg-amber-400/15";
    case "put":
      return "text-blue-700 bg-blue-500/12 dark:text-blue-400 dark:bg-blue-400/15";
    case "patch":
      return "text-violet-700 bg-violet-500/12 dark:text-violet-400 dark:bg-violet-400/15";
    case "delete":
      return "text-red-700 bg-red-500/12 dark:text-red-400 dark:bg-red-400/15";
    case "head":
      return "text-teal-700 bg-teal-500/12 dark:text-teal-400 dark:bg-teal-400/15";
    case "options":
      return "text-indigo-700 bg-indigo-500/12 dark:text-indigo-400 dark:bg-indigo-400/15";
    default:
      return "text-muted-foreground bg-muted";
  }
}

export function methodTextClasses(method?: string): string {
  switch (methodTone(method)) {
    case "get":
      return "text-emerald-700 dark:text-emerald-400";
    case "post":
      return "text-amber-700 dark:text-amber-400";
    case "put":
      return "text-blue-700 dark:text-blue-400";
    case "patch":
      return "text-violet-700 dark:text-violet-400";
    case "delete":
      return "text-red-700 dark:text-red-400";
    case "head":
      return "text-teal-700 dark:text-teal-400";
    case "options":
      return "text-indigo-700 dark:text-indigo-400";
    default:
      return "text-muted-foreground";
  }
}
