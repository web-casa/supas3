import { ImageResponse } from "next/og";
import { APP_VERSION } from "@/lib/site";

export const dynamic = "force-static";
export const size = { width: 1200, height: 630 };
export const contentType = "image/png";

export function GET() {
  return new ImageResponse(
    (
      <div
        style={{
          width: "100%",
          height: "100%",
          display: "flex",
          flexDirection: "column",
          justifyContent: "space-between",
          padding: "68px 76px",
          backgroundColor: "#09080d",
          backgroundImage:
            "radial-gradient(circle at 82% 20%, rgba(249,115,22,0.18), transparent 48%)",
          color: "#f5f5f7",
          fontFamily: "sans-serif",
          border: "1px solid #22212a",
        }}
      >
        <div
          style={{
            display: "flex",
            alignItems: "center",
            justifyContent: "space-between",
          }}
        >
          <div style={{ display: "flex", alignItems: "center", gap: "18px" }}>
            <div
              style={{
                width: "52px",
                height: "52px",
                borderRadius: "13px",
                backgroundColor: "#14131a",
                border: "1.5px solid rgba(255,255,255,0.14)",
                display: "flex",
                alignItems: "center",
                justifyContent: "center",
              }}
            >
              <svg width="34" height="34" viewBox="0 0 64 64" fill="none">
                <path
                  d="M 9 14.5 H 17.5 L 29.2 28.8 Q 30.2 30.0 30.2 32.0 Q 30.2 34.0 29.2 35.2 L 17.5 49.5 H 9 V 43.2 L 18.2 32.0 L 9 20.8 Z"
                  fill="#F5F5F7"
                />
                <path
                  d="M 55 14.5 H 46.5 L 34.8 28.8 Q 33.8 30.0 33.8 32.0 Q 33.8 34.0 34.8 35.2 L 46.5 49.5 H 55 V 43.2 L 45.8 32.0 L 55 20.8 Z"
                  fill="#F97316"
                />
              </svg>
            </div>
            <span style={{ fontSize: "32px", fontWeight: 700, letterSpacing: "-0.03em" }}>
              supaS3
            </span>
          </div>
          <div
            style={{
              display: "flex",
              padding: "8px 16px",
              borderRadius: "999px",
              backgroundColor: "#14131a",
              border: "1px solid #272630",
              color: "#fb923c",
              fontSize: "18px",
              fontWeight: 600,
            }}
          >
            {`v${APP_VERSION} · Rust + GPUI · AGPL-3.0`}
          </div>
        </div>

        <div style={{ display: "flex", flexDirection: "column", gap: "22px" }}>
          <div
            style={{
              fontSize: "64px",
              fontWeight: 700,
              lineHeight: 1.06,
              letterSpacing: "-0.04em",
              maxWidth: "960px",
            }}
          >
            Native Multi-Cloud Object Storage Workbench.
          </div>
          <div
            style={{
              fontSize: "26px",
              color: "#a1a1aa",
              lineHeight: 1.45,
              maxWidth: "900px",
            }}
          >
            Dual-pane streaming transfers, capability-hardened bidirectional sync, and S3 Object Lock governance across S3, OSS, COS, and R2.
          </div>
        </div>

        <div
          style={{
            display: "flex",
            alignItems: "center",
            gap: "16px",
            fontSize: "18px",
            color: "#d4d4d8",
          }}
        >
          {["macOS arm64 / x64", "Windows x64 / arm64", "Linux x64 / arm64"].map(
            (item) => (
              <div
                key={item}
                style={{
                  padding: "8px 16px",
                  borderRadius: "10px",
                  backgroundColor: "#14131a",
                  border: "1px solid #272630",
                }}
              >
                {item}
              </div>
            )
          )}
        </div>
      </div>
    ),
    size
  );
}
