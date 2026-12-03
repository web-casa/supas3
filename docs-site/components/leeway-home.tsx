"use client";

import Link from "next/link";
import {
  motion,
  MotionConfig,
  useMotionValueEvent,
  useScroll,
  useTransform,
  AnimatePresence,
} from "motion/react";
import { useRef, useState } from "react";
import { ArrowUpRight, GithubLogo, List, X } from "@phosphor-icons/react";
import { HeroFlow } from "@/components/home/hero-flow";
import { HomeFaq } from "@/components/home/home-faq";
import { ReleaseBento } from "@/components/home/release-bento";
import {
  Counter,
  EASE_OUT,
  Magnetic,
  MaskedLines,
  Reveal,
  ScrollProgress,
  ScrollStatement,
  Spotlight,
} from "@/components/home/motion-primitives";
import { StickyShowcase, type ShowcaseChapter } from "@/components/home/sticky-showcase";
import { BrandMark } from "@/components/logo";
import { SharedReleaseMatrix, VariantDownloadActions } from "@/components/release-block";
import { HOME_CONTENT } from "@/lib/home-content";
import { HOME_COPY } from "@/lib/home-copy";
import type { Lang } from "@/lib/i18n";
import { PLATFORM_ARTIFACTS, RELEASES_URL, assetUrl } from "@/lib/releases";
import { APP_VERSION, GITHUB_URL, localePath } from "@/lib/site";

/* ------------------------------------------------------------------ */
/* Header                                                              */
/* ------------------------------------------------------------------ */

function SiteNav({ lang }: { lang: Lang }) {
  const t = HOME_CONTENT[lang].nav;
  const isZh = lang === "zh";
  const { scrollY } = useScroll();
  const [scrolled, setScrolled] = useState(false);
  const [open, setOpen] = useState(false);
  useMotionValueEvent(scrollY, "change", (v) => setScrolled(v > 24));

  const links = [
    { href: "#architecture", label: t.architecture },
    { href: "#tour", label: t.tour },
    { href: localePath(lang, "/docs/compatibility"), label: t.compatibility },
    { href: localePath(lang, "/docs"), label: t.docs },
  ];

  return (
    <header
      className={`fixed inset-x-0 top-0 z-50 transition-[background-color,border-color,backdrop-filter] duration-500 ${
        scrolled || open
          ? "border-b border-white/[0.07] bg-[#07060b]/80 backdrop-blur-xl"
          : "border-b border-transparent bg-transparent"
      }`}
    >
      <div className="mx-auto flex h-[72px] max-w-[1320px] items-center justify-between px-5 sm:px-8 lg:px-10">
        <Link
          href={localePath(lang)}
          className="group inline-flex items-center gap-2.5 font-mono text-[13px] uppercase tracking-[0.22em] text-white"
        >
          <span className="transition-transform duration-300 group-hover:scale-105">
            <BrandMark size={22} />
          </span>
          <span>supaS3</span>
        </Link>

        <nav className="hidden items-center gap-1 md:flex" aria-label="Primary">
          {links.map((l) => (
            <Link
              key={l.href}
              href={l.href}
              className="s3-navlink rounded-full px-3.5 py-2 text-[13px] text-[#a1a1aa] transition-colors hover:text-white"
            >
              {l.label}
            </Link>
          ))}
        </nav>

        <div className="flex items-center gap-2">
          <Link
            href={localePath(isZh ? "en" : "zh")}
            className="hidden rounded-full px-3 py-2 font-mono text-[11px] tracking-wider text-[#a1a1aa] transition-colors hover:text-white sm:inline-flex"
            hrefLang={isZh ? "en" : "zh-CN"}
          >
            {isZh ? "EN" : "中文"}
          </Link>
          <a
            href={GITHUB_URL}
            target="_blank"
            rel="noopener noreferrer"
            aria-label="GitHub"
            className="hidden h-9 w-9 items-center justify-center rounded-full border border-white/10 text-[#a1a1aa] transition-colors hover:border-white/25 hover:text-white sm:inline-flex"
          >
            <GithubLogo size={16} />
          </a>
          <Magnetic strength={0.2}>
            <a
              href="#downloads"
              className="s3-btn-primary inline-flex h-9 items-center rounded-full px-4 text-[12px] font-semibold"
            >
              {t.download}
            </a>
          </Magnetic>
          <button
            type="button"
            onClick={() => setOpen((v) => !v)}
            aria-expanded={open}
            aria-label={open ? t.close : t.menu}
            className="inline-flex h-9 w-9 items-center justify-center rounded-full border border-white/10 text-white md:hidden"
          >
            {open ? <X size={16} /> : <List size={16} />}
          </button>
        </div>
      </div>

      <AnimatePresence>
        {open ? (
          <motion.nav
            initial={{ opacity: 0, height: 0 }}
            animate={{ opacity: 1, height: "auto" }}
            exit={{ opacity: 0, height: 0 }}
            transition={{ duration: 0.45, ease: EASE_OUT }}
            className="overflow-hidden border-t border-white/[0.06] md:hidden"
            aria-label="Mobile"
          >
            <div className="flex flex-col px-5 py-4">
              {links.map((l) => (
                <Link
                  key={l.href}
                  href={l.href}
                  onClick={() => setOpen(false)}
                  className="border-b border-white/[0.05] py-3.5 text-lg font-light text-white"
                >
                  {l.label}
                </Link>
              ))}
              <Link
                href={localePath(isZh ? "en" : "zh")}
                className="py-3.5 font-mono text-xs tracking-wider text-[#a1a1aa]"
              >
                {isZh ? "English" : "简体中文"}
              </Link>
            </div>
          </motion.nav>
        ) : null}
      </AnimatePresence>
    </header>
  );
}

