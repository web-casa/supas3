import type { ReactNode } from "react";
import { Geist, Geist_Mono, Manrope } from "next/font/google";
import "@/app/global.css";
import type { Lang } from "@/lib/i18n";
import { Providers } from "@/lib/providers";
import { SITE_META } from "@/lib/site-meta";

const geistSans = Geist({
  subsets: ["latin"],
  variable: "--font-geist-sans",
  display: "swap",
});

const geistMono = Geist_Mono({
  subsets: ["latin"],
  variable: "--font-geist-mono",
  display: "swap",
});

const manrope = Manrope({
  subsets: ["latin"],
  weight: ["200", "300", "400", "500", "600"],
  variable: "--font-manrope",
  display: "swap",
});

export function LocaleShell({
  lang,
  children,
}: {
  lang: Lang;
  children: ReactNode;
}) {
  return (
    <html
      lang={SITE_META[lang].htmlLang}
      className={`${geistSans.variable} ${geistMono.variable} ${manrope.variable}`}
      suppressHydrationWarning
    >
      <body className="flex min-h-dvh flex-col font-sans antialiased">
        <Providers locale={lang}>{children}</Providers>
      </body>
    </html>
  );
}
