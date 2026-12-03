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
          backgroundColor: "#0f0f10",
          color: "#f4f4f6",
          fontFamily: "sans-serif",
          border: "1px solid #26262a",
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
                width: "44px",
                height: "44px",
                borderRadius: "10px",
                backgroundColor: "#1c1c1f",
                border: "2px solid #f97316",
                display: "flex",
                alignItems: "center",
                justifyContent: "center",
                color: "#f97316",
                fontWeight: 700,
                fontSize: "20px",
              }}
            >
              S3
            </div>
            <span style={{ fontSize: "30px", fontWeight: 700, letterSpacing: "-0.03em" }}>
              supaS3
            </span>
          </div>
          <div
            style={{
              display: "flex",
              padding: "8px 16px",
              borderRadius: "8px",
              backgroundColor: "#171719",
              border: "1px solid #26262a",
              color: "#f97316",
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
              color: "#9ca3af",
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
                  borderRadius: "8px",
                  backgroundColor: "#171719",
                  border: "1px solid #26262a",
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