/* ------------------------------------------------------------------ */
/* Pillar icons                                                        */
/* ------------------------------------------------------------------ */

function PillarIcon({ kind }: { kind: "stream" | "sync" | "lock" }) {
  return (
    <svg viewBox="0 0 120 96" fill="none" aria-hidden="true" className="h-16 w-20">
      {kind === "stream" ? (
        <>
          <path d="M14 60 L58 36 L104 60 L60 84 Z" stroke="#34303f" strokeWidth="1.2" />
          <path d="M14 44 L58 20 L104 44 L60 68 Z" fill="#110d0f" stroke="#f97316" strokeWidth="1.3" />
          <ellipse cx="59" cy="44" rx="22" ry="11" stroke="#fb923c" strokeOpacity="0.7" strokeDasharray="4 3" className="s3-ring-spin" />
          <path d="M14 28 L58 4 L104 28 L60 52 Z" stroke="#34303f" strokeWidth="1.2" />
        </>
      ) : null}
      {kind === "sync" ? (
        <>
          <rect x="18" y="16" width="36" height="62" rx="4" stroke="#34303f" strokeWidth="1.2" />
          <rect x="66" y="16" width="36" height="62" rx="4" fill="#110d0f" stroke="#f97316" strokeWidth="1.3" />
          <path d="M46 38 H74 M74 38 L69 33.5 M74 56 H46 M46 56 L51 60.5" stroke="#fb923c" strokeWidth="1.3" strokeLinecap="round" />
          <path d="M26 28 H46 M26 36 H40 M74 28 H94 M74 36 H88" stroke="#3f3b4d" strokeWidth="1.2" strokeLinecap="round" />
        </>
      ) : null}
      {kind === "lock" ? (
        <>
          <path d="M32 36 L60 20 L88 36 V70 L60 86 L32 70 Z" fill="#0d0b12" stroke="#34303f" strokeWidth="1.2" />
          <path d="M47 46 V39 A13 13 0 0 1 73 39 V46" stroke="#f97316" strokeWidth="1.3" />
          <rect x="43" y="46" width="34" height="24" rx="3.5" fill="#110d0f" stroke="#f97316" strokeWidth="1.3" />
          <circle cx="60" cy="56" r="2.5" fill="#fb923c" />
          <path d="M60 58.5 V63" stroke="#fb923c" strokeWidth="1.3" strokeLinecap="round" />
        </>
      ) : null}
    </svg>
  );
}

