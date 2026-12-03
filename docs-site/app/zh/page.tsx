import type { Metadata } from "next";
import { HomePage } from "@/routes/home-page";
import { alternates } from "@/lib/site";
import { SITE_META } from "@/lib/site-meta";

export const metadata: Metadata = {
  title: SITE_META.zh.title,
  description: SITE_META.zh.description,
  alternates: alternates("zh"),
};

export default function Page() {
  return <HomePage lang="zh" />;
}
