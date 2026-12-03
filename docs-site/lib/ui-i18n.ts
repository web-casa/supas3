import { defineI18nUI } from "fumadocs-ui/i18n";
import { i18n } from "@/lib/i18n";

export const uiI18n = defineI18nUI(i18n, {
  en: {
    displayName: "English",
  },
  zh: {
    displayName: "简体中文",
    "Search(search trigger)": "搜索文档",
    "Search(search dialog)": "输入关键词搜索文档…",
    "No results found(search dialog)": "未找到匹配结果",
    "On this page(table of contents)": "本页目录",
    "Table of Contents(inline table of contents)": "本页目录",
    "No Headings(table of contents)": "暂无小节标题",
    "Previous Page(pagination)": "上一页",
    "Next Page(pagination)": "下一页",
    "Last updated on(page footer)": "最后更新于",
    "Choose a language(language switcher)": "选择语言",
    "Toggle Theme(theme switcher)(aria-label)": "切换主题",
    "Edit on GitHub(edit page)": "在 GitHub 查看",
  },
});