/* ------------------------------------------------------------------ */
/* Footer wordmark — the two halves of the name converge as you arrive */
/* ------------------------------------------------------------------ */

function ConvergingWordmark() {
  const ref = useRef<HTMLDivElement>(null);
  const { scrollYProgress } = useScroll({ target: ref, offset: ["start end", "end end"] });
  const left = useTransform(scrollYProgress, [0, 1], ["-14%", "0%"]);
  const right = useTransform(scrollYProgress, [0, 1], ["14%", "0%"]);
  const seam = useTransform(scrollYProgress, [0.55, 1], [0, 1]);
  return (
    <div ref={ref} aria-hidden="true" className="relative select-none overflow-hidden pt-6">
      <div className="flex items-end justify-center font-[family-name:var(--font-manrope)] text-[21vw] font-extralight leading-[0.78] tracking-[-0.07em] xl:text-[17rem]">
        <motion.span style={{ x: left }} className="bg-gradient-to-b from-white to-white/20 bg-clip-text text-transparent">
          supa
        </motion.span>
        <motion.span style={{ x: right }} className="bg-gradient-to-b from-[#fdba74] via-[#f97316] to-[#f97316]/10 bg-clip-text text-transparent">
          S3
        </motion.span>
      </div>
      <motion.div
        style={{ opacity: seam }}
        className="pointer-events-none absolute inset-x-0 bottom-0 h-px bg-gradient-to-r from-transparent via-[#f97316]/60 to-transparent"
      />
    </div>
  );
}

/* ------------------------------------------------------------------ */
/* Page                                                                */
/* ------------------------------------------------------------------ */

