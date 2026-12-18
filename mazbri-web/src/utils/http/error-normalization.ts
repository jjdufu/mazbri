import type { ProblemDetails } from "@/types/error";
export function isProblemDetails(error: unknown): error is ProblemDetails {
  if (typeof error !== "object" || error === null) {
    return false;
  }
  const obj = error as Record<string, unknown>;
  return (
    typeof obj["type"] === "string" &&
    typeof obj["title"] === "string" &&
    typeof obj["status"] === "number"
  );
}
