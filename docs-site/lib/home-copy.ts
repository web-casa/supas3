import type { Lang } from "@/lib/i18n";

export interface HomeCopy {
  nav: {
    docs: string;
    downloads: string;
    compatibility: string;
    switchLangLabel: string;
    switchThemeAria: string;
  };
  hero: {
    badge: string;
    headline: string;
    subtext: string;
    docsCta: string;
    downloadPrefix: string;
    allPlatforms: string;
    previewDark: string;
    previewLight: string;
    frameCaption: string;
  };
  providers: {
    heading: string;
    matrixLink: string;
    liveBadge: string;
    specBadge: string;
    items: {
      name: string;
      detail: string;
      verified: "live" | "spec";
    }[];
  };
  bento: {
    eyebrow: string;
    heading: string;
    lead: string;
    cells: {
      c1Title: string;
      c1Body: string;
      c2Title: string;
      c2Body: string;
      c3Title: string;
      c3Body: string;
      c4Title: string;
      c4Body: string;
      c5Title: string;
      c5Body: string;
    };
  };
  showcase: {
    heading: string;
    lead: string;
    tabs: {
      id: string;
      label: string;
      title: string;
      description: string;
      bullets: string[];
      image: string;
      alt: string;
    }[];
  };
  specs: {
    heading: string;
    lead: string;
    rows: {
      term: string;
      value: string;
      detail: string;
    }[];
  };
  releases: {
    eyebrow: string;
    heading: string;
    lead: string;
    colPlatform: string;
    colArch: string;
    colPrimary: string;
    colAlt: string;
    colNotes: string;
    checksumLabel: string;
    allReleasesLink: string;
  };
  footer: {
    summary: string;
    licenseNote: string;
    docs: string;
    compatibility: string;
    troubleshooting: string;
    changelog: string;
  };
}

