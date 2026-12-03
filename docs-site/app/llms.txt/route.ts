import { APP_VERSION, GITHUB_URL, RELEASES_URL, SITE_URL } from "@/lib/site";
import { source } from "@/lib/source";

export const dynamic = "force-static";

export function GET() {
  const enPages = source.getPages("en");
  const zhPages = source.getPages("zh");

  const lines: string[] = [
    "# supaS3",
    "",
    `> Native multi-cloud object storage desktop workbench (v${APP_VERSION}) built in Rust and GPUI for macOS (arm64 / x64), Windows (x64 / arm64), and Linux (x64 / arm64). Supports Amazon S3, Alibaba Cloud OSS, Tencent Cloud COS, Cloudflare R2, IDrive e2, MinIO, and S3-compatible storage under AGPL-3.0-or-later.`,
    "",
    "## Canonical Links",
    "",
    `- [Homepage (English)](${SITE_URL}): Overview, 6-platform downloads, architecture, and compatibility summary`,
    `- [Homepage (简体中文)](${SITE_URL}/zh): 产品概览、六大平台安装包下载与实测兼容性说明`,
    `- [GitHub Repository](${GITHUB_URL}): Source code, CI workflows, and issue tracker`,
    `- [Releases](${RELEASES_URL}): Signed & Apple-notarized macOS DMGs, Windows Hybrid-CRT installers/portable zips, Linux deb/rpm/AppImage/tar.gz, and SHA256SUMS.txt`,
    `- [Full Documentation Corpus](${SITE_URL}/llms-full.txt): Plain-text summary of all documentation pages`,
    "",
    "## Documentation (English)",
    "",
    ...enPages.map((p) => {
      const url = `${SITE_URL}${p.url}`;
      const desc = p.data.description ? `: ${p.data.description}` : "";
      return `- [${p.data.title}](${url})${desc}`;
    }),
    "",
    "## 文档（简体中文）",
    "",
    ...zhPages.map((p) => {
      const url = `${SITE_URL}${p.url}`;
      const desc = p.data.description ? `：${p.data.description}` : "";
      return `- [${p.data.title}](${url})${desc}`;
    }),
    "",
  ];

  return new Response(lines.join("\n"), {
    headers: {
      "Content-Type": "text/plain; charset=utf-8",
    },
  });
}
