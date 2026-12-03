import { afterEach, expect, it, vi } from "vitest";
import { isMobileLayout, keyboardNeedsGesture, MOBILE_QUERY } from "./layout";

afterEach(() => vi.unstubAllGlobals());

it("asks the stylesheet's own query, so a fractional width is never neither layout", () => {
  const asked: string[] = [];
  // 850.4 CSS px: innerWidth reports a whole number, the query the real width.
  vi.stubGlobal("window", { innerWidth: 851 });
  vi.stubGlobal("matchMedia", (query: string) => {
    asked.push(query);
    return { matches: true };
  });
  expect(isMobileLayout()).toBe(true);
  expect(asked).toEqual([MOBILE_QUERY]);
  expect(MOBILE_QUERY).toBe("(max-width: 850px)");
});

it("falls back to the window's width where there is no matchMedia", () => {
  vi.stubGlobal("matchMedia", undefined);
  vi.stubGlobal("window", { innerWidth: 850 });
  expect(isMobileLayout()).toBe(true);
  vi.stubGlobal("window", { innerWidth: 851 });
  expect(isMobileLayout()).toBe(false);
});

it("knows where only a gesture raises a keyboard: iPhone, iPad, and an iPad saying it is a Mac", () => {
  const on = (platform: string, maxTouchPoints: number) => {
    vi.stubGlobal("navigator", { platform, maxTouchPoints });
    return keyboardNeedsGesture();
  };
  expect(on("iPhone", 5)).toBe(true);
  expect(on("iPad", 5)).toBe(true);
  expect(on("MacIntel", 5)).toBe(true);
  // A Mac, Android, a PC.
  expect(on("MacIntel", 0)).toBe(false);
  expect(on("Linux armv8l", 5)).toBe(false);
  expect(on("Win32", 10)).toBe(false);
});
