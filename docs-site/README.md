# supaS3 Website & Documentation (`docs-site`)

Static official website and bilingual (`en` + `zh`) documentation center for **supaS3**, built with Next.js (`output: "export"`), Fumadocs, and Tailwind CSS v4.

## Commands

```sh
npm install          # install dependencies and generate .source MDX manifest
npm run dev          # start local dev server on http://localhost:3000
npm run check-parity # verify 1:1 en/zh MDX slug & frontmatter parity
npm run build        # check parity and prerender static output into out/
npm run smoke        # verify out/ artifacts, search index, sitemap, llms.txt, and internal links
npm run preview      # preview out/ locally with Cloudflare Pages (wrangler pages dev out)
```

## Cloudflare Pages Configuration

- **Root directory**: `docs-site`
- **Build command**: `npm run build`
- **Build output directory**: `out`
- **Environment variables**:
  - `NEXT_PUBLIC_SITE_URL`: Canonical production origin (for example `https://supas3.com`), used for `sitemap.xml`, `robots.txt`, `llms.txt`, canonical tags, and Open Graph metadata.
