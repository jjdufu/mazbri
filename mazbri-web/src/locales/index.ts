import { useCallback, useEffect } from "react";
import { LanguageEnum } from "@/enums/appEnum";
import { useLocaleStore } from "@/stores/locale";
import zhMessages from "./langs/zh.json";

type MessageDict = Record<string, unknown>;

const dictionaries: Partial<Record<LanguageEnum, MessageDict>> = {
  [LanguageEnum.ZH]: zhMessages as MessageDict,
};

let enLoadPromise: Promise<void> | null = null;

function ensureLocaleLoaded(locale: LanguageEnum): Promise<void> {
  if (locale === LanguageEnum.ZH || dictionaries[locale]) {
    return Promise.resolve();
  }
  if (!enLoadPromise) {
    enLoadPromise = import("./langs/en.json")
      .then((mod) => {
        dictionaries[LanguageEnum.EN] = (mod.default ?? mod) as MessageDict;
        useLocaleStore.getState().bumpDictVersion();
      })
      .catch(() => {
        enLoadPromise = null;
      });
  }
  return enLoadPromise;
}

if (useLocaleStore.getState().locale === LanguageEnum.EN) {
  void ensureLocaleLoaded(LanguageEnum.EN);
}

useLocaleStore.subscribe((state) => {
  if (state.locale === LanguageEnum.EN && !dictionaries[LanguageEnum.EN]) {
    void ensureLocaleLoaded(LanguageEnum.EN);
  }
});

function resolvePath(dict: MessageDict | undefined, key: string): string | undefined {
  if (!dict) return undefined;
  let cursor: unknown = dict;
  for (const part of key.split(".")) {
    if (cursor && typeof cursor === "object" && !Array.isArray(cursor)) {
      cursor = (cursor as Record<string, unknown>)[part];
    } else {
      return undefined;
    }
  }
  return typeof cursor === "string" ? cursor : undefined;
}

function interpolate(
  template: string,
  named?: Record<string, unknown>,
): string {
  if (!named) return template;
  return template.replace(/\{(\w+)\}/g, (match, token: string) => {
    if (!(token in named)) return match;
    const value = named[token];
    return value === undefined || value === null ? "" : String(value);
  });
}

export function translate(
  locale: LanguageEnum,
  key: string,
  named?: Record<string, unknown>,
): string {
  const primary = resolvePath(dictionaries[locale], key);
  const resolved =
    primary ?? resolvePath(dictionaries[LanguageEnum.ZH], key) ?? key;
  return interpolate(resolved, named);
}

/** Imperative translation helper (reads current reactive Zustand locale). */
export function $t(key: string, named?: Record<string, unknown>): string {
  return translate(useLocaleStore.getState().locale, key, named);
}

export function getLocale(): LanguageEnum {
  return useLocaleStore.getState().locale;
}

export function setLocale(locale: LanguageEnum): void {
  void ensureLocaleLoaded(locale);
  useLocaleStore.getState().setLocale(locale);
}

/** Reactive React hook for hot-switching zh/en without page reload (U4). */
export function useT() {
  const locale = useLocaleStore((s) => s.locale);
  const dictVersion = useLocaleStore((s) => s.dictVersion);
  const setLocaleFn = useLocaleStore((s) => s.setLocale);
  const toggleLocale = useLocaleStore((s) => s.toggleLocale);

  useEffect(() => {
    if (locale !== LanguageEnum.ZH && !dictionaries[locale]) {
      void ensureLocaleLoaded(locale);
    }
  }, [locale]);

  const boundT = useCallback(
    (key: string, named?: Record<string, unknown>) => {
      void dictVersion;
      return translate(locale, key, named);
    },
    [locale, dictVersion],
  );
  return {
    t: boundT,
    locale,
    setLocale: setLocaleFn,
    toggleLocale,
  };
}
