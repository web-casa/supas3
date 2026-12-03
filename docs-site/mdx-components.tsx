import defaultMdxComponents from "fumadocs-ui/mdx";
import type { MDXComponents } from "mdx/types";
import { ZoomableDocImage } from "@/components/screenshot-lightbox";

export function getMDXComponents(components?: MDXComponents): MDXComponents {
  return {
    ...defaultMdxComponents,
    img: ZoomableDocImage,
    ...components,
  };
}
