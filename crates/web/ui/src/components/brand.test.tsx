// @vitest-environment jsdom
import { readFileSync } from "node:fs";
import { renderToStaticMarkup } from "react-dom/server";
import { expect, it } from "vitest";
import { BrandMark, Wordmark } from "./brand";

const file = (path: string) => readFileSync(new URL(path, import.meta.url), "utf8");
/** The angle of each bar of the asterisk; the favicon's rounded tile is not one. */
const bars = (svg: string) =>
  [...svg.matchAll(/<rect\b[^>]*>/g)]
    .map((tag) => tag[0])
    .filter((tag) => !tag.includes('width="32"'))
    .map((tag) => Number(/rotate\((\d+)/.exec(tag)?.[1] ?? 0));

it("draws the mark as three bars, hidden from assistive technology, at either size", () => {
  const mark = renderToStaticMarkup(<BrandMark />);
  expect(mark).toContain('class="brand-mark "');
  expect(mark).toContain('aria-hidden="true"');
  expect(bars(mark)).toEqual([0, 60, 120]);
  expect(renderToStaticMarkup(<BrandMark small />)).toContain('class="brand-mark small"');
});

it("sets the name with a full stop in the brand colour", () => {
  const container = document.createElement("div");
  container.innerHTML = renderToStaticMarkup(<Wordmark />);
  expect(container.textContent).toBe("bruh.");
  expect(container.querySelector(".brand-period")?.textContent).toBe(".");
  expect(container.querySelector(".brand-mark")).not.toBeNull();
});

it("keeps the favicon the same asterisk, in the same persimmon as the --brand token", () => {
  const favicon = file("../../public/favicon.svg");
  expect(bars(favicon)).toEqual([0, 60, 120]);
  const brand = [...file("../index.css").matchAll(/--brand:\s*(#[0-9a-f]{6});/g)].map((match) => match[1]);
  // Light and dark themes share it.
  expect(brand).toHaveLength(2);
  expect(new Set(brand).size).toBe(1);
  expect(favicon).toContain(`fill="${brand[0]}"`);
});
