import type { Metadata } from "next";
import { Geist, Geist_Mono } from "next/font/google";
import "@/app/global.css";
import { Brand } from "@/components/logo";

const geistSans = Geist({
  subsets: ["latin"],
  variable: "--font-geist-sans",
  display: "swap",
});

const geistMono = Geist_Mono({
  subsets: ["latin"],
  variable: "--font-geist-mono",
  display: "swap",
});

export const metadata: Metadata = {
  title: "404 · supaS3",
  robots: { index: false, follow: false },
};

export default function GlobalNotFound() {
  return (
    <html
      lang="en"
      data-lang="en"
      className={`dark ${geistSans.variable} ${geistMono.variable}`}
      suppressHydrationWarning
    >
      <head>
        <script
          dangerouslySetInnerHTML={{
            __html: `try{var p=location.pathname;if(/^\\/zh(\\/|$)/.test(p)){document.documentElement.dataset.lang="zh";document.documentElement.lang="zh-CN";}}catch(e){}`,
          }}
        />
      </head>
      <body className="s3-404 flex min-h-dvh flex-col justify-center bg-[#0f0f10] px-6 py-16 font-sans text-[#f4f4f6]">
        <div className="mx-auto w-full max-w-xl space-y-6">
          <Brand />
          <p className="font-mono text-xs tracking-wider text-[#f97316]">
            404 · NoSuchKey
          </p>
          <section lang="en" className="space-y-4">
            <h1 className="text-4xl font-semibold tracking-tight">
              This object key does not exist.
            </h1>
            <p className="text-base leading-relaxed text-[#9ca3af]">
              The requested page could not be found in this bucket. Return to the
              overview or browse the documentation index.
            </p>
            <div className="flex flex-wrap gap-3 pt-2">
              <a
                href="/"
                className="inline-flex items-center rounded-lg bg-[#f97316] px-4 py-2.5 text-sm font-semibold text-[#0f0f10] transition hover:bg-[#fb923c]"
              >
                Back to Overview
              </a>
              <a
                href="/docs"
                className="inline-flex items-center rounded-lg border border-[#26262a] bg-[#171719] px-4 py-2.5 text-sm font-medium text-[#f4f4f6] transition hover:border-[#38383f]"
              >
                Documentation
              </a>
            </div>
          </section>
          <section lang="zh" className="space-y-4">
            <h1 className="text-4xl font-semibold tracking-tight">
              未找到该路径对应的页面。
            </h1>
            <p className="text-base leading-relaxed text-[#9ca3af]">
              当前访问的地址不存在或已迁移，可返回产品首页或打开文档目录查阅。
            </p>
            <div className="flex flex-wrap gap-3 pt-2">
              <a
                href="/zh"
                className="inline-flex items-center rounded-lg bg-[#f97316] px-4 py-2.5 text-sm font-semibold text-[#0f0f10] transition hover:bg-[#fb923c]"
              >
                返回首页
              </a>
              <a
                href="/zh/docs"
                className="inline-flex items-center rounded-lg border border-[#26262a] bg-[#171719] px-4 py-2.5 text-sm font-medium text-[#f4f4f6] transition hover:border-[#38383f]"
              >
                浏览文档
              </a>
            </div>
          </section>
        </div>
      </body>
    </html>
  );
}
