"use client";

import { ArrowsOutSimple, X } from "@phosphor-icons/react";
import { useEffect, useState, type ImgHTMLAttributes } from "react";
import { createPortal } from "react-dom";

interface StaticImageLike {
  src: string;
  width?: number;
  height?: number;
}

type DocImgProps = Omit<ImgHTMLAttributes<HTMLImageElement>, "src"> & {
  src?: string | Blob | StaticImageLike;
  blurDataURL?: string;
  blurWidth?: number;
  blurHeight?: number;
};

function resolveImageSrc(src: DocImgProps["src"]): {
  url: string;
  width?: number;
  height?: number;
} | null {
  if (typeof src === "string" && src.length > 0) {
    return { url: src };
  }
  if (
    src &&
    typeof src === "object" &&
    "src" in src &&
    typeof src.src === "string" &&
    src.src.length > 0
  ) {
    return { url: src.src, width: src.width, height: src.height };
  }
  return null;
}

export function ScreenshotLightbox({
  open,
  src,
  alt,
  caption,
  closeLabel = "Close",
  onClose,
}: {
  open: boolean;
  src: string;
  alt: string;
  caption?: string;
  closeLabel?: string;
  onClose: () => void;
}) {
  const [mounted, setMounted] = useState(false);

  useEffect(() => {
    setMounted(true);
  }, []);

  useEffect(() => {
    if (!open) return;
    const prevOverflow = document.body.style.overflow;
    document.body.style.overflow = "hidden";
    const onKeyDown = (e: KeyboardEvent) => {
      if (e.key === "Escape") onClose();
    };
    window.addEventListener("keydown", onKeyDown);
    return () => {
      document.body.style.overflow = prevOverflow;
      window.removeEventListener("keydown", onKeyDown);
    };
  }, [open, onClose]);

  if (!mounted || !open) return null;

  return createPortal(
    <div
      role="dialog"
      aria-modal="true"
      aria-label={alt}
      onClick={onClose}
      className="fixed inset-0 z-[100] flex items-center justify-center bg-black/88 p-4 backdrop-blur-md sm:p-8"
    >
      <div
        onClick={(e) => e.stopPropagation()}
        className="relative flex max-h-[94vh] max-w-[min(95vw,1600px)] flex-col overflow-hidden rounded-2xl border border-white/15 bg-[#0b0a10] shadow-2xl"
      >
        <div className="flex items-center justify-between gap-4 border-b border-white/[0.08] bg-[#0b0a10] px-4 py-2.5">
          <div className="flex min-w-0 items-center gap-2">
            <span className="h-2.5 w-2.5 shrink-0 rounded-full bg-white/15" />
            <span className="h-2.5 w-2.5 shrink-0 rounded-full bg-white/15" />
            <span className="h-2.5 w-2.5 shrink-0 rounded-full bg-white/15" />
            <span className="ml-2 truncate font-mono text-[11px] text-[#a1a1aa]">
              {caption || alt}
            </span>
          </div>
          <button
            type="button"
            onClick={onClose}
            aria-label={closeLabel}
            className="inline-flex h-7 w-7 shrink-0 items-center justify-center rounded-full border border-white/10 bg-white/[0.04] text-[#d4d4d8] transition-colors hover:border-white/25 hover:bg-white/10 hover:text-white"
          >
            <X size={14} weight="bold" aria-hidden="true" />
          </button>
        </div>

        <div className="overflow-auto bg-[#09080d]">
          <img
            src={src}
            alt={alt}
            className="block max-h-[calc(94vh-3rem)] w-auto max-w-full object-contain"
          />
        </div>
      </div>
    </div>,
    document.body
  );
}

export function ZoomableDocImage({
  src,
  alt = "",
  width,
  height,
  className,
  loading,
  blurDataURL: _blurDataURL,
  blurWidth: _blurWidth,
  blurHeight: _blurHeight,
  ...rest
}: DocImgProps) {
  const [open, setOpen] = useState(false);
  const resolved = resolveImageSrc(src);

  if (!resolved) return null;

  return (
    <>
      <span className="group relative my-6 block overflow-hidden rounded-xl border border-white/10 bg-[#0b0a10] shadow-[0_18px_50px_-24px_rgba(0,0,0,0.85)]">
        <button
          type="button"
          onClick={() => setOpen(true)}
          aria-label={alt ? `${alt} — open full size` : "Open full size screenshot"}
          className="relative block w-full cursor-zoom-in p-0 text-left focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-[#f97316]"
        >
          <img
            {...rest}
            src={resolved.url}
            alt={alt}
            width={width ?? resolved.width}
            height={height ?? resolved.height}
            loading={loading ?? "lazy"}
            decoding="async"
            className={`!my-0 block h-auto w-full ${className ?? ""}`}
          />
          <span
            aria-hidden="true"
            className="pointer-events-none absolute bottom-3 right-3 inline-flex items-center gap-1.5 rounded-full border border-white/15 bg-black/75 px-2.5 py-1 font-mono text-[10px] tracking-[0.06em] text-[#e4e4e7] opacity-0 backdrop-blur-sm transition-opacity duration-200 group-hover:opacity-100"
          >
            <ArrowsOutSimple size={12} />
            <span>2×</span>
          </span>
        </button>
      </span>
      <ScreenshotLightbox
        open={open}
        src={resolved.url}
        alt={alt}
        caption={alt}
        onClose={() => setOpen(false)}
      />
    </>
  );
}
