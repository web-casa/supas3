"use client";

import Link from "next/link";
import { useEffect, useRef, useState } from "react";
import {
  ArrowUpRight,
  CaretDown,
  CheckCircle,
  DownloadSimple,
} from "@phosphor-icons/react";
import type { Lang } from "@/lib/i18n";
import {
  CHECKSUMS_URL,
  PLATFORM_ARTIFACTS,
  RELEASES_URL,
  type PlatformId,
  assetUrl,
} from "@/lib/releases";
import { APP_VERSION, localePath } from "@/lib/site";

export function useDetectedPlatform(): [
  PlatformId,
  (id: PlatformId) => void
] {
  const [selectedId, setSelectedId] = useState<PlatformId>("macos-arm64");
  useEffect(() => {
    if (typeof navigator === "undefined") return;
    const ua = navigator.userAgent.toLowerCase();
    const uaData = (
      navigator as Navigator & {
        userAgentData?: { architecture?: string };
      }
    ).userAgentData;
    const arch = (uaData?.architecture ?? "").toLowerCase();
    const isArm =
      arch.includes("arm") ||
      ua.includes("arm64") ||
      ua.includes("aarch64");
    if (ua.includes("win")) {
      setSelectedId(isArm ? "windows-arm64" : "windows-x64");
    } else if (ua.includes("linux")) {
      setSelectedId(isArm ? "linux-arm64" : "linux-x64");
    } else if (ua.includes("mac")) {
      setSelectedId(arch === "x86" ? "macos-x64" : "macos-arm64");
    }
  }, []);
  return [selectedId, setSelectedId];
}

export function VariantDownloadActions({
  lang,
  styleVariant,
}: {
  lang: Lang;
  styleVariant: "eventide" | "autoxa" | "leeway" | "cassis";
}) {
  const [selectedId, setSelectedId] = useDetectedPlatform();
  const [open, setOpen] = useState(false);
  const ref = useRef<HTMLDivElement>(null);

  useEffect(() => {
    const onOutside = (e: MouseEvent) => {
      if (ref.current && !ref.current.contains(e.target as Node)) {
        setOpen(false);
      }
    };
    document.addEventListener("mousedown", onOutside);
    return () => document.removeEventListener("mousedown", onOutside);
  }, []);

  const current =
    PLATFORM_ARTIFACTS.find((p) => p.id === selectedId) ??
    PLATFORM_ARTIFACTS[0];

  const dlText = lang === "zh" ? "下载" : "Download";
  const docsText = lang === "zh" ? "阅读文档" : "Read Docs";

  const primaryClass =
    styleVariant === "eventide"
      ? "bg-[#fafaf9] text-[#110f0d] hover:bg-white rounded-lg"
      : "s3-btn-primary rounded-full";

  const chevronClass =
    styleVariant === "eventide"
      ? "bg-[#fafaf9] text-[#110f0d] border-l border-black/15 hover:bg-white rounded-r-lg"
      : "s3-btn-primary border-l border-black/25 rounded-r-full";

  const primaryLeftRadius =
    styleVariant === "eventide" ? "rounded-l-lg" : "rounded-l-full";

  const secondaryClass =
    styleVariant === "cassis"
      ? "rounded-full bg-[#f4f4f6] text-[#09090b] hover:bg-white px-5"
      : styleVariant === "eventide"
      ? "rounded-lg border border-[#322e2a] bg-[#181512] text-[#f5f5f4] hover:border-[#f97316]/60 px-4"
      : "rounded-full border border-white/12 bg-white/[0.03] text-[#f4f4f6] backdrop-blur-sm hover:border-white/30 hover:bg-white/[0.06] px-5";

  return (
    <div
      className={`flex flex-wrap items-center gap-3 ${
        styleVariant === "cassis" ? "justify-center" : ""
      }`}
    >
      <div ref={ref} className="relative inline-flex">
        <a
          href={assetUrl(current.primaryFile)}
          className={`inline-flex h-11 items-center gap-2 whitespace-nowrap px-5 text-sm font-semibold transition active:scale-[0.98] ${primaryClass} ${primaryLeftRadius} !rounded-r-none`}
        >
          <DownloadSimple size={16} weight="bold" />
          <span>
            {dlText} · {current.primaryLabel[lang]}
          </span>
        </a>
        <button
          type="button"
          onClick={() => setOpen((v) => !v)}
          aria-label="Select platform"
          className={`inline-flex h-11 w-10 items-center justify-center transition active:scale-[0.98] ${chevronClass}`}
        >
          <CaretDown size={15} weight="bold" />
        </button>

        {open ? (
          <div className="absolute left-0 top-[calc(100%+0.5rem)] z-50 w-[min(23rem,calc(100vw-2.5rem))] rounded-2xl border border-white/12 backdrop-blur-xl bg-[#100e15] p-1.5 text-left shadow-2xl">
            <div className="px-2.5 py-1 font-mono text-[11px] text-[#a1a1aa]">
              {lang === "zh" ? "选择目标系统与架构" : "All 6 native targets"}
            </div>
            {PLATFORM_ARTIFACTS.map((item) => (
              <div
                key={item.id}
                className={`flex items-center justify-between rounded-lg px-2.5 py-2 text-xs transition ${
                  item.id === current.id
                    ? "bg-[#f97316]/15 text-white"
                    : "text-[#e4e4e7] hover:bg-white/5"
                }`}
              >
                <button
                  type="button"
                  onClick={() => {
                    setSelectedId(item.id);
                    setOpen(false);
                  }}
                  className="flex flex-1 flex-col items-start text-left"
                >
                  <span className="font-medium">{item.primaryLabel[lang]}</span>
                  <span className="whitespace-nowrap font-mono text-[11px] text-[#a1a1aa]">
                    {item.primaryFile}
                  </span>
                </button>
                <a
                  href={assetUrl(item.primaryFile)}
                  onClick={() => setOpen(false)}
                  className="ml-2 rounded border border-white/15 px-2 py-0.5 font-mono text-[11px] text-[#f97316] hover:border-[#f97316]"
                >
                  ↓
                </a>
              </div>
            ))}
          </div>
        ) : null}
      </div>

      <Link
        href={localePath(lang, "/docs")}
        className={`inline-flex h-11 items-center gap-1.5 whitespace-nowrap text-sm font-medium transition active:scale-[0.98] ${secondaryClass}`}
      >
        <span>{docsText}</span>
        <ArrowUpRight size={15} weight="bold" />
      </Link>
    </div>
  );
}

