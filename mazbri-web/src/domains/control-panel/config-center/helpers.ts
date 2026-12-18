export const FALLBACK_CORE_CONFIG_NAMES = [
  "global",
  "mazbri-cert",
  "mazbri-mgmt",
  "mazbri-auth",
  "mazbri-ratelimit",
  "mazbri-cache",
  "mazbri-billing",
  "mazbri-cbpro",
  "mazbri-cbpro-ext",
  "mazbri-bypass",
  "mazbri-gateway",
  "mazbri-analytics",
] as const;

export function isCoreProtectedConfigName(
  serviceName: string,
  protectedSet: ReadonlySet<string> = new Set(FALLBACK_CORE_CONFIG_NAMES),
): boolean {
  return protectedSet.has(serviceName.trim());
}

export interface GatewayCorsConfig {
  allowed_origins: string[];
  allow_credentials: boolean;
}

const CORS_SECTION_REGEX =
  /(^|\r?\n)([ \t]*\[cors\][ \t]*(?:#[^\r\n]*)?(?:\r?\n|$)[\s\S]*?)(?=\r?\n[ \t]*\[[a-zA-Z_]|$)/;

function parseTomlStringArray(section: string, key: string): string[] {
  const keyRegex = new RegExp(`^[ \\t]*${key}[ \\t]*=[ \\t]*\\[`, "m");
  const match = keyRegex.exec(section);
  if (!match) return [];
  let idx = match.index + match[0].length;
  const items: string[] = [];
  let quote: '"' | "'" | null = null;
  let current = "";
  let escaped = false;
  let inComment = false;

  while (idx < section.length) {
    const ch = section[idx]!;
    idx += 1;
    if (inComment) {
      if (ch === "\n") inComment = false;
      continue;
    }
    if (quote !== null) {
      if (quote === '"' && escaped) {
        current += ch;
        escaped = false;
        continue;
      }
      if (quote === '"' && ch === "\\") {
        current += ch;
        escaped = true;
        continue;
      }
      if (ch === quote) {
        let value = current;
        if (quote === '"') {
          try {
            value = JSON.parse(`"${current}"`) as string;
          } catch {
            value = current;
          }
        }
        const trimmed = value.trim();
        if (trimmed.length > 0) items.push(trimmed);
        current = "";
        quote = null;
        continue;
      }
      current += ch;
      continue;
    }
    if (ch === "#") {
      inComment = true;
      continue;
    }
    if (ch === '"' || ch === "'") {
      quote = ch;
      current = "";
      escaped = false;
      continue;
    }
    if (ch === "]") {
      break;
    }
  }
  return items;
}

export function parseGatewayCors(tomlContent: string): GatewayCorsConfig {
  const match = tomlContent.match(CORS_SECTION_REGEX);
  if (!match) {
    return {
      allowed_origins: [],
      allow_credentials: false,
    };
  }
  const corsSection = match[2] ?? "";
  const allowed_origins = parseTomlStringArray(corsSection, "allowed_origins");

  let allow_credentials = false;
  const credentialsMatch = corsSection.match(
    /^[ \t]*allow_credentials[ \t]*=[ \t]*(true|false)\b/m,
  );
  if (credentialsMatch) {
    allow_credentials = credentialsMatch[1] === "true";
  }

  return { allowed_origins, allow_credentials };
}

export function serializeGatewayCors(
  tomlContent: string,
  allowedOrigins: string[],
  allowCredentials: boolean,
): string {
  const safeCredentials = allowedOrigins.includes("*")
    ? false
    : allowCredentials;
  const formattedOrigins = `allowed_origins = [${allowedOrigins.map((s) => JSON.stringify(s)).join(", ")}]`;
  const formattedCredentials = `allow_credentials = ${safeCredentials}`;
  const newCorsSection = `[cors]\n${formattedOrigins}\n${formattedCredentials}\n\n`;

  if (CORS_SECTION_REGEX.test(tomlContent)) {
    return tomlContent.replace(
      CORS_SECTION_REGEX,
      (_full, leadingNewline: string) => `${leadingNewline}${newCorsSection}`,
    );
  }
  const trimmed = tomlContent.trim();
  if (trimmed.length === 0) {
    return newCorsSection;
  }
  return `${trimmed}\n\n${newCorsSection}`;
}
