import type { Lang } from "@/lib/i18n";

export interface HomeContent {
  nav: { architecture: string; tour: string; compatibility: string; docs: string; download: string; menu: string; close: string };
  hero: {
    kicker: string;
    lines: string[];
    sub: string;
    quick: string;
    scroll: string;
    flow: { cloud: string; cloudSub: string; ring: string; ringSub: string; local: string; localSub: string };
  };
  marqueeLive: string;
  marqueeSpec: string;
  manifesto: { label: string; tokens: string[] };
  pillars: {
    heading: string;
    sub: string;
    items: { kind: "stream" | "sync" | "lock"; tag: string; title: string; body: string; spec: { k: string; v: string }[] }[];
  };
  metrics: {
    label: string;
    items: { value: number; prefix?: string; suffix?: string; label: string; note: string }[];
  };
  tour: { heading: string; sub: string; caption: string };
  ledger: { heading: string; sub: string; colService: string; colState: string; colNotes: string; link: string };
  closing: { heading: string[]; sub: string };
  footer: { product: string; resources: string; project: string; tagline: string };
}

export const HOME_CONTENT: Record<Lang, HomeContent> = {
  en: {
    nav: {
      architecture: "Architecture",
      tour: "Product tour",
      compatibility: "Compatibility",
      docs: "Docs",
      download: "Download",
      menu: "Menu",
      close: "Close",
    },
    hero: {
      kicker: "v0.11.0 · Native Rust + GPUI · AGPL-3.0",
      lines: ["One workbench", "for local disk", "and every cloud."],
      sub: "A dual-pane desktop app for S3, OSS, COS and R2. Streams between clouds in 64 MiB of memory, syncs without ever deleting what's yours.",
      quick: "Also on",
      scroll: "Scroll",
      flow: {
        cloud: "CLOUD",
        cloudSub: "OSS · COS · R2 · S3",
        ring: "64 MiB RING",
        ringSub: "zero-disk streaming",
        local: "LOCAL DISK",
        localSub: "O_NOFOLLOW handles",
      },
    },
    marqueeLive: "Live-tested",
    marqueeSpec: "Spec-implemented",
    manifesto: {
      label: "Why supaS3",
      tokens: [
        "Two ", "panes. ", "*Every* ", "*cloud.* ", "Zero ", "silent ", "overwrites. ",
        "supaS3 ", "moves ", "your ", "objects ", "at ", "native ", "speed, ", "and ", "verifies ",
        "every ", "copy ", "before ", "it ", "lets ", "go ", "of ", "the ", "original.",
      ],
    },
    pillars: {
      heading: "Built for storage you can't afford to lose.",
      sub: "Three guarantees hold through every transfer, sync and bucket edit.",
      items: [
        {
          kind: "stream",
          tag: "Stream",
          title: "Cross-cloud copies that never touch your disk.",
          body: "Objects flow between providers through a bounded 64 MiB ring. Large downloads split into four parallel ranges and resume exactly where they stopped.",
          spec: [
            { k: "RAM cap", v: "64 MiB" },
            { k: "Ranges", v: "4×" },
            { k: "Auto-retry", v: "3×" },
          ],
        },
        {
          kind: "sync",
          tag: "Sync",
          title: "Two-way sync pinned to the real folder.",
          body: "Every sync compares first and runs once. Local folders are opened through non-symlink handles bound to their OS identity, and files that exist only on the destination are never deleted.",
          spec: [
            { k: "Handles", v: "O_NOFOLLOW" },
            { k: "Rescan", v: "O(1)" },
            { k: "Deletes", v: "0" },
          ],
        },
        {
          kind: "lock",
          tag: "Govern",
          title: "Secrets in the keychain. Buckets under lock.",
          body: "Keys never leave the OS credential store. Encryption, Public Access Block, Object Lock retention and Legal Hold are edited losslessly, with unknown XML kept read-only.",
          spec: [
            { k: "Plain keys", v: "0" },
            { k: "Retention", v: "WORM" },
            { k: "Logs", v: "0600" },
          ],
        },
      ],
    },
    metrics: {
      label: "Engine limits, as shipped in v0.11.0",
      items: [
        { value: 64, suffix: " MiB", label: "Cross-cloud ring", note: "No local staging" },
        { value: 32, prefix: "≥ ", suffix: " MiB", label: "Multi-range threshold", note: "4 × HTTP 206" },
        { value: 1000, label: "Objects per batch", note: "Links, tags, classes" },
        { value: 6, label: "Native targets", note: "macOS · Windows · Linux" },
      ],
    },
    tour: {
      heading: "The real app, not a mockup.",
      sub: "Every frame below is captured from supaS3 v0.11.0 running against live object storage.",
      caption: "supaS3 — v0.11.0",
    },
    ledger: {
      heading: "Honest about every provider.",
      sub: "Each service is either tested against a real bucket, or labelled as implemented from its specification.",
      colService: "Service",
      colState: "Status",
      colNotes: "How supaS3 handles it",
      link: "Full compatibility matrix",
    },
    closing: {
      heading: ["Two panes.", "Every cloud."],
      sub: "Free and open source. Signed and notarized on macOS, self-contained on Windows, glibc 2.35+ on Linux.",
    },
    footer: {
      product: "Product",
      resources: "Resources",
      project: "Project",
      tagline: "Native multi-cloud object storage workbench, built with Rust and GPUI.",
    },
  },
  zh: {
    nav: {
      architecture: "核心架构",
      tour: "产品实机",
      compatibility: "兼容矩阵",
      docs: "文档",
      download: "下载",
      menu: "菜单",
      close: "关闭",
    },
    hero: {
      kicker: "v0.11.0 · 原生 Rust + GPUI · AGPL-3.0",
      lines: ["一个原生工作台，", "统管本机与每一朵云。"],
      sub: "面向 S3、OSS、COS 与 R2 的双栏桌面应用。跨云复制只占 64 MiB 内存，双向同步绝不删除你的文件。",
      quick: "其他平台",
      scroll: "向下滚动",
      flow: {
        cloud: "云端存储",
        cloudSub: "OSS · COS · R2 · S3",
        ring: "64 MiB 内存环",
        ringSub: "零落盘流式直传",
        local: "本机磁盘",
        localSub: "O_NOFOLLOW 句柄",
      },
    },
    marqueeLive: "真实存储桶实测",
    marqueeSpec: "按规范实现",
    manifesto: {
      label: "为什么是 supaS3",
      tokens: [
        "两个", "面板，", "*连接*", "*每一朵云*", "，", "绝不", "静默", "覆盖。",
        "supaS3 ", "以", "原生", "速度", "搬运", "你的", "对象，", "并在", "放开", "原件", "之前，",
        "校验", "每一份", "副本。",
      ],
    },
    pillars: {
      heading: "为不能丢失的数据而设计。",
      sub: "无论传输、同步还是修改存储桶配置，这三项保证始终成立。",
      items: [
        {
          kind: "stream",
          tag: "流式直传",
          title: "跨云复制，全程不落本地磁盘。",
          body: "对象在两个服务商之间经由 64 MiB 有界内存环直接流转。大文件拆成 4 路并发 Range 下载，中断后从断点精确续传。",
          spec: [
            { k: "内存上限", v: "64 MiB" },
            { k: "并发分块", v: "4×" },
            { k: "自动重试", v: "3×" },
          ],
        },
        {
          kind: "sync",
          tag: "安全同步",
          title: "双向同步，锁定真实目录。",
          body: "每次同步先比对、只执行一次。本地目录通过绑定系统身份的无跟随句柄打开，仅存在于目标端的文件绝不删除。",
          spec: [
            { k: "目录句柄", v: "O_NOFOLLOW" },
            { k: "增量重扫", v: "O(1)" },
            { k: "误删文件", v: "0" },
          ],
        },
        {
          kind: "lock",
          tag: "合规治理",
          title: "密钥留在钥匙串，存储桶上锁。",
          body: "密钥从不离开系统凭据库。默认加密、阻止公共访问、Object Lock 保留期与法律保留均无损编辑，未知 XML 字段自动只读保留。",
          spec: [
            { k: "明文密钥", v: "0" },
            { k: "合规保留", v: "WORM" },
            { k: "日志权限", v: "0600" },
          ],
        },
      ],
    },
    metrics: {
      label: "v0.11.0 引擎规格",
      items: [
        { value: 64, suffix: " MiB", label: "跨云内存环", note: "零本地暂存" },
        { value: 32, prefix: "≥ ", suffix: " MiB", label: "并发分块阈值", note: "4 路 HTTP 206" },
        { value: 1000, label: "单次批处理对象", note: "链接 · 标签 · 存储类别" },
        { value: 6, label: "原生桌面平台", note: "macOS · Windows · Linux" },
      ],
    },
    tour: {
      heading: "真实应用，不是效果图。",
      sub: "下方每一帧都截自连接真实对象存储运行的 supaS3 v0.11.0。",
      caption: "supaS3 — v0.11.0",
    },
    ledger: {
      heading: "对每一家服务商都诚实。",
      sub: "每个服务要么经过真实存储桶实测，要么明确标注为按官方规范实现。",
      colService: "服务",
      colState: "验证状态",
      colNotes: "supaS3 的处理方式",
      link: "完整兼容性矩阵",
    },
    closing: {
      heading: ["两个面板，", "连接每一朵云。"],
      sub: "免费开源。macOS 版经 Apple 签名公证，Windows 版零运行库依赖，Linux 版兼容 glibc 2.35+。",
    },
    footer: {
      product: "产品",
      resources: "资源",
      project: "项目",
      tagline: "基于 Rust 与 GPUI 构建的原生多云对象存储桌面工作台。",
    },
  },
};