export const HOME_COPY: Record<Lang, HomeCopy> = {
  en: {
    nav: {
      docs: "Docs",
      downloads: "Downloads",
      compatibility: "Compatibility",
      switchLangLabel: "中文",
      switchThemeAria: "Toggle color theme",
    },
    hero: {
      badge: "v0.11.0 · Rust + GPUI · AGPL-3.0",
      headline: "Move objects across clouds at native speed.",
      subtext:
        "Dual-pane Rust & GPUI workbench for S3, OSS, COS, and R2—streaming copies, safe sync, zero Electron bloat.",
      docsCta: "Read Docs",
      downloadPrefix: "Download",
      allPlatforms: "All 6 platforms",
      previewDark: "Graphite Dark",
      previewLight: "Minimal Light",
      frameCaption: "Live capture · supaS3 v0.11.0 dual-pane workbench",
    },
    providers: {
      heading: "Verified against real multi-cloud endpoints — never guessed",
      matrixLink: "Full compatibility matrix →",
      liveBadge: "Live-tested",
      specBadge: "Spec + HTTP tested",
      items: [
        {
          name: "Alibaba Cloud OSS",
          detail: "x-oss-forbid-overwrite · V2/V1 listing & custom domain mode",
          verified: "live",
        },
        {
          name: "Tencent Cloud COS",
          detail: "Bucket-APPID aware · x-cos-forbid-overwrite · Versioning",
          verified: "live",
        },
        {
          name: "Cloudflare R2",
          detail: "Dedicated preset · auto region · Conditional If-None-Match",
          verified: "live",
        },
        {
          name: "IDrive e2",
          detail: "Dedicated preset · SSE-KMS aware sync state & ACL handling",
          verified: "live",
        },
        {
          name: "MinIO & Generic S3",
          detail: "Path/virtual addressing · Multipart, Object Lock & Versioning",
          verified: "live",
        },
        {
          name: "Amazon S3 & Huawei OBS",
          detail: "Official aws-sdk-s3 / AWS SSO & OBS spec (not live-bucket tested)",
          verified: "spec",
        },
      ],
    },
    bento: {
      eyebrow: "ARCHITECTURE",
      heading: "Engineered for high-stakes storage operations",
      lead: "Every transfer, sync scan, and XML bucket policy edit is bounded in memory, verified before commit, and honest about provider quirks.",
      cells: {
        c1Title: "Bounded 64 MiB cross-cloud streaming & multi-range resume",
        c1Body:
          "Copies between two clouds stream directly through memory under a strict 64 MiB cap whenever supported, falling back to a staging folder only when required. Downloads ≥ 32 MiB fetch concurrent byte ranges and resume cleanly across network drops or restarts.",
        c2Title: "Capability-hardened bidirectional sync",
        c2Body:
          "Sync Local → Cloud or Cloud → Local interactively or on recurring schedules. Opens verified non-symlink folder handles (O_NOFOLLOW / FolderIdentity), blocks Unicode NFC/NFD & Windows device-name collisions, and never deletes local-only files on download sync.",
        c3Title: "Native Rust + GPUI dual-pane ergonomics",
        c3Body:
          "Independent tabs per pane, expandable breadcrumb dropdowns, desktop multi-selection preserved across refreshes and sorts, row-level drag-and-drop, and a global Command Palette (⌘K / Ctrl+K).",
        c4Title: "S3 Object Lock (WORM) & lossless XML governance",
        c4Body:
          "Configure SSE-S3/KMS encryption, Public Access Block, GOVERNANCE/COMPLIANCE retention, Legal Hold, CORS, and Lifecycle rules—downgrading unrecognized provider XML tags to read-only instead of silently stripping them.",
        c5Title: "Archive RestoreObject, MPU guardrails & Version Diff",
        c5Body:
          "Unfreeze Glacier/Archive objects with structured pre-flight guards, abort stale incomplete multipart uploads without touching active/paused transfers, and compare object versions in Split or Unified diff with pure-Rust syntect highlighting.",
      },
    },
    showcase: {
      heading: "Inspect the real desktop workbench",
      lead: "Captured directly from supaS3 v0.11.0 running against live object storage—no mockups or synthetic DOM frames.",
      tabs: [
        {
          id: "workbench",
          label: "Dual-Pane Workbench",
          title: "Side-by-side local filesystem and cloud storage",
          description:
            "Keep any two locations open at once—two cloud accounts, two buckets, or local disk beside production storage—with independent tabs, instant client-side search filters, and safe verified moves.",
          bullets: [
            "Originals are removed during Move only after target integrity checks succeed",
            "Local deletions move items to the OS Trash (NSFileManager on macOS, zero Finder TCC hangs)",
            "Resizable bottom transfer queue with per-task pause, resume, retry, and speed caps",
          ],
          image: "/screenshots/workbench-dark.png",
          alt: "supaS3 v0.11.0 dual-pane workbench in Graphite Dark mode",
        },
        {
          id: "sync",
          label: "Bidirectional Sync",
          title: "Preview dry-run diffs before a single byte moves",
          description:
            "Compare a local directory and a remote bucket prefix in either direction, inspect exact create/overwrite counts, and run once or save as an unattended scheduled sync job.",
          bullets: [
            "Anti-starvation FolderSyncGate serializes opposite-direction runs on the same folder",
            "Private 0600 sync-state.json tracks ETag, version_id, SHA-256, and FileIdentity for O(1) rescans",
            "Unattended download jobs skip archived or unverified objects fail-closed",
          ],
          image: "/screenshots/sync-dialog.png",
          alt: "supaS3 bidirectional folder sync dialog over the workbench",
        },
        {
          id: "details",
          label: "Inspector & Governance",
          title: "Deep object metadata, tags, storage classes, and ACLs",
          description:
            "Inspect ETag, Content-Type, storage class, up to 10 S3 object tags, Object Lock retention/legal hold, and presigned URLs without leaving the file pane.",
          bullets: [
            "Automatic Content-MD5 injection on custom S3 endpoints for XML write operations",
            "Batch-update tags, storage class, or metadata across up to 1,000 selected objects",
            "Batch presigned URL export (.txt or formula-neutralized .csv) with expiry warnings",
          ],
          image: "/screenshots/details-dark.png",
          alt: "supaS3 object details and governance inspector panel",
        },
        {
          id: "palette",
          label: "Command Palette (⌘K)",
          title: "Keyboard-first navigation across connections and buckets",
          description:
            "Jump straight to any saved cloud profile, recent bucket prefix, scheduled job manager, storage usage analytics, or workspace action from a single shortcut.",
          bullets: [
            "OS-aware shortcuts: ⌘K / Ctrl+K palette, ⌘T / Ctrl+T new tab, ⌘L / Ctrl+L path bar",
            "Built-in SVG Preview/Source viewer, bounded GIF/BMP/ICO decoder, and Range media cards",
            "syntect code & JSON editor with folding, search, and 512 KiB / 4 KiB line guardrails",
          ],
          image: "/screenshots/command-palette.png",
          alt: "supaS3 Command Palette open over the dual-pane workspace",
        },
      ],
    },
    specs: {
      heading: "Security & supply-chain guarantees",
      lead: "Designed for credentials and production buckets you cannot afford to leak or corrupt.",
      rows: [
        {
          term: "OS Keychain & Scoped Credentials",
          value: "Zero plaintext secrets on disk",
          detail:
            "Access keys, secret keys, session tokens, and proxy passwords live in macOS Keychain, Windows Credential Manager, or Linux Secret Service. Every backend call binds profile_id explicitly rather than mutating global active state.",
        },
        {
          term: "Fail-Closed Credential Recovery",
          value: "Strict secret-reuse prevention",
          detail:
            "Imported or secret-less profiles are marked credentials_missing, evicting cached S3 clients immediately. Editing an endpoint URL, credential mode, or Access Key ID refuses to silently carry over a prior secret key.",
        },
        {
          term: "Sanitized Config Portability",
          value: "Two-phase 15-minute approval import",
          detail:
            "Exported JSON bundles strip all secrets and internal IDs (with optional Access Key omission). Imports require per-connection conflict review, explicit local-folder re-approval, and always start scheduled jobs paused.",
        },
        {
          term: "Enterprise Network & SSRF Isolation",
          value: "Custom PEM CAs + isolated web fetch",
          detail:
            "Supports Direct, System Env, or Manual HTTP/HTTPS proxies with NO_PROXY and custom root CA PEM bundles (keeping OS roots active), while keeping URL-to-bucket imports isolated from private proxies and custom CAs.",
        },
        {
          term: "Sanitized Diagnostics & Logging",
          value: "5 MiB × 3 rolling 0600 logs",
          detail:
            "Lock-free rolling logs redact headers, tokens, query signatures, and credentials before disk write, paired with atomic panic.log capture and one-click sanitized diagnostics copy.",
        },
        {
          term: "Signed, Notarized & Self-Contained Binaries",
          value: "6 native targets · AGPL-3.0-or-later",
          detail:
            "macOS arm64 & x64 DMGs are Developer ID signed, Apple notarized, and stapled; Windows builds use Hybrid CRT (no VCRUNTIME140.dll needed); Linux packages target glibc 2.35+ (Ubuntu 22.04+).",
        },
      ],
    },
    releases: {
      eyebrow: "RELEASES · v0.11.0",
      heading: "Native packages for all six desktop targets",
      lead: "Every release is built reproducibly on public GitHub Actions runners alongside a published SHA256SUMS.txt manifest and third-party license audit.",
      colPlatform: "OS",
      colArch: "Architecture",
      colPrimary: "Primary Installer",
      colAlt: "Alternate Formats",
      colNotes: "Runtime & Signing",
      checksumLabel: "Verify download integrity:",
      allReleasesLink: "Release notes & SHA256SUMS.txt on GitHub →",
    },
    footer: {
      summary:
        "Native multi-cloud object storage workbench built with Rust and GPUI. Derived from Brows3 (MIT) and released under AGPL-3.0-or-later.",
      licenseNote: "AGPL-3.0-or-later · Copyright © supaS3 Contributors",
      docs: "Documentation",
      compatibility: "Compatibility",
      troubleshooting: "Troubleshooting",
      changelog: "Releases",
    },
  },
  zh: {
    nav: {
      docs: "文档",
      downloads: "安装包下载",
      compatibility: "兼容矩阵",
      switchLangLabel: "EN",
      switchThemeAria: "切换明暗主题",
    },
    hero: {
      badge: "v0.11.0 · Rust + GPUI · AGPL-3.0",
      headline: "以原生速度，跨云调度每一份对象存储。",
      subtext:
        "基于 Rust 与 GPUI 构建的双栏桌面工作台，面向 S3、OSS、COS 与 R2，流式直传、安全同步、零 Electron 负担。",
      docsCta: "阅读文档",
      downloadPrefix: "下载",
      allPlatforms: "全部 6 大平台",
      previewDark: "石墨暗色",
      previewLight: "极简亮色",
      frameCaption: "实机运行截图 · supaS3 v0.11.0 双栏工作台",
    },
    providers: {
      heading: "基于真实存储桶实测验证，诚实标注每一项能力边界",
      matrixLink: "查看完整兼容性实测矩阵 →",
      liveBadge: "真实存储桶实测",
      specBadge: "按文档实现 · HTTP 验证",
      items: [
        {
          name: "阿里云 OSS",
          detail: "x-oss-forbid-overwrite · V2/V1 列举与桶绑定域名模式",
          verified: "live",
        },
        {
          name: "腾讯云 COS",
          detail: "原生识别 Bucket-APPID · x-cos-forbid-overwrite · 多版本实测",
          verified: "live",
        },
        {
          name: "Cloudflare R2",
          detail: "专属连接预设 · auto 区域 · 原生 If-None-Match 防覆盖",
          verified: "live",
        },
        {
          name: "IDrive e2",
          detail: "专属连接预设 · 兼容 SSE-KMS 同步状态记录与无 ID ACL",
          verified: "live",
        },
        {
          name: "MinIO 与通用 S3",
          detail: "路径 / 虚拟主机寻址 · 分片续传、多版本与 Object Lock 实测",
          verified: "live",
        },
        {
          name: "Amazon S3 与华为云 OBS",
          detail: "官方 aws-sdk-s3 / AWS SSO 与 OBS 文档适配（当前版本未做真桶实测）",
          verified: "spec",
        },
      ],
    },
    bento: {
      eyebrow: "核心架构",
      heading: "为高可靠生产存储运维而设计",
      lead: "每一次跨云传输、目录同步扫描与存储桶 XML 策略修改均受严格内存预算约束、先校验后提交，并如实处理各云厂商差异。",
      cells: {
        c1Title: "64 MiB 受限内存跨云流式直传与多 Range 并发续传",
        c1Body:
          "跨连接复制在服务端支持时默认在 64 MiB 内存预算内流式直传，仅在必要时回退至可配置暂存目录；32 MiB 及以上大文件支持多 Range 并发分块下载，断网、暂停或重启应用后从断点精确恢复。",
        c2Title: "能力句柄加固的双向同步与定时任务",
        c2Body:
          "支持本地 → 云端与云端 → 本地交互式或定时自动同步。全程使用 O_NOFOLLOW 与 FolderIdentity 绑定真实目录句柄防符号链接注入，拦截 Unicode NFC/NFD 与 Windows 设备名冲突，且下载同步绝不删除本地独有文件。",
        c3Title: "原生 Rust + GPUI 双栏桌面效率体验",
        c3Body:
          "左右面板各自拥有独立标签页、可折叠跳转的面包屑导航、刷新/排序/翻页后保持选区的标准多选、行级文件夹/存储桶拖放，以及全局命令面板（⌘K / Ctrl+K）。",
        c4Title: "S3 Object Lock 合规锁与无损 XML 安全治理",
        c4Body:
          "一站式管理默认加密（SSE-S3/KMS）、Public Access Block、GOVERNANCE/COMPLIANCE 合规保留与法律保留、CORS 及生命周期规则；遇到未知扩展 XML 标签自动降级为只读查看，绝不静默丢失配置。",
        c5Title: "归档解冻保护、未完成分片清理与版本文本 Diff",
        c5Body:
          "内置各云归档解冻（RestoreObject）天数/速率预校验与结构化访问保护；清理残留分片上传（MPU）时原子级保护活跃与暂停中的续传任务；支持纯 Rust syntect 语法高亮与历史版本双栏/统一 Diff 对比。",
      },
    },
    showcase: {
      heading: "真实桌面工作台实机预览",
      lead: "以下画面全部由 supaS3 v0.11.0 连接真实对象存储服务直接截取，绝非静态概念拼图。",
      tabs: [
        {
          id: "workbench",
          label: "双栏传输工作台",
          title: "本机文件系统与多云对象存储并排协作",
          description:
            "同时打开任意两个位置——两个云账号、两个存储桶或本机目录与远端生产桶，拥有独立标签页、即时客户端多维筛选与先校验后删除的安全移动。",
          bullets: [
            "移动（Move）操作仅在目标端完整性校验通过后才移除原文件，无法校验时保留原件",
            "本地删除移入系统回收站（macOS 采用 NSFileManager 原生接口，彻底消除 Finder 授权超时）",
            "可拖拽调节高度的底部传输面板，支持单任务暂停、继续、重试与并发/带宽限速",
          ],
          image: "/screenshots/zh/workbench-dark.png",
          alt: "supaS3 v0.11.0 石墨暗色主题双栏工作台实机截图",
        },
        {
          id: "sync",
          label: "双向同步与任务",
          title: "传输前先预览差异清单，支持定时自动执行",
          description:
            "在本地文件夹与云端前缀之间双向比对差异，清晰展示待新增与覆盖条目数，可立即单次运行或保存为后台周期同步任务。",
          bullets: [
            "防饥饿 FolderSyncGate 自动串行化同一本地目录上的反向同步，不阻塞其他传输槽位",
            "0600 私有权限 sync-state.json 记录 ETag、version_id、SHA-256 与文件身份，实现 O(1) 增量重扫",
            "无人值守定时下载自动跳过归档态或完整性未知对象，故障闭合不卡死队列",
          ],
          image: "/screenshots/zh/sync-dialog.png",
          alt: "supaS3 双向目录同步配置对话框实机截图",
        },
        {
          id: "details",
          label: "属性检视与桶治理",
          title: "对象元数据、标签、存储类型与访问权限一目了然",
          description:
            "无需离开文件列表，即可在右侧详情栏查看与修改 Content-Type、存储类别、最多 10 组对象标签、Object Lock 锁状态与预签名下载链接。",
          bullets: [
            "面向自定义 S3 兼容端点的 XML 写请求自动计算并注入 Content-MD5 校验头",
            "支持最多 1,000 个选中对象的批量标签、存储类型与自定义元数据合并/替换任务",
            "支持最多 1,000 个对象的一键批量预签名链接生成与防公式注入 CSV / TXT 导出",
          ],
          image: "/screenshots/zh/details-dark.png",
          alt: "supaS3 右侧对象详情与权限治理面板实机截图",
        },
        {
          id: "palette",
          label: "命令面板 (⌘K)",
          title: "全键盘跨连接、跨存储桶与工具极速跳转",
          description:
            "按下 ⌘K（Windows / Linux 为 Ctrl+K）即可在连接配置、最近访问前缀、定时任务管理器、存储用量统计与常用动作间瞬时切换。",
          bullets: [
            "系统感知快捷键：⌘/Ctrl+K 命令面板、⌘/Ctrl+T 新建标签、⌘/Ctrl+L 聚焦路径栏",
            "内置 SVG 预览/源码双模切换、受限内存 GIF/BMP/ICO 解码与 Range 音视频/PDF 元数据卡片",
            "内置 syntect 代码与 JSON 编辑器，具备代码折叠、页内搜索与 512 KiB / 4 KiB 行长保护",
          ],
          image: "/screenshots/zh/command-palette.png",
          alt: "supaS3 命令面板实机截图",
        },
      ],
    },
    specs: {
      heading: "安全边界与供应链保障",
      lead: "专为不能泄露凭据、不能损坏数据的生产存储环境打造。",
      rows: [
        {
          term: "系统钥匙串与作用域隔离凭据",
          value: "磁盘零明文密钥落盘",
          detail:
            "Access Key Secret、临时会话令牌与代理密码统一存入 macOS 钥匙串、Windows 凭据管理器或 Linux Secret Service；每次后端调用显式绑定连接 ID，绝不通过篡改全局活跃状态切换目标。",
        },
        {
          term: "缺失凭据故障闭合恢复",
          value: "严格禁止跨端点静默复用密钥",
          detail:
            "导入脱敏配置或移除钥匙串条目后自动标记 credentials_missing 并立即驱逐缓存客户端；修改端点 URL、认证模式或 Access Key ID 时强制要求重新输入密钥，杜绝凭据跨账号误发。",
        },
        {
          term: "脱敏配置包与两阶段审批导入",
          value: "15 分钟单次会话 · 逐项确认",
          detail:
            "导出的 JSON 配置包彻底剥离密钥与内部引用（可选连同 Access Key ID 一并省略）；导入时逐条确认冲突策略、重新审批真实非符号链接本地目录，且所有定时任务默认以暂停状态导入。",
        },
        {
          term: "企业代理、自定义根证书与 SSRF 隔离",
          value: "PEM 根证书叠加 + URL 抓取隔离",
          detail:
            "支持直连、系统环境变量或手动 HTTP/HTTPS 代理（含 NO_PROXY）与企业自签 PEM 根证书包（保留系统根证书）；同时将通过 URL 导入对象的网络栈与私有代理及自定义 CA 严格隔离以防 SSRF。",
        },
        {
          term: "脱敏滚动日志与一键诊断",
          value: "5 MiB × 3 无锁滚动日志 (0600)",
          detail:
            "落盘前自动脱敏请求头、签名参数与敏感令牌，配备原子级 panic.log 捕获与设置页一键复制脱敏诊断摘要。",
        },
        {
          term: "官方签名公证与零运行时前置依赖",
          value: "六大原生架构 · AGPL-3.0 开源",
          detail:
            "macOS arm64 与 x64 安装包均经 Apple Developer ID 签名、官方公证与票据钉合；Windows 采用 Hybrid CRT 链接（纯净系统无需安装 VCRUNTIME140.dll）；Linux 严格锁定 glibc 2.35+（兼容 Ubuntu 22.04+）。",
        },
      ],
    },
    releases: {
      eyebrow: "版本下载 · v0.11.0",
      heading: "全六大桌面平台原生安装包",
      lead: "所有发行产物均由公开仓库 GitHub Actions 自动编译打包，同步附带第三方开源许可清单与 SHA256SUMS.txt 校验文件。",
      colPlatform: "操作系统",
      colArch: "处理器架构",
      colPrimary: "主推安装包",
      colAlt: "其他格式",
      colNotes: "签名与运行环境说明",
      checksumLabel: "校验安装包 SHA-256 摘要：",
      allReleasesLink: "前往 GitHub Releases 查看发版说明与 SHA256SUMS.txt →",
    },
    footer: {
      summary:
        "基于 Rust 与 GPUI 构建的原生多云对象存储桌面工作台。后端衍生自 Brows3（MIT），整体以 AGPL-3.0-or-later 协议开源。",
      licenseNote: "AGPL-3.0-or-later · Copyright © supaS3 Contributors",
      docs: "使用文档",
      compatibility: "兼容矩阵",
      troubleshooting: "故障排查",
      changelog: "版本发布",
    },
  },
};
