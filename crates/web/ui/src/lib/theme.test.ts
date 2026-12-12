// @vitest-environment jsdom
import { afterEach, beforeEach, expect, it, vi } from "vitest";
import { applyTheme, initialTheme, saveTheme } from "./theme";

const DARK = "(prefers-color-scheme: dark)";
const system = (dark: boolean) =>
  vi.stubGlobal("matchMedia", (query: string) => ({ matches: dark && query === DARK }));

beforeEach(() => {
  localStorage.clear();
  document.documentElement.className = "";
  document.head.innerHTML = '<meta name="theme-color" content="#fbfaf7">';
});
afterEach(() => {
  vi.restoreAllMocks();
  vi.unstubAllGlobals();
});

it("opens in the saved theme, whatever the system prefers", () => {
  localStorage.setItem("bruh-theme", "light");
  system(true);
  expect(initialTheme()).toBe("light");
  localStorage.setItem("bruh-theme", "dark");
  system(false);
  expect(initialTheme()).toBe("dark");
});

it("follows the system with no saved theme, or one this build does not know", () => {
  system(true);
  expect(initialTheme()).toBe("dark");
  localStorage.setItem("bruh-theme", "sepia");
  expect(initialTheme()).toBe("dark");
  system(false);
  expect(initialTheme()).toBe("light");
});

it("opens in the dark theme where the LCARS look, now gone, was saved", () => {
  system(false);
  localStorage.setItem("bruh-theme", "lcars");
  expect(initialTheme()).toBe("dark");
});

it("falls back to the light theme without matchMedia, and to the system's without storage", () => {
  vi.stubGlobal("matchMedia", undefined);
  expect(initialTheme()).toBe("light");
  system(true);
  vi.spyOn(Storage.prototype, "getItem").mockImplementation(() => {
    throw new DOMException("Storage is disabled", "SecurityError");
  });
  expect(initialTheme()).toBe("dark");
});

it("puts the theme on the root element and in the browser's chrome colour", () => {
  const color = () => document.querySelector('meta[name="theme-color"]')!.getAttribute("content");
  applyTheme("dark");
  expect(document.documentElement.classList.contains("dark")).toBe(true);
  expect(color()).toBe("#1a1917");
  applyTheme("light");
  expect(document.documentElement.classList.contains("dark")).toBe(false);
  expect(color()).toBe("#fbfaf7");
  // A page without the meta is not an error.
  document.head.innerHTML = "";
  expect(() => applyTheme("dark")).not.toThrow();
});

it("keeps the choice for the next visit, and carries on where storage refuses it", () => {
  saveTheme("dark");
  expect(localStorage.getItem("bruh-theme")).toBe("dark");
  vi.spyOn(Storage.prototype, "setItem").mockImplementation(() => {
    throw new DOMException("Quota exceeded", "QuotaExceededError");
  });
  expect(() => saveTheme("light")).not.toThrow();
});
