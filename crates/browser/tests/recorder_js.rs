//! The live viewer's scripts for a page, run in QuickJS against a small
//! stand-in for one. The page recorder (`src/live/recorder.js`, as a
//! watchable browser installs it): which fields report only a length, that a
//! password stays one however it is revealed — before its first focus, after
//! being added late, or inside a shadow root — and that the click Enter makes
//! on a form's default button is not a second step. The sensitive-field test
//! the recorder shares with the agent's own reads (`sensitiveField`,
//! `safeText`). And the question asked after a click, whether focus is
//! somewhere to type.
//!
//! The stand-in keeps what these rules lean on real: mutation records
//! delivered after the task that caused them, observers that see only the
//! tree they observe and never into a shadow root, events whose path runs
//! through shadow roots to the window, timers that run when the test says the
//! human paused, and a clock (`performance.now()`) that moves only when the
//! test moves it. `tests/live_firefox.rs` checks a few of these against a
//! real Firefox: passwords revealed after and before their first focus, one
//! the page adds late, an autocomplete hint, a `user_pin` name, and where a
//! click leaves focus. Shadow roots and the other names run only here.

// The payment test's field list is one `json!` literal, a name per term.
#![recursion_limit = "512"]
#![cfg(unix)]

use rquickjs::{Context, Promise, Runtime};
use serde_json::{Value, json};

/// A page as far as the recorder reaches into it.
const PAGE: &str = r#"
globalThis.window = globalThis;
globalThis.top = globalThis;
globalThis.location = { href: "https://shop.test/account" };
globalThis.reports = [];

// The typing pause: run when the test says the human paused.
const timers = new Map();
let timerIds = 0;
globalThis.setTimeout = (fn) => {
  timers.set(++timerIds, fn);
  return timerIds;
};
globalThis.clearTimeout = (id) => timers.delete(id);
globalThis.paused = () => {
  for (const [id, fn] of [...timers]) {
    timers.delete(id);
    fn();
  }
};
// A clock the test moves: `performance.now()` is what the recorder reads.
let now = 0;
Object.defineProperty(globalThis, "performance", {
  value: { now: () => now },
  configurable: true,
  writable: true,
});
globalThis.wait = (ms) => {
  now += ms;
};

// Mutation records go to observers watching the tree they happened in — a
// shadow root's tree ends at the root — and arrive after the current task.
const observers = [];
let delivering = false;
const inside = (node, root, subtree) =>
  node === root || (subtree && !!node.parentNode && inside(node.parentNode, root, subtree));
const record = (change) => {
  for (const observer of observers) {
    const wants = observer.targets.find(({ root, options }) =>
      inside(change.target, root, options.subtree) &&
      (change.type === "childList"
        ? options.childList
        : !options.attributeFilter || options.attributeFilter.includes(change.attributeName)));
    if (!wants) continue;
    observer.records.push({ ...change, oldValue: wants.options.attributeOldValue ? change.oldValue : null });
    if (!delivering) {
      delivering = true;
      Promise.resolve().then(() => {
        delivering = false;
        for (const o of observers) {
          const records = o.records.splice(0);
          if (records.length) o.callback(records, o);
        }
      });
    }
  }
};
globalThis.MutationObserver = class {
  constructor(callback) {
    this.callback = callback;
    this.records = [];
    this.targets = [];
    observers.push(this);
  }
  observe(root, options) {
    this.targets.push({ root, options });
  }
};

