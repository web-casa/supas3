import { defineI18n } from "fumadocs-core/i18n";

export const i18n = defineI18n({
  languages: ["en", "zh"] as const,
  defaultLanguage: "en",
  hideLocale: "default-locale",
  parser: "dir",
});

export type Lang = (typeof i18n.languages)[number];
