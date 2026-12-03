import type { Metadata } from "next";
import { notFound } from "next/navigation";
import { DocsBody, DocsPage, DocsTitle } from "fumadocs-ui/layouts/docs/page";
import { JsonLd } from "@/components/json-ld";
import { getMDXComponents } from "@/mdx-components";
import type { Lang } from "@/lib/i18n";
import { SITE_META } from "@/lib/site-meta";
import {
  OG_IMAGE,
  SITE_NAME,
  SITE_URL,
  absoluteUrl,
  alternates,
} from "@/lib/site";
import { source } from "@/lib/source";

type Props = { params: Promise<{ slug?: string[] }> };

const STRINGS = {
  en: {
    updated: "Last updated",
    home: "Home",
    docs: "Docs",
    dateLocale: "en-US",
  },
  zh: {
    updated: "最后更新",
    home: "首页",
    docs: "文档",
    dateLocale: "zh-CN",
  },
} as const;

const docPath = (slug?: string[]) =>
  `/docs${slug?.length ? `/${slug.join("/")}` : ""}`;

function flattenPages(nodes: typeof source.pageTree.en.children): { url: string }[] {
  const result: { url: string }[] = [];
  for (const node of nodes) {
    if (node.type === "page") {
      result.push({ url: node.url });
    } else if (node.type === "folder") {
      if (node.index) result.push({ url: node.index.url });
      result.push(...flattenPages(node.children));
    }
  }
  return result;
}

export async function DocsPageView({
  lang,
  params: promise,
}: Props & { lang: Lang }) {
  const params = { lang, ...(await promise) };
  const page = source.getPage(params.slug, params.lang);
  if (!page) notFound();

  const order = flattenPages(source.pageTree[params.lang].children);
  const index = order.findIndex((n) => n.url === page.url);
  const pad = (n: number) => String(n).padStart(2, "0");

  const MDX = page.data.body;
  const s = STRINGS[params.lang];
  const path = docPath(params.slug);
  const url = absoluteUrl(params.lang, path);
  const modified = page.data.lastModified;

  return (
    <DocsPage
      toc={page.data.toc}
      full={page.data.full}
      tableOfContent={{ style: "clerk" }}
    >
      {index >= 0 ? (
        <p className="s3-page-eyebrow">
          <span>
            <b>{pad(index + 1)}</b> / {pad(order.length)}
          </span>
        </p>
      ) : null}
      <DocsTitle>{page.data.title}</DocsTitle>
      {page.data.description ? (
        <p className="s3-page-lede">{page.data.description}</p>
      ) : null}
      <DocsBody>
        <MDX components={getMDXComponents()} />
      </DocsBody>
      {modified ? (
        <p className="s3-page-updated">
          {s.updated}{" "}
          <time dateTime={modified.toISOString()}>
            {modified.toLocaleDateString(s.dateLocale, {
              year: "numeric",
              month: "long",
              day: "numeric",
              timeZone: "UTC",
            })}
          </time>
        </p>
      ) : null}
      <JsonLd
        data={{
          "@context": "https://schema.org",
          "@graph": [
            {
              "@type": "TechArticle",
              "@id": `${url}#article`,
              mainEntityOfPage: url,
              headline: page.data.title,
              description: page.data.description,
              url,
              image: OG_IMAGE.url,
              inLanguage: SITE_META[params.lang].htmlLang,
              ...(modified ? { dateModified: modified.toISOString() } : {}),
              author: { "@id": `${SITE_URL}/#organization` },
              publisher: { "@id": `${SITE_URL}/#organization` },
              isPartOf: { "@id": `${SITE_URL}/#website` },
              about: { "@id": `${SITE_URL}/#software` },
            },
            {
              "@type": "BreadcrumbList",
              itemListElement: [
                {
                  "@type": "ListItem",
                  position: 1,
                  name: s.home,
                  item: absoluteUrl(params.lang),
                },
                {
                  "@type": "ListItem",
                  position: 2,
                  name: s.docs,
                  item: absoluteUrl(params.lang, "/docs"),
                },
                ...(params.slug?.length
                  ? [
                      {
                        "@type": "ListItem",
                        position: 3,
                        name: page.data.title,
                        item: url,
                      },
                    ]
                  : []),
              ],
            },
          ],
        }}
      />
    </DocsPage>
  );
}

export function docsStaticParams(lang: Lang) {
  return source
    .generateParams()
    .filter((p) => p.lang === lang)
    .map(({ slug }) => ({ slug }));
}

export async function docsMetadata(
  lang: Lang,
  props: Props
): Promise<Metadata> {
  const params = { lang, ...(await props.params) };
  const page = source.getPage(params.slug, params.lang);
  if (!page) notFound();
  const path = docPath(params.slug);
  const title = page.data.title;
  const description = page.data.description;
  return {
    title: `${title} · ${SITE_NAME}`,
    description,
    alternates: alternates(params.lang, path),
    openGraph: {
      type: "article",
      siteName: SITE_NAME,
      title: `${title} · ${SITE_NAME}`,
      description,
      url: absoluteUrl(params.lang, path),
      locale: SITE_META[params.lang].locale,
      images: [OG_IMAGE],
    },
    twitter: {
      card: "summary_large_image",
      title: `${title} · ${SITE_NAME}`,
      description,
      images: [OG_IMAGE],
    },
  };
}
