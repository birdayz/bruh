// @vitest-environment jsdom
import { afterEach, beforeEach, expect, it, vi } from "vitest";

// What the root saw of the page when it first rendered.
const seen = vi.hoisted(() => ({ dark: null as boolean | null }));
vi.mock("./Root", () => ({
  default: () => {
    seen.dark = document.documentElement.classList.contains("dark");
    return null;
  },
}));
vi.mock("./index.css", () => ({}));

beforeEach(() => {
  vi.resetModules();
  vi.stubGlobal("IS_REACT_ACT_ENVIRONMENT", false);
  localStorage.clear();
  document.documentElement.className = "";
  document.body.innerHTML = '<div id="root"></div>';
  seen.dark = null;
});
afterEach(() => vi.unstubAllGlobals());

it("applies the saved theme before the first render, whichever page the root shows", async () => {
  localStorage.setItem("bruh-theme", "dark");
  await import("./main");
  await vi.waitFor(() => expect(seen.dark).not.toBeNull());
  expect(seen.dark).toBe(true);
});

it("applies the system's theme before the first render when none is saved", async () => {
  vi.stubGlobal("matchMedia", (query: string) => ({ matches: query === "(prefers-color-scheme: dark)" }));
  await import("./main");
  await vi.waitFor(() => expect(seen.dark).not.toBeNull());
  expect(seen.dark).toBe(true);
});

it("leaves a light page light", async () => {
  localStorage.setItem("bruh-theme", "light");
  await import("./main");
  await vi.waitFor(() => expect(seen.dark).not.toBeNull());
  expect(seen.dark).toBe(false);
});
