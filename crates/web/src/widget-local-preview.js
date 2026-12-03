// A private file preview carries no web account authority and makes no requests.
(() => {
  const payload = JSON.parse(document.getElementById("widget-input").textContent);
  const frame = document.querySelector("iframe");
  const status = document.getElementById("status");
  document.getElementById("title").textContent = payload.title || "Widget preview";
  document.title = `${payload.title || "Widget"} · Preview`;
  frame.title = payload.title || "Widget preview";
  let ready = false;
  addEventListener("message", event => {
    if (event.source !== frame.contentWindow || !event.data || typeof event.data !== "object") return;
    if (event.data.type === "bruh-widget:ready") {
      ready = true;
      status.hidden = true;
      frame.setAttribute("aria-busy", "false");
      frame.contentWindow.postMessage({ type: "bruh-widget:input", data: payload.data }, "*");
    } else if (event.data.type === "bruh-widget:resize" && typeof event.data.height === "number" && Number.isFinite(event.data.height)) {
      frame.style.height = `${Math.min(1600, Math.max(120, event.data.height))}px`;
    }
  });
  document.getElementById("reload").addEventListener("click", () => location.reload());
  frame.setAttribute("aria-busy", "true");
  frame.src = `data:text/html;charset=utf-8,${encodeURIComponent(payload.frame)}`;
  setTimeout(() => {
    if (!ready) {
      status.textContent = "Widget did not respond. Use Reload widget to try again.";
      status.setAttribute("role", "alert");
    }
  }, 15000);
})();
