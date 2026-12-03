"use client";

import { ArrowsOutSimple } from "@phosphor-icons/react";
import { AnimatePresence, motion, useInView } from "motion/react";
import { useEffect, useRef, useState } from "react";
import { EASE_OUT } from "@/components/home/motion-primitives";
import { ScreenshotLightbox } from "@/components/screenshot-lightbox";

export interface ShowcaseChapter {
  id: string;
  kicker: string;
  title: string;
  body: string;
  bullets: string[];
  image: string;
  alt: string;
  /** Optional alternate image (e.g. the light theme) selectable from the frame. */
  altImage?: { image: string; alt: string; label: string; baseLabel: string };
}

function Chapter({
  chapter,
  index,
  active,
  onActive,
  children,
}: {
  chapter: ShowcaseChapter;
  index: number;
  active: boolean;
  onActive: (i: number) => void;
  children?: React.ReactNode;
}) {
  const ref = useRef<HTMLDivElement>(null);
  const inView = useInView(ref, { margin: "-45% 0px -45% 0px" });
  useEffect(() => {
    if (inView) onActive(index);
  }, [inView, index, onActive]);

  return (
    <div
      ref={ref}
      className="flex flex-col justify-center py-10 lg:min-h-[78vh] lg:py-0"
    >
      <div
        className={`space-y-5 transition-opacity duration-700 lg:max-w-[26rem] ${
          active ? "lg:opacity-100" : "lg:opacity-35"
        }`}
      >
        <div className="flex items-center gap-3 font-mono text-[11px] uppercase tracking-[0.2em]">
          <span className="text-[#f97316]">{String(index + 1).padStart(2, "0")}</span>
          <span className="h-px w-8 bg-white/15" />
          <span className="text-[#a1a1aa]">{chapter.kicker}</span>
        </div>
        <h3 className="s3-display text-3xl leading-[1.12] text-white sm:text-[2.4rem]">
          {chapter.title}
        </h3>
        <p className="text-[15px] font-light leading-relaxed text-[#a1a1aa]">{chapter.body}</p>
        <ul className="space-y-2.5 border-t border-white/[0.08] pt-5">
          {chapter.bullets.map((b) => (
            <li key={b} className="flex items-start gap-3 text-[13px] leading-relaxed text-[#d4d4d8]">
              <span className="mt-[0.55em] h-1 w-1 shrink-0 rounded-full bg-[#f97316]" />
              <span>{b}</span>
            </li>
          ))}
        </ul>
      </div>
      {children}
    </div>
  );
}

function FrameChrome({
  caption,
  right,
}: {
  caption: string;
  right?: React.ReactNode;
}) {
  return (
    <div className="flex items-center justify-between gap-3 border-b border-white/[0.07] bg-[#0b0a10] px-4 py-2.5">
      <div className="flex min-w-0 items-center gap-2">
        <span className="h-2.5 w-2.5 shrink-0 rounded-full bg-white/10" />
        <span className="h-2.5 w-2.5 shrink-0 rounded-full bg-white/10" />
        <span className="h-2.5 w-2.5 shrink-0 rounded-full bg-white/10" />
        <span className="ml-2 hidden truncate font-mono text-[11px] text-[#85858f] sm:inline">
          {caption}
        </span>
      </div>
      {right ? <div className="flex shrink-0 items-center gap-2">{right}</div> : null}
    </div>
  );
}

/**
 * Scroll-driven product tour: the text chapters scroll on the left (4 cols)
 * while one wide pinned frame on the right (8 cols) cross-fades cleanly
 * (opacity only — no blur/scale filter that softens crisp UI glyphs) to the
 * matching 2x HiDPI real screenshot. Clicking the frame opens a full-size
 * lightbox for 1:1 inspection.
 */
