import type { Lang } from "@/lib/i18n";

export const SITE_META: Record<
  Lang,
  {
    locale: string;
    htmlLang: string;
    title: string;
    description: string;
    tagline: string;
  }
> = {
  en: {
    locale: "en_US",
    htmlLang: "en",
    title: "supaS3 — Native Multi-Cloud Object Storage Workbench",
    description:
      "Fast native desktop workbench built with Rust and GPUI for browsing, transferring, syncing, and governing Amazon S3, Alibaba Cloud OSS, Tencent Cloud COS, Cloudflare R2, and S3-compatible object storage.",
    tagline: "Native Rust + GPUI multi-cloud object storage workbench.",
  },
  zh: {
    locale: "zh_CN",
    htmlLang: "zh-CN",
    title: "supaS3 — 原生多云对象存储桌面工作台",
    description:
      "基于 Rust 与 GPUI 构建的高性能原生桌面对象存储工作台，支持 Amazon S3、阿里云 OSS、腾讯云 COS、Cloudflare R2 与通用 S3 兼容存储的双栏浏览、跨云流式直传、双向安全同步与桶合规治理。",
    tagline: "基于 Rust + GPUI 构建的原生多云对象存储工作台。",
  },
};
