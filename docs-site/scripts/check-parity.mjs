import { readdirSync, readFileSync, statSync } from "node:fs";
import { join } from "node:path";

const root = new URL("../content/docs/", import.meta.url).pathname;

function slugs(dir) {
  const out = [];
  for (const entry of readdirSync(dir)) {
    const full = join(dir, entry);
    if (statSync(full).isDirectory()) {
      out.push(...slugs(full).map((s) => `${entry}/${s}`));
    } else if (entry.endsWith(".mdx")) {
      out.push(entry.replace(/\.mdx$/, ""));
    }
  }
  return out.sort();
}

function checkFrontmatter(locale, slugList) {
  const errors = [];
  for (const s of slugList) {
    const file = join(root, locale, `${s}.mdx`);
    const raw = readFileSync(file, "utf8");
    const m = raw.match(/^---\n([\s\S]*?)\n---/);
    if (!m) {
      errors.push(`${locale}/${s}.mdx: missing frontmatter`);
      continue;
    }
    if (!/^title:\s*\S+/m.test(m[1])) {
      errors.push(`${locale}/${s}.mdx: missing title`);
    }
    if (!/^description:\s*\S+/m.test(m[1])) {
      errors.push(`${locale}/${s}.mdx: missing description`);
    }
  }
  return errors;
}

const en = slugs(join(root, "en"));
const zh = slugs(join(root, "zh"));
const missingEn = zh.filter((s) => !en.includes(s));
const missingZh = en.filter((s) => !zh.includes(s));
const fmErrors = [...checkFrontmatter("en", en), ...checkFrontmatter("zh", zh)];

if (missingEn.length || missingZh.length || fmErrors.length) {
  console.error("docs parity / frontmatter check failed:");
  for (const s of missingEn) console.error(`  en missing: ${s}`);
  for (const s of missingZh) console.error(`  zh missing: ${s}`);
  for (const e of fmErrors) console.error(`  ${e}`);
  process.exit(1);
}

console.log(`parity ok: ${en.length} slugs verified in both en and zh`);
