export function BrandMark({ size = 22 }: { size?: number }) {
  return (
    <svg
      width={size}
      height={size}
      viewBox="0 0 24 24"
      fill="none"
      aria-hidden="true"
      className="s3-mark"
    >
      <rect
        x="2"
        y="3"
        width="9"
        height="18"
        rx="2.2"
        stroke="currentColor"
        strokeWidth="1.75"
      />
      <rect
        x="13"
        y="3"
        width="9"
        height="18"
        rx="2.2"
        fill="currentColor"
        fillOpacity="0.16"
        stroke="currentColor"
        strokeWidth="1.75"
      />
      <path
        d="M5 8.5h3M5 12h3M16 8.5h3M16 12h3"
        stroke="currentColor"
        strokeWidth="1.6"
        strokeLinecap="round"
      />
    </svg>
  );
}

export function Brand({ tag }: { tag?: string }) {
  return (
    <span className="s3-brand">
      <BrandMark size={20} />
      <span>supaS3</span>
      {tag ? <span className="s3-brand-tag">{tag}</span> : null}
    </span>
  );
}
