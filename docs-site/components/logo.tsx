/**
 * Canonical supaS3 brand mark — Concept C (Twin-Rail Kinetic Transfer).
 * Left chevron inherits `currentColor` (titanium white on dark surfaces,
 * deep obsidian on light surfaces); right chevron uses solid signature
 * vibrant orange (#F97316) so it never depends on SVG gradient IDs that can
 * break when layout frameworks clone `nav.title` into hidden mobile headers.
 */
export function BrandMark({ size = 22 }: { size?: number }) {
  return (
    <svg
      width={size}
      height={size}
      viewBox="0 0 64 64"
      fill="none"
      aria-hidden="true"
      className="s3-mark"
    >
      <path
        d="M 9 14.5 H 17.5 L 29.2 28.8 Q 30.2 30.0 30.2 32.0 Q 30.2 34.0 29.2 35.2 L 17.5 49.5 H 9 V 43.2 L 18.2 32.0 L 9 20.8 Z"
        fill="currentColor"
      />
      <path
        d="M 55 14.5 H 46.5 L 34.8 28.8 Q 33.8 30.0 33.8 32.0 Q 33.8 34.0 34.8 35.2 L 46.5 49.5 H 55 V 43.2 L 45.8 32.0 L 55 20.8 Z"
        fill="#F97316"
      />
    </svg>
  );
}

export function Brand({ tag }: { tag?: string }) {
  return (
    <span className="s3-brand">
      <BrandMark size={22} />
      <span>supaS3</span>
      {tag ? <span className="s3-brand-tag">{tag}</span> : null}
    </span>
  );
}
