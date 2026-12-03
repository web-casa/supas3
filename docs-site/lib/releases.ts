import { APP_VERSION, RELEASE_DOWNLOAD_BASE, RELEASES_URL } from "@/lib/site";

export type PlatformId =
  | "macos-arm64"
  | "macos-x64"
  | "windows-x64"
  | "windows-arm64"
  | "linux-x64"
  | "linux-arm64";

export interface PlatformArtifact {
  id: PlatformId;
  os: "macOS" | "Windows" | "Linux";
  archLabel: { en: string; zh: string };
  primaryLabel: { en: string; zh: string };
  primaryFile: string;
  alternates: { label: string; file: string }[];
  notes: { en: string; zh: string };
}

export const PLATFORM_ARTIFACTS: PlatformArtifact[] = [
  {
    id: "macos-arm64",
    os: "macOS",
    archLabel: { en: "Apple Silicon (M1–M4)", zh: "Apple Silicon (M1–M4)" },
    primaryLabel: { en: "macOS · Apple Silicon", zh: "macOS · Apple Silicon" },
    primaryFile: `supas3-${APP_VERSION}-macos-arm64.dmg`,
    alternates: [],
    notes: {
      en: "Developer ID signed & Apple notarized DMG (macOS 13+)",
      zh: "Apple Developer ID 签名与官方公证 DMG（macOS 13+）",
    },
  },
  {
    id: "macos-x64",
    os: "macOS",
    archLabel: { en: "Intel (x86_64)", zh: "Intel 处理器 (x86_64)" },
    primaryLabel: { en: "macOS · Intel x64", zh: "macOS · Intel x64" },
    primaryFile: `supas3-${APP_VERSION}-macos-x64.dmg`,
    alternates: [],
    notes: {
      en: "Developer ID signed & Apple notarized DMG (macOS 13+)",
      zh: "Apple Developer ID 签名与官方公证 DMG（macOS 13+）",
    },
  },
  {
    id: "windows-x64",
    os: "Windows",
    archLabel: { en: "x64 (64-bit)", zh: "x64（64 位）" },
    primaryLabel: { en: "Windows · x64", zh: "Windows · x64" },
    primaryFile: `supas3-${APP_VERSION}-windows-x64-setup.exe`,
    alternates: [
      { label: "Portable .zip", file: `supas3-${APP_VERSION}-windows-x64.zip` },
    ],
    notes: {
      en: "Hybrid CRT linked — zero VCRUNTIME140.dll prerequisite (Win 10/11)",
      zh: "Hybrid CRT 静态运行时链接，纯净 Win 10/11 开箱即用",
    },
  },
  {
    id: "windows-arm64",
    os: "Windows",
    archLabel: { en: "ARM64", zh: "ARM64" },
    primaryLabel: { en: "Windows · ARM64", zh: "Windows · ARM64" },
    primaryFile: `supas3-${APP_VERSION}-windows-arm64-setup.exe`,
    alternates: [
      {
        label: "Portable .zip",
        file: `supas3-${APP_VERSION}-windows-arm64.zip`,
      },
    ],
    notes: {
      en: "Native ARM64 installer & portable archive (Windows 11 ARM)",
      zh: "原生 Windows 11 ARM64 安装程序与免安装压缩包",
    },
  },
  {
    id: "linux-x64",
    os: "Linux",
    archLabel: { en: "x86_64 (amd64)", zh: "x86_64 (amd64)" },
    primaryLabel: { en: "Linux · x86_64", zh: "Linux · x86_64" },
    primaryFile: `supas3-${APP_VERSION}-linux-x64.AppImage`,
    alternates: [
      { label: ".deb", file: `supas3_${APP_VERSION}_amd64.deb` },
      { label: ".rpm", file: `supas3-${APP_VERSION}-1.x86_64.rpm` },
      { label: ".tar.gz", file: `supas3-${APP_VERSION}-linux-x64.tar.gz` },
    ],
    notes: {
      en: "Ubuntu 22.04+ baseline (glibc 2.35+), Wayland & X11 Vulkan",
      zh: "兼容 Ubuntu 22.04+ 基线（glibc 2.35+），支持 Wayland / X11",
    },
  },
  {
    id: "linux-arm64",
    os: "Linux",
    archLabel: { en: "aarch64 (arm64)", zh: "aarch64 (arm64)" },
    primaryLabel: { en: "Linux · ARM64", zh: "Linux · ARM64" },
    primaryFile: `supas3-${APP_VERSION}-linux-arm64.AppImage`,
    alternates: [
      { label: ".deb", file: `supas3_${APP_VERSION}_arm64.deb` },
      { label: ".rpm", file: `supas3-${APP_VERSION}-1.aarch64.rpm` },
      { label: ".tar.gz", file: `supas3-${APP_VERSION}-linux-arm64.tar.gz` },
    ],
    notes: {
      en: "Ubuntu 22.04+ baseline (glibc 2.35+), native aarch64",
      zh: "兼容 Ubuntu 22.04+ 基线（glibc 2.35+），原生 aarch64",
    },
  },
];

export function assetUrl(filename: string): string {
  return `${RELEASE_DOWNLOAD_BASE}/${filename}`;
}

export const CHECKSUMS_URL = `${RELEASE_DOWNLOAD_BASE}/SHA256SUMS.txt`;
export { RELEASES_URL };
