import { JsonLd } from "@/components/json-ld";
import { LeewayHome } from "@/components/leeway-home";
import type { Lang } from "@/lib/i18n";
import { RELEASES_URL } from "@/lib/releases";
import { APP_VERSION, SITE_NAME, SITE_URL, absoluteUrl } from "@/lib/site";
import { SITE_META } from "@/lib/site-meta";

export function HomePage({ lang }: { lang: Lang }) {
  const meta = SITE_META[lang];
  const pageUrl = absoluteUrl(lang);

  return (
    <>
      <LeewayHome lang={lang} />

      <JsonLd
        data={{
          "@context": "https://schema.org",
          "@graph": [
            {
              "@type": "WebSite",
              "@id": `${SITE_URL}/#website`,
              url: SITE_URL,
              name: SITE_NAME,
              inLanguage: meta.htmlLang,
            },
            {
              "@type": "SoftwareApplication",
              "@id": `${SITE_URL}/#software`,
              name: SITE_NAME,
              url: pageUrl,
              softwareVersion: APP_VERSION,
              applicationCategory: "DeveloperApplication",
              operatingSystem:
                "macOS 13+, Windows 10/11 (x64, ARM64), Linux (x86_64, aarch64)",
              license: "https://www.gnu.org/licenses/agpl-3.0.html",
              downloadUrl: RELEASES_URL,
              description: meta.description,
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
