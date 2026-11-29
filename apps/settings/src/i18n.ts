import type { Language } from "./config";
import en from "./i18n/en.json";

export type Texts = typeof en;
export type ResolvedLanguage = Exclude<Language, "auto">;

const LANGUAGES: readonly ResolvedLanguage[] = ["en", "es", "fr", "zh", "hi", "ar", "bn", "pt"];
const LOADED: Partial<Record<ResolvedLanguage, Texts>> = { en };
const IN_FLIGHT: Partial<Record<ResolvedLanguage, Promise<Texts>>> = {};

const IMPORTERS: Record<Exclude<ResolvedLanguage, "en">, () => Promise<{ default: Texts }>> = {
  es: () => import("./i18n/es.json"),
  fr: () => import("./i18n/fr.json"),
  zh: () => import("./i18n/zh.json"),
  hi: () => import("./i18n/hi.json"),
  ar: () => import("./i18n/ar.json"),
  bn: () => import("./i18n/bn.json"),
  pt: () => import("./i18n/pt.json"),
};

/** Autonyms keep the language picker usable after an accidental selection. */
export const LANGUAGE_OPTIONS: readonly { value: ResolvedLanguage; label: string }[] = [
  { value: "en", label: "English" },
  { value: "es", label: "Español" },
  { value: "fr", label: "Français" },
  { value: "zh", label: "简体中文" },
  { value: "hi", label: "हिन्दी" },
  { value: "ar", label: "العربية" },
  { value: "bn", label: "বাংলা" },
  { value: "pt", label: "Português" },
];

export function resolveLanguage(language: Language, systemLanguage: string): ResolvedLanguage {
  if (language !== "auto") return language;
  const primary = systemLanguage.toLowerCase().split(/[-_]/)[0];
  return (LANGUAGES as readonly string[]).includes(primary) ? primary as ResolvedLanguage : "en";
}

export function isTextsLoaded(language: ResolvedLanguage): boolean {
  return LOADED[language] !== undefined;
}

export async function loadTexts(language: ResolvedLanguage): Promise<Texts> {
  const existing = LOADED[language];
  if (existing) return existing;
  if (language === "en") return en;
  return (IN_FLIGHT[language] ??= IMPORTERS[language]()
    .then((mod) => {
      LOADED[language] = mod.default;
      return mod.default;
    })
    .finally(() => {
      delete IN_FLIGHT[language];
    }));
}

declare const require: ((id: string) => unknown) | undefined;

export function textsFor(language: ResolvedLanguage): Texts {
  const existing = LOADED[language];
  if (existing) return existing;
  // In Node test runners (compiled to CJS without Vite), `import.meta.env` is absent
  // and `require` loads the JSON synchronously. Vite compiles out the `!import.meta.env`
  // branch so non-English locales remain dynamically code-split in the app bundle.
  if (!import.meta.env && typeof require === "function") {
    const loaded = require(`./i18n/${language}.json`) as Texts;
    LOADED[language] = loaded;
    return loaded;
  }
  return en;
}