export function StickyShowcase({
  chapters,
  caption,
  zoomLabel = "Expand",
  closeLabel = "Close",
}: {
  chapters: ShowcaseChapter[];
  caption: string;
  zoomLabel?: string;
  closeLabel?: string;
}) {
  const [active, setActive] = useState(0);
  const [useAlt, setUseAlt] = useState(false);
  const [lightbox, setLightbox] = useState<{ src: string; alt: string; caption: string } | null>(
    null
  );

  const current = chapters[active] ?? chapters[0];
  const showAlt = Boolean(current.altImage && useAlt);
  const src = showAlt ? current.altImage!.image : current.image;
  const alt = showAlt ? current.altImage!.alt : current.alt;

  const openCurrentLightbox = () =>
    setLightbox({ src, alt, caption: `${caption} — ${current.kicker}` });

  const toggle = current.altImage ? (
    <div className="inline-flex rounded-full border border-white/10 bg-black/40 p-0.5 font-mono text-[10px]">
      {[false, true].map((isAlt) => (
        <button
          key={String(isAlt)}
          type="button"
          onClick={() => setUseAlt(isAlt)}
          aria-pressed={useAlt === isAlt}
          className={`rounded-full px-2.5 py-1 transition-colors duration-300 ${
            useAlt === isAlt ? "bg-[#f97316] text-[#0a0908]" : "text-[#a1a1aa] hover:text-white"
          }`}
        >
          {isAlt ? current.altImage!.label : current.altImage!.baseLabel}
        </button>
      ))}
    </div>
  ) : null;

  const zoomButton = (
    <button
      type="button"
      onClick={openCurrentLightbox}
      aria-label={zoomLabel}
      title={zoomLabel}
      className="inline-flex items-center gap-1.5 rounded-full border border-white/10 bg-white/[0.03] px-2.5 py-1 font-mono text-[10px] text-[#a1a1aa] transition-colors hover:border-white/25 hover:bg-white/[0.08] hover:text-white"
    >
      <ArrowsOutSimple size={12} aria-hidden="true" />
      <span className="hidden xl:inline">{zoomLabel}</span>
    </button>
  );

  return (
    <>
      <div className="grid grid-cols-1 gap-x-12 lg:grid-cols-12">
        <div className="lg:col-span-4">
          {chapters.map((ch, i) => (
            <Chapter key={ch.id} chapter={ch} index={i} active={i === active} onActive={setActive}>
              <div className="mt-8 overflow-hidden rounded-2xl border border-white/10 bg-[#0b0a10] lg:hidden">
                <FrameChrome
                  caption={caption}
                  right={
                    <button
                      type="button"
                      onClick={() =>
                        setLightbox({
                          src: ch.image,
                          alt: ch.alt,
                          caption: `${caption} — ${ch.kicker}`,
                        })
                      }
                      aria-label={zoomLabel}
                      className="inline-flex items-center gap-1 rounded-full border border-white/10 bg-white/[0.03] px-2 py-0.5 font-mono text-[10px] text-[#a1a1aa]"
                    >
                      <ArrowsOutSimple size={11} aria-hidden="true" />
                      <span>{zoomLabel}</span>
                    </button>
                  }
                />
                <button
                  type="button"
                  onClick={() =>
                    setLightbox({
                      src: ch.image,
                      alt: ch.alt,
                      caption: `${caption} — ${ch.kicker}`,
                    })
                  }
                  aria-label={`${ch.alt} — ${zoomLabel}`}
                  className="block w-full cursor-zoom-in p-0 text-left"
                >
                  <img
                    src={ch.image}
                    alt={ch.alt}
                    width={2480}
                    height={1550}
                    loading="lazy"
                    decoding="async"
                    className="block h-auto w-full"
                  />
                </button>
              </div>
            </Chapter>
          ))}
        </div>

        <div className="hidden lg:col-span-8 lg:block">
          <div className="sticky top-[calc(50vh-19rem)]">
            <div className="s3-frame overflow-hidden rounded-2xl border border-white/10 bg-[#0b0a10]">
              <FrameChrome
                caption={caption}
                right={
                  <>
                    {toggle}
                    {zoomButton}
                  </>
                }
              />
              <button
                type="button"
                onClick={openCurrentLightbox}
                aria-label={`${alt} — ${zoomLabel}`}
                className="group relative block aspect-[16/10] w-full cursor-zoom-in bg-[#0f0f10] p-0 text-left focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-inset focus-visible:ring-[#f97316]"
              >
                <AnimatePresence initial={false} mode="sync">
                  <motion.img
                    key={src}
                    src={src}
                    alt={alt}
                    width={2480}
                    height={1550}
                    decoding="async"
                    className="absolute inset-0 h-full w-full object-contain"
                    initial={{ opacity: 0 }}
                    animate={{ opacity: 1 }}
                    exit={{ opacity: 0 }}
                    transition={{ duration: 0.45, ease: EASE_OUT }}
                  />
                </AnimatePresence>
                <span
                  aria-hidden="true"
                  className="pointer-events-none absolute bottom-3.5 right-3.5 inline-flex items-center gap-1.5 rounded-full border border-white/15 bg-black/75 px-3 py-1 font-mono text-[10px] tracking-[0.06em] text-[#e4e4e7] opacity-0 backdrop-blur-sm transition-opacity duration-200 group-hover:opacity-100"
                >
                  <ArrowsOutSimple size={12} />
                  <span>{zoomLabel}</span>
                </span>
              </button>
            </div>

            {/* Chapter rail */}
            <div className="mt-5 flex items-center gap-3">
              {chapters.map((ch, i) => (
                <div key={ch.id} className="flex flex-1 flex-col gap-2">
                  <div className="h-px w-full overflow-hidden bg-white/10">
                    <motion.div
                      className="h-full origin-left bg-[#f97316]"
                      animate={{ scaleX: i <= active ? 1 : 0 }}
                      transition={{ duration: 0.6, ease: EASE_OUT }}
                    />
                  </div>
                  <span
                    className={`font-mono text-[10px] uppercase tracking-[0.16em] transition-colors duration-500 ${
                      i === active ? "text-[#e4e4e7]" : "text-[#7a7a86]"
                    }`}
                  >
                    {String(i + 1).padStart(2, "0")} · {ch.kicker}
                  </span>
                </div>
              ))}
            </div>
          </div>
        </div>
      </div>

      <ScreenshotLightbox
        open={Boolean(lightbox)}
        src={lightbox?.src ?? src}
        alt={lightbox?.alt ?? alt}
        caption={lightbox?.caption}
        closeLabel={closeLabel}
        onClose={() => setLightbox(null)}
      />
    </>
  );
}
