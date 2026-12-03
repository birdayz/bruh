/** The sidebar's column, as `.app-layout` in index.css lays it out. */
export const SIDEBAR_WIDTH = 264;
/**
 * The phone layout's media query, exactly as index.css writes it; the wide
 * layout is `not all and` this. Asking the same query the stylesheet asks
 * keeps a fractional width from falling between the two.
 */
export const MOBILE_QUERY = "(max-width: 850px)";
const MOBILE_MAX_WIDTH = 850;

/**
 * Lets go of focus held outside `inside`. A touch screen's keyboard types
 * into whatever last had it, the chat's composer included: text meant for
 * the browser, a password say, must never land there.
 */
export function blurOutside(inside: Element | null | undefined): void {
  const active = document.activeElement;
  if (active instanceof HTMLElement && active !== document.body && !inside?.contains(active)) active.blur();
}

/**
 * iOS and iPadOS, which may say it is a Mac but has touch points: there a
 * keyboard comes up only from a gesture, so a focus from code focuses the
 * field and shows nothing.
 */
export function keyboardNeedsGesture(): boolean {
  if (typeof navigator === "undefined") return false;
  const platform = navigator.platform ?? "";
  return /iPhone|iPad|iPod/.test(platform) || (platform === "MacIntel" && (navigator.maxTouchPoints ?? 0) > 1);
}

/** The phone layout applies now. */
export function isMobileLayout(): boolean {
  const media = typeof matchMedia === "function" ? matchMedia(MOBILE_QUERY) : undefined;
  return typeof media?.matches === "boolean" ? media.matches : window.innerWidth <= MOBILE_MAX_WIDTH;
}
