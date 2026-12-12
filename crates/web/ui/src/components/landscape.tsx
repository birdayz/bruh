import type { ReactNode } from "react";
import "./landscape.css";

/**
 * A pen-and-ink landscape: five ridges in hairlines, hatched on the flanks
 * that face away from a flat persimmon sun.
 *
 * Sizing: the drawing is 4:1 (viewBox 800 x 200). With no class it is as wide
 * as its parent and a quarter as tall. A class can give it any box, by width
 * and height or by absolute position: it fills the box, anchored to the
 * bottom right, and crops the left and top instead of letterboxing, so a
 * narrow box keeps the sun and the nearest ridges. Hairlines keep their
 * width at every size.
 *
 * Colours: the ink is currentColor, so set "color" on it or a parent; the sun
 * is var(--brand). Nothing is filled but the sun, so it sits on any
 * background, and it fades out toward the left edge (--landscape-fade sets how
 * far, a class may replace the mask). Decorative: hidden from assistive
 * technology.
 */
export function Landscape({ className = "" }: { className?: string }) {
  return (
    <svg
      className={"landscape " + className}
      viewBox={"0 0 " + W + " " + H}
      preserveAspectRatio="xMaxYMax slice"
      aria-hidden="true"
      focusable="false"
    >
      {drawing()}
    </svg>
  );
}

const W = 800;
const H = 200;
const SUN = { x: 650, y: 70, r: 21 };

/** A peak: where, how high, and how far its left and right flanks reach. */
type Peak = [x: number, rise: number, left: number, right: number];

type Ridge = {
  /** The valley floor the peaks rise from. */
  base: number;
  peaks: Peak[];
  /** How far the pen wanders along the crest. */
  shake: number;
  /** Opacity of the crest; hatching and contours follow it. */
  ink: number;
  /** How close the hatching is. */
  hatch: number;
  /** How many contour lines run under the crest. */
  contours: number;
};

/** From the farthest ridge to the nearest. */
const RIDGES: Ridge[] = [
  { base: 118, shake: 0.6, ink: 0.36, hatch: 0.5, contours: 0,
    peaks: [[150, 12, 80, 60], [290, 24, 70, 70], [420, 18, 60, 80], [545, 40, 85, 45], [660, 14, 70, 60], [775, 34, 70, 60]] },
  { base: 136, shake: 0.8, ink: 0.5, hatch: 0.7, contours: 1,
    peaks: [[100, 14, 60, 50], [235, 20, 60, 50], [390, 38, 100, 55], [520, 24, 55, 70], [710, 46, 100, 60]] },
  { base: 156, shake: 1, ink: 0.66, hatch: 0.85, contours: 1,
    peaks: [[55, 12, 50, 40], [190, 32, 85, 45], [330, 20, 55, 75], [480, 50, 120, 50], [630, 24, 60, 60], [765, 30, 45, 60]] },
  { base: 176, shake: 1.2, ink: 0.82, hatch: 1, contours: 2,
    peaks: [[25, 10, 40, 40], [140, 16, 60, 50], [275, 36, 85, 45], [420, 20, 55, 75], [590, 40, 95, 40], [735, 22, 55, 55]] },
  { base: 196, shake: 1.3, ink: 0.95, hatch: 1, contours: 1,
    peaks: [[90, 12, 70, 60], [235, 20, 75, 55], [390, 12, 70, 80], [540, 28, 80, 55], [705, 24, 65, 70]] },
];

let cached: ReactNode;

/** Drawn once, on first use: every mount shares the same elements. */
function drawing(): ReactNode {
  return (cached ??= draw());
}

