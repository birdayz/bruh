/**
 * The mark: a persimmon asterisk drawn from three bars, the same shape as
 * `public/favicon.svg`. It takes its colour from `--brand` through
 * `currentColor`, so a parent can set another.
 */
export function BrandMark({ small = false }: { small?: boolean }) {
  return (
    <span className={`brand-mark ${small ? "small" : ""}`} aria-hidden="true">
      <svg viewBox="0 0 24 24" focusable="false">
        <g fill="currentColor">
          <rect x="10" y="1.5" width="4" height="21" rx="1.3" />
          <rect x="10" y="1.5" width="4" height="21" rx="1.3" transform="rotate(60 12 12)" />
          <rect x="10" y="1.5" width="4" height="21" rx="1.3" transform="rotate(120 12 12)" />
        </g>
      </svg>
    </span>
  );
}

/** The mark and the name, whose full stop is persimmon too. */
export function Wordmark() {
  return (
    <>
      <BrandMark />
      <span>
        bruh<span className="brand-period">.</span>
      </span>
    </>
  );
}
