import type { Metadata } from "next";
import type { ReactNode } from "react";
import { LocaleShell } from "@/routes/locale-layout";
import { OG_IMAGE, SITE_NAME, SITE_URL, absoluteUrl } from "@/lib/site";
import { SITE_META } from "@/lib/site-meta";

export const metadata: Metadata = {
  metadataBase: new URL(SITE_URL),
  title: SITE_META.zh.title,
  description: SITE_META.zh.description,
  openGraph: {
    type: "website",
    siteName: SITE_NAME,
    title: SITE_META.zh.title,
    description: SITE_META.zh.description,
    url: absoluteUrl("zh"),
    locale: SITE_META.zh.locale,
    images: [OG_IMAGE],
  },
  twitter: {
    card: "summary_large_image",
    title: SITE_META.zh.title,
    description: SITE_META.zh.description,
    images: [OG_IMAGE],
  },
};

export default function ZhLayout({ children }: { children: ReactNode }) {
  return <LocaleShell lang="zh">{children}</LocaleShell>;
}
