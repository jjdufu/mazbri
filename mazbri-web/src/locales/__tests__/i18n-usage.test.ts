import assert from "node:assert/strict";
import { readdirSync, readFileSync, statSync } from "node:fs";
import path from "node:path";
import test from "node:test";
import { fileURLToPath } from "node:url";

const SRC_ROOT = path.resolve(
  path.dirname(fileURLToPath(import.meta.url)),
  "../..",
);
const ZH_PATH = path.join(SRC_ROOT, "locales/langs/zh.json");
const EN_PATH = path.join(SRC_ROOT, "locales/langs/en.json");

function flattenKeys(
  node: unknown,
  prefix = "",
  out: Map<string, string> = new Map(),
): Map<string, string> {
  if (!node || typeof node !== "object" || Array.isArray(node)) {
    return out;
  }
  for (const [key, value] of Object.entries(node as Record<string, unknown>)) {
    const next = prefix ? `${prefix}.${key}` : key;
    if (typeof value === "string") {
      out.set(next, value);
    } else if (value && typeof value === "object" && !Array.isArray(value)) {
      flattenKeys(value, next, out);
    }
  }
  return out;
}

function collectSourceFiles(dir: string, acc: string[] = []): string[] {
  for (const entry of readdirSync(dir)) {
    const full = path.join(dir, entry);
    const stat = statSync(full);
    if (stat.isDirectory()) {
      if (entry === "__tests__" || entry === "generated" || entry === "test") {
        continue;
      }
      collectSourceFiles(full, acc);
    } else if (
      (entry.endsWith(".ts") || entry.endsWith(".tsx")) &&
      !entry.endsWith(".test.ts") &&
      !entry.endsWith(".test.tsx")
    ) {
      acc.push(full);
    }
  }
  return acc;
}

// Match static `t("a.b.c")` / `t('a.b.c')` / `$t("a.b.c")` / `$t('a.b.c')` calls.
const STATIC_I18N_CALL_RE =
  /(?<![A-Za-z0-9_$.])(?:\$?t)\(\s*["']([A-Za-z0-9_-]+(?:\.[A-Za-z0-9_-]+)+)["']\s*(?:,|\))/g;

test("zh.json and en.json have 100% symmetric leaf key sets", () => {
  const zhDict = flattenKeys(JSON.parse(readFileSync(ZH_PATH, "utf8")));
  const enDict = flattenKeys(JSON.parse(readFileSync(EN_PATH, "utf8")));

  const missingInEn = [...zhDict.keys()].filter((k) => !enDict.has(k)).sort();
  const missingInZh = [...enDict.keys()].filter((k) => !zhDict.has(k)).sort();

  assert.deepEqual(
    missingInEn,
    [],
    `Keys present in zh.json but missing in en.json (${missingInEn.length}): ${missingInEn.slice(0, 20).join(", ")}`,
  );
  assert.deepEqual(
    missingInZh,
    [],
    `Keys present in en.json but missing in zh.json (${missingInZh.length}): ${missingInZh.slice(0, 20).join(", ")}`,
  );
});

test("all static t(...) and $t(...) keys across src/ exist in both zh.json and en.json", () => {
  const zhDict = flattenKeys(JSON.parse(readFileSync(ZH_PATH, "utf8")));
  const enDict = flattenKeys(JSON.parse(readFileSync(EN_PATH, "utf8")));

  const files = collectSourceFiles(SRC_ROOT);
  assert.ok(files.length > 50, `Expected >50 source files, got ${files.length}`);

  const missingZh: string[] = [];
  const missingEn: string[] = [];
  let totalMatches = 0;

  for (const file of files) {
    const content = readFileSync(file, "utf8");
    const rel = path.relative(SRC_ROOT, file);
    for (const match of content.matchAll(STATIC_I18N_CALL_RE)) {
      const key = match[1];
      totalMatches += 1;
      if (!zhDict.has(key)) {
        missingZh.push(`${rel}: ${key}`);
      }
      if (!enDict.has(key)) {
        missingEn.push(`${rel}: ${key}`);
      }
    }
  }

  assert.ok(totalMatches > 100, `Expected >100 static i18n calls, got ${totalMatches}`);
  assert.deepEqual(
    missingZh,
    [],
    `Missing keys in zh.json (${missingZh.length}):\n${missingZh.slice(0, 30).join("\n")}`,
  );
  assert.deepEqual(
    missingEn,
    [],
    `Missing keys in en.json (${missingEn.length}):\n${missingEn.slice(0, 30).join("\n")}`,
  );
});
