"use client";

import {
  ArrowUpRight,
  Cpu,
  Cube,
  LockSimple,
  ShieldCheck,
  Sparkle,
  TerminalWindow,
} from "@phosphor-icons/react";
import { motion, useInView } from "motion/react";
import Link from "next/link";
import { useRef, useState } from "react";
import { EASE_OUT, Reveal, Spotlight } from "@/components/home/motion-primitives";
import { APP_VERSION, localePath } from "@/lib/site";
import type { Lang } from "@/lib/i18n";

const BENTO_COPY = {
  en: {
    eyebrow: `Release v${APP_VERSION}`,
    heroTitle: `supaS3 v${APP_VERSION}`,
    heroSub: "Released 2026-12 · Apple Notarized · AGPL-3.0",
    engineFrom: "Electron / Web UI",
    engineTo: "Rust + GPUI",
    engineTitle: "Native GPU Engine",
    engineSub: "Dual-pane desktop frames without browser tab overhead",
    barsTitle: "Bounded Streaming & Batch",
    barsSub: "Multi-range downloads, constant-memory cross-cloud copy",
    bars: [
      { key: "stream_mem", from: "unbounded", to: "64 MiB", pct: 74 },
      { key: "multipart", from: "single", to: "≥ 32 MiB", pct: 62 },
      { key: "batch_ops", from: "1 obj", to: "1,000", pct: 88 },
    ],
    syncTitle: "Capability-Safe Sync",
    syncSub: "O_NOFOLLOW + FolderIdentity anti-symlink traversal",
    targetsTitle: "6 Native Targets",
    targetsSub: "macOS arm64/x64 · Windows · Linux installers",
    guardLabelOn: "no-overwrite",
    guardLabelOff: "ask-conflict",
    guardHintOn: "If-None-Match: *",
    guardHintOff: "Skip · Keep · Replace",
    guardTitle: "Zero Silent Overwrite",
    guardSub: "Conditional write guards & verified-copy safe moves",
  },
  zh: {
    eyebrow: `最新版本 v${APP_VERSION}`,
    heroTitle: `supaS3 v${APP_VERSION}`,
    heroSub: "2026-12 发布 · Apple 原生公证 · AGPL-3.0",
    engineFrom: "Electron / 网页控制台",
    engineTo: "Rust + GPUI",
    engineTitle: "原生 GPU 渲染引擎",
    engineSub: "告别繁杂网页标签页与重型运行时，冷启动即用",
    barsTitle: "有界流式传输与批量引擎",
    barsSub: "大对象多 Range 并发下载，跨云直传恒定内存",
    bars: [
      { key: "stream_mem", from: "无上限", to: "64 MiB", pct: 74 },
      { key: "multipart", from: "单流", to: "≥ 32 MiB", pct: 62 },
      { key: "batch_ops", from: "单对象", to: "1,000", pct: 88 },
    ],
    syncTitle: "安全同步防护",
    syncSub: "O_NOFOLLOW + FolderIdentity 防符号链接替换",
    targetsTitle: "6 平台原生构建",
    targetsSub: "macOS arm64/x64 · Windows · Linux 原生包",
    guardLabelOn: "no-overwrite",
    guardLabelOff: "ask-conflict",
    guardHintOn: "If-None-Match: *",
    guardHintOff: "跳过 · 保留两者 · 替换",
    guardTitle: "默认防静默覆盖",
    guardSub: "条件写请求头保护，移动操作先校验后删除",
  },
} as const;

const DOT_PATTERN = {
  backgroundImage:
    "radial-gradient(rgba(255,255,255,0.09) 1px, transparent 1px)",
  backgroundSize: "16px 16px",
} as const;

