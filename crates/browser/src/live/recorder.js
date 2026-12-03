// The page side of repro recording (RFC 0026), installed as a preload script in
// its own sandbox: page code can neither see nor tamper with it, and it sees
// the same DOM events the page does. Every realm gets one — tabs, frames,
// cross-origin frames — so input made directly in a headful window is heard
// too, not only input forwarded from the web viewer.
//
// It reports what a human would describe — "clicked button Save", "typed
// shoes into Search" — not raw event streams. The host keeps reports only
// while a human holds control and private mode is off, so this never decides
// what is recorded; it only decides what a report says. Sensitive values never
// leave the page: password, payment and one-time-code fields report a length.
(send) => {
  if (globalThis.__bruhRecorder) return;
  globalThis.__bruhRecorder = true;
  const win = window;
  const doc = win.document;
  __SENSITIVE__
  const isTop = (() => {
    try {
      return win.top === win;
    } catch {
      return false;
    }
  })();
  const clip = (value, max) => {
    const text = String(value ?? "").replace(/\s+/g, " ").trim();
    return text.length > max ? text.slice(0, max - 1) + "…" : text;
  };
  // A password stays a password when a "show password" toggle makes it a text
  // field, so a field once seen as secret is remembered as one; and a field
  // that says it holds a password, a code or a PIN is taken at its word.
  const secrets = new WeakSet();
  const SECRET_AUTOCOMPLETE = /(^|\s)(current-password|new-password|one-time-code)(\s|$)/;
  // Unambiguous words count wherever they appear, joined to others or not
  // (`newpassword`, `otpcode`, `smsotp`); short ones that hide inside
  // ordinary words count only as words (`user_pin`, `pinCode` and `otp1` are
  // secrets, `compass`, `Passenger`, `spinner` and `hotpot` are not).
  const SECRET_NAME = new RegExp([
    "passw(or)?[dt]", "passcode", "passphrase", "pwd", "kennwort", "wachtwoord", "mot ?de ?passe",
    "contrase[n\u00f1]a", "senha", "l\u00f6senord", "salasana",
    "(otp|totp|mfa|2fa|pin|sms|verification|security|one ?time|auth) ?code", "(security|secret) ?answer",
    "pin ?(entry|number|input)",
    "\\b(pass|pin|otp|totp|mfa|2fa|secret)\\b", "\\botp", "otp\\b",
    // Payment fields are sensitiveField's, shared with the agent's own reads.
  ].join("|"));
  // Names are gathered and split as sensitiveField does (`pinCode`, `OTPCode`
  // and `otp1` become `pin code`, `otp code`, `otp 1`), and tested as written
  // too, so `OTPcode` is `otpcode`.
  const secret = (el) => {
    if (secrets.has(el)) return true;
    const autocomplete = (el.getAttribute("autocomplete") || "").toLowerCase();
    const named = fieldName(el);
    if (sensitiveField(el) || SECRET_AUTOCOMPLETE.test(autocomplete) ||
      SECRET_NAME.test(fieldWords(named)) || SECRET_NAME.test(named.toLowerCase())) {
      secrets.add(el);
      return true;
    }
    return false;
  };
  // Every password field is remembered from the moment it is one, whatever
  // it is called, so revealing it later changes nothing. An open shadow root
  // is watched once its host is added (alone or inside anything else), once
  // an event passes through it, or, for a root attached after its host was
  // added, once the human presses something: before the page hears the press
  // that would reveal a field in it. A closed shadow root is out of reach;
  // its fields fall back to `secret`.
  const watched = new WeakSet();
  const observer = new win.MutationObserver((mutations) => {
    for (const mutation of mutations) {
      if (mutation.type === "attributes") {
        if ((mutation.oldValue || "").toLowerCase() === "password") secrets.add(mutation.target);
        passwords(mutation.target);
      } else for (const node of mutation.addedNodes) passwords(node);
    }
  });
  const watch = (root) => {
    if (watched.has(root)) return;
    watched.add(root);
    observer.observe(root, { subtree: true, childList: true, attributes: true, attributeFilter: ["type"], attributeOldValue: true });
    passwords(root);
  };
  const remember = (el) => {
    if (el.tagName === "INPUT" && (el.getAttribute("type") || "").toLowerCase() === "password") secrets.add(el);
    if (el.shadowRoot) watch(el.shadowRoot);
  };
  const passwords = (root) => {
    if (root.nodeType === 1) remember(root);
    else if (root.nodeType !== 11 && root.nodeType !== 9) return;
    for (const el of root.querySelectorAll("*")) remember(el);
  };
  // Roots attached after their host was added announce nothing.
  const sweep = (root) => {
    for (const el of root.querySelectorAll("*")) {
      if (!el.shadowRoot) continue;
      watch(el.shadowRoot);
      sweep(el.shadowRoot);
    }
  };
  watch(doc);
  for (const kind of ["pointerdown", "mousedown", "touchstart", "keydown", "focusin", "input"]) {
    win.addEventListener(kind, (event) => {
      // Once per press: a click is also a mousedown, a tap also a touchstart.
      const press = kind === "keydown" ? event.key === "Enter" || event.key === " " : kind === "pointerdown";
      if (press) sweep(doc);
      for (const node of event.composedPath ? event.composedPath() : []) if (node.nodeType === 11) watch(node);
      if (kind !== "focusin" && kind !== "input") return;
      const el = elementOf(event);
      if (el && el.tagName === "INPUT") secret(el);
    }, true);
  }
  const ROLES = {
    a: "link", button: "button", select: "combobox", textarea: "textbox", img: "image",
    summary: "button", option: "option", h1: "heading", h2: "heading", h3: "heading",
    h4: "heading", h5: "heading", h6: "heading", form: "form", nav: "navigation",
    dialog: "dialog", li: "listitem", td: "cell", th: "columnheader", label: "label",
    canvas: "canvas", video: "video",
  };
  const INPUT_ROLES = {
    checkbox: "checkbox", radio: "radio", button: "button", submit: "button", reset: "button",
    image: "button", range: "slider", search: "searchbox", file: "file input", email: "textbox",
    password: "password field", number: "spinbutton", date: "date field", color: "color picker",
  };
  const roleOf = (el) => {
    const explicit = el.getAttribute("role");
    if (explicit) return explicit.split(/\s+/)[0];
    const tag = el.tagName.toLowerCase();
    if (tag === "input") return INPUT_ROLES[(el.getAttribute("type") || "text").toLowerCase()] || "textbox";
    if (tag === "a" && !el.hasAttribute("href")) return "a";
    if (ROLES[tag]) return ROLES[tag];
    return el.isContentEditable ? "textbox" : tag;
  };
  const nameOf = (el) => {
    const aria = el.getAttribute("aria-label");
    if (aria) return aria;
    const by = el.getAttribute("aria-labelledby");
    if (by) {
      const text = by.split(/\s+/).map((id) => doc.getElementById(id)?.textContent || "").join(" ");
      if (text.trim()) return text;
    }
    if (el.labels && el.labels.length) return [...el.labels].map((l) => l.textContent).join(" ");
    const attr = el.getAttribute("alt") || el.getAttribute("title") || el.getAttribute("placeholder");
    if (attr) return attr;
    const tag = el.tagName.toLowerCase();
    const type = (el.getAttribute("type") || "").toLowerCase();
    if (tag === "input" && ["button", "submit", "reset"].includes(type)) return el.value;
    if (["input", "textarea", "select"].includes(tag)) return el.getAttribute("name") || "";
    return safeText(el);
  };
  const escape = (value) => (win.CSS && win.CSS.escape ? win.CSS.escape(value) : value);
  // A selector that finds this element alone, so a repro can click it again:
  // the first of its id, a test id, its name, label, link, title or
  // placeholder that is unique where it lives; else a short path from the
  // nearest ancestor with an id. Never longer than the host keeps.
  const SELECTOR_MAX = 200;
  const unique = (root, selector) => {
    try {
      return selector.length <= SELECTOR_MAX && root.querySelectorAll(selector).length === 1;
    } catch {
      return false;
    }
  };
  const selectorOf = (el) => {
    const root = el.getRootNode ? el.getRootNode() : doc;
    const tag = el.tagName.toLowerCase();
    const byId = el.id ? `${tag}#${escape(el.id)}` : null;
    if (byId && unique(root, byId)) return byId;
    const names = ["data-testid", "data-test", "data-qa", "name", "aria-label", ...(tag === "a" ? ["href"] : []), "title", "placeholder"];
    for (const name of names) {
      const value = el.getAttribute(name);
      // Exactly as written, or not at all: a value with odd whitespace is
      // one a selector would have to escape past reading.
      if (!value || value.length > 120 || /[^\S ]| {2}/.test(value)) continue;
      const selector = `${tag}[${name}="${value.replace(/["\\]/g, "\\$&")}"]`;
      if (unique(root, selector)) return selector;
    }
    const classed = tag + [...el.classList].slice(0, 2).map((c) => "." + escape(c)).join("");
    if (classed !== tag && unique(root, classed)) return classed;
    const steps = [];
    for (let node = el; node && node.nodeType === 1 && steps.length < 6; node = node.parentElement) {
      if (node !== el && node.id) {
        steps.unshift(`#${escape(node.id)}`);
        break;
      }
      const parent = node.parentElement;
      const alike = parent ? [...parent.children].filter((c) => c.tagName === node.tagName) : [node];
      const name = node.tagName.toLowerCase();
      steps.unshift(alike.length > 1 ? `${name}:nth-of-type(${alike.indexOf(node) + 1})` : name);
    }
    const path = steps.join(" > ");
    if (unique(root, path)) return path;
    return byId || classed;
  };
  const describe = (el) => {
    const role = roleOf(el);
    const name = clip(nameOf(el), 80);
    return { target: name ? `${role} "${name}"` : role, selector: selectorOf(el) };
  };
  const ACTIONABLE =
    'a[href],button,input,select,textarea,summary,label,[role=button],[role=link],[role=checkbox],' +
    "[role=radio],[role=tab],[role=menuitem],[role=option],[role=switch],[role=combobox]," +
    '[contenteditable=""],[contenteditable=true],[onclick]';
  const actionable = (el) => (el.closest && el.closest(ACTIONABLE)) || el;
  // What a click was on: a control, or something the page made clickable
  // (the outermost element the pointer cursor runs through); `null` when it
  // was on the page itself.
  const cursorOf = (el) => {
    try {
      return win.getComputedStyle(el).cursor;
    } catch {
      return "";
    }
  };
  const clicked = (el) => {
    const control = el.closest && el.closest(ACTIONABLE);
    if (control) return control;
    if (cursorOf(el) !== "pointer") return null;
    let top = el;
    for (let i = 0; i < 10 && top.parentElement && cursorOf(top.parentElement) === "pointer"; i++) top = top.parentElement;
    return top;
  };
  const textOf = (el) => clip(safeText(el), 80);
  // A heading that says where on the page something is: the container's own
  // first heading, else the last one before it, in the page's main content
  // when it has some.
  const headingOf = (el) => {
    const scope = (el.closest && el.closest("main, [role=main]")) || (el.getRootNode ? el.getRootNode() : doc);
    let before = null;
    for (const heading of scope.querySelectorAll("h1, h2, h3, h4, h5, h6, [role=heading]")) {
      if (heading !== el && el.contains(heading)) return textOf(heading);
      if (heading.contains(el)) return "";
      if (heading.compareDocumentPosition(el) & 4) before = heading;
      else break;
    }
    return before ? textOf(before) : "";
  };
  // Not a control: what it is, if it is short enough to say (a heading, an
  // image, a line of text), else where on the page it was. A container's
  // text is everything in it, and says nothing.
  const placeOf = (el) => {
    const tag = el.tagName.toLowerCase();
    const role = roleOf(el);
    const name = String(nameOf(el) || "").replace(/\s+/g, " ").trim();
    if (name && name.length <= 60) {
      return { target: `${role === tag ? "text" : role} "${name}"`, selector: selectorOf(el) };
    }
    const heading = headingOf(el);
    return { target: heading ? `the page under heading "${heading}"` : "the page", selector: selectorOf(el) };
  };
  const elementOf = (event) => {
    let node = event.composedPath ? event.composedPath()[0] : event.target;
    while (node && node.nodeType !== 1) node = node.parentNode;
    return node || null;
  };
  const post = (report) => {
    try {
      send(JSON.stringify({ ...report, url: win.location.href, top: isTop }));
    } catch {}
  };

  // Enter in a form clicks its default button for it (no pointer, `detail`
  // 0): the Enter is already told, and the submit follows.
  let entered = -Infinity;
  for (const kind of ["click", "dblclick", "contextmenu"]) {
    win.addEventListener(kind, (event) => {
      if (!event.isTrusted) return;
      if (kind === "click" && event.detail === 0 && performance.now() - entered < 250) return;
      const el = elementOf(event);
      if (!el) return;
      const on = clicked(el);
      post({ kind, ...(on ? describe(on) : placeOf(el)), x: Math.round(event.clientX), y: Math.round(event.clientY) });
    }, true);
  }

  // Typing is reported once it pauses, as the value the field then holds.
  const typing = new Map();
  const valueOf = (el) => {
    if (secret(el)) return { sensitive: true, length: String(el.value ?? el.innerText ?? "").length };
    if (el.isContentEditable) return { value: clip(el.innerText, 200) };
    if (el.tagName === "SELECT") return { value: clip([...el.selectedOptions].map((o) => o.text).join(", "), 200) };
    const type = (el.getAttribute("type") || "").toLowerCase();
    if (type === "checkbox" || type === "radio") return { checked: !!el.checked };
    if (type === "file") return { value: clip([...(el.files || [])].map((f) => f.name).join(", "), 200) };
    return { value: clip(el.value, 200) };
  };
  const flush = (el) => {
    if (!typing.has(el)) return;
    clearTimeout(typing.get(el));
    typing.delete(el);
    post({ kind: "input", ...describe(el), ...valueOf(el) });
  };
  const flushWithin = (root) => {
    for (const el of [...typing.keys()]) if (!root || root === el || root.contains(el)) flush(el);
  };
  const fieldOf = (el) => (el.closest && el.closest("input,textarea,select,[contenteditable]")) || el;
  const CHOICES = ["checkbox", "radio", "file", "range", "date", "color", "time", "month", "week"];
  const choice = (el) => el.tagName === "SELECT" || CHOICES.includes((el.getAttribute("type") || "").toLowerCase());
  win.addEventListener("input", (event) => {
    if (!event.isTrusted) return;
    const el = elementOf(event);
    if (!el) return;
    const field = fieldOf(el);
    if (choice(field)) return;
    clearTimeout(typing.get(field));
    typing.set(field, setTimeout(() => flush(field), 800));
  }, true);
  win.addEventListener("change", (event) => {
    if (!event.isTrusted) return;
    const el = elementOf(event);
    if (!el) return;
    if (typing.has(el)) return flush(el);
    if (choice(el)) post({ kind: "change", ...describe(el), ...valueOf(el) });
  }, true);
  win.addEventListener("blur", (event) => {
    const el = elementOf(event);
    if (el) flushWithin(el);
  }, true);
  win.addEventListener("pagehide", () => flushWithin(null), true);

  // Only keys that mean something on their own; ordinary typing is the value.
  const SPECIAL = new Set(["Enter", "Escape", "Tab", "Delete", "PageUp", "PageDown", "Home", "End",
    "F1", "F2", "F3", "F4", "F5", "F6", "F7", "F8", "F9", "F10", "F11", "F12"]);
  win.addEventListener("keydown", (event) => {
    if (!event.isTrusted || event.repeat) return;
    const chord = event.ctrlKey || event.metaKey || event.altKey;
    if (!SPECIAL.has(event.key) && !(chord && event.key.length === 1)) return;
    const el = elementOf(event);
    // The value typed so far belongs before the Enter that submits it.
    if (el) flushWithin(fieldOf(el));
    const parts = [];
    if (event.ctrlKey) parts.push("Ctrl");
    if (event.altKey) parts.push("Alt");
    if (event.metaKey) parts.push("Meta");
    if (event.shiftKey) parts.push("Shift");
    parts.push(event.key.length === 1 ? event.key.toUpperCase() : event.key);
    if (event.key === "Enter") entered = performance.now();
    const where = el && el !== doc.body && el !== doc.documentElement ? describe(actionable(el)) : {};
    post({ kind: "key", key: parts.join("+"), ...where });
  }, true);

  win.addEventListener("submit", (event) => {
    const form = event.target;
    if (!form || form.nodeType !== 1) return;
    flushWithin(form);
    post({ kind: "submit", ...describe(form) });
  }, true);

  // Scrolling is reported where it came to rest.
  let resting = null;
  let scroller = null;
  win.addEventListener("scroll", (event) => {
    if (!event.isTrusted) return;
    const node = event.target;
    scroller = node && node.nodeType === 1 ? node : null;
    clearTimeout(resting);
    resting = setTimeout(() => {
      const el = scroller;
      if (el) post({ kind: "scroll", ...describe(el), x: Math.round(el.scrollLeft), y: Math.round(el.scrollTop) });
      else post({ kind: "scroll", x: Math.round(win.scrollX), y: Math.round(win.scrollY) });
    }, 500);
  }, true);
}
