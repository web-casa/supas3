import { JsonLd } from "@/components/json-ld";
import { LeewayHome } from "@/components/leeway-home";
import type { Lang } from "@/lib/i18n";
import { RELEASES_URL } from "@/lib/releases";
import {
  APP_VERSION,
  GITHUB_URL,
  OG_IMAGE,
  SITE_NAME,
  SITE_URL,
  absoluteUrl,
} from "@/lib/site";
import { SITE_META } from "@/lib/site-meta";

const FEATURES = {
  en: [
    "Dual-pane native Rust and GPUI workspace with independent tabs",
    "Bounded 64 MiB streaming cross-cloud copy without temporary disk files",
    "Multi-range concurrent downloads for objects >= 32 MiB with resumable state",
    "Non-destructive bidirectional sync hardened with O_NOFOLLOW and FolderIdentity",
    "S3 Object Lock (WORM), Legal Hold, Public Access Block, Encryption, CORS, and Lifecycle governance",
    "OS keychain credential storage with zero plaintext secrets on disk",
  ],
  zh: [
    "基于 Rust 与 GPUI 构建的原生左右双栏独立标签页工作台",
    "固定 64 MiB 内存上限跨云流式直传，无需本地中转落盘",
    "大对象（>= 32 MiB）多 Range 并发下载与断点续传",
    "基于 O_NOFOLLOW 与 FolderIdentity 能力句柄加固的非破坏式双向同步",
    "支持 S3 Object Lock 合规锁、Legal Hold、加密、CORS、生命周期与公共访问拦截治理",
    "系统钥匙串安全托管凭据，磁盘零明文密钥落盘",
  ],
} as const;

export function HomePage({ lang }: { lang: Lang }) {
  const meta = SITE_META[lang];
  const pageUrl = absoluteUrl(lang);
  const screenshotUrl = `${SITE_URL}${
    lang === "zh" ? "/screenshots/zh/workbench-dark.png" : "/screenshots/workbench-dark.png"
  }`;

  return (
    <>
      <LeewayHome lang={lang} />

      <JsonLd
        data={{
          "@context": "https://schema.org",
          "@graph": [
            {
              "@type": "Organization",
              "@id": `${SITE_URL}/#organization`,
              name: SITE_NAME,
              url: SITE_URL,
              logo: {
                "@type": "ImageObject",
                url: `${SITE_URL}/icon.svg`,
              },
              sameAs: [GITHUB_URL],
            },
            {
              "@type": "WebSite",
              "@id": `${SITE_URL}/#website`,
              url: SITE_URL,
              name: SITE_NAME,
              inLanguage: meta.htmlLang,
              publisher: { "@id": `${SITE_URL}/#organization` },
            },
            {
              "@type": "SoftwareApplication",
              "@id": `${SITE_URL}/#software`,
              name: SITE_NAME,
              url: pageUrl,
              image: OG_IMAGE.url,
              screenshot: screenshotUrl,
              softwareVersion: APP_VERSION,
              applicationCategory: "DeveloperApplication",
              operatingSystem:
                "macOS 13+ (arm64, x64), Windows 10/11 (x64, arm64), Linux (x86_64, aarch64)",
              license: "https://www.gnu.org/licenses/agpl-3.0.html",
              codeRepository: GITHUB_URL,
              downloadUrl: RELEASES_URL,
              softwareHelp: {
                "@type": "WebPage",
                url: absoluteUrl(lang, "/docs"),
              },
              author: { "@id": `${SITE_URL}/#organization` },
              publisher: { "@id": `${SITE_URL}/#organization` },
              description: meta.description,
              featureList: FEATURES[lang],
              offers: {
                "@type": "Offer",
                price: "0",
                priceCurrency: "USD",
              },
            },
          ],
        }}
      />
    </>
  );
}
