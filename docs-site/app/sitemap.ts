import type { MetadataRoute } from "next";
import { absoluteUrl, alternates } from "@/lib/site";
import { source } from "@/lib/source";

export const dynamic = "force-static";

export default function sitemap(): MetadataRoute.Sitemap {
  const enPages = source.getPages("en");
  const zhPages = source.getPages("zh");
  const latestTimestamp = Math.max(
    0,
    ...[...enPages, ...zhPages]
      .map((p) => p.data.lastModified?.getTime() ?? 0)
  );
  const siteLastMod = latestTimestamp > 0 ? new Date(latestTimestamp) : new Date("2026-12-03T00:00:00Z");

  const entries: MetadataRoute.Sitemap = [
    {
      url: absoluteUrl("en"),
      lastModified: siteLastMod,
      changeFrequency: "weekly",
      priority: 1.0,
      alternates: alternates("en"),
    },
    {
      url: absoluteUrl("zh"),
      lastModified: siteLastMod,
      changeFrequency: "weekly",
      priority: 0.9,
      alternates: alternates("zh"),
    },
  ];

  for (const page of enPages) {
    const slugPath = page.slugs.length
      ? `/docs/${page.slugs.join("/")}`
      : "/docs";
    const zhPage = source.getPage(page.slugs, "zh");
    const lastMod = page.data.lastModified ?? siteLastMod;
    entries.push({
      url: absoluteUrl("en", slugPath),
      lastModified: lastMod,
      changeFrequency: "weekly",
      priority: page.slugs.length === 0 ? 0.9 : 0.8,
      alternates: alternates("en", slugPath),
    });
    if (zhPage) {
      entries.push({
        url: absoluteUrl("zh", slugPath),
        lastModified: zhPage.data.lastModified ?? lastMod,
        changeFrequency: "weekly",
        priority: page.slugs.length === 0 ? 0.85 : 0.75,
        alternates: alternates("zh", slugPath),
      });
    }
  }

  return entries;
}