export function ReleaseBento({ lang }: { lang: Lang }) {
  const t = BENTO_COPY[lang];
  const [strictGuard, setStrictGuard] = useState(true);
  const barsRef = useRef<HTMLDivElement>(null);
  const barsInView = useInView(barsRef, { once: true, amount: 0.2 });
  const majorMinor = APP_VERSION.split(".").slice(0, 2).join(".");

  return (
    <section
      aria-label={t.eyebrow}
      className="relative mx-auto max-w-[1320px] px-5 pt-24 sm:px-8 sm:pt-28 lg:px-10"
    >
      {/* Top asymmetric 1-large + 2-stacked Bento */}
      <div className="grid grid-cols-1 gap-4 lg:grid-cols-12">
        {/* Hero release card (spans 7 cols & full height of right 2 cards) */}
        <Reveal className="lg:col-span-7">
          <Spotlight className="group relative flex min-h-[360px] h-full flex-col justify-between overflow-hidden rounded-3xl border border-white/[0.08] bg-[#0b0a10] p-7 sm:min-h-[430px] sm:p-9">
            {/* Warm radial highlight inspired by editorial release showcase */}
            <div
              aria-hidden="true"
              className="pointer-events-none absolute inset-0"
              style={{
                background:
                  "radial-gradient(72% 68% at 38% 34%, rgba(249,115,22,0.18), rgba(249,115,22,0.04) 55%, transparent 100%)",
              }}
            />
            <div
              aria-hidden="true"
              className="pointer-events-none absolute inset-0 opacity-35 [mask-image:radial-gradient(60%_60%_at_50%_42%,black,transparent)]"
              style={DOT_PATTERN}
            />

            <div className="relative z-[1] flex items-center justify-between">
              <span className="inline-flex items-center gap-2 rounded-full border border-white/[0.08] bg-white/[0.03] px-3 py-1 font-mono text-[10px] uppercase tracking-[0.18em] text-[#a1a1aa]">
                <span className="h-1.5 w-1.5 rounded-full bg-[#f97316]" />
                {t.eyebrow}
              </span>
              <span className="font-mono text-[11px] text-[#7a7a86]">
                Graphite Dark
              </span>
            </div>

            <div className="relative z-[1] my-8 flex flex-1 items-center justify-center sm:my-10">
              <span
                className="select-none bg-gradient-to-b from-[#fb923c] via-[#f97316] to-[#ea580c] bg-clip-text font-extrabold leading-[0.88] tracking-[-0.06em] text-transparent drop-shadow-[0_18px_60px_rgba(249,115,22,0.34)]"
                style={{ fontSize: "clamp(6.8rem, 13.5vw, 11.8rem)" }}
              >
                {majorMinor}
              </span>
            </div>

            <div className="relative z-[1] space-y-1.5">
              <div className="flex items-center gap-2 text-[16px] font-medium text-white">
                <Sparkle size={17} weight="fill" className="text-[#f97316]" aria-hidden="true" />
                <span>{t.heroTitle}</span>
              </div>
              <p className="text-[13px] font-light text-[#a1a1aa]">{t.heroSub}</p>
            </div>
          </Spotlight>
        </Reveal>

        {/* Right stacked pair */}
        <div className="flex flex-col gap-4 lg:col-span-5">
          {/* Top-right: Before -> After architecture shift */}
          <Reveal delay={0.07} className="flex-1">
            <Spotlight className="group relative flex h-full min-h-[205px] flex-col justify-between overflow-hidden rounded-3xl border border-white/[0.08] bg-[#0b0a10] p-7">
              <div
                aria-hidden="true"
                className="pointer-events-none absolute -right-12 -top-12 h-40 w-40 rounded-full opacity-50 blur-3xl transition-opacity duration-500 group-hover:opacity-80"
                style={{ background: "radial-gradient(circle, rgba(249,115,22,0.2), transparent 70%)" }}
              />

              <div className="relative z-[1] flex justify-end">
                <Link
                  href={localePath(lang, "/docs")}
                  aria-label={t.engineTitle}
                  className="inline-flex h-8 w-8 items-center justify-center rounded-full border border-white/10 bg-white/[0.03] text-[#a1a1aa] transition-all duration-300 hover:border-[#f97316]/50 hover:bg-[#f97316]/10 hover:text-[#fb923c]"
                >
                  <ArrowUpRight size={15} weight="bold" aria-hidden="true" />
                </Link>
              </div>

              <div className="relative z-[1] my-5 flex flex-wrap items-center justify-center gap-x-3 gap-y-2 text-center font-mono">
                <span className="relative text-[14px] text-[#7a7a86] sm:text-[15px]">
                  {t.engineFrom}
                  <span
                    aria-hidden="true"
                    className="absolute inset-x-0 top-1/2 h-[1.5px] -translate-y-1/2 bg-[#f97316]/85"
                  />
                </span>
                <span className="text-[#f97316]" aria-hidden="true">→</span>
                <span className="text-[15px] font-semibold text-white sm:text-[17px]">
                  {t.engineTo}
                </span>
              </div>

              <div className="relative z-[1] space-y-1">
                <div className="flex items-center gap-2 text-[15px] font-medium text-white">
                  <TerminalWindow size={16} className="text-[#f97316]" aria-hidden="true" />
                  <span>{t.engineTitle}</span>
                </div>
                <p className="text-[13px] font-light text-[#a1a1aa]">{t.engineSub}</p>
              </div>
            </Spotlight>
          </Reveal>

          {/* Bottom-right: 3-bar spec comparison */}
          <Reveal delay={0.14} className="flex-1">
            <Spotlight className="group relative flex h-full min-h-[210px] flex-col justify-between overflow-hidden rounded-3xl border border-white/[0.08] bg-[#0b0a10] p-7">
              <div ref={barsRef} className="relative z-[1] my-auto space-y-3 py-2 font-mono text-[12px]">
                {t.bars.map((row, idx) => (
                  <div key={row.key} className="grid grid-cols-[5.6rem_1fr_auto] items-center gap-3">
                    <span className="truncate text-[#85858f]">{row.key}</span>
                    <div className="h-1.5 w-full overflow-hidden rounded-full bg-white/[0.08]">
                      <motion.div
                        className="h-full origin-left rounded-full bg-gradient-to-r from-[#ea580c] via-[#f97316] to-[#fb923c]"
                        initial={{ scaleX: 0 }}
                        animate={{ scaleX: barsInView ? 1 : 0 }}
                        transition={{ duration: 0.85, delay: 0.12 + idx * 0.1, ease: EASE_OUT }}
                        style={{ width: `${row.pct}%` }}
                      />
                    </div>
                    <div className="flex items-center gap-1.5 whitespace-nowrap text-[11px]">
                      <span className="text-[#7a7a86]">{row.from}</span>
                      <span className="text-[#f97316]" aria-hidden="true">→</span>
                      <span className="font-semibold text-white">{row.to}</span>
                    </div>
                  </div>
                ))}
              </div>

              <div className="relative z-[1] mt-5 space-y-1">
                <div className="flex items-center gap-2 text-[15px] font-medium text-white">
                  <Cube size={16} className="text-[#f97316]" aria-hidden="true" />
                  <span>{t.barsTitle}</span>
                </div>
                <p className="text-[13px] font-light text-[#a1a1aa]">{t.barsSub}</p>
              </div>
            </Spotlight>
          </Reveal>
        </div>
      </div>

      {/* Bottom 3 equal-width Bento cards */}
      <div className="mt-4 grid grid-cols-1 gap-4 md:grid-cols-3">
        {/* Bottom-left: Centered circular shield badge */}
        <Reveal delay={0.05}>
          <Spotlight className="group relative flex min-h-[245px] h-full flex-col justify-between overflow-hidden rounded-3xl border border-white/[0.08] bg-[#0b0a10] p-7">
            <div
              aria-hidden="true"
              className="pointer-events-none absolute inset-0 opacity-35 [mask-image:radial-gradient(50%_50%_at_50%_38%,black,transparent)]"
              style={DOT_PATTERN}
            />
            <div className="relative z-[1] flex flex-1 items-center justify-center py-4">
              <div className="relative flex h-20 w-20 items-center justify-center rounded-full border border-[#f97316]/20 bg-[#f97316]/[0.05] transition-transform duration-500 group-hover:scale-105">
                <div className="flex h-12 w-12 items-center justify-center rounded-full bg-[#f97316] text-[#09080d] shadow-[0_0_32px_rgba(249,115,22,0.45)]">
                  <ShieldCheck size={24} weight="fill" aria-hidden="true" />
                </div>
              </div>
            </div>
            <div className="relative z-[1] space-y-1">
              <div className="flex items-center gap-2 text-[15px] font-medium text-white">
                <ShieldCheck size={16} className="text-[#f97316]" aria-hidden="true" />
                <span>{t.syncTitle}</span>
              </div>
              <p className="text-[13px] font-light text-[#a1a1aa]">{t.syncSub}</p>
            </div>
          </Spotlight>
        </Reveal>

        {/* Bottom-middle: Centered rounded-square chip icon */}
        <Reveal delay={0.11}>
          <Spotlight className="group relative flex min-h-[245px] h-full flex-col justify-between overflow-hidden rounded-3xl border border-white/[0.08] bg-[#0b0a10] p-7">
            <div
              aria-hidden="true"
              className="pointer-events-none absolute inset-0 opacity-35 [mask-image:radial-gradient(50%_50%_at_50%_38%,black,transparent)]"
              style={DOT_PATTERN}
            />
            <div className="relative z-[1] flex flex-1 items-center justify-center py-4">
              <div className="flex h-16 w-16 items-center justify-center rounded-2xl border border-[#f97316]/45 bg-[#f97316]/[0.07] text-[#fb923c] shadow-[0_0_36px_rgba(249,115,22,0.18)] transition-all duration-500 group-hover:scale-105 group-hover:border-[#f97316]/75">
                <Cpu size={28} weight="duotone" aria-hidden="true" />
              </div>
            </div>
            <div className="relative z-[1] space-y-1">
              <div className="flex items-center gap-2 text-[15px] font-medium text-white">
                <Cpu size={16} className="text-[#f97316]" aria-hidden="true" />
                <span>{t.targetsTitle}</span>
              </div>
              <p className="text-[13px] font-light text-[#a1a1aa]">{t.targetsSub}</p>
            </div>
          </Spotlight>
        </Reveal>

        {/* Bottom-right: Interactive no-overwrite toggle motif */}
        <Reveal delay={0.17}>
          <Spotlight className="group relative flex min-h-[245px] h-full flex-col justify-between overflow-hidden rounded-3xl border border-white/[0.08] bg-[#0b0a10] p-7">
            <div
              aria-hidden="true"
              className="pointer-events-none absolute inset-0 opacity-35 [mask-image:radial-gradient(50%_50%_at_50%_38%,black,transparent)]"
              style={DOT_PATTERN}
            />
            <div className="relative z-[1] flex flex-1 flex-col items-center justify-center gap-3 py-4">
              <button
                type="button"
                role="switch"
                aria-checked={strictGuard}
                onClick={() => setStrictGuard((v) => !v)}
                className="inline-flex items-center gap-3.5 rounded-full border border-white/[0.08] bg-white/[0.02] py-2 pl-4 pr-2.5 transition-colors hover:border-white/20 focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-[#f97316]"
              >
                <span className="font-mono text-[12px] text-[#a1a1aa]">
                  {strictGuard ? t.guardLabelOn : t.guardLabelOff}
                </span>
                <span
                  className={`relative inline-flex h-7 w-12 items-center rounded-full p-1 transition-colors duration-300 ${
                    strictGuard ? "bg-[#f97316]" : "bg-white/15"
                  }`}
                >
                  <motion.span
                    layout
                    transition={{ type: "spring", stiffness: 500, damping: 32 }}
                    className={`h-5 w-5 rounded-full bg-white shadow-sm ${
                      strictGuard ? "ml-auto" : "mr-auto"
                    }`}
                  />
                </span>
              </button>
              <span className="font-mono text-[11px] text-[#7a7a86]">
                {strictGuard ? t.guardHintOn : t.guardHintOff}
              </span>
            </div>
            <div className="relative z-[1] space-y-1">
              <div className="flex items-center gap-2 text-[15px] font-medium text-white">
                <LockSimple size={16} className="text-[#f97316]" aria-hidden="true" />
                <span>{t.guardTitle}</span>
              </div>
              <p className="text-[13px] font-light text-[#a1a1aa]">{t.guardSub}</p>
            </div>
          </Spotlight>
        </Reveal>
      </div>
    </section>
  );
}
