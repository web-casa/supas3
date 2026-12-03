import { Plus } from "@phosphor-icons/react";
import { Reveal } from "@/components/home/motion-primitives";
import type { Lang } from "@/lib/i18n";

const FAQ_COPY = {
  en: {
    eyebrow: "FAQ",
    heading: "Direct answers to the engineering questions.",
    sub: "Verified behavior, memory bounds, credential storage, and exact provider test coverage.",
    items: [
      {
        q: "What is supaS3, and how does it differ from Electron or web-based S3 consoles?",
        a: "supaS3 is an open-source (AGPL-3.0) native desktop object storage workbench written in Rust and GPUI. Unlike browser consoles or Electron apps, it renders GPU-accelerated dual-pane views directly on macOS, Windows, and Linux with instant startup, native OS trash integration, and bounded memory usage.",
      },
      {
        q: "Which cloud object storage providers are live-bucket tested?",
        a: "End-to-end live-bucket verification covers Alibaba Cloud OSS, Tencent Cloud COS, Cloudflare R2, IDrive e2, and MinIO / generic S3-compatible servers. Amazon S3 and Huawei Cloud OBS (along with OSS, COS, and OBS RestoreObject XML dialects) are implemented per official SDK and protocol specifications and verified via HTTP protocol unit tests.",
      },
      {
        q: "How does cross-cloud copy stay within a 64 MiB memory budget?",
        a: "When copying objects between two different buckets or cloud providers, supaS3 streams chunks directly from the source GET stream into the target multipart upload through a bounded 64 MiB in-memory ring buffer—never writing temporary files to local disk and never buffering whole multi-gigabyte objects in RAM.",
      },
      {
        q: "Can bidirectional sync delete files, and how is symlink safety enforced?",
        a: "Sync is strictly non-destructive: neither Local → Cloud nor Cloud → Local sync deletes files that exist only on the destination. Local traversal binds OS FolderIdentity (dev/ino on Unix, volume serial + file index on Windows) and uses O_NOFOLLOW capability handles to block symlink-swap (TOCTOU) attacks, while remote keys are checked for path traversal and Windows reserved names.",
      },
      {
        q: "How are Access Key / Secret Key credentials stored?",
        a: "Credentials are stored in the operating system keychain—macOS Keychain, Windows Credential Manager, or Linux Secret Service—and scoped per connection profile. Plaintext secrets are never written to profiles.json, logs, or temporary files, and existing AWS CLI profiles or STS session tokens work out of the box.",
      },
      {
        q: "Is supaS3 free, open source, and notarized on macOS?",
        a: "Yes. supaS3 is free and open source under AGPL-3.0-or-later. Official macOS arm64 and x64 DMG releases are signed with an Apple Developer ID certificate, notarized by Apple, and stapled; Windows builds ship signed-layout MSI/portable archives and Linux ships deb, rpm, AppImage, and tar.gz alongside SHA256SUMS.txt.",
      },
    ],
  },
  zh: {
    eyebrow: "常见问题",
    heading: "关于架构与安全边界的直接回答。",
    sub: "覆盖实测云服务商边界、64 MiB 内存模型、防符号链接同步、凭据托管与签名公证。",
    items: [
      {
        q: "supaS3 是什么？和网页控制台或 Electron 客户端有什么区别？",
        a: "supaS3 是一款基于 Rust 与 GPUI 构建的开源（AGPL-3.0）原生多云对象存储桌面工作台。区别于繁杂的网页标签页与高内存占用的 Electron 应用，它提供原生 GPU 渲染的左右双栏界面、系统原生回收站集成、即开即用的冷启动速度以及严格受限的内存预算。",
      },
      {
        q: "哪些对象存储服务商经过了真实存储桶实测？",
        a: "目前已完成真实存储桶端到端实测的服务商包括：阿里云 OSS、腾讯云 COS、Cloudflare R2、IDrive e2 以及 MinIO / 通用 S3 兼容服务。Amazon S3 与华为云 OBS（以及 OSS / COS / OBS 的归档解冻 XML 方言）严格按照官方协议规范实现并通过脚本化 HTTP 协议单测验证，文档矩阵中对两者做了明确区分。",
      },
      {
        q: "跨云对象复制为什么只需要 64 MiB 内存上限？",
        a: "在不同存储桶或不同云厂商之间复制大对象时，supaS3 直接从源端 GET 响应流分片读取并推送到目标端分片上传接口，全程通过固定 64 MiB 内存缓冲池流式直传，既不占用本机临时磁盘空间，也不会把数 GB 大文件整个读入内存。",
      },
      {
        q: "双向同步会误删目标端文件吗？如何防范符号链接替换？",
        a: "绝不删除目标端独有文件：无论是「本地 → 云端」还是「云端 → 本地」，同步均为非破坏式增量操作，执行前先预览精确的新增与替换差异清单。本地目录遍历绑定系统级 FolderIdentity，全程通过 O_NOFOLLOW 能力句柄相对访问以阻断 TOCTOU 符号链接替换，同时在下载前拦截路径穿越与 Windows 保留设备名。",
      },
      {
        q: "AK / SK 密钥存在哪里？会明文落盘吗？",
        a: "所有访问密钥均由操作系统原生钥匙串托管（macOS Keychain、Windows 凭据管理器、Linux Secret Service）并按连接配置隔离，绝不向 profiles.json、日志或临时文件写入明文密钥；同时也直接兼容本地 AWS CLI 配置文件与临时 STS 凭据。",
      },
      {
        q: "supaS3 免费开源吗？macOS 安装包是否经过 Apple 公证？",
        a: "完全免费并遵循 AGPL-3.0-or-later 开源。官方发布的 macOS arm64 / x64 DMG 均使用 Apple Developer ID 签名并通过 Apple 官方公证与装订；同时提供 Windows x64/arm64 安装包与便携版、Linux deb/rpm/AppImage/tar.gz 及完整 SHA256SUMS.txt 校验清单。",
      },
    ],
  },
} as const;

