# bruh brand assets

The bruh mark is a shell prompt `›` followed by a persimmon block cursor resting on a
lowercase `b`, which it shows inverted, as a terminal does. The wordmark continues
the line: `› [b]ruh`. Every glyph is drawn from the same 140-unit stroke on one grid
(x-height 465, ascender 690), so the files need no fonts. The candidates it was
chosen from are on the `logo-proposals` branch (`assets/brand/proposals`). PNGs
are rendered from the SVGs with `rsvg-convert`.

| File | Use |
|------|-----|
| `mark-dark.svg` | App icon: stone prompt and a persimmon cursor on an ink tile |
| `mark-light.svg` | App icon for light backgrounds |
| `mark-maskable.svg` | App icon without rounded corners, the mark inside the maskable safe zone (home screens, iOS) |
| `icon-{16..512}.png` | Rendered app icons (favicons, desktop entries) |
| `wordmark-on-dark.svg` | Wordmark for dark backgrounds (README, GitHub dark mode, site) |
| `wordmark-on-light.svg` | Wordmark for light backgrounds |
| `social-preview.png` | GitHub social preview (1280×640; upload in repo settings) |

Colors (from `crates/web/ui/src/index.css`): ink `#24231f`, paper `#fbfaf7`,
graphite `#1a1917`, stone `#ece8e0`, persimmon `#e65d30`. Persimmon is for
graphics only (the cursor, marks, rules); text and focus rings use the darker
`#ad3f18` on paper and `#ff8a5c` on graphite.

Type: Newsreader for display headings, Geist for text, both under the SIL Open
Font License. The web UI draws the same mark and wordmark in `crates/web/ui/src/components/brand.tsx`,
with the `b` cut out of the cursor so it shows whatever is behind it.

Render PNGs: `for s in 16 32 64 128 256 512; do rsvg-convert -w $s mark-dark.svg -o icon-$s.png; done`
and `rsvg-convert -w 1280 social-preview.svg -o social-preview.png`.

The web UI's home-screen icons in `crates/web/ui/public` (Firefox and Chrome on Android
do not use an SVG favicon there): `icon-192.png` and `icon-512.png` from `mark-dark.svg`,
`icon-maskable-512.png` (`-w 512`) and `apple-touch-icon.png` (`-w 180`) from
`mark-maskable.svg`. `manifest.webmanifest` and `index.html` name them.
