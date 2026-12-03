import type { ReactNode } from "react";
import { DocsLayout } from "fumadocs-ui/layouts/docs";
import { baseOptions } from "@/app/layout.config";
import type { Lang } from "@/lib/i18n";
import { GITHUB_URL, RELEASES_URL, APP_VERSION } from "@/lib/site";
import { source } from "@/lib/source";

function SidebarFooter({ lang }: { lang: Lang }) {
  return (
    <div className="flex items-center justify-between px-2 pb-2 pt-1 text-xs text-[var(--color-fd-muted-foreground)]">
      <a
        className="s3-sidebar-github !m-0"
        href={GITHUB_URL}
        target="_blank"
        rel="noopener noreferrer"
      >
        GitHub
      </a>
      <a
        className="font-mono hover:text-[var(--color-fd-foreground)]"
        href={RELEASES_URL}
        target="_blank"
        rel="noopener noreferrer"
      >
        v{APP_VERSION} {lang === "zh" ? "下载" : "Downloads"} →
      </a>
    </div>
  );
}

export function DocsShell({
  lang,
  children,
}: {
  lang: Lang;
  children: ReactNode;
}) {
  return (
    <DocsLayout
      tree={source.pageTree[lang]}
      {...baseOptions(lang)}
      sidebar={{ footer: <SidebarFooter lang={lang} /> }}
    >
      {children}
    </DocsLayout>
  );
}
