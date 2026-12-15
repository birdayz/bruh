# bruh brand assets

The bruh mark is a geometric lowercase `b` followed by a full stop in persimmon, the
short form of the wordmark `bruh.`. Every letter is drawn from the same 140-unit
stroke on one grid (x-height 465, ascender 690), so the files need no fonts. PNGs
are rendered from the SVGs with `rsvg-convert`.

| File | Use |
|------|-----|
| `mark-dark.svg` | App icon: stone `b`, persimmon stop on an ink tile |
| `mark-light.svg` | App icon for light backgrounds |
| `icon-{16..512}.png` | Rendered app icons (favicons, desktop entries) |
| `wordmark-on-dark.svg` | "bruh." wordmark for dark backgrounds (README, GitHub dark mode, site) |
| `wordmark-on-light.svg` | "bruh." wordmark for light backgrounds |
| `social-preview.png` | GitHub social preview (1280×640; upload in repo settings) |

Colors (from `crates/web/ui/src/index.css`): ink `#24231f`, paper `#fbfaf7`,
graphite `#1a1917`, stone `#ece8e0`, persimmon `#e65d30`. Persimmon is for
graphics only (the stop, marks, rules); text and focus rings use the darker
`#ad3f18` on paper and `#ff8a5c` on graphite.

Type: Newsreader for display headings, Geist for text, both under the SIL Open
Font License.

Render PNGs: `for s in 16 32 64 128 256 512; do rsvg-convert -w $s mark-dark.svg -o icon-$s.png; done`
and `rsvg-convert -w 1280 social-preview.svg -o social-preview.png`.
