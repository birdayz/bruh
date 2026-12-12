/**
 * Copies `text` to the clipboard and says whether it worked; never rejects.
 *
 * Browsers expose `navigator.clipboard` to secure contexts only, and a bruh
 * server on a LAN or Tailscale address is not one (loopback is). There, and
 * wherever the API refuses, the text is selected in an off-screen field and
 * copied with `execCommand`. Without the API that runs before the first
 * `await`, so it still counts as the click that asked.
 */
export async function copyText(text: string): Promise<boolean> {
  try {
    if (navigator.clipboard?.writeText) {
      await navigator.clipboard.writeText(text);
      return true;
    }
  } catch {
    // Refused, as in a frame without permission: try the older way.
  }
  return copyBySelection(text);
}

function copyBySelection(text: string): boolean {
  if (typeof document.execCommand !== "function") return false;
  const previous = document.activeElement instanceof HTMLElement ? document.activeElement : null;
  const field = document.createElement("textarea");
  field.value = text;
  field.readOnly = true;
  field.tabIndex = -1;
  field.setAttribute("aria-hidden", "true");
  // 16px keeps iOS from zooming to the field.
  field.style.cssText = "position:fixed;top:0;left:0;opacity:0;pointer-events:none;font-size:16px";
  document.body.append(field);
  try {
    field.select();
    field.setSelectionRange(0, text.length);
    return document.execCommand("copy");
  } catch {
    return false;
  } finally {
    field.remove();
    // Whoever pressed Copy keeps the keyboard where it was.
    previous?.focus({ preventScroll: true });
  }
}
