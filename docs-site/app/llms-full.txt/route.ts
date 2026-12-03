import { readFileSync } from "node:fs";
import { join } from "node:path";
import { APP_VERSION, GITHUB_URL, RELEASES_URL, SITE_URL } from "@/lib/site";
import { source } from "@/lib/source";

export const dynamic = "force-static";

export function GET() {
  const enPages = source.getPages("en");
  const sections: string[] = [
    `# supaS3 v${APP_VERSION} — Complete Technical Documentation`,
    "",
    `Repository: ${GITHUB_URL}`,
    `Releases: ${RELEASES_URL}`,
    `Website: ${SITE_URL}`,
    `License: AGPL-3.0-or-later`,
    "",
  ];

  for (const page of enPages) {
    const fileRel = page.slugs.length
      ? `${page.slugs.join("/")}.mdx`
      : "index.mdx";
    const filePath = join(process.cwd(), "content", "docs", "en", fileRel);
    let raw = "";
    try {
      raw = readFileSync(filePath, "utf8").replace(/^---[\s\S]*?---\s*/, "");
    } catch {
      raw = page.data.description ?? "";
    }
    sections.push(
      `---`,
      `## ${page.data.title} (${SITE_URL}${page.url})`,
      page.data.description ? `> ${page.data.description}` : "",
      "",
      raw.trim(),
      ""
    );
  }

  return new Response(sections.join("\n"), {
    headers: {
      "Content-Type": "text/plain; charset=utf-8",
    },
  });
}
