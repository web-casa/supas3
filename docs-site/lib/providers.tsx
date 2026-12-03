"use client";

import type { ReactNode } from "react";
import { useRouter } from "next/navigation";
import { RootProvider } from "fumadocs-ui/provider/next";
import { localePath } from "@/lib/site";
import { uiI18n } from "@/lib/ui-i18n";

export function Providers({
  locale,
  children,
}: {
  locale: "en" | "zh";
  children: ReactNode;
}) {
  const router = useRouter();
  return (
    <RootProvider
      theme={{
        defaultTheme: "dark",
        enableSystem: true,
      }}
      i18n={{
        ...uiI18n.provider(locale),
        onLocaleChange: (nextLocale) => {
          document.cookie = `supas3_lang=${nextLocale}; path=/; max-age=31536000; samesite=lax`;
          const rawPath = window.location.pathname.replace(/^\/zh(?=\/|$)/, "");
          router.replace(localePath(nextLocale, rawPath === "/" ? "" : rawPath));
        },
      }}
      search={{
        options: {
          type: "static",
          api: "/api/search",
        },
      }}
    >
      {children}
    </RootProvider>
  );
}
