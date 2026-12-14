// Run in the tool sandbox. A wheel sent to a child process can move a list
// inside the frame but cannot always scroll past the frame into its parent.
(x, y, dx, dy) => {
  // Find the first scroll container that can move, or a boundary that stops
  // chaining. Check before the wheel moves it: hitting the end is one turn,
  // scrolling the containing page is the next one.
  const scroller = (el, dx, dy) => {
    for (let n = el; n?.nodeType === 1; n = n.parentElement || n.getRootNode().host) {
      const doc = n.ownerDocument;
      const root = n === doc.scrollingElement;
      const style = doc.defaultView.getComputedStyle(n);
      const axis = (delta, overflow, stop, pos, extent, client) => {
        if (!delta || !(root || /^(auto|scroll|overlay)$/.test(overflow))) return false;
        if (stop === 'contain' || stop === 'none') return true;
        if (root && /^(hidden|clip)$/.test(overflow)) return false;
        return delta < 0 ? pos > 0 : pos + client < extent;
      };
      if (axis(dy, style.overflowY, style.overscrollBehaviorY, n.scrollTop, n.scrollHeight, n.clientHeight) ||
          axis(dx, style.overflowX, style.overscrollBehaviorX, n.scrollLeft, n.scrollWidth, n.clientWidth)) return n;
    }
    return null;
  };
  if (x === undefined) {
    globalThis.__bruhWheelEnd?.();
    let pass = null;
    const hear = e => {
      if (!e.isTrusted) return;
      const target = e.composedPath()[0];
      if (target?.nodeType === 1 && !scroller(target, e.deltaX, e.deltaY)) pass = e;
    };
    window.addEventListener('wheel', hear, { capture: true, passive: true, once: true });
    globalThis.__bruhWheelEnd = () => {
      window.removeEventListener('wheel', hear, true);
      delete globalThis.__bruhWheelEnd;
      return !!pass && !pass.defaultPrevented;
    };
    return true;
  }
  // The child left the wheel unused. Move a containing scroller directly:
  // dispatching a second wheel could run a page handler twice.
  let el = document.elementFromPoint(x, y);
  for (let depth = 0; el && depth < 20; depth++) {
    const inner = el.shadowRoot?.elementFromPoint(x, y);
    if (!inner || inner === el) break;
    el = inner;
  }
  const outer = scroller(el, dx, dy);
  if (!outer) return true;
  outer.scrollBy({ left: dx, top: dy, behavior: 'instant' });
  return false;
}
