import { existsSync, readFileSync, readdirSync, statSync } from "node:fs";
import { join } from "node:path";
import { fileURLToPath } from "node:url";

const OUT = join(fileURLToPath(new URL(".", import.meta.url)), "..", "out");

if (!existsSync(join(OUT, "index.html"))) {
  console.error("smoke: out/ is missing or unbuilt — run `npm run build` first");
  process.exit(1);
}

const failures = [];
let checks = 0;

function check(name, ok, detail = "") {
  checks++;
  if (!ok) failures.push(detail ? `${name} — ${detail}` : name);
}

const requiredFiles = [
  "index.html",
  "zh.html",
  "docs.html",
  "zh/docs.html",
  "404.html",
  "robots.txt",
  "sitemap.xml",
  "llms.txt",
  "llms-full.txt",
  "opengraph-image",
  "api/search",
  "_headers",
  "_redirects",
  "screenshots/workbench-dark.png",
  "screenshots/workbench-light.png",
  "screenshots/details-dark.png",
  "screenshots/command-palette.png",
  "screenshots/sync-dialog.png",
];

for (const rel of requiredFiles) {
  const full = join(OUT, rel);
  const altHtml = rel.endsWith(".html")
    ? join(OUT, rel.replace(/\.html$/, ""), "index.html")
    : null;
  const present = existsSync(full) || (altHtml && existsSync(altHtml));
  check(`artifact exists: ${rel}`, Boolean(present));
}

function readRouteHtml(route) {
  if (route === "/") return readFileSync(join(OUT, "index.html"), "utf8");
  const clean = route.replace(/^\/+/, "");
  const p1 = join(OUT, `${clean}.html`);
  if (existsSync(p1)) return readFileSync(p1, "utf8");
  const p2 = join(OUT, clean, "index.html");
  if (existsSync(p2)) return readFileSync(p2, "utf8");
  return "";
}

for (const route of [
  "/",
  "/zh",
  "/docs",
  "/zh/docs",
  "/docs/installation",
  "/zh/docs/installation",
  "/docs/compatibility",
  "/zh/docs/compatibility",
]) {
  const html = readRouteHtml(route);
  check(`${route} rendered non-empty HTML`, html.length > 500, `len=${html.length}`);
  check(
    `${route} has no localhost URL leak`,
    !html.includes("localhost:3000")
  );
  check(
    `${route} has absolute og:image`,
    /property="og:image" content="https?:\/\/[^"]+\/opengraph-image"/.test(html)
  );
}

// Verify static Orama search index
{
  const raw = readFileSync(join(OUT, "api/search"), "utf8");
  const parsed = JSON.parse(raw);
  check(
    "/api/search is baked Orama i18n index",
    parsed?.type === "advanced" &&
      parsed?.i18n === true &&
      parsed?.docs?.count >= 20,
    `type=${parsed?.type} count=${parsed?.docs?.count}`
  );
}

// Verify llms.txt & sitemap.xml
{
  const llms = readFileSync(join(OUT, "llms.txt"), "utf8");
  check("llms.txt mentions supaS3 & AGPL-3.0", llms.includes("supaS3") && llms.includes("AGPL-3.0"));
  const sitemap = readFileSync(join(OUT, "sitemap.xml"), "utf8");
  check("sitemap.xml lists /docs/compatibility", sitemap.includes("/docs/compatibility"));
  check("sitemap.xml lists /zh/docs/compatibility", sitemap.includes("/zh/docs/compatibility"));
}

// Verify zero broken internal hrefs across all generated HTML pages
function collectHtmlFiles(dir) {
  const list = [];
  for (const name of readdirSync(dir)) {
    const full = join(dir, name);
    if (statSync(full).isDirectory()) {
      list.push(...collectHtmlFiles(full));
    } else if (name.endsWith(".html")) {
      list.push(full);
    }
  }
  return list;
}

const htmlFiles = collectHtmlFiles(OUT);
let brokenLinks = 0;
for (const file of htmlFiles) {
  const html = readFileSync(file, "utf8");
  const matches = html.matchAll(/href="(\/[^"#?]*)"/g);
  for (const m of matches) {
    const href = m[1];
    if (href === "/") continue;
    if (href.startsWith("/_next/")) continue;
    const clean = href.replace(/^\/+|\/+$/g, "");
    const ok =
      existsSync(join(OUT, clean)) ||
      existsSync(join(OUT, `${clean}.html`)) ||
      existsSync(join(OUT, clean, "index.html"));
    if (!ok) {
      brokenLinks++;
      failures.push(`broken internal href "${href}" in ${file.slice(OUT.length)}`);
    }
  }
}
check("zero broken internal hrefs across HTML output", brokenLinks === 0, `broken=${brokenLinks}`);

if (failures.length) {
  console.error(`smoke: ${failures.length} of ${checks} checks failed`);
  for (const f of failures) console.error(`  ✗ ${f}`);
  process.exit(1);
}

console.log(`smoke: ${checks} checks passed across ${htmlFiles.length} static HTML pages`);
