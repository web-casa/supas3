import type { Metadata } from "next";
import type { ReactNode } from "react";
import { LocaleShell } from "@/routes/locale-layout";
import { OG_IMAGE, SITE_NAME, SITE_URL } from "@/lib/site";
import { SITE_META } from "@/lib/site-meta";

export const metadata: Metadata = {
  metadataBase: new URL(SITE_URL),
  title: SITE_META.en.title,
  description: SITE_META.en.description,
  openGraph: {
    type: "website",
    siteName: SITE_NAME,
    title: SITE_META.en.title,
    description: SITE_META.en.description,
    url: SITE_URL,
    locale: SITE_META.en.locale,
    images: [OG_IMAGE],
  },
  twitter: {
    card: "summary_large_image",
    title: SITE_META.en.title,
    description: SITE_META.en.description,
    images: [OG_IMAGE],
  },
};

export default function EnLayout({ children }: { children: ReactNode }) {
  return <LocaleShell lang="en">{children}</LocaleShell>;
}
