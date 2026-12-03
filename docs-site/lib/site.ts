import type { Lang } from "@/lib/i18n";

export const SITE_NAME = "supaS3";
export const APP_VERSION = "0.11.0";
export const GITHUB_REPO = "web-casa/supas3";
export const GITHUB_URL = `https://github.com/${GITHUB_REPO}`;
export const RELEASES_URL = `${GITHUB_URL}/releases`;
export const LATEST_RELEASE_TAG = `v${APP_VERSION}`;
export const RELEASE_DOWNLOAD_BASE = `${GITHUB_URL}/releases/download/${LATEST_RELEASE_TAG}`;

export const SITE_URL = (
  process.env.NEXT_PUBLIC_SITE_URL ||
  process.env.SITE_URL ||
  "https://supas3.pages.dev"
).replace(/\/+$/, "");

export const OG_IMAGE = {
  url: `${SITE_URL}/opengraph-image`,
  width: 1200,
  height: 630,
  alt: "supaS3 — Native Multi-Cloud Object Storage Workbench",
} as const;

export function localePath(lang: string, path = ""): string {
  const clean = path ? (path.startsWith("/") ? path : `/${path}`) : "";
  if (lang === "zh") {
    return clean ? `/zh${clean}` : "/zh";
  }
  return clean || "/";
}

export function absoluteUrl(lang: Lang, path = ""): string {
  const rel = localePath(lang, path);
  return `${SITE_URL}${rel === "/" ? "" : rel}` || SITE_URL;
}

export function alternates(lang: Lang, path = "") {
  const enUrl = `${SITE_URL}${localePath("en", path)}`;
  const zhUrl = `${SITE_URL}${localePath("zh", path)}`;
  return {
    canonical: lang === "zh" ? zhUrl : enUrl,
    languages: {
      en: enUrl,
      "zh-CN": zhUrl,
      "x-default": enUrl,
    },
  };
}
