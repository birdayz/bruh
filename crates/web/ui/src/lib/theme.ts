/** The page's two looks. */
export type Theme = "light" | "dark";

const STORAGE_KEY = "bruh-theme";

/** `--background` of each look, for the browser's own chrome (the `theme-color` meta). */
const CHROME: Record<Theme, string> = { light: "#fbfaf7", dark: "#1a1917" };

/**
 * The look the page opens in: the one saved here, else the system's. Storage
 * that is switched off holds no choice, so the system's look applies.
 */
export function initialTheme(): Theme {
  let saved: string | null = null;
  try {
    saved = localStorage.getItem(STORAGE_KEY);
  } catch {
    // No storage, no saved choice.
  }
  if (saved === "light" || saved === "dark") return saved;
  // The LCARS look, which is gone, was a dark one.
  if (saved === "lcars") return "dark";
  return typeof matchMedia === "function" && matchMedia("(prefers-color-scheme: dark)").matches ? "dark" : "light";
}

/** Shows `theme`: the class on the root element every colour follows, and the browser's chrome. */
export function applyTheme(theme: Theme): void {
  document.documentElement.classList.toggle("dark", theme === "dark");
  document.querySelector('meta[name="theme-color"]')?.setAttribute("content", CHROME[theme]);
}

/** Keeps the choice for the next visit, where storage allows. */
export function saveTheme(theme: Theme): void {
  try {
    localStorage.setItem(STORAGE_KEY, theme);
  } catch {
    // Not kept; the page still shows it.
  }
}
