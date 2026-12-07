export function parseBoolean(value?: string): boolean | undefined {
  const normalized = value?.trim().toLowerCase();
  if (!normalized) return undefined;
  if (["true", "1", "yes", "y", "on", "enabled"].includes(normalized)) {
    return true;
  }
  if (["false", "0", "no", "n", "off", "disabled"].includes(normalized)) {
    return false;
  }
  return undefined;
}