class Node {
  constructor(nodeType) {
    this.nodeType = nodeType;
    this.parentNode = null;
    this.childNodes = [];
  }
  append(...nodes) {
    for (const node of nodes) {
      node.parentNode = this;
      this.childNodes.push(node);
      record({ type: "childList", target: this, addedNodes: [node] });
    }
  }
  *all() {
    for (const child of this.childNodes) {
      yield child;
      yield* child.all();
    }
  }
  querySelectorAll(selector) {
    return [...this.all()].filter((n) => n.nodeType === 1 && matches(n, selector));
  }
  contains(node) {
    for (let n = node; n; n = n.parentNode) if (n === this) return true;
    return false;
  }
  get parentElement() {
    return this.parentNode && this.parentNode.nodeType === 1 ? this.parentNode : null;
  }
  get children() {
    return this.childNodes.filter((n) => n.nodeType === 1);
  }
  getRootNode() {
    let node = this;
    while (node.parentNode) node = node.parentNode;
    return node;
  }
  // Only whether `other` comes after this node in its tree (4) or not (2).
  compareDocumentPosition(other) {
    const order = [this.getRootNode(), ...this.getRootNode().all()];
    return order.indexOf(other) > order.indexOf(this) ? 4 : 2;
  }
}
// The selectors the recorder writes and asks: comma lists of `>` chains of
// `tag#id.class[attr="value" i]:nth-of-type(n)`. Anything else throws, to be
// added here.
const outside = (text, separator) => {
  const parts = [];
  let depth = 0, quoted = false, part = "";
  for (let i = 0; i < text.length; i++) {
    const c = text[i];
    if (c === "\\") { part += c + text[++i]; continue; }
    if (c === '"') quoted = !quoted;
    else if (!quoted && (c === "[" || c === "(")) depth++;
    else if (!quoted && (c === "]" || c === ")")) depth--;
    if (!quoted && depth === 0 && text.startsWith(separator, i)) {
      parts.push(part);
      part = "";
      i += separator.length - 1;
      continue;
    }
    part += c;
  }
  return [...parts, part].map((p) => p.trim());
};
const unescape = (text) => text.replace(/\\(.)/g, "$1");
const compound = (text) => {
  let rest = text;
  const take = (re) => {
    const m = rest.match(re);
    if (m) rest = rest.slice(m[0].length);
    return m;
  };
  const tests = [];
  let m = take(/^(\*|[a-z][a-z0-9-]*)/i);
  const tag = m && m[1] !== "*" ? m[1].toLowerCase() : null;
  if (tag) tests.push((el) => el.tagName.toLowerCase() === tag);
  while (rest) {
    if ((m = take(/^#((?:\\.|[^\\.#\[:])+)/))) {
      const id = unescape(m[1]);
      tests.push((el) => el.id === id);
    } else if ((m = take(/^\.((?:\\.|[^\\.#\[:])+)/))) {
      const name = unescape(m[1]);
      tests.push((el) => el.classList.includes(name));
    } else if ((m = take(/^\[([a-z-]+)(?:=(?:"((?:\\.|[^"\\])*)"|([^\]\s]*))(\s+i)?)?\]/i))) {
      const [, name, quotedValue, bare, ci] = m;
      const value = quotedValue !== undefined ? unescape(quotedValue) : bare;
      const fold = (v) => (ci ? String(v).toLowerCase() : v);
      tests.push((el) => el.hasAttribute(name) && (value === undefined || fold(el.getAttribute(name)) === fold(value)));
    } else if ((m = take(/^:nth-of-type\((\d+)\)/))) {
      const n = Number(m[1]);
      tests.push((el) => {
        const alike = el.parentElement ? el.parentElement.children.filter((c) => c.tagName === el.tagName) : [el];
        return alike.indexOf(el) + 1 === n;
      });
    } else throw new Error(`the stand-in cannot match ${text}`);
  }
  return (el) => tests.every((test) => test(el));
};
const matches = (el, selector) =>
  outside(selector, ",").some((chain) => {
    const steps = outside(chain, ">").map(compound);
    let node = el;
    for (let i = steps.length - 1; i >= 0; i--) {
      if (!node || node.nodeType !== 1 || !steps[i](node)) return false;
      node = i > 0 ? node.parentElement : node;
    }
    return true;
  });
class Element extends Node {
  constructor(tag, attributes = {}, text = "") {
    super(1);
    this.tagName = tag.toUpperCase();
    this.attributes = new Map(Object.entries(attributes));
    this.textContent = text;
    this.value = "";
    this.labels = [];
    this.classList = [];
    this.shadowRoot = null;
    this.isContentEditable = false;
    this.disabled = false;
    this.readOnly = false;
  }
  get id() {
    return this.getAttribute("id") || "";
  }
  get innerText() {
    return this.textContent;
  }
  getAttribute(name) {
    return this.attributes.has(name) ? this.attributes.get(name) : null;
  }
  hasAttribute(name) {
    return this.attributes.has(name);
  }
  setAttribute(name, value) {
    const oldValue = this.getAttribute(name);
    this.attributes.set(name, String(value));
    record({ type: "attributes", target: this, attributeName: name, oldValue });
  }
  attachShadow() {
    this.shadowRoot = new ShadowRoot(this);
    return this.shadowRoot;
  }
  closest(selector) {
    for (let n = this; n && n.nodeType === 1; n = n.parentNode) if (matches(n, selector)) return n;
    return null;
  }
}
class ShadowRoot extends Node {
  constructor(host) {
    super(11);
    this.host = host;
    this.activeElement = null;
  }
}
class Document extends Node {
  constructor() {
    super(9);
    this.documentElement = new Element("html");
    this.body = new Element("body");
    this.append(this.documentElement);
    this.documentElement.append(this.body);
    this.activeElement = this.body;
  }
  getElementById(id) {
    return this.querySelectorAll("*").find((el) => el.id === id) || null;
  }
}
globalThis.Element = Element;
globalThis.document = new Document();
// The pointer cursor a page gives what it makes clickable, inherited.
globalThis.getComputedStyle = (el) => {
  for (let n = el; n && n.nodeType === 1; n = n.parentNode) {
    if (n.hasAttribute("cursor")) return { cursor: n.getAttribute("cursor") };
  }
  return { cursor: "auto" };
};

// Events the human causes: up through every shadow root and its host to the
// window, seen there as coming from the outermost host.
const listeners = {};
globalThis.addEventListener = (type, listener) => (listeners[type] ||= []).push(listener);
globalThis.dispatch = (type, target, extra = {}) => {
  const path = [];
  let outer = target;
  for (let node = target; node; node = node.nodeType === 11 ? node.host : node.parentNode) {
    path.push(node);
    if (node.nodeType === 11) outer = node.host;
  }
  path.push(window);
  const event = { type, isTrusted: true, target: outer, composedPath: () => path, clientX: 1, clientY: 1, ...extra };
  for (const listener of listeners[type] || []) listener(event);
};
// The turns after a task: mutation records are delivered in them.
globalThis.settle = async () => {
  for (let turn = 0; turn < 10; turn++) await null;
};
// Focus a field, type into it, pause: what the recorder said about it.
globalThis.type = async (el, text) => {
  dispatch("focusin", el);
  await settle();
  el.value = text;
  dispatch("input", el);
  await settle();
  paused();
  const said = reports.filter((r) => r.kind === "input" && r.selector === `input#${el.id}`).pop();
  if (!said) throw new Error(`nothing was reported for ${el.id}`);
  return said.sensitive ? { length: said.length } : { value: said.value };
};
// Press a button as a human does: pointer down in one task, the click (and
// whatever the page does on it) in the next.
globalThis.press = async (button, onClick) => {
  dispatch("pointerdown", button);
  dispatch("mousedown", button);
  await settle();
  dispatch("click", button, { detail: 1 });
  onClick();
  await settle();
};
// The same press from the keyboard: a key that activates what has focus.
globalThis.pressKey = async (button, key, onClick) => {
  dispatch("keydown", button, { key });
  await settle();
  // A click the keyboard made has no pointer: `detail` 0.
  dispatch("click", button, { detail: 0 });
  onClick();
  await settle();
};
globalThis.field = (id, attributes = {}) => new Element("input", { id, type: "text", ...attributes });
"#;

/// Load a page, install the recorder in it, run `scenario` (an async
/// function body that may set up the page first, via `before`), and return
/// what it returned along with every report.
fn run(before: &str, scenario: &str) -> (Value, String) {
    let runtime = Runtime::new().unwrap();
    let context = Context::full(&runtime).unwrap();
    context.with(|ctx| {
        ctx.eval::<(), _>(PAGE).unwrap();
        ctx.eval::<(), _>(before).unwrap();
        let recorder = bruh_browser::testing::recorder_script();
        ctx.eval::<(), _>(format!(
            "({recorder})((text) => reports.push(JSON.parse(text)))"
        ))
        .unwrap();
        let script = format!(
            "(async () => {{ {scenario} }})().then((out) => JSON.stringify([out, reports]))"
        );
        let promise: Promise = ctx.eval(script).unwrap();
        let out: String = promise
            .finish()
            .unwrap_or_else(|error| panic!("the scenario failed: {error} {:?}", ctx.catch()));
        let [out, reports]: [Value; 2] = serde_json::from_str(&out).unwrap();
        (out, reports.to_string())
    })
}

/// The value of `body`, a function body, run on the stand-in page with no
/// recorder installed.
fn on_page(body: &str) -> Value {
    let runtime = Runtime::new().unwrap();
    let context = Context::full(&runtime).unwrap();
    context.with(|ctx| {
        ctx.eval::<(), _>(PAGE).unwrap();
        let out: String = ctx
            .eval(format!("JSON.stringify((() => {{ {body} }})())"))
            .unwrap_or_else(|error| panic!("the script failed: {error} {:?}", ctx.catch()));
        serde_json::from_str(&out).unwrap()
    })
}

/// What each field says it holds, through its `name` unless given whole.
/// Secrets report a length; ordinary fields their value.
#[test]
fn fields_named_for_a_secret_report_only_a_length() {
    let named = |name: &str| (name.to_string(), json!({ "name": name }));
    let labelled = |label: &str| (label.to_string(), json!({ "aria-label": label }));
    let mut secrets: Vec<(String, Value)> = [
        "newpassword",
        "confirmpassword",
        "password1",
        "otpcode",
        "otp1",
        "smsotp",
        "verificationcode",
        "securityanswer",
        "user_pin",
        "pinCode",
        // Split as words: an acronym before a word, a letter before a digit.
        "OTPCode",
        "MFACode",
        "PINEntry",
        "pin2",
        // Or read as written: an acronym run into the word after it.
        "OTPcode",
        "PINcode",
        "MFAcode",
        "TOTPcode",
        "OTPinput",
        "SMScode",
        "PINentry",
        // Payment fields, numbered or dotted as forms number them.
        "cvv2",
        "cardNumber1",
        "creditCard2",
        "card.number",
        "CVVCode",
        "expiryDate1",
        "cardnumber",
        "PINnumber",
    ]
    .into_iter()
    .map(named)
    .collect();
    secrets.push(labelled("Mot de passe"));
    secrets.push((
        "one-time-code".into(),
        json!({ "name": "code", "autocomplete": "one-time-code" }),
    ));
    let mut ordinary: Vec<(String, Value)> =
        // A card term runs on into an ordinary word: not a card field.
        ["compass", "spinner", "hotpot", "shippingNumber", "Spinach", "discardNotes", "cardNotes", "scorecard"]
            .into_iter()
            .map(named)
            .collect();
    ordinary.extend(["Passenger", "Promo code", "Zip code", "Gift card note"].map(labelled));

    let fields: serde_json::Map<String, Value> = secrets.iter().chain(&ordinary).cloned().collect();
    let (out, _) = run(
        "",
        &format!(
            r#"
            const fields = {};
            const said = {{}};
            let n = 0;
            for (const [label, attributes] of Object.entries(fields)) {{
              const el = field(`f${{n++}}`, attributes);
              document.body.append(el);
              await settle();
              said[label] = await type(el, "4711");
            }}
            return said;
        "#,
            Value::Object(fields)
        ),
    );
    for (secret, _) in &secrets {
        assert_eq!(out[secret], json!({ "length": 4 }), "{secret}: {out}");
    }
    for (plain, _) in &ordinary {
        assert_eq!(out[plain], json!({ "value": "4711" }), "{plain}: {out}");
    }
}

/// A password on the page when it loads, revealed before anyone focuses it.
#[test]
fn a_password_revealed_before_its_first_focus_stays_secret() {
    let (out, reports) = run(
        r#"document.body.append(field("entry", { type: "password" }));"#,
        r#"
        const entry = document.getElementById("entry");
        entry.setAttribute("type", "text");
        await settle();
        return await type(entry, "hunter2");
    "#,
    );
    assert_eq!(out, json!({ "length": 7 }));
    assert!(!reports.contains("hunter2"), "{reports}");
}

/// A password the page adds after it loaded, revealed before its first focus.
#[test]
fn a_password_added_later_and_revealed_stays_secret() {
    let (out, reports) = run(
        "",
        r#"
        const late = field("late", { type: "password" });
        document.body.append(late);
        await settle();
        late.setAttribute("type", "text");
        await settle();
        return await type(late, "hunter2");
    "#,
    );
    assert_eq!(out, json!({ "length": 7 }));
    assert!(!reports.contains("hunter2"), "{reports}");
}

/// Added and revealed in one task: by the time anything is told, the field
/// is a text field, and only the change it went through says otherwise.
#[test]
fn a_password_added_and_revealed_at_once_stays_secret() {
    let (out, reports) = run(
        "",
        r#"
        const late = field("late", { type: "password" });
        document.body.append(late);
        late.setAttribute("type", "text");
        await settle();
        return await type(late, "hunter2");
    "#,
    );
    assert_eq!(out, json!({ "length": 7 }));
    assert!(!reports.contains("hunter2"), "{reports}");
}

/// A web component that builds its shadow root once on the page, with a
/// "show password" toggle inside it: nothing outside sees into the root
/// until the human's press passes through it, before the reveal.
#[test]
fn a_password_in_a_shadow_root_stays_secret_once_a_press_passes_through() {
    let (out, reports) = run(
        "",
        r#"
        const host = new Element("x-login");
        document.body.append(host);
        await settle();
        const root = host.attachShadow({ mode: "open" });
        const entry = field("entry", { type: "password" });
        const show = new Element("button", {}, "Show");
        root.append(entry, show);
        await settle();
        await press(show, () => entry.setAttribute("type", "text"));
        return await type(entry, "hunter2");
    "#,
    );
    assert_eq!(out, json!({ "length": 7 }));
    assert!(!reports.contains("hunter2"), "{reports}");
}

/// A component added with its shadow root already built: its password is
/// known from the moment it arrives, so a reveal by script, with no event
/// through the root, changes nothing.
#[test]
fn a_password_in_a_shadow_root_added_with_its_host_stays_secret() {
    let (out, reports) = run(
        "",
        r#"
        const host = new Element("x-login");
        const entry = field("entry", { type: "password" });
        host.attachShadow({ mode: "open" }).append(entry);
        document.body.append(host);
        await settle();
        entry.setAttribute("type", "text");
        await settle();
        return await type(entry, "hunter2");
    "#,
    );
    assert_eq!(out, json!({ "length": 7 }));
    assert!(!reports.contains("hunter2"), "{reports}");
}

/// The same component inside a wrapper the page adds: nested, its root is
/// known all the same, and a reveal by script changes nothing.
#[test]
fn a_password_in_a_shadow_root_nested_in_an_added_wrapper_stays_secret() {
    let (out, reports) = run(
        "",
        r#"
        const wrapper = new Element("div");
        const host = new Element("x-login");
        const entry = field("entry", { type: "password" });
        host.attachShadow({ mode: "open" }).append(entry);
        wrapper.append(host);
        document.body.append(wrapper);
        await settle();
        entry.setAttribute("type", "text");
        await settle();
        return await type(entry, "hunter2");
    "#,
    );
    assert_eq!(out, json!({ "length": 7 }));
    assert!(!reports.contains("hunter2"), "{reports}");
}

/// A component that builds its shadow root after it is on the page, revealed
/// by a "show password" button outside it: the press, by pointer or by key,
/// finds the root before the page hears it.
#[test]
fn a_password_in_a_late_shadow_root_stays_secret_once_anything_is_pressed() {
    for press in [
        "press(show, reveal)",
        "pressKey(show, \"Enter\", reveal)",
        "pressKey(show, \" \", reveal)",
    ] {
        let (out, reports) = run(
            "",
            &format!(
                r#"
                const host = new Element("x-login");
                const show = new Element("button", {{}}, "Show");
                document.body.append(host, show);
                await settle();
                const entry = field("entry", {{ type: "password" }});
                host.attachShadow({{ mode: "open" }}).append(entry);
                await settle();
                const reveal = () => entry.setAttribute("type", "text");
                await {press};
                return await type(entry, "hunter2");
            "#
            ),
        );
        assert_eq!(out, json!({ "length": 7 }), "{press}");
        assert!(!reports.contains("hunter2"), "{press}: {reports}");
    }
}

/// The stand-in is not lenient: an ordinary field in a shadow root, which
/// nothing marks secret, reports its value.
#[test]
fn an_ordinary_field_in_a_shadow_root_reports_its_value() {
    let (out, _) = run(
        "",
        r#"
        const host = new Element("x-search");
        const query = field("query", { name: "q" });
        host.attachShadow({ mode: "open" }).append(query);
        document.body.append(host);
        await settle();
        return await type(query, "shoes");
    "#,
    );
    assert_eq!(out, json!({ "value": "shoes" }));
}

/// Enter in a form makes the browser click its default button, with no
/// pointer (`detail` 0): the Enter is told, and that click is not a second
/// step. A button pressed with Space (which is not told), a real click just
/// after an Enter, or a pointerless click long after one is still a click.
#[test]
fn the_click_enter_makes_in_a_form_is_not_a_second_step() {
    let (out, _) = run(
        "",
        r#"
        const query = field("query", { name: "q" });
        const go = new Element("button", {}, "Go");
        document.body.append(query, go);
        await settle();
        const told = () => {
          const said = reports
            .filter((r) => r.kind === "click" || r.kind === "key")
            .map((r) => (r.kind === "key" ? r.key : r.target));
          reports.length = 0;
          return said;
        };
        dispatch("keydown", query, { key: "Enter" });
        wait(5);
        dispatch("click", go, { detail: 0 });
        const enter = told();
        wait(1000);
        dispatch("keydown", go, { key: " " });
        dispatch("click", go, { detail: 0 });
        const space = told();
        dispatch("keydown", query, { key: "Enter" });
        wait(5);
        dispatch("click", go, { detail: 1 });
        const pointer = told();
        wait(1000);
        dispatch("keydown", query, { key: "Enter" });
        wait(300);
        dispatch("click", go, { detail: 0 });
        const later = told();
        return { enter, space, pointer, later };
    "#,
    );
    assert_eq!(
        out,
        json!({
            "enter": ["Enter"],
            "space": ["button \"Go\""],
            "pointer": ["Enter", "button \"Go\""],
            "later": ["Enter", "button \"Go\""],
        })
    );
}

/// What the agent's own reads of a page hold back (`sensitiveField`, which
/// the recorder shares): payment fields however a form names them — split as
/// forms join words (`cardNumber1`, `CVVCode`, `card.number`), or read as
/// written (`cardnumber`) — by name, label, placeholder or autocomplete hint.
/// A word that merely contains a payment term, or one a term runs on into,
/// is no payment field.
#[test]
fn payment_fields_are_sensitive_to_the_agents_reads_however_a_form_names_them() {
    let sensitive: Value = json!({
        "cvv2": { "name": "cvv2" },
        "cardNumber1": { "name": "cardNumber1" },
        "creditCard2": { "name": "creditCard2" },
        "card.number": { "name": "card.number" },
        "CVVCode": { "name": "CVVCode" },
        "cardnumber": { "name": "cardnumber" },
        // An acronym run into a word: split, it would be `car dnumber`.
        "CARDnumber": { "name": "CARDnumber" },
        "CARDno": { "name": "CARDno" },
        "CARDname": { "name": "CARDname" },
        "EXPIRYdate": { "name": "EXPIRYdate" },
        "CVVcode": { "name": "CVVcode" },
        // Joined as old forms join them, read as written.
        "cardholdername": { "name": "cardholdername" },
        "billingcardname": { "name": "billingcardname" },
        "custcardnum": { "name": "custcardnum" },
        "ccexpirydate": { "name": "ccexpirydate" },
        "paymentcvc": { "name": "paymentcvc" },
        "ccNumber": { "name": "ccNumber" },
        "ccnum": { "name": "ccnum" },
        "ccnumberconfirm": { "name": "ccnumberconfirm" },
        "cvn": { "name": "cvn" },
        "cardNum": { "name": "cardNum" },
        "card[number]": { "name": "card[number]" },
        // One name for each term of the rule, caught by that term alone.
        "giftcardexpiry": { "name": "giftcardexpiry" },
        "giftcardverification": { "name": "giftcardverification" },
        "giftcardsecurity": { "name": "giftcardsecurity" },
        "mycreditcard": { "name": "mycreditcard" },
        "mydebitcard": { "name": "mydebitcard" },
        "txtsecuritycode": { "name": "txtsecuritycode" },
        "ccexpirationdate": { "name": "ccexpirationdate" },
        "cardcvv": { "name": "cardcvv" },
        "billingcvn": { "name": "billingcvn" },
        "CSCcode": { "name": "CSCcode" },
        "cc_no": { "name": "cc_no" },
        "billingcard_number": { "name": "billingcard_number" },
        "paymentCcNumber": { "name": "paymentCcNumber" },
        "billingexpirydate": { "name": "billingexpirydate" },
        "billingexpirationdate": { "name": "billingexpirationdate" },
        "exp_month": { "name": "exp_month" },
        "expYear": { "name": "expYear" },
        "exp_mm": { "name": "exp_mm" },
        "exp_yy": { "name": "exp_yy" },
        "cardExp": { "name": "cardExp" },
        "ccExp": { "name": "ccExp" },
        // And in the languages of the forms people meet.
        "label Kartennummer": { "label": "Kartennummer" },
        "label Kreditkarte": { "label": "Kreditkarte" },
        "label Kaartnummer": { "label": "Kaartnummer" },
        "label Numéro de carte": { "label": "Num\u{e9}ro de carte" },
        "label Número de tarjeta": { "label": "N\u{fa}mero de tarjeta" },
        "label Numero della carta": { "label": "Numero della carta" },
        "label Número do cartão": { "label": "N\u{fa}mero do cart\u{e3}o" },
        "label Prüfnummer": { "label": "Pr\u{fc}fnummer" },
        "label Cryptogramme visuel": { "label": "Cryptogramme visuel" },
        "label Ablaufdatum": { "label": "Ablaufdatum" },
        "label Vervaldatum": { "label": "Vervaldatum" },
        "label Date d’expiration": { "label": "Date d\u{2019}expiration" },
        "label Fecha de vencimiento": { "label": "Fecha de vencimiento" },
        "label Fecha de caducidad": { "label": "Fecha de caducidad" },
        "label Data di scadenza": { "label": "Data di scadenza" },
        "label Sicherheitscode": { "label": "Sicherheitscode" },
        "label Code de sécurité": { "label": "Code de s\u{e9}curit\u{e9}" },
        "label Beveiligingscode": { "label": "Beveiligingscode" },
        "label Verificatiecode": { "label": "Verificatiecode" },
        "label Código de seguridad": { "label": "C\u{f3}digo de seguridad" },
        "label Código de segurança": { "label": "C\u{f3}digo de seguran\u{e7}a" },
        "label Código de verificación": { "label": "C\u{f3}digo de verificaci\u{f3}n" },
        "label Codice di sicurezza": { "label": "Codice di sicurezza" },
        "label Codice di verifica": { "label": "Codice di verifica" },
        "label Gültig bis": { "label": "G\u{fc}ltig bis" },
        "label Verloopdatum": { "label": "Verloopdatum" },
        "label Geldig tot": { "label": "Geldig tot" },
        "label Fecha de expiración": { "label": "Fecha de expiraci\u{f3}n" },
        "label Data de vencimento": { "label": "Data de vencimento" },
        "label Data de expiração": { "label": "Data de expira\u{e7}\u{e3}o" },
        "label Validade": { "label": "Validade" },
        "expiryDate1": { "name": "expiryDate1" },
        "card_holder": { "name": "card_holder" },
        "securityCode": { "id": "securityCode" },
        "Card number": { "aria-label": "Card number" },
        "CVC": { "placeholder": "CVC" },
        "label Expiry date": { "label": "Expiry date" },
        "cc-number": { "name": "n1", "autocomplete": "cc-number" },
        "password": { "name": "n2", "type": "password" },
    });
    let ordinary: Value = json!({
        "discardNotes": { "name": "discardNotes" },
        "cardNotes": { "name": "cardNotes" },
        "cardNotes1": { "name": "cardNotes1" },
        "scorecard": { "name": "scorecard" },
        "cc_notes": { "name": "cc_notes" },
        "experience": { "name": "experience" },
        "expected_month": { "name": "expected_month" },
        "Gutscheincode": { "label": "Gutscheincode" },
        "C\u{f3}digo postal": { "label": "C\u{f3}digo postal" },
        "Postcode": { "label": "Postcode" },
        "Bestelnummer": { "label": "Bestelnummer" },
        "Gift card note": { "aria-label": "Gift card note" },
        "label Gift card note": { "label": "Gift card note" },
        "Promo code": { "placeholder": "Promo code" },
        "q": { "name": "q" },
    });
    let script = bruh_browser::testing::sensitive_field_script();
    let out = on_page(&format!(
        r#"
        {script}
        const said = {{}};
        for (const [name, {{ label, ...attributes }}] of Object.entries({{ ...{sensitive}, ...{ordinary} }})) {{
          const el = new Element("input", attributes);
          if (label) el.labels = [{{ textContent: label }}];
          said[name] = sensitiveField(el);
        }}
        // A form as the agent reads it: the card's number is not in it.
        const form = new Element("form", {{}}, "Card 4111 1111 1111 1111 for Ada");
        const number = field("number", {{ name: "cardNumber1" }});
        number.value = "4111 1111 1111 1111";
        const nick = field("nick", {{ name: "nickname" }});
        nick.value = "Ada";
        form.append(number, nick);
        return {{ said, text: safeText(form) }};
    "#
    ));
    for (name, _) in sensitive.as_object().unwrap() {
        assert_eq!(out["said"][name], true, "{name}: {out}");
    }
    for (name, _) in ordinary.as_object().unwrap() {
        assert_eq!(out["said"][name], false, "{name}: {out}");
    }
    assert_eq!(out["text"], "Card (sensitive value not shown) for Ada");
}

/// The question asked after a click: somewhere to type is a text field, a
/// textarea or an editor, followed through open shadow roots; not a button,
/// a checkbox, a field a phone opens a picker for, a field that is readonly
/// or disabled, or a shadow host focused itself. A focused frame is named,
/// to be asked in turn.
#[test]
fn focus_is_somewhere_to_type_only_in_what_takes_typing() {
    let question = bruh_browser::testing::editable_focus_script();
    let out = on_page(&format!(
        r#"
        const ask = (el) => {{
          document.activeElement = el;
          return {question};
        }};
        const input = (attributes, set = {{}}) => Object.assign(new Element("input", attributes), set);
        const shadowed = (inner) => {{
          const host = new Element("x-field");
          const root = host.attachShadow({{ mode: "open" }});
          root.append(inner);
          root.activeElement = inner;
          return host;
        }};
        const editor = Object.assign(new Element("div"), {{ isContentEditable: true }});
        const frame = new Element("iframe");
        frame.contentWindow = {{ frame: "inner" }};
        const named = ask(frame);
        return {{
          text: ask(input({{ type: "text" }})),
          untyped: ask(input({{}})),
          email: ask(input({{ type: "Email" }})),
          textarea: ask(new Element("textarea")),
          editor: ask(editor),
          shadow: ask(shadowed(input({{}}))),
          nested: ask(shadowed(shadowed(input({{}})))),
          button: ask(new Element("button")),
          checkbox: ask(input({{ type: "checkbox" }})),
          date: ask(input({{ type: "date" }})),
          time: ask(input({{ type: "time" }})),
          readonly: ask(input({{ type: "text" }}, {{ readOnly: true }})),
          disabled: ask(input({{ type: "text" }}, {{ disabled: true }})),
          readonlyInShadow: ask(shadowed(input({{}}, {{ readOnly: true }}))),
          hostItself: ask(new Element("x-field")),
          body: ask(document.body),
          nothing: ask(null),
          frame: named[0] === frame.contentWindow && named[3] === "focused frame",
        }};
    "#
    ));
    let expected = json!({
        "text": true, "untyped": true, "email": true, "textarea": true, "editor": true,
        "shadow": true, "nested": true,
        "button": false, "checkbox": false, "date": false, "time": false,
        "readonly": false, "disabled": false, "readonlyInShadow": false,
        "hostItself": false, "body": false, "nothing": false,
        "frame": true,
    });
    assert_eq!(out, expected);
}

/// A click on something that is not a control is told as what it is when
/// that is short to say, else as where on the page it was: a container's text
/// is everything in it. Something the page made clickable (the pointer
/// cursor) is still named as the thing clicked.
#[test]
fn a_click_on_the_page_itself_says_where_not_everything_it_holds() {
    let (out, _) = run(
        "",
        r#"
        const el = (tag, attributes = {}, text = "") => new Element(tag, attributes, text);
        const nav = el("nav");
        nav.append(el("h2", {}, "Contents"));
        const main = el("main");
        const title = el("h1", {}, "WebRTC");
        const lead = el("section", { id: "lead" }, "WebRTC Original authors Justin Uberti Peter Thatcher Release 2011; 15 years ago, an open standard");
        const apps = el("section", { id: "apps" }, "Applications WebRTC is used in video calls, file sharing and remote desktops across browsers");
        const appsTitle = el("h2", {}, "Applications");
        apps.append(appsTitle);
        const line = el("p", {}, "Hello there");
        const logo = el("img", { alt: "Logo" });
        const card = el("div", { cursor: "pointer" }, "Wireless Headphones Pro, noise cancelling, forty hours of battery, free delivery");
        const price = el("span", {}, "$199");
        card.append(price);
        main.append(title, lead, apps, line, logo, card);
        document.body.append(nav, main);
        const said = (target) => {
          reports.length = 0;
          dispatch("click", target);
          return reports[0].target;
        };
        return {
          lead: said(lead),
          apps: said(apps),
          heading: said(appsTitle),
          line: said(line),
          logo: said(logo),
          card: said(price),
        };
        "#,
    );
    assert_eq!(
        out,
        json!({
            "lead": "the page under heading \"WebRTC\"",
            "apps": "the page under heading \"Applications\"",
            "heading": "heading \"Applications\"",
            "line": "text \"Hello there\"",
            "logo": "image \"Logo\"",
            "card": "div \"Wireless Headphones Pro, noise cancelling, forty hours of battery, free delivery\"",
        })
    );
}

/// A step's selector finds the element it names and no other, so a repro can
/// click it again: an id, then a test id, name, label, link, title or
/// placeholder unique where it lives, then a short path from the nearest
/// ancestor with an id. A duplicated id is not trusted.
#[test]
fn a_steps_selector_finds_its_element_alone() {
    let (out, _) = run(
        "",
        r#"
        const el = (tag, attributes = {}, text = "") => new Element(tag, attributes, text);
        const list = el("ol", { id: "results" });
        const item = (link) => { const li = el("li"); li.append(link); list.append(li); return link; };
        const go = el("button", { id: "go" }, "Go");
        const toA = item(el("a", { href: "/wiki/A" }, "A"));
        const toB = item(el("a", { href: "/wiki/B" }, "B"));
        const titled = item(el("a", { href: "/wiki/B", title: "B, \"again\"" }, "B again"));
        const twin1 = item(el("a", { href: "/wiki/C" }, "C"));
        const twin2 = item(el("a", { href: "/wiki/C" }, "C"));
        const dup1 = el("button", { id: "dup" }, "One");
        const dup2 = el("button", { id: "dup", "aria-label": "Second" }, "Two");
        document.body.append(go, list, dup1, dup2);
        const said = (target) => {
          reports.length = 0;
          dispatch("click", target);
          const selector = reports[0].selector;
          const found = document.querySelectorAll(selector);
          return [selector, found.length === 1 && found[0] === target];
        };
        return {
          go: said(go),
          toA: said(toA),
          toB: said(toB),
          titled: said(titled),
          twin: said(twin2),
          dup: said(dup2),
        };
        "#,
    );
    assert_eq!(
        out,
        json!({
            "go": ["button#go", true],
            "toA": ["a[href=\"/wiki/A\"]", true],
            // Its link is the titled one's too: the path tells them apart.
            "toB": ["#results > li:nth-of-type(2) > a", true],
            "titled": ["a[title=\"B, \\\"again\\\"\"]", true],
            "twin": ["#results > li:nth-of-type(5) > a", true],
            "dup": ["button[aria-label=\"Second\"]", true],
        })
    );
}

#[test]
fn injected_secrets_weakset_redacts_text_inputs_across_read_page_page_text_readback_and_recorder() {
    let focus_secret = bruh_browser::testing::focus_secret_text_script("ref_testns_0").unwrap();
    let read_page = bruh_browser::testing::read_page_script();
    let page_text = bruh_browser::testing::page_text_script();
    let text_value = bruh_browser::testing::text_value_script("ref_testns_0").unwrap();

    // Minimal DOM extensions required by `read_page` and `focus_secret_text`.
    let dom_shim = r#"
        window.innerWidth = 1280;
        window.innerHeight = 800;
        window.crypto = {
          getRandomValues(arr) {
            for (let i = 0; i < arr.length; i++) arr[i] = 0x12345678 + i;
            return arr;
          }
        };
        const origGetComputedStyle = window.getComputedStyle;
        window.getComputedStyle = (el) => ({
          ...origGetComputedStyle(el),
          visibility: "visible",
          display: "block",
          opacity: "1",
        });
        Object.defineProperty(Node.prototype, "isConnected", {
          get() { return this === document || this.getRootNode() === document; }
        });
        Object.defineProperty(Element.prototype, "ownerDocument", {
          get() { return document; }
        });
        Element.prototype.matches = function(selector) {
          if (selector.includes(":not(")) return this.tagName === "INPUT";
          return matches(this, selector);
        };
        Element.prototype.getBoundingClientRect = function() {
          return { left: 10, top: 10, width: 120, height: 24 };
        };
        Element.prototype.focus = function() { document.activeElement = this; };
        Element.prototype.select = function() {};
        const userField = field("u", { name: "username", "aria-label": "User" });
        const plainField = field("q", { name: "search", "aria-label": "Search" });
        const form = new Element("form");
        form.append(userField, plainField);
        document.body.append(form);
        document.__defineGetter__("defaultView", () => window);
        window.__bruhRefNamespace = "testns";
        window.__bruhRefs = [userField, plainField];
    "#;

    let (out, reports) = run(
        dom_shim,
        &format!(
            r#"
            userField.value = "alice@example.com";
            plainField.value = "shoes";
            document.body.textContent = "Sign in as alice@example.com for shoes";

            // Before marking in __bruhInjectedSecrets, ordinary username text field is NOT redacted.
            const readBefore = JSON.parse({read_page});
            const textBefore = {page_text};
            const readbackBefore = JSON.parse({text_value});
            const recBefore = await type(userField, "alice@example.com");

            // Focus via focus_secret_text (adds userField to window.__bruhInjectedSecrets).
            const focused = JSON.parse({focus_secret});
            // Simulate keystroke injection after focus_secret_text.
            userField.value = "alice@secret.org";
            document.body.textContent = "Sign in as alice@secret.org for shoes";

            const readAfter = JSON.parse({read_page});
            const textAfter = {page_text};
            const readbackAfter = JSON.parse({text_value});
            const recAfter = await type(userField, "alice@secret.org");
            const recPlain = await type(plainField, "shoes");

            return {{
              readBefore,
              textBefore,
              readbackBefore,
              recBefore,
              focused,
              readAfter,
              textAfter,
              readbackAfter,
              recAfter,
              recPlain,
            }};
            "#
        ),
    );

    // Before: unredacted.
    assert!(
        out["readBefore"]["lines"][0]
            .as_str()
            .unwrap()
            .contains("= \"alice@example.com\""),
        "{}",
        out["readBefore"]
    );
    assert!(
        out["textBefore"]
            .as_str()
            .unwrap()
            .contains("alice@example.com")
    );
    assert_eq!(out["readbackBefore"]["secret"], false);
    assert_eq!(out["recBefore"], json!({ "value": "alice@example.com" }));

    // After focus_secret_text: userField is in __bruhInjectedSecrets -> redacted EVERYWHERE!
    assert_eq!(
        out["readAfter"]["lines"][0],
        "text \"User\" [ref_testns_0] = (filled)"
    );
    assert_eq!(
        out["readAfter"]["lines"][1],
        "text \"Search\" [ref_testns_1] = \"shoes\""
    );
    assert!(
        !out["textAfter"]
            .as_str()
            .unwrap()
            .contains("alice@secret.org"),
        "{}",
        out["textAfter"]
    );
    assert!(
        out["textAfter"]
            .as_str()
            .unwrap()
            .contains("(sensitive value not shown)"),
        "{}",
        out["textAfter"]
    );
    assert_eq!(out["readbackAfter"]["secret"], true);
    assert_eq!(out["recAfter"], json!({ "length": 16 }));
    assert_eq!(out["recPlain"], json!({ "value": "shoes" }));
    assert!(!reports.contains("alice@secret.org"), "{reports}");
}

#[test]
fn text_readback_and_focus_preserve_input_textarea_whitespace_and_normalize_contenteditable() {
    let focus_input = bruh_browser::testing::focus_text_script("ref_testns_0").unwrap();
    let focus_textarea = bruh_browser::testing::focus_text_script("ref_testns_1").unwrap();
    let focus_editor = bruh_browser::testing::focus_text_script("ref_testns_2").unwrap();
    let read_input = bruh_browser::testing::text_value_script("ref_testns_0").unwrap();
    let read_textarea = bruh_browser::testing::text_value_script("ref_testns_1").unwrap();
    let read_editor = bruh_browser::testing::text_value_script("ref_testns_2").unwrap();

    let out = on_page(&format!(
        r#"
        Object.defineProperty(Node.prototype, "isConnected", {{
          get() {{ return this === document || this.getRootNode() === document; }}
        }});
        Object.defineProperty(Element.prototype, "ownerDocument", {{
          get() {{ return document; }}
        }});
        document.__defineGetter__("defaultView", () => window);
        document.createRange = () => ({{ selectNodeContents() {{}} }});
        window.getSelection = () => ({{ removeAllRanges() {{}}, addRange() {{}} }});
        Element.prototype.focus = function() {{ document.activeElement = this; }};
        Element.prototype.select = function() {{}};

        const input = field("single", {{ type: "text", name: "single" }});
        input.value = " foo ";
        const textarea = new Element("textarea", {{ name: "multi" }});
        textarea.value = " para1\r\npara2\n";
        const editor = Object.assign(new Element("div"), {{
          isContentEditable: true,
          textContent: " \u00a0hello\u00a0world\r\n ",
        }});
        document.body.append(input, textarea, editor);
        window.__bruhRefNamespace = "testns";
        window.__bruhRefs = [input, textarea, editor];

        return {{
          focusInput: JSON.parse({focus_input}),
          focusTextarea: JSON.parse({focus_textarea}),
          focusEditor: JSON.parse({focus_editor}),
          readInput: JSON.parse({read_input}),
          readTextarea: JSON.parse({read_textarea}),
          readEditor: JSON.parse({read_editor}),
        }};
        "#
    ));

    assert_eq!(
        out["focusInput"],
        json!({ "value": " foo ", "singleLine": true })
    );
    assert_eq!(
        out["focusTextarea"],
        json!({ "value": " para1\npara2\n", "singleLine": false })
    );
    assert_eq!(
        out["focusEditor"],
        json!({ "value": "hello world", "singleLine": false })
    );
    assert_eq!(
        out["readInput"],
        json!({ "value": " foo ", "secret": false, "contentEditable": false })
    );
    assert_eq!(
        out["readTextarea"],
        json!({ "value": " para1\npara2\n", "secret": false, "contentEditable": false })
    );
    assert_eq!(
        out["readEditor"],
        json!({ "value": "hello world", "secret": false, "contentEditable": true })
    );
}
