// @vitest-environment jsdom
import { readFileSync } from "node:fs";
import { renderToStaticMarkup } from "react-dom/server";
import { expect, it } from "vitest";
import { BrandMark, Wordmark } from "./brand";

const file = (path: string) => readFileSync(new URL(path, import.meta.url), "utf8");
const PROMPT = 'd="M300 560 L470 737.5 L300 915"';

it("draws the mark as a prompt and a cursor with the b cut out, hidden from assistive technology", () => {
  const container = document.createElement("div");
  container.innerHTML = renderToStaticMarkup(<BrandMark />);
  const mark = container.querySelector(".brand-mark")!;
  expect(mark.getAttribute("aria-hidden")).toBe("true");
  expect(mark.innerHTML).toContain(PROMPT);
  const cursor = mark.querySelector(".brand-cursor")!;
  const mask = mark.querySelector("mask")!;
  expect(cursor.getAttribute("mask")).toBe(`url(#${mask.id})`);
  expect(mask.querySelectorAll("circle, line")).toHaveLength(2);
});

it("names the wordmark once, for assistive technology, and gives each copy its own mask", () => {
  const container = document.createElement("div");
  container.innerHTML = renderToStaticMarkup(
    <>
      <Wordmark />
      <Wordmark />
    </>,
  );
  const [first, second] = container.querySelectorAll("svg.brand-wordmark");
  expect(first.getAttribute("role")).toBe("img");
  expect(first.getAttribute("aria-label")).toBe("bruh");
  expect(first.querySelector("mask")!.id).not.toBe(second.querySelector("mask")!.id);
});

it("keeps the favicon the same mark, in the same persimmon as the --brand token", () => {
  const favicon = file("../../public/favicon.svg");
  expect(favicon).toContain(PROMPT);
  const brand = [...file("../index.css").matchAll(/--brand:\s*(#[0-9a-f]{6});/g)].map((match) => match[1]);
  // Light and dark themes share it.
  expect(brand).toHaveLength(2);
  expect(new Set(brand).size).toBe(1);
  expect(favicon).toContain(`fill="${brand[0]}"`);
});
