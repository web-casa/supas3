import type { MetadataRoute } from "next";
import { SITE_URL, absoluteUrl, alternates } from "@/lib/site";
import { source } from "@/lib/source";

export const dynamic = "force-static";

export default function sitemap(): MetadataRoute.Sitemap {
  const now = new Date();
  const entries: MetadataRoute.Sitemap = [
    {
      url: SITE_URL,
      lastModified: now,
      changeFrequency: "weekly",
      priority: 1.0,
      alternates: alternates("en"),
    },
    {
      url: absoluteUrl("zh"),
      lastModified: now,
      changeFrequency: "weekly",
      priority: 0.9,
      alternates: alternates("zh"),
    },
  ];

  const enPages = source.getPages("en");
  for (const page of enPages) {
    const slugPath = page.slugs.length
      ? `/docs/${page.slugs.join("/")}`
      : "/docs";
    const zhPage = source.getPage(page.slugs, "zh");
    const lastMod = page.data.lastModified ?? now;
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