function draw(): ReactNode {
  const columns = W + 1;
  const heights = RIDGES.map((ridge, n) => {
    const ys: number[] = [];
    for (let x = 0; x < columns; x++) {
      let rise = 0;
      const bump = (px: number, a: number, left: number, right: number) => {
        const t = Math.abs(x - px) / (x < px ? left : right);
        if (t < 1) rise = Math.max(rise, a * Math.pow(1 - t, 1.35));
      };
      for (const [px, a, left, right] of ridge.peaks) {
        bump(px, a, left, right);
        // Lesser peaks on the flanks of the big ones.
        if (a > 20) {
          bump(px - left * 0.55, a * 0.48, left * 0.4, left * 0.35);
          bump(px + right * 0.5, a * 0.38, right * 0.3, right * 0.4);
        }
      }
      const wander = Math.sin(x * 0.37 + n) * 0.5 + Math.sin(x * 0.113 + n * 2) * 0.9 + Math.sin(x * 1.7 + n * 3) * 0.25;
      ys.push(ridge.base - rise + wander * ridge.shake);
    }
    return ys;
  });
  const at = (i: number, x: number) => {
    const p = Math.min(columns - 1, Math.max(0, x));
    const k = Math.floor(p);
    return heights[i][k] + (heights[i][Math.min(columns - 1, k + 1)] - heights[i][k]) * (p - k);
  };
  /** Whether a point of ridge i shows, or a nearer ridge covers it. */
  const shows = (i: number, x: number, y: number) => {
    for (let j = i + 1; j < heights.length; j++) if (y >= at(j, x) - 0.5) return false;
    return true;
  };
  const next = random(7);

  const ridges = RIDGES.map((ridge, i) => {
    // The crest, in the runs the nearer ridges leave showing.
    const runs: Point[][] = [[]];
    for (let x = 0; x <= W; x += 2) {
      const y = at(i, x);
      if (shows(i, x, y)) runs.at(-1)!.push([x, y]);
      else if (runs.at(-1)!.length) runs.push([]);
    }
    const crest = runs.map((run) => line(simplify(run, 0.3))).join("");

    // Hatching below the flanks that rise to the right, away from the sun.
    let hatch = "";
    for (let x = 3 + next() * 4; x < W; x += (3 + next() * 2.6) / ridge.hatch) {
      const slope = (at(i, x + 2) - at(i, x - 2)) / 4;
      if (slope > -0.16) continue;
      const steep = Math.min(1, -slope / 1.1);
      const length = Math.min(38, 3 + steep * 20 * ridge.hatch + next() * 6);
      const lean = -0.12 - steep * 0.24 - next() * 0.08;
      const y0 = at(i, x) + 2 + next() * 1.6;
      let cut = 0;
      while (cut < length && shows(i, x + lean * (cut + 1), y0 + cut + 1)) cut++;
      if (cut > 2) hatch += "M" + Math.round(x) + " " + Math.round(y0) + "l" + Math.round(lean * cut) + " " + cut;
    }

    // Contours: the crest smoothed and dropped, in strokes with gaps.
    let contour = "";
    for (let k = 1; k <= ridge.contours; k++) {
      const drop = 9 * k + 3 * k * k;
      const reach = 18 * k;
      let pen = true;
      let left = 40 + next() * 40;
      let run: Point[] = [];
      const lift = () => {
        contour += line(simplify(run, 0.4));
        run = [];
      };
      for (let x = 0; x <= W; x += 4) {
        let sum = 0;
        let count = 0;
        for (let w = -reach; w <= reach; w += 6) {
          sum += at(i, x + w);
          count++;
        }
        const y = sum / count + drop;
        if ((left -= 4) <= 0) {
          pen = !pen;
          left = pen ? 40 + next() * 90 : 8 + next() * 18;
        }
        if (pen && shows(i, x, y)) run.push([x, y]);
        else lift();
      }
      lift();
    }
    return { crest, hatch, contour, ink: ridge.ink };
  });

  return (
    <>
      <circle className="landscape-sun" cx={SUN.x} cy={SUN.y} r={SUN.r} />
      <circle className="landscape-ink" cx={SUN.x} cy={SUN.y} r={SUN.r + 8} strokeOpacity={0.4} strokeWidth={0.7} />
      {ridges.map(({ crest, hatch, contour, ink }, i) => (
        <g key={i} className="landscape-ink">
          <path d={contour} strokeOpacity={ink * 0.6} strokeWidth={0.6} />
          <path d={hatch} strokeOpacity={0.2 + ink * 0.75} strokeWidth={0.7} />
          <path d={crest} strokeOpacity={ink} strokeWidth={1.1} />
        </g>
      ))}
    </>
  );
}

type Point = [x: number, y: number];

/** A mulberry32 generator: the same drawing on every machine. */
function random(seed: number) {
  let a = seed;
  return () => {
    a = (a + 0x6d2b79f5) | 0;
    let t = Math.imul(a ^ (a >>> 15), 1 | a);
    t = (t + Math.imul(t ^ (t >>> 7), 61 | t)) ^ t;
    return ((t ^ (t >>> 14)) >>> 0) / 4294967296;
  };
}

const tenth = (v: number) => Math.round(v * 10) / 10;

function line(points: Point[]) {
  return points.length < 2 ? "" : "M" + points.map(([x, y]) => tenth(x) + " " + tenth(y)).join("L");
}

/** Ramer-Douglas-Peucker: the same line in a third of the points. */
function simplify(points: Point[], tolerance: number): Point[] {
  if (points.length < 3) return points;
  const [a, b] = [points[0], points[points.length - 1]];
  const length = Math.hypot(b[0] - a[0], b[1] - a[1]) || 1;
  let far = 0;
  let apart = 0;
  for (let i = 1; i < points.length - 1; i++) {
    const d = Math.abs((b[1] - a[1]) * points[i][0] - (b[0] - a[0]) * points[i][1] + b[0] * a[1] - b[1] * a[0]) / length;
    if (d > apart) [far, apart] = [i, d];
  }
  if (apart <= tolerance) return [a, b];
  return [...simplify(points.slice(0, far + 1), tolerance).slice(0, -1), ...simplify(points.slice(far), tolerance)];
}