export function LeewayHome({ lang }: { lang: Lang }) {
  const c = HOME_COPY[lang];
  const t = HOME_CONTENT[lang];
  const isZh = lang === "zh";

  const quickTargets = [
    { label: "macOS arm64", file: PLATFORM_ARTIFACTS[0].primaryFile },
    { label: "macOS x64", file: PLATFORM_ARTIFACTS[1].primaryFile },
    { label: "Windows", file: PLATFORM_ARTIFACTS[2].primaryFile },
    { label: "Linux", file: PLATFORM_ARTIFACTS[4].primaryFile },
  ];

  const shot = (name: string) =>
    isZh ? `/screenshots/zh/${name}` : `/screenshots/${name}`;

  const chapters: ShowcaseChapter[] = [
    {
      id: "workbench",
      kicker: isZh ? "双栏工作台" : "Workbench",
      title: c.showcase.tabs[0].title,
      body: c.showcase.tabs[0].description,
      bullets: c.showcase.tabs[0].bullets,
      image: shot("workbench-dark.png"),
      alt: c.showcase.tabs[0].alt,
      altImage: {
        image: shot("workbench-light.png"),
        alt: isZh ? "supaS3 极简亮色主题双栏工作台" : "supaS3 workbench in Minimal Light",
        label: isZh ? "亮色" : "Light",
        baseLabel: isZh ? "暗色" : "Dark",
      },
    },
    {
      id: "palette",
      kicker: isZh ? "命令面板" : "Command",
      title: c.showcase.tabs[3].title,
      body: c.showcase.tabs[3].description,
      bullets: c.showcase.tabs[3].bullets,
      image: shot("command-palette.png"),
      alt: c.showcase.tabs[3].alt,
    },
    {
      id: "sync",
      kicker: isZh ? "双向同步" : "Sync",
      title: c.showcase.tabs[1].title,
      body: c.showcase.tabs[1].description,
      bullets: c.showcase.tabs[1].bullets,
      image: shot("sync-dialog.png"),
      alt: c.showcase.tabs[1].alt,
    },
    {
      id: "inspector",
      kicker: isZh ? "属性治理" : "Inspector",
      title: c.showcase.tabs[2].title,
      body: c.showcase.tabs[2].description,
      bullets: c.showcase.tabs[2].bullets,
      image: shot("details-dark.png"),
      alt: c.showcase.tabs[2].alt,
    },
  ];

  const marqueeItems = [...c.providers.items, ...c.providers.items];

  return (
    <MotionConfig reducedMotion="user">
      <div className="s3-home relative min-h-dvh overflow-x-clip bg-[#07060b] font-[family-name:var(--font-manrope)] text-[#f5f5f7]">
        <ScrollProgress />
        <SiteNav lang={lang} />

        {/* Fine grain over the whole page keeps large dark fields from banding. */}
        <div aria-hidden="true" className="s3-grain pointer-events-none fixed inset-0 z-[1]" />

        <main className="relative z-[2]">
          {/* ============================== HERO ============================== */}
          <section className="relative">
            <div
              aria-hidden="true"
              className="pointer-events-none absolute right-[-10%] top-[-10%] h-[720px] w-[720px] rounded-full opacity-70 blur-[140px]"
              style={{ background: "radial-gradient(closest-side, rgba(249,115,22,0.16), transparent)" }}
            />

            <div className="mx-auto grid min-h-[100svh] max-w-[1320px] grid-cols-1 items-center gap-10 px-5 pb-16 pt-28 sm:px-8 lg:grid-cols-12 lg:gap-8 lg:px-10 lg:pb-10">
              <div className="lg:col-span-7">
                <motion.p
                  initial={{ opacity: 0, y: 10 }}
                  animate={{ opacity: 1, y: 0 }}
                  transition={{ duration: 0.8, ease: EASE_OUT }}
                  className="mb-8 inline-flex items-center gap-2.5 rounded-full border border-white/[0.08] bg-white/[0.02] py-1.5 pl-2 pr-3.5 font-mono text-[11px] tracking-[0.08em] text-[#a1a1aa]"
                >
                  <span className="relative flex h-1.5 w-1.5">
                    <span className="absolute inline-flex h-full w-full animate-ping rounded-full bg-[#f97316] opacity-60" />
                    <span className="relative inline-flex h-1.5 w-1.5 rounded-full bg-[#f97316]" />
                  </span>
                  {t.hero.kicker}
                </motion.p>

                <h1 className="s3-display s3-hero-title text-white">
                  <MaskedLines lines={t.hero.lines} />
                </h1>

                <motion.p
                  initial={{ opacity: 0, y: 14 }}
                  animate={{ opacity: 1, y: 0 }}
                  transition={{ duration: 1, ease: EASE_OUT, delay: 0.5 }}
                  className="mt-7 max-w-[34rem] text-[17px] font-light leading-[1.65] text-[#a1a1aa] sm:text-lg"
                >
                  {t.hero.sub}
                </motion.p>

                <motion.div
                  initial={{ opacity: 0, y: 14 }}
                  animate={{ opacity: 1, y: 0 }}
                  transition={{ duration: 1, ease: EASE_OUT, delay: 0.62 }}
                  className="mt-9"
                >
                  <VariantDownloadActions lang={lang} styleVariant="leeway" />
                </motion.div>

                <motion.div
                  initial={{ opacity: 0 }}
                  animate={{ opacity: 1 }}
                  transition={{ duration: 1, ease: EASE_OUT, delay: 0.8 }}
                  className="mt-7 flex flex-wrap items-center gap-x-4 gap-y-2 font-mono sm:gap-x-5 text-[11px] tracking-[0.08em] text-[#85858f]"
                >
                  <span>{t.hero.quick}</span>
                  {quickTargets.map((q) => (
                    <a key={q.file} href={assetUrl(q.file)} className="s3-underline text-[#a1a1aa] transition-colors hover:text-white">
                      {q.label}
                    </a>
                  ))}
                </motion.div>
              </div>

              <div className="relative lg:col-span-5">
                <div className="mx-auto w-full max-w-[560px] lg:-ml-[14%] lg:w-[114%] lg:max-w-none">
                  <HeroFlow labels={t.hero.flow} />
                </div>
              </div>
            </div>

            {/* Scroll cue */}
            <motion.div
              initial={{ opacity: 0 }}
              animate={{ opacity: 1 }}
              transition={{ delay: 1.4, duration: 1 }}
              className="pointer-events-none absolute bottom-8 right-[max(2.5rem,calc((100vw-1320px)/2+2.5rem))] hidden flex-col items-center gap-3 lg:flex"
            >
              <span className="font-mono text-[10px] uppercase tracking-[0.3em] text-[#7a7a86]">{t.hero.scroll}</span>
              <span className="relative h-10 w-px overflow-hidden bg-white/10">
                <span className="s3-scroll-cue absolute inset-x-0 top-0 h-4 bg-gradient-to-b from-transparent to-[#f97316]" />
              </span>
            </motion.div>
          </section>

          {/* ============================ MARQUEE ============================= */}
          <section aria-label={c.providers.heading} className="border-y border-white/[0.06] bg-[#08070c] py-5">
            <div className="s3-marquee-mask overflow-hidden">
              <div className="s3-marquee flex w-max items-center gap-12 pr-12">
                {marqueeItems.map((p, i) => (
                  <span key={`${p.name}-${i}`} className="inline-flex items-center gap-3 whitespace-nowrap" aria-hidden={i >= c.providers.items.length}>
                    <span className={`h-1.5 w-1.5 rounded-full ${p.verified === "live" ? "bg-[#f97316]" : "bg-[#52525b]"}`} />
                    <span className="text-[15px] font-light text-[#e4e4e7]">{p.name}</span>
                    <span className="font-mono text-[10px] uppercase tracking-[0.16em] text-[#7a7a86]">
                      {p.verified === "live" ? t.marqueeLive : t.marqueeSpec}
                    </span>
                  </span>
                ))}
              </div>
            </div>
          </section>

          {/* ========================= RELEASE BENTO ========================== */}
          <ReleaseBento lang={lang} />

          {/* =========================== MANIFESTO ============================ */}
          <section className="relative mx-auto max-w-[1320px] px-5 py-32 sm:px-8 sm:py-40 lg:px-10">
            <div className="grid grid-cols-1 gap-10 lg:grid-cols-12">
              <div className="lg:col-span-3">
                <Reveal>
                  <p className="font-mono text-[11px] uppercase tracking-[0.22em] text-[#85858f]">
                    <span className="mr-3 text-[#f97316]">—</span>
                    {t.manifesto.label}
                  </p>
                </Reveal>
              </div>
              <div className="lg:col-span-9">
                <ScrollStatement
                  tokens={t.manifesto.tokens}
                  className="s3-display s3-manifesto text-white"
                />
              </div>
            </div>
          </section>

          {/* ============================ PILLARS ============================= */}
          <section id="architecture" className="relative mx-auto max-w-[1320px] scroll-mt-24 px-5 pb-28 sm:px-8 lg:px-10">
            <div className="mb-14 grid grid-cols-1 gap-6 border-t border-white/[0.07] pt-10 lg:grid-cols-12">
              <Reveal className="lg:col-span-7">
                <h2 className="s3-display s3-h2 text-white">{t.pillars.heading}</h2>
              </Reveal>
              <Reveal delay={0.08} className="lg:col-span-4 lg:col-start-9 lg:self-end">
                <p className="text-[15px] font-light leading-relaxed text-[#a1a1aa]">{t.pillars.sub}</p>
              </Reveal>
            </div>

            <div className="grid grid-cols-1 gap-4 md:grid-cols-3">
              {t.pillars.items.map((p, i) => (
                <Reveal key={p.kind} delay={i * 0.08} className="h-full">
                  <Spotlight className="group h-full rounded-3xl border border-white/[0.07] bg-[#0a0910] p-7 sm:p-8">
                    <div className="relative z-[1] flex h-full flex-col">
                      <div className="flex items-start justify-between">
                        <PillarIcon kind={p.kind} />
                        <span className="font-mono text-[10px] uppercase tracking-[0.2em] text-[#7a7a86]">
                          0{i + 1} / {p.tag}
                        </span>
                      </div>
                      <h3 className="s3-display mt-8 text-[22px] leading-[1.25] text-white">{p.title}</h3>
                      <p className="mt-4 flex-1 text-[14px] font-light leading-[1.7] text-[#a1a1aa]">{p.body}</p>
                      <dl className="mt-8 grid grid-cols-3 gap-3 border-t border-white/[0.07] pt-5">
                        {p.spec.map((s) => (
                          <div key={s.k}>
                            <dt className="font-mono text-[10px] uppercase tracking-[0.12em] text-[#7a7a86]">{s.k}</dt>
                            <dd className="mt-1 font-mono text-[13px] text-[#fb923c]">{s.v}</dd>
                          </div>
                        ))}
                      </dl>
                    </div>
                  </Spotlight>
                </Reveal>
              ))}
            </div>
          </section>

          {/* ============================ METRICS ============================= */}
          <section className="relative border-y border-white/[0.06] bg-[#08070c]">
            <div className="mx-auto max-w-[1320px] px-5 sm:px-8 lg:px-10">
              <div className="flex items-center gap-2.5 border-b border-white/[0.06] py-5 font-mono text-[11px] uppercase tracking-[0.2em] text-[#85858f]">
                <span className="h-1.5 w-1.5 rounded-full bg-[#f97316]" />
                {t.metrics.label}
              </div>
              <div className="grid grid-cols-2 lg:grid-cols-4">
                {t.metrics.items.map((m, i) => (
                  <div
                    key={m.label}
                    className={`group relative py-10 sm:py-14 ${i % 2 === 1 ? "pl-6 sm:pl-10" : "pr-6"} ${
                      i > 0 ? "lg:border-l lg:border-white/[0.06] lg:pl-10" : ""
                    } ${i % 2 === 1 ? "border-l border-white/[0.06] lg:border-l" : ""} ${i >= 2 ? "border-t border-white/[0.06] lg:border-t-0" : ""}`}
                  >
                    <div className="font-mono text-[10px] uppercase tracking-[0.16em] text-[#85858f]">{m.label}</div>
                    <div className="mt-4 text-[clamp(2.4rem,5vw,4rem)] font-extralight leading-none tracking-[-0.04em] text-white">
                      {m.prefix ? <span className="text-[#7a7a86]">{m.prefix}</span> : null}
                      <Counter to={m.value} />
                      {m.suffix ? <span className="ml-1 text-[0.45em] font-light tracking-normal text-[#a1a1aa]">{m.suffix.trim()}</span> : null}
                    </div>
                    <div className="mt-3 font-mono text-[11px] text-[#f97316]">{m.note}</div>
                  </div>
                ))}
              </div>
            </div>
          </section>

          {/* ============================== TOUR ============================== */}
          <section id="tour" className="relative mx-auto max-w-[1320px] scroll-mt-16 px-5 pt-32 sm:px-8 lg:px-10">
            <div className="mb-8 grid grid-cols-1 gap-6 lg:mb-0 lg:grid-cols-12">
              <Reveal className="lg:col-span-7">
                <h2 className="s3-display s3-h2 text-white">{t.tour.heading}</h2>
              </Reveal>
              <Reveal delay={0.08} className="lg:col-span-4 lg:col-start-9 lg:self-end">
                <p className="text-[15px] font-light leading-relaxed text-[#a1a1aa]">{t.tour.sub}</p>
              </Reveal>
            </div>
            <StickyShowcase
              chapters={chapters}
              caption={t.tour.caption}
              zoomLabel={isZh ? "查看大图" : "Expand"}
              closeLabel={isZh ? "关闭预览" : "Close preview"}
            />
          </section>

          {/* ============================= LEDGER ============================= */}
          <section className="relative mx-auto max-w-[1320px] px-5 py-32 sm:px-8 lg:px-10">
            <div className="mb-12 grid grid-cols-1 gap-6 lg:grid-cols-12">
              <Reveal className="lg:col-span-7">
                <h2 className="s3-display s3-h2 text-white">{t.ledger.heading}</h2>
              </Reveal>
              <Reveal delay={0.08} className="lg:col-span-4 lg:col-start-9 lg:self-end">
                <p className="text-[15px] font-light leading-relaxed text-[#a1a1aa]">{t.ledger.sub}</p>
              </Reveal>
            </div>

            <div className="border-t border-white/[0.08]">
              <div className="hidden grid-cols-12 gap-6 border-b border-white/[0.06] py-3 font-mono text-[10px] uppercase tracking-[0.18em] text-[#7a7a86] md:grid">
                <span className="col-span-4">{t.ledger.colService}</span>
                <span className="col-span-3">{t.ledger.colState}</span>
                <span className="col-span-5">{t.ledger.colNotes}</span>
              </div>
              {c.providers.items.map((p, i) => {
                const live = p.verified === "live";
                return (
                  <Reveal key={p.name} delay={i * 0.04} y={10}>
                    <div className="s3-ledger-row group grid grid-cols-1 gap-2 border-b border-white/[0.06] py-6 md:grid-cols-12 md:items-center md:gap-6">
                      <div className="flex items-center gap-4 md:col-span-4">
                        <span className="font-mono text-[11px] text-[#7a7a86]">{String(i + 1).padStart(2, "0")}</span>
                        <span className="text-xl font-light text-white transition-transform duration-500 group-hover:translate-x-1.5">{p.name}</span>
                      </div>
                      <div className="md:col-span-3">
                        <span
                          className={`inline-flex items-center gap-2 rounded-full px-3 py-1 font-mono text-[10px] uppercase tracking-[0.12em] ${
                            live ? "bg-[#f97316]/10 text-[#fb923c]" : "border border-white/10 text-[#a1a1aa]"
                          }`}
                        >
                          <span className={`h-1.5 w-1.5 rounded-full ${live ? "bg-[#f97316]" : "bg-[#71717a]"}`} />
                          {live ? c.providers.liveBadge : c.providers.specBadge}
                        </span>
                      </div>
                      <p className="font-mono text-[12px] leading-relaxed text-[#a1a1aa] md:col-span-5">{p.detail}</p>
                    </div>
                  </Reveal>
                );
              })}
            </div>
            <Reveal className="mt-8">
              <Link
                href={localePath(lang, "/docs/compatibility")}
                className="s3-underline inline-flex items-center gap-1.5 font-mono text-[12px] text-[#fb923c]"
              >
                {t.ledger.link}
                <ArrowUpRight size={13} weight="bold" />
              </Link>
            </Reveal>
          </section>

          {/* ============================== FAQ =============================== */}
          <HomeFaq lang={lang} />

          {/* =========================== DOWNLOADS ============================ */}
          <section id="downloads" className="relative scroll-mt-20 border-t border-white/[0.06] bg-[#08070c] py-28">
            <div className="mx-auto max-w-[1320px] space-y-10 px-5 sm:px-8 lg:px-10">
              <div className="grid grid-cols-1 gap-6 lg:grid-cols-12">
                <Reveal className="lg:col-span-7">
                  <p className="mb-5 font-mono text-[11px] uppercase tracking-[0.22em] text-[#f97316]">{c.releases.eyebrow}</p>
                  <h2 className="s3-display s3-h2 text-white">{c.releases.heading}</h2>
                </Reveal>
                <Reveal delay={0.08} className="lg:col-span-4 lg:col-start-9 lg:self-end">
                  <p className="text-[15px] font-light leading-relaxed text-[#a1a1aa]">{c.releases.lead}</p>
                </Reveal>
              </div>
              <Reveal>
                <SharedReleaseMatrix lang={lang} />
              </Reveal>
            </div>
          </section>

          {/* ============================ CLOSING ============================= */}
          <section className="relative overflow-hidden border-t border-white/[0.06] px-5 py-28 text-center sm:px-8 sm:py-36">
            <div
              aria-hidden="true"
              className="pointer-events-none absolute left-1/2 top-0 h-[460px] w-[900px] max-w-[140vw] -translate-x-1/2 -translate-y-1/2 rounded-full blur-[110px]"
              style={{ background: "radial-gradient(closest-side, rgba(249,115,22,0.22), transparent)" }}
            />
            <div className="relative mx-auto max-w-3xl">
              <h2 className="s3-display s3-closing text-white">
                {t.closing.heading.map((line, i) => (
                  <Reveal key={line} delay={i * 0.1} as="span" className="block">
                    {line}
                    {i < t.closing.heading.length - 1 ? " " : ""}
                  </Reveal>
                ))}
              </h2>
              <Reveal delay={0.2}>
                <p className="mx-auto mt-7 max-w-[34rem] text-[15px] font-light leading-relaxed text-[#a1a1aa]">{t.closing.sub}</p>
              </Reveal>
              <Reveal delay={0.28} className="mt-10 flex justify-center">
                <VariantDownloadActions lang={lang} styleVariant="leeway" />
              </Reveal>
            </div>
          </section>
        </main>

        {/* ============================= FOOTER ============================= */}
        <footer className="relative z-[2] border-t border-white/[0.06]">
          <div className="mx-auto grid max-w-[1320px] grid-cols-2 gap-10 px-5 pt-16 sm:px-8 md:grid-cols-12 lg:px-10">
            <div className="col-span-2 space-y-4 md:col-span-5">
              <div className="inline-flex items-center gap-2.5 font-mono text-[13px] uppercase tracking-[0.22em] text-white">
                <BrandMark size={20} />
                supaS3
              </div>
              <p className="max-w-xs text-[13px] font-light leading-relaxed text-[#85858f]">{t.footer.tagline}</p>
              <p className="inline-flex items-center gap-2 font-mono text-[11px] text-[#a1a1aa]">
                <span className="h-1.5 w-1.5 rounded-full bg-[#22c55e]" />
                v{APP_VERSION} · AGPL-3.0-or-later
              </p>
            </div>
            {[
              {
                title: t.footer.product,
                links: [
                  { href: "#architecture", label: t.nav.architecture },
                  { href: "#tour", label: t.nav.tour },
                  { href: "#downloads", label: t.nav.download },
                ],
              },
              {
                title: t.footer.resources,
                links: [
                  { href: localePath(lang, "/docs"), label: c.footer.docs },
                  { href: localePath(lang, "/docs/compatibility"), label: c.footer.compatibility },
                  { href: localePath(lang, "/docs/troubleshooting"), label: c.footer.troubleshooting },
                ],
              },
              {
                title: t.footer.project,
                links: [
                  { href: GITHUB_URL, label: "GitHub", external: true },
                  { href: RELEASES_URL, label: c.footer.changelog, external: true },
                  { href: localePath(isZh ? "en" : "zh"), label: isZh ? "English" : "简体中文" },
                ],
              },
            ].map((col) => (
              <div key={col.title} className="md:col-span-2 md:last:col-span-3">
                <p className="mb-4 font-mono text-[10px] uppercase tracking-[0.2em] text-[#7a7a86]">{col.title}</p>
                <ul className="space-y-2.5">
                  {col.links.map((l) => (
                    <li key={l.label}>
                      {"external" in l && l.external ? (
                        <a href={l.href} target="_blank" rel="noopener noreferrer" className="s3-underline text-[13px] text-[#a1a1aa] transition-colors hover:text-white">
                          {l.label}
                        </a>
                      ) : (
                        <Link href={l.href} className="s3-underline text-[13px] text-[#a1a1aa] transition-colors hover:text-white">
                          {l.label}
                        </Link>
                      )}
                    </li>
                  ))}
                </ul>
              </div>
            ))}
          </div>
          <ConvergingWordmark />
          <div className="mx-auto flex max-w-[1320px] flex-col justify-between gap-2 px-5 py-6 font-mono text-[10px] uppercase tracking-[0.16em] text-[#7a7a86] sm:flex-row sm:px-8 lg:px-10">
            <span>{c.footer.licenseNote}</span>
            <span>{isZh ? "后端衍生自 Brows3（MIT）" : "Backend derived from Brows3 (MIT)"}</span>
          </div>
        </footer>
      </div>
    </MotionConfig>
  );
}
