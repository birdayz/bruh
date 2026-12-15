import { useId } from "react";

/*
 * The brand (assets/brand): a shell prompt, then a persimmon block cursor
 * resting on a b, which it shows inverted, as a terminal does. Glyphs share
 * one grid: 140-unit strokes, baseline 970, x-height 505, ascender 280. The
 * prompt and letters take `currentColor`; the cursor takes `--brand`, with
 * the b cut out of it so it shows whatever is behind.
 */

const stroke = { fill: "none", strokeWidth: 140 } as const;

function Prompt() {
  return <path d="M300 560 L470 737.5 L300 915" stroke="currentColor" {...stroke} />;
}

function CursorOnB() {
  const id = `brand-cursor-${useId().replace(/[^A-Za-z0-9_-]/g, "")}`;
  return (
    <>
      <mask id={id} maskUnits="userSpaceOnUse" x="640" y="210" width="605" height="830">
        <rect x="640" y="210" width="605" height="830" fill="white" />
        <g transform="translate(410 0)" stroke="black" {...stroke}>
          <circle cx="532.5" cy="737.5" r="162.5" />
          <line x1="370" y1="280" x2="370" y2="970" />
        </g>
      </mask>
      <rect className="brand-cursor" x="640" y="210" width="605" height="830" mask={`url(#${id})`} />
    </>
  );
}

/** The mark: the prompt and the cursor on the b, as `public/favicon.svg` draws it on a tile. */
export function BrandMark() {
  return (
    <span className="brand-mark" aria-hidden="true">
      <svg viewBox="230 200 1025 850" focusable="false">
        <Prompt />
        <CursorOnB />
      </svg>
    </span>
  );
}

/** The wordmark: the mark, continued to "› [b]ruh". */
export function Wordmark() {
  return (
    <svg className="brand-wordmark" viewBox="230 200 2360 850" role="img" aria-label="bruh" focusable="false">
      <Prompt />
      <CursorOnB />
      <g transform="translate(480 0)" stroke="currentColor" {...stroke}>
        <path d="M880 970 V720 A145 145 0 0 1 1025 575 H1080" />
        <path d="M1185 505 V737.5 A162.5 162.5 0 0 0 1510 737.5 M1510 505 V970" />
        <path d="M1690 280 V970 M1690 737.5 A162.5 162.5 0 0 1 2015 737.5 V970" />
      </g>
    </svg>
  );
}
