// Installed before the saved build. Input is structured-cloned, never emitted
// into HTML or eval'd. This bridge exposes no application or tool capabilities.
(() => {
  let resolve;
  const ready = new Promise(done => { resolve = done; });
  const bridge = { data: null, ready };
  Object.defineProperty(window, "bruhWidget", { value: bridge });
  addEventListener("message", event => {
    if (event.source !== parent || event.data?.type !== "bruh-widget:input") return;
    const data = event.data.data;
    if (!data || typeof data !== "object" || Array.isArray(data)) return;
    bridge.data = data;
    resolve(data);
    dispatchEvent(new CustomEvent("bruh-widget-input", { detail: data }));
  });
  addEventListener("DOMContentLoaded", () => {
    let previous = 0;
    let scheduled = false;
    const resize = () => {
      if (scheduled) return;
      scheduled = true;
      requestAnimationFrame(() => {
        scheduled = false;
        const height = Math.ceil(Math.max(document.body?.scrollHeight ?? 0, document.documentElement.scrollHeight));
        if (height !== previous) {
          previous = height;
          parent.postMessage({ type: "bruh-widget:resize", height }, "*");
        }
      });
    };
    new ResizeObserver(resize).observe(document.documentElement);
    if (document.body) new ResizeObserver(resize).observe(document.body);
    resize();
    parent.postMessage({ type: "bruh-widget:ready" }, "*");
  }, { once: true });
})();