export function SharedReleaseMatrix({
  lang,
  sharpGrid = false,
}: {
  lang: Lang;
  sharpGrid?: boolean;
}) {
  const isZh = lang === "zh";
  return (
    <div className="space-y-4">
      <div
        className={`overflow-x-auto border border-white/10 bg-[#0a0910] ${
          sharpGrid ? "rounded-none" : "rounded-2xl"
        }`}
      >
        <table className="w-full min-w-[720px] border-collapse text-left text-sm text-[#f4f4f5]">
          <thead>
            <tr className="border-b border-white/10 bg-white/[0.03] font-mono text-[11px] uppercase tracking-wider text-[#a1a1aa]">
              <th className="px-4 py-3">{isZh ? "系统" : "OS"}</th>
              <th className="px-4 py-3">{isZh ? "架构" : "Arch"}</th>
              <th className="px-4 py-3">
                {isZh ? `主安装包 (v${APP_VERSION})` : `Primary Package (v${APP_VERSION})`}
              </th>
              <th className="px-4 py-3">
                {isZh ? "可选格式" : "Alternate Formats"}
              </th>
              <th className="px-4 py-3">
                {isZh ? "签名与兼容基线" : "Signing & Baseline"}
              </th>
            </tr>
          </thead>
          <tbody className="divide-y divide-white/8">
            {PLATFORM_ARTIFACTS.map((item) => (
              <tr
                key={item.id}
                className="transition hover:bg-[#f97316]/[0.06]"
              >
                <td className="px-4 py-3.5 font-medium">{item.os}</td>
                <td className="px-4 py-3.5 font-mono text-xs text-[#a1a1aa]">
                  {item.archLabel[lang]}
                </td>
                <td className="px-4 py-3.5">
                  <a
                    href={assetUrl(item.primaryFile)}
                    className="inline-flex items-center gap-1.5 font-mono text-xs font-medium text-[#f97316] hover:underline"
                  >
                    <DownloadSimple size={14} weight="bold" />
                    <span>{item.primaryFile}</span>
                  </a>
                </td>
                <td className="px-4 py-3.5">
                  {item.alternates.length ? (
                    <div className="flex flex-wrap gap-1.5">
                      {item.alternates.map((alt) => (
                        <a
                          key={alt.file}
                          href={assetUrl(alt.file)}
                          className="rounded border border-white/15 bg-white/[0.04] px-2 py-0.5 font-mono text-[11px] text-[#e4e4e7] hover:border-[#f97316]"
                        >
                          {alt.label}
                        </a>
                      ))}
                    </div>
                  ) : (
                    <span className="font-mono text-xs text-[#85858f]">—</span>
                  )}
                </td>
                <td className="px-4 py-3.5 text-xs text-[#a1a1aa]">
                  <span className="inline-flex items-center gap-1.5">
                    <CheckCircle
                      size={14}
                      weight="fill"
                      className="shrink-0 text-[#f97316]"
                    />
                    <span>{item.notes[lang]}</span>
                  </span>
                </td>
              </tr>
            ))}
          </tbody>
        </table>
      </div>

      <div
        className={`flex flex-col justify-between gap-3 border border-white/10 bg-[#0a0910] px-4 py-3.5 sm:flex-row sm:items-center ${
          sharpGrid ? "rounded-none" : "rounded-xl"
        }`}
      >
        <code className="font-mono text-xs text-[#d4d4d8]">
          curl -sLO {CHECKSUMS_URL} &amp;&amp; sha256sum --ignore-missing -c SHA256SUMS.txt
        </code>
        <a
          href={RELEASES_URL}
          target="_blank"
          rel="noopener noreferrer"
          className="shrink-0 font-mono text-xs font-medium text-[#f97316] hover:underline"
        >
          {isZh ? "GitHub Releases 全部产物 →" : "All GitHub Release Assets →"}
        </a>
      </div>
    </div>
  );
}
