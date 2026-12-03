import { createMDX } from "fumadocs-mdx/next";

export default createMDX()({
  output: "export",
  reactStrictMode: true,
  images: {
    unoptimized: true,
  },
  experimental: {
    globalNotFound: true,
  },
});
