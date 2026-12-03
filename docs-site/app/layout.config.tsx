import type { BaseLayoutProps } from "fumadocs-ui/layouts/shared";
import { Brand } from "@/components/logo";
import { GITHUB_URL, RELEASES_URL, localePath } from "@/lib/site";

const STRINGS = {
  en: {
    tag: "docs",
    home: "Overview",
    releases: "Releases",
  },
  zh: {
    tag: "文档",
    home: "产品首页",
    releases: "下载发布",
  },
} as const;

export function baseOptions(
  lang: string,
  opts: { tag?: boolean } = {}
): BaseLayoutProps {
  const s = STRINGS[lang as keyof typeof STRINGS] ?? STRINGS.en;
  return {
    i18n: true,
    nav: {
      title: <Brand tag={opts.tag === false ? undefined : s.tag} />,
      url: localePath(lang),
    },
    links: [
      { text: s.home, url: localePath(lang) },
      { text: s.releases, url: RELEASES_URL, external: true },
      { text: "GitHub", url: GITHUB_URL, external: true },
    ],
  };
}