export function HomeFaq({ lang }: { lang: Lang }) {
  const t = FAQ_COPY[lang];

  return (
    <section
      id="faq"
      aria-labelledby="faq-heading"
      className="relative mx-auto max-w-[1320px] scroll-mt-24 border-t border-white/[0.06] px-5 py-28 sm:px-8 lg:px-10"
    >
      <div className="grid grid-cols-1 gap-12 lg:grid-cols-12">
        <div className="lg:col-span-4">
          <Reveal className="lg:sticky lg:top-28">
            <p className="mb-4 font-mono text-[11px] uppercase tracking-[0.22em] text-[#f97316]">
              {t.eyebrow}
            </p>
            <h2 id="faq-heading" className="s3-display s3-h2 text-white">
              {t.heading}
            </h2>
            <p className="mt-5 text-[15px] font-light leading-relaxed text-[#a1a1aa]">
              {t.sub}
            </p>
          </Reveal>
        </div>

        <div className="divide-y divide-white/[0.07] border-y border-white/[0.07] lg:col-span-8">
          {t.items.map((item, idx) => (
            <details
              key={item.q}
              open={idx === 0}
              className="group py-6"
            >
              <summary className="flex cursor-pointer list-none items-start justify-between gap-6 text-left text-[16px] font-medium leading-snug text-white transition-colors hover:text-[#fb923c] [&::-webkit-details-marker]:hidden">
                <span className="flex items-baseline gap-4">
                  <span className="font-mono text-[11px] font-normal text-[#7a7a86]">
                    {String(idx + 1).padStart(2, "0")}
                  </span>
                  <span>{item.q}</span>
                </span>
                <span
                  aria-hidden="true"
                  className="mt-0.5 inline-flex h-6 w-6 shrink-0 items-center justify-center rounded-full border border-white/10 text-[#a1a1aa] transition-all duration-300 group-hover:border-[#f97316]/40 group-hover:text-[#fb923c] group-open:rotate-45 group-open:border-[#f97316]/50 group-open:text-[#f97316]"
                >
                  <Plus size={13} weight="bold" />
                </span>
              </summary>
              <p className="mt-4 pl-8 pr-8 text-[14px] font-light leading-[1.8] text-[#a1a1aa]">
                {item.a}
              </p>
            </details>
          ))}
        </div>
      </div>
    </section>
  );
}
